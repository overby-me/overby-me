//! `src/boot/boot-secret.c`: a secret for the system that needs no TPM.
//!
//! It comes from a secret in a variable that nobody can read anymore when the firmware has handed over to the kernel. The system gets a hash
//! of that in its initrd, and can protect with it what a TPM would protect otherwise. Two more things go into the hash, not to make the secret
//! better, but to have another one for each disk and for each system: a file on the ESP with random bytes, and the ID of the system.
//!
//! This is much weaker than a TPM: no isolation, no policies, only the hope that the firmware keeps its variables to itself. But the keys of
//! the owner in shim depend on that too.

use alloc::vec::Vec;

use crate::efi::*;
use crate::efi_efivars::{LOADER_GUID, efivar_get_raw_full, set_variable};
use crate::efi_string::{CStr16, line_get_key_value};
use crate::memory_util::Erase;
use crate::proto::file_io::*;
use crate::proto::loaded_image::LoadedImage;
use crate::random_seed::linux_efi_random_seed;
use crate::sha256::{SHA256_DIGEST_SIZE, Sha256};
use crate::util::{EFI_STATUS_IS_WRITE_REFUSED, get_file_info, open_volume};

pub const BOOT_SECRET_SIZE: usize = SHA256_DIGEST_SIZE;

type Secret = [u8; BOOT_SECRET_SIZE];

const BOOT_SECRET_VARIABLE: &CStr16 = u!("LoaderBootSecret");
const BOOT_SECRET_MIXIN_PATH: &CStr16 = u!("\\loader\\boot-secret-mixin");

/// The seed for the kernel is as good a source of randomness as there is. Maybe we have made it ourselves, from everything that the firmware
/// has to offer.
fn random_seed_find_table() -> Result<&'static mut [u8]> {
    // SAFETY: process_random_seed() has returned, and nobody else here uses it.
    let Some(seed) = (unsafe { linux_efi_random_seed() }) else {
        return Err(log_debug_synthetic!(
            EFI_NOT_FOUND,
            "No random seed available, not creating a boot secret."
        ));
    };
    if seed.len() < BOOT_SECRET_SIZE {
        return Err(log_debug_synthetic!(
            EFI_NOT_FOUND,
            "Random seed is available, but too short."
        ));
    }
    Ok(seed)
}

fn hash_seed(label: &[u8], seed: &[u8]) -> Secret {
    let mut hash = Sha256::new();
    hash.process_bytes(label);
    hash.process_bytes(&(seed.len() as u32).to_le_bytes());
    hash.process_bytes(seed);
    hash.finish()
}

/// Replaces the beginning of the seed, so that nobody gets what something was derived from.
fn random_seed_evolve(seed: &mut [u8]) {
    let new = Erase(hash_seed(b"systemd-stub random seed evolve label v1", seed));
    seed[..new.len()].copy_from_slice(&new[..]);
}

/// Derives a new secret from the seed.
fn random_seed_make_secret(seed: &mut [u8]) -> Erase<Secret> {
    let secret = Erase(hash_seed(
        b"systemd-stub random seed make secret label v1",
        seed,
    ));
    random_seed_evolve(seed);
    secret
}

/// Reads the secret of the firmware, if it is one that the system cannot read.
fn read_efivar_secret() -> Result<Erase<Secret>> {
    let (data, attributes) = efivar_get_raw_full(&LOADER_GUID, BOOT_SECRET_VARIABLE)
        .map_err(|err| log_debug_status!(err, "Failed to read LoaderBootSecret EFI variable"))?;
    let data = Erase(data);
    // Not through a variable of its own, which would leave another copy behind.
    let mut secret = Erase([0; BOOT_SECRET_SIZE]);
    if data.len() != secret.len() {
        return Err(log_debug_synthetic!(
            EFI_PROTOCOL_ERROR,
            "Unexpected size of BootSecret EFI variable, ignoring."
        ));
    }
    secret.copy_from_slice(&data);
    let known =
        EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS;
    if attributes & known != EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS {
        return Err(log_debug_synthetic!(
            EFI_PROTOCOL_ERROR,
            "Unexpected attributes of BootSecret EFI variable, ignoring."
        ));
    }
    Ok(secret)
}

/// Makes one, and stores it.
fn setup_efivar_secret(seed: &mut [u8]) -> Result<Erase<Secret>> {
    let secret = random_seed_make_secret(seed);
    // Without EFI_VARIABLE_RUNTIME_ACCESS, that is the point.
    let flags = EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS;
    set_variable(&LOADER_GUID, BOOT_SECRET_VARIABLE, flags, &secret[..])
        .map_err(|err| log_debug_status!(err, "Failed to set boot secret EFI variable"))?;
    Ok(secret)
}

fn acquire_efivar_secret(seed: &mut [u8]) -> Result<Erase<Secret>> {
    match read_efivar_secret() {
        Err(EFI_NOT_FOUND) => setup_efivar_secret(seed),
        r => r,
    }
}

