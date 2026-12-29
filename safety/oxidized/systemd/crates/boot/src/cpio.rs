//! `src/boot/cpio.c`: archives that the kernel unpacks as initrds
//! (<https://docs.kernel.org/driver-api/early-userspace/buffer-format.html>).

use alloc::vec::Vec;

use crate::efi::*;
use crate::efi_string::{CStr16, CString16, endswith_no_case, xstr16_to_ascii};
use crate::measure::tpm_log_ipl_event;
use crate::memory_util::ALIGN4;
use crate::proto::file_io::FileInfo;
use crate::proto::loaded_image::LoadedImage;
use crate::tpm2_pcr::{TPM2_PCR_KERNEL_CONFIG, TPM2_PCR_SYSEXTS};
use crate::util::*;

pub struct CpioTarget {
    /// Where the files are placed
    pub directory: &'static str,
    pub dir_mode: u32,
    /// Of the files in it
    pub access_mode: u32,
    /// Where the archive is measured into. Nowhere if it is `u32::MAX`.
    pub tpm_pcr: u32,
}

const S_IFREG: u32 = 0o100000;
const S_IFDIR: u32 = 0o040000;

/// Appends the header with a name, and makes room for `extra` bytes behind it.
fn pack_header(
    buffer: &mut Vec<u8>,
    inode_counter: &mut u32,
    mode: u32,
    name: &[&[u8]],
    extra: usize,
) -> Result {
    if *inode_counter == u32::MAX {
        // There is no number for another inode.
        return Err(EFI_OUT_OF_RESOURCES);
    }
    let name_len = name.iter().map(|n| n.len()).sum::<usize>() + 1;
    let name_size = u32::try_from(name_len).map_err(|_e| EFI_OUT_OF_RESOURCES)?;
    let content_size = u32::try_from(extra).map_err(|_e| EFI_LOAD_ERROR)?;
    let size = ALIGN4(6 + 13 * 8 + name_len)
        .checked_add(ALIGN4(extra))
        .ok_or(EFI_OUT_OF_RESOURCES)?;
    buffer
        .try_reserve(size)
        .map_err(|_e| EFI_OUT_OF_RESOURCES)?;

    let start = buffer.len();
    buffer.extend(b"070701");
    let fields = [
        *inode_counter,
        mode,
        0, // uid
        0, // gid
        1, // nlink
        // The time stays 0: it would be another one for each boot, and the archive goes into a PCR.
        0,
        content_size,
        0, // major(dev)
        0, // minor(dev)
        0, // major(rdev)
        0, // minor(rdev)
        name_size,
        0, // "crc"
    ];
    *inode_counter += 1;
    for field in fields {
        let digit = |i: u32| b"0123456789abcdef"[(field >> (4 * i) & 0xf) as usize];
        buffer.extend((0..8).rev().map(digit));
    }
    for part in name {
        buffer.extend(*part);
    }
    buffer.push(0);
    pad4(buffer, start);
    Ok(())
}

/// Appends NUL bytes until the size is a multiple of 4, counted from `start`.
fn pad4(buffer: &mut Vec<u8>, start: usize) {
    buffer.resize(start + ALIGN4(buffer.len() - start), 0);
}

/// Appends a file.
pub fn pack_cpio_one(
    fname: &CStr16,
    contents: &[u8],
    target: &CpioTarget,
    inode_counter: &mut u32,
    cpio_buffer: &mut Vec<u8>,
) -> Result {
    let fname = xstr16_to_ascii(fname).ok_or(EFI_INVALID_PARAMETER)?;
    let start = cpio_buffer.len();
    pack_header(
        cpio_buffer,
        inode_counter,
        target.access_mode | S_IFREG,
        &[target.directory.as_bytes(), b"/", &fname],
        contents.len(),
    )?;
    cpio_buffer.extend(contents);
    pad4(cpio_buffer, start);
    Ok(())
}

