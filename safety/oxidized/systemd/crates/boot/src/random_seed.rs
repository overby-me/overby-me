//! `src/boot/random-seed.c`: makes a random seed for the kernel, from a file on the ESP and whatever else the firmware has to offer.

use core::mem::offset_of;
use core::ptr;

use alloc::vec::Vec;

use crate::efi::*;
use crate::efi_efivars::{LOADER_GUID, efivar_get_raw};
use crate::efi_log::{LOG_DEBUG, LOG_ERR};
use crate::efi_string::CStr16;
use crate::firmware::{free_pool, install_configuration_table, locate_protocol};
use crate::memory_util::{Erase, explicit_bzero_safe};
use crate::proto::file_io::*;
use crate::proto::rng::EFI_RNG_PROTOCOL;
use crate::runtime::{BS, RT};
use crate::secure_boot::secure_boot_enabled;
use crate::sha256::{SHA256_DIGEST_SIZE, Sha256};
use crate::util::{
    EFI_STATUS_IS_WRITE_REFUSED, find_configuration_table, get_file_info, get_volume_ro,
};

pub const LINUX_EFI_RANDOM_SEED_TABLE_GUID: EFI_GUID = EFI_GUID::new(
    0x1ce1e5bc,
    0x7ceb,
    0x42f2,
    [0x81, 0xe5, 0x8a, 0xad, 0xf1, 0x80, 0xf5, 0x7b],
);

const RANDOM_MAX_SIZE_MIN: u64 = 32;
const RANDOM_MAX_SIZE_MAX: u64 = 32 * 1024;

/// What the random number generator of Linux takes.
const DESIRED_SEED_SIZE: usize = SHA256_DIGEST_SIZE;

/// So that nobody who uses the same inputs elsewhere gets the same.
const HASH_LABEL: &[u8] = b"systemd-boot random seed label v1";

const RANDOM_SEED_PATH: &CStr16 = u!("\\loader\\random-seed");

/// `struct linux_efi_random_seed`: the size, and as many bytes behind it.
#[repr(C)]
struct SeedTable {
    size: u32,
    seed: [u8; 0],
}

/// The seed in the table that the firmware has for Linux, if there is one. Whoever derives something from it has to change it afterwards.
///
/// # Safety
///
/// There must not be another reference to it.
pub unsafe fn linux_efi_random_seed() -> Option<&'static mut [u8]> {
    let table = find_configuration_table(&LINUX_EFI_RANDOM_SEED_TABLE_GUID).cast::<SeedTable>();
    if table.is_null() {
        return None;
    }
    // SAFETY: a table with this GUID begins with the size.
    let size = unsafe { ptr::read_unaligned(table.cast::<u32>()) } as usize;
    // SAFETY: the seed is behind the size.
    let seed = unsafe { table.byte_add(offset_of!(SeedTable, seed)) }.cast::<u8>();
    // SAFETY: it has this size, and the caller promises the rest.
    Some(unsafe { core::slice::from_raw_parts_mut(seed, size) })
}

fn acquire_rng(buffer: &mut [u8]) -> Result {
    let rng = locate_protocol::<EFI_RNG_PROTOCOL>()?;
    rng.get_rng(buffer).inspect_err(|err| {
        // Some are not ready so early.
        if *err != EFI_NOT_READY {
            log_warning_status!(*err, "Failed to acquire RNG data, proceeding without");
        }
    })
}

/// A secret that the installer has put into a variable, so that copies of a disk image have different seeds.
fn acquire_system_token() -> Result<Erase<Vec<u8>>> {
    let data = efivar_get_raw(&LOADER_GUID, u!("LoaderSystemToken")).inspect_err(|err| {
        if *err != EFI_NOT_FOUND {
            log_error_status!(*err, "Failed to read LoaderSystemToken EFI variable");
        }
    })?;
    if data.is_empty() {
        return Err(log_error_synthetic!(
            EFI_NOT_FOUND,
            "System token too short, ignoring."
        ));
    }
    Ok(Erase(data))
}

fn random_seed_file_read_only(root_dir: &File) -> bool {
    root_dir
        .open(RANDOM_SEED_PATH, EFI_FILE_MODE_READ, 0)
        .inspect_err(|err| {
            if *err != EFI_NOT_FOUND {
                log_debug_status!(
                    *err,
                    "Failed to open random seed file for reading, ignoring"
                );
            }
        })
        .and_then(|handle| {
            get_file_info(&handle).inspect_err(|err| {
                log_debug_status!(
                    *err,
                    "Failed to get file info of random seed file, ignoring"
                );
            })
        })
        .is_ok_and(|info| info.is_read_only())
}

/// That a file cannot be written is nothing special.
fn level_for(err: EFI_STATUS) -> u8 {
    if EFI_STATUS_IS_WRITE_REFUSED(err) {
        LOG_DEBUG
    } else {
        LOG_ERR
    }
}