/// Fills the file.
fn setup_secret_mixin(handle: &File, seed: &mut [u8]) -> Result<Secret> {
    let mixin = random_seed_make_secret(seed);
    let n = handle
        .write(&mixin[..])
        .map_err(|err| log_debug_status!(err, "Failed to write secret mixin file"))?;
    if n != mixin.len() {
        return Err(log_debug_status!(
            EFI_LOAD_ERROR,
            "Short write while writing secret mixin file"
        ));
    }
    handle
        .flush()
        .map_err(|err| log_debug_status!(err, "Failed to flush secret mixin file"))?;
    Ok(*mixin)
}

/// What the file on the ESP has. If there is none it is made.
fn acquire_secret_mixin(root_dir: &File, seed: &mut [u8]) -> Result<Secret> {
    let path = BOOT_SECRET_MIXIN_PATH;
    let create = EFI_FILE_MODE_READ | EFI_FILE_MODE_WRITE | EFI_FILE_MODE_CREATE;
    let (handle, writable) = match root_dir.open(path, create, 0) {
        Ok(handle) => (handle, true),
        Err(err) if EFI_STATUS_IS_WRITE_REFUSED(err) => {
            let handle = root_dir.open(path, EFI_FILE_MODE_READ, 0).map_err(|err| {
                log_debug_status!(err, "Failed to read the boot secret mixin file '{path}'")
            })?;
            (handle, false)
        }
        Err(err) => {
            return Err(log_debug_status!(
                err,
                "Failed to access the boot secret mixin file '{path}'"
            ));
        }
    };

    let info = get_file_info(&handle).map_err(|err| {
        log_debug_status!(err, "Failed to get boot secret mixin file '{path}' info")
    })?;
    let size = info.FileSize();
    if size == 0 && writable {
        // Somebody may have made it so on purpose, to have none.
        if info.is_read_only() {
            return Err(log_debug_synthetic!(
                EFI_WRITE_PROTECTED,
                "Boot secret mixin file '{path}' is marked read-only, not initializing it."
            ));
        }
        return setup_secret_mixin(&handle, seed);
    }
    // It stays as it is, something could depend on it.
    if size < BOOT_SECRET_SIZE as u64 {
        return Err(log_debug_synthetic!(
            EFI_PROTOCOL_ERROR,
            "Boot secret mixin file '{path}' is too short {size} < {BOOT_SECRET_SIZE}"
        ));
    }

    let mut mixin = [0; BOOT_SECRET_SIZE];
    let n = handle
        .read(&mut mixin)
        .map_err(|err| log_debug_status!(err, "Failed to read boot secret mixin file '{path}'"))?;
    if n != mixin.len() {
        return Err(log_debug_synthetic!(
            EFI_PROTOCOL_ERROR,
            "Unexpected size from Read(): {n} != {BOOT_SECRET_SIZE}"
        ));
    }
    Ok(mixin)
}

/// The first `IMAGE_ID=`, or else the last `ID=`, or else "linux".
fn pick_id(osrel: &[u8]) -> Vec<u8> {
    let mut os_id = None;
    let mut pos = 0;
    while let Some((key, value)) = line_get_key_value(osrel, b"=", &mut pos) {
        match key {
            b"IMAGE_ID" => return value.to_vec(),
            b"ID" => os_id = Some(value),
            _ => {}
        }
    }
    os_id.unwrap_or(b"linux").to_vec()
}

fn derive_secret(efivar_secret: &Secret, secret_mixin: &Secret, id: &[u8]) -> Erase<Secret> {
    let mut hash = Sha256::new();
    hash.process_bytes(b"systemd-stub derive secret label v1");
    hash.process_bytes(efivar_secret);
    hash.process_bytes(secret_mixin);
    hash.process_sized(id);
    Erase(hash.finish())
}

/// The secret for the system. None if there is no device to have the file on.
pub fn prepare_boot_secret(
    loaded_image: LoadedImage,
    osrel: Option<&[u8]>,
) -> Result<Option<Erase<Secret>>> {
    if loaded_image.DeviceHandle.is_null() {
        return Ok(None);
    }
    let root = open_volume(loaded_image.DeviceHandle)?;
    let seed = random_seed_find_table()?;
    let efivar_secret = acquire_efivar_secret(seed)?;
    let secret_mixin = acquire_secret_mixin(&root, seed)?;
    let id = pick_id(osrel.unwrap_or_default());
    Ok(Some(derive_secret(&efivar_secret, &secret_mixin, &id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_id() {
        assert_eq!(pick_id(b""), b"linux");
        assert_eq!(pick_id(b"NAME=x\n"), b"linux");
        assert_eq!(pick_id(b"ID=a\nID='b'\nVERSION_ID=3\n"), b"b");
        assert_eq!(pick_id(b"IMAGE_ID=\"c\"\nIMAGE_ID=d\nID=a"), b"c");
        assert_eq!(pick_id(b"ID=\n"), b"");
        assert_eq!(pick_id(b"ID=a\0IMAGE_ID=b"), b"a");
    }
}