fn pack_cpio_dir(
    path: &str,
    access_mode: u32,
    inode_counter: &mut u32,
    cpio_buffer: &mut Vec<u8>,
) -> Result {
    pack_header(
        cpio_buffer,
        inode_counter,
        access_mode | S_IFDIR,
        &[path.as_bytes()],
        0,
    )
}

/// Appends the directory of `target` and all above it. They have to come before the files in them, and those above have mode 0555.
pub fn pack_cpio_prefix(
    target: &CpioTarget,
    inode_counter: &mut u32,
    cpio_buffer: &mut Vec<u8>,
) -> Result {
    let path = target.directory;
    for (i, _) in path.match_indices('/') {
        if i > 0 && !path[..i].ends_with('/') {
            pack_cpio_dir(&path[..i], 0o555, inode_counter, cpio_buffer)?;
        }
    }
    pack_cpio_dir(path, target.dir_mode, inode_counter, cpio_buffer)
}

/// Appends the record that ends the archive.
pub fn pack_cpio_trailer(cpio_buffer: &mut Vec<u8>) {
    // The kernel reads hexadecimal numbers of both kinds, upstream's have a capital B here.
    const TRAILER: &[u8; 124] = b"070701\
        00000000000000000000000000000000000000010000000000000000\
        000000000000000000000000000000000000000B00000000\
        TRAILER!!!\0\0\0\0";
    cpio_buffer.extend(TRAILER);
}

fn measure(buffer: &[u8], target: &CpioTarget, tpm_description: Option<&CStr16>) -> Result<bool> {
    tpm_log_ipl_event(target.tpm_pcr, buffer, tpm_description).map_err(|err| {
        log_error_status!(
            err,
            "Unable to add cpio TPM measurement for PCR {} ({})",
            target.tpm_pcr,
            tpm_description.unwrap_or(u!("(null)"))
        )
    })
}

/// An archive with the files of a directory that end in `match_suffix` and not in `exclude_suffix`, and whether it was measured. Without
/// `dropin_dir` it is the ".extra.d" of the image. If there are none, there is no archive but an empty buffer.
pub fn pack_cpio(
    loaded_image: LoadedImage,
    dropin_dir: Option<&CStr16>,
    match_suffix: Option<&CStr16>,
    exclude_suffix: Option<&CStr16>,
    target: &CpioTarget,
    tpm_description: Option<&CStr16>,
) -> Result<(Vec<u8>, bool)> {
    let nothing = Ok((Vec::new(), false));

    if loaded_image.DeviceHandle.is_null() {
        return nothing;
    }
    let root = match open_volume(loaded_image.DeviceHandle) {
        Ok(root) => root,
        // A boot loader that does not implement the file system protocol for its device.
        Err(EFI_UNSUPPORTED) => return nothing,
        Err(err) => return Err(log_error_status!(err, "Unable to open root directory")),
    };

    let rel_dropin_dir;
    let dropin_dir = match dropin_dir {
        Some(dir) => dir,
        None => match get_extra_dir(loaded_image.file_path().as_deref()) {
            Some(dir) => {
                rel_dropin_dir = dir;
                &rel_dropin_dir
            }
            None => return nothing,
        },
    };
    let extra_dir = match open_directory(&root, dropin_dir) {
        Ok(dir) => dir,
        Err(EFI_NOT_FOUND) => return nothing,
        Err(err) => {
            return Err(log_error_status!(
                err,
                "Failed to open extra directory of loaded image"
            ));
        }
    };

    let mut items: Vec<CString16> = Vec::new();
    let mut dirent = FileInfo::new();
    while readdir(&extra_dir, &mut dirent)
        .map_err(|err| log_error_status!(err, "Failed to read extra directory of loaded image"))?
    {
        let name = dirent.FileName();
        let has = |suffix: &CStr16| endswith_no_case(name, suffix).is_some();
        if name.first() == Some(&b'.'.into())
            || dirent.is_directory()
            || !match_suffix.is_none_or(has)
            || exclude_suffix.is_some_and(has)
            || !is_ascii(name)
            // Linux allows no longer name.
            || name.len() > 255
        {
            continue;
        }
        items.push(name.to_cstring16());
    }
    if items.is_empty() {
        return nothing;
    }

    // The order in the directory is arbitrary, that of the measurements must not be.
    sort_pointer_array(&mut items, Ord::cmp);

    let mut inode = 1;
    let mut buffer = Vec::new();
    pack_cpio_prefix(target, &mut inode, &mut buffer)
        .map_err(|err| log_error_status!(err, "Failed to pack cpio prefix"))?;
    for item in &items {
        let content = match file_read(&extra_dir, item, 0, 0) {
            Ok(content) => content,
            Err(err) => {
                log_warning_status!(err, "Failed to read {item}, ignoring");
                continue;
            }
        };
        pack_cpio_one(item, &content, target, &mut inode, &mut buffer)
            .map_err(|err| log_error_status!(err, "Failed to pack cpio file {item}"))?;
    }
    pack_cpio_trailer(&mut buffer);

    let measured = measure(&buffer, target, tpm_description)?;
    Ok((buffer, measured))
}