/// The file with the seed, and whether it is new.
fn open_seed_file(root_dir: &File, may_create: bool) -> Result<(File, bool)> {
    let rw = EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE;
    match root_dir.open(RANDOM_SEED_PATH, rw, 0) {
        Ok(file) => return Ok((file, false)),
        Err(EFI_NOT_FOUND) if may_create => {}
        Err(err) => {
            let level = if err == EFI_NOT_FOUND {
                LOG_DEBUG
            } else {
                level_for(err)
            };
            return Err(log_full_status!(
                level,
                err,
                "Failed to open random seed file"
            ));
        }
    }
    // The directory is missing if there is no systemd-boot. If it is there we do not ask to write to it, because some firmware refuses that.
    let dir = match root_dir.open(u!("\\loader"), EFI_FILE_MODE_READ, 0) {
        Err(EFI_NOT_FOUND) => root_dir.open(
            u!("\\loader"),
            rw | EFI_FILE_MODE_CREATE,
            EFI_FILE_DIRECTORY,
        ),
        r => r,
    }
    .map_err(|err| {
        log_full_status!(
            level_for(err),
            err,
            "Failed to open or create loader directory"
        )
    })?;
    dir.open(u!("random-seed"), rw | EFI_FILE_MODE_CREATE, 0)
        .map(|file| (file, true))
        .map_err(|err| log_full_status!(level_for(err), err, "Failed to open random seed file"))
}

/// Writes all of `data` at `position`, and makes sure that it is on the disk.
fn write_seed_file(handle: &File, position: u64, data: &[u8]) -> Result {
    if position > 0 {
        handle.set_position(position).map_err(|err| {
            log_error_status!(err, "Failed to seek to offset of random seed file")
        })?;
    }
    let n = handle
        .write(data)
        .map_err(|err| log_full_status!(level_for(err), err, "Failed to write random seed file"))?;
    if n != data.len() {
        return Err(log_error_synthetic!(
            EFI_PROTOCOL_ERROR,
            "Short write on random seed file."
        ));
    }
    handle
        .flush()
        .map_err(|err| log_full_status!(level_for(err), err, "Failed to flush random seed file"))
}

/// Hashes the seed of the file, and leaves the position where it was. Zeros of the same size remain, which are for the file.
fn read_seed_file(handle: &File, size: u64, hash: &mut Sha256) -> Result<Vec<u8>> {
    let size = usize::try_from(size).unwrap_or(usize::MAX);
    if size as u64 > RANDOM_MAX_SIZE_MAX {
        return Err(log_error_synthetic!(
            EFI_INVALID_PARAMETER,
            "Random seed file is too large."
        ));
    }
    let mut seed = alloc::vec![0; size];
    let r = handle.read(&mut seed);
    if r == Ok(size) {
        hash.process_sized(&seed);
    }
    explicit_bzero_safe(&mut seed);
    let n = r.map_err(|err| log_error_status!(err, "Failed to read random seed file"))?;
    if n != size {
        return Err(log_error_synthetic!(
            EFI_PROTOCOL_ERROR,
            "Short read on random seed file."
        ));
    }
    seek_to_beginning(handle)?;
    Ok(seed)
}

fn seek_to_beginning(handle: &File) -> Result {
    handle
        .set_position(0)
        .map_err(|err| log_error_status!(err, "Failed to seek to beginning of random seed file"))
}

/// Updates the seed on the ESP, and gives the kernel another one.
///
/// Both come from a hash of LABEL || sizeof(input1) || input1 || ... || sizeof(inputN) || inputN.
pub fn process_random_seed(root_dir: &File) -> Result {
    // A seed that cannot be updated would be the same at each boot, so it is not used.
    match get_volume_ro(root_dir) {
        Ok(true) => {
            log_debug!("Volume is read-only, not updating random seed.");
            return Ok(());
        }
        Ok(false) => {}
        Err(err) => {
            log_debug_status!(
                err,
                "Failed to determine if volume is read-only, assuming not"
            );
        }
    }
    let read_only = || {
        log_debug!("Random seed file is read-only, not updating random seed.");
        Ok(())
    };
    // With this attribute it stays as it is, for disk images that are copied to many systems.
    if random_seed_file_read_only(root_dir) {
        return read_only();
    }

    let mut hash = Sha256::new();
    hash.process_bytes(HASH_LABEL);

    // What an earlier boot loader has left. It stays until there is a new one, in case that we fail.
    let mut seeded_by_efi = {
        // SAFETY: the only reference in this function, and gone at the end of the block.
        let previous = unsafe { linux_efi_random_seed() }.unwrap_or_default();
        hash.process_sized(previous);
        previous.len() >= DESIRED_SEED_SIZE
    };

    // Not necessary, but it helps if somebody has put a seed into an image that is copied many times.
    let mut random_bytes = Erase([0; DESIRED_SEED_SIZE]);
    if acquire_rng(&mut random_bytes[..]).is_ok() {
        seeded_by_efi = true;
        hash.process_sized(&random_bytes[..]);
    } else {
        // Then there is nothing but the ESP, which anybody can write to.
        if !seeded_by_efi && secure_boot_enabled() {
            return Err(EFI_NOT_FOUND);
        }
        hash.process_sized(&[]);
    }

    match acquire_system_token() {
        // Not from a good source, and not enough of it. Like upstream this is no error.
        Ok(token) if token.len() < DESIRED_SEED_SIZE && !seeded_by_efi => return Ok(()),
        Ok(token) => hash.process_sized(&token[..]),
        Err(err) if !seeded_by_efi => return Err(err),
        Err(_) => hash.process_sized(&[]),
    }

    let (handle, mut created) = open_seed_file(root_dir, seeded_by_efi)?;
    let mut file_size = 0;
    if !created {
        let info = get_file_info(&handle)
            .map_err(|err| log_error_status!(err, "Failed to get file info for random seed"))?;
        if info.is_read_only() {
            return read_only();
        }
        file_size = info.FileSize();
        // Somebody may have turned the computer off just when it was created.
        created = file_size < RANDOM_MAX_SIZE_MIN;
    }
    let zeros = if created {
        hash.process_sized(&[]);
        Vec::new()
    } else {
        read_seed_file(&handle, file_size, &mut hash)?
    };

    // This is another number at each boot, so that the seed is another one too if what we write gets lost.
    let mut uefi_monotonic_counter = 0u64;
    // SAFETY: there is a place for the result.
    let r = unsafe { (BS().GetNextMonotonicCount)(&raw mut uefi_monotonic_counter) }.ok();
    if let Err(err) = r
        && !seeded_by_efi
    {
        return Err(log_error_status!(
            err,
            "Failed to acquire UEFI monotonic counter"
        ));
    }
    hash.process_sized(&uefi_monotonic_counter.to_le_bytes());

    // Many a clock does not work.
    let mut now = [0u8; size_of::<EFI_TIME>()];
    // SAFETY: there is a place for the result, the firmware writes it byte by byte or aligned as it likes on this processor.
    let r = unsafe { (RT().GetTime)(now.as_mut_ptr().cast(), ptr::null_mut()) };
    hash.process_sized(if r == EFI_SUCCESS { &now } else { &[] });

    let hash_key = Erase(hash.finish());
    let derive = |n: u8| {
        let mut hash = Sha256::new();
        hash.process_bytes(&hash_key[..]);
        hash.process_bytes(&[n]);
        Erase(hash.finish())
    };
    let new_seed = derive(0);

    // Zeros for the rest of the file, if it is longer. It would be better to make it shorter, but drivers for file systems in firmware are
    // not to be trusted with that. The system does it.
    if zeros.len() > new_seed.len() {
        write_seed_file(&handle, new_seed.len() as u64, &zeros[new_seed.len()..])?;
        seek_to_beginning(&handle)?;
    }
    // It has to be on the disk before the kernel gets the other one.
    write_seed_file(&handle, 0, &new_seed[..])?;

    install_seed_table(&derive(1)[..])
}

/// Hands the seed to the kernel, and erases what it would have got otherwise.
fn install_seed_table(seed: &[u8]) -> Result {
    let previous = find_configuration_table(&LINUX_EFI_RANDOM_SEED_TABLE_GUID);

    let mut table = ptr::null_mut();
    let size = offset_of!(SeedTable, seed) + seed.len();
    // SAFETY: there is a place for the result.
    unsafe { (BS().AllocatePool)(EfiACPIReclaimMemory, size, &raw mut table) }
        .ok()
        .map_err(|err| log_error_status!(err, "Failed to allocate EFI table for random seed"))?;
    // SAFETY: just allocated with this size.
    let bytes = unsafe { core::slice::from_raw_parts_mut(table.cast::<u8>(), size) };
    let (header, place) = bytes.split_at_mut(offset_of!(SeedTable, seed));
    header.copy_from_slice(&(seed.len() as u32).to_le_bytes());
    place.copy_from_slice(seed);

    // SAFETY: that is what Linux expects, and nobody frees it.
    let r = unsafe { install_configuration_table(&LINUX_EFI_RANDOM_SEED_TABLE_GUID, table) };
    if let Err(err) = r {
        explicit_bzero_safe(place);
        // SAFETY: the firmware has not taken it.
        unsafe { free_pool(table) };
        return Err(log_error_status!(
            err,
            "Failed to install EFI table for random seed"
        ));
    }

    if !previous.is_null() {
        // SAFETY: a table with this GUID begins with the size.
        let size = unsafe { ptr::read_unaligned(previous.cast::<u32>()) } as usize;
        // SAFETY: it is as long as it says, and the firmware does not know it anymore.
        let old = unsafe {
            core::slice::from_raw_parts_mut(
                previous.cast::<u8>(),
                offset_of!(SeedTable, seed) + size,
            )
        };
        explicit_bzero_safe(old);
        // SAFETY: a table of the firmware is from the pool, and it has forgotten this one.
        unsafe { free_pool(previous) };
    }
    Ok(())
}