/// The same with a single file, which has these contents.
pub fn pack_cpio_literal(
    data: &[u8],
    target: &CpioTarget,
    target_filename: &CStr16,
    tpm_description: Option<&CStr16>,
) -> Result<(Vec<u8>, bool)> {
    let mut inode = 1;
    let mut buffer = Vec::new();
    pack_cpio_prefix(target, &mut inode, &mut buffer)
        .map_err(|err| log_error_status!(err, "Failed to pack cpio prefix"))?;
    pack_cpio_one(target_filename, data, target, &mut inode, &mut buffer)
        .map_err(|err| log_error_status!(err, "Failed to pack cpio file {target_filename}"))?;
    pack_cpio_trailer(&mut buffer);
    let measured = measure(&buffer, target, tpm_description)?;
    Ok((buffer, measured))
}

// In one place, so that the modes are the same wherever they are used.

pub const cpio_target_credentials: CpioTarget = CpioTarget {
    directory: ".extra/credentials",
    dir_mode: 0o500,
    access_mode: 0o400,
    tpm_pcr: TPM2_PCR_KERNEL_CONFIG,
};

pub const cpio_target_global_credentials: CpioTarget = CpioTarget {
    directory: ".extra/global_credentials",
    dir_mode: 0o500,
    access_mode: 0o400,
    tpm_pcr: TPM2_PCR_KERNEL_CONFIG,
};

pub const cpio_target_sysext: CpioTarget = CpioTarget {
    directory: ".extra/sysext",
    dir_mode: 0o555,
    access_mode: 0o444,
    tpm_pcr: TPM2_PCR_SYSEXTS,
};

pub const cpio_target_global_sysext: CpioTarget = CpioTarget {
    directory: ".extra/global_sysext",
    dir_mode: 0o555,
    access_mode: 0o444,
    tpm_pcr: TPM2_PCR_SYSEXTS,
};

pub const cpio_target_confext: CpioTarget = CpioTarget {
    directory: ".extra/confext",
    dir_mode: 0o555,
    access_mode: 0o444,
    tpm_pcr: TPM2_PCR_KERNEL_CONFIG,
};

pub const cpio_target_global_confext: CpioTarget = CpioTarget {
    directory: ".extra/global_confext",
    dir_mode: 0o555,
    access_mode: 0o444,
    tpm_pcr: TPM2_PCR_KERNEL_CONFIG,
};

pub const cpio_target_meta: CpioTarget = CpioTarget {
    directory: ".extra",
    dir_mode: 0o555,
    access_mode: 0o444,
    tpm_pcr: u32::MAX,
};

pub const cpio_target_meta_secret: CpioTarget = CpioTarget {
    directory: ".extra",
    dir_mode: 0o555,
    access_mode: 0o400,
    tpm_pcr: u32::MAX,
};

#[cfg(test)]
#[path = "tests/cpio.rs"]
mod tests;
