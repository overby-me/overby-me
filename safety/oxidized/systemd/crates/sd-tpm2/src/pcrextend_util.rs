//! `src/shared/pcrextend-util.c`: the strings that get measured into PCRs, and asking the service to measure them.
//!
//! `pcrextend_verity_word()` and `pcrextend_verity_now()` are in sd-dissect, which this crate depends on.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};

use nix::fcntl::OFlag;
use sd_basic::blockdev_util::get_block_device_fd;
use sd_basic::chase::{ChaseFlags, chase_and_open_full};
use sd_basic::escape::xescape;
use sd_basic::hexdecoct::base64mem;
use sd_basic::id128::{id128_get_product, sd_id128_get_machine};
use sd_basic::log::LOG_DEBUG;
use sd_basic::mountpoint_util::is_mount_point_at;
use sd_basic::sha256::sha256_direct_hex;
use sd_basic::{
    Errno, Result, dlsym_table, log_debug, log_debug_errno, log_error_errno, log_notice_errno,
};
use sd_device::Device;
use sd_shared::log_error_synthetic;
use sd_userdb::user_record::{UserRecord, UserRecordLoadFlags, user_group_record_mangle};
use sd_varlink::Varlink;
use sd_varlink::json::{Builder, FormatFlags, format, normalize};

use crate::log_debug_synthetic;
use crate::tpm2_util::TPM2_PCR_KERNEL_CONFIG;

fn pcrextend_call(what: &str, parameters: Builder) -> Result {
    let mut vl = Varlink::connect_address("/run/systemd/io.systemd.PCRExtend")?;
    let reply = vl
        .call_full("io.systemd.PCRExtend.Extend", parameters)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to issue io.systemd.PCRExtend.Extend() varlink call"
            )
        })?;
    if let Some(id) = &reply.error_id {
        return Err(match sd_varlink::error_to_errno(id, &reply.parameters) {
            e @ Errno::EBADR => {
                log_debug_synthetic!(
                    e,
                    "Failed to issue io.systemd.PCRExtend.Extend() varlink call: {id}"
                )
            }
            e => log_debug_errno!(
                e,
                "Failed to issue io.systemd.PCRExtend.Extend() varlink call"
            ),
        });
    }
    log_debug!("Measurement of {what} completed.");
    Ok(())
}

/// Has a string measured into a PCR, or if there is a secret a hash of both. The error is quiet if there is no service.
pub fn pcrextend_pcr_now(pcr: u32, word: &str, secret: &[u8], event: &str) -> Result {
    let mut parameters = Builder::new().unsigned("pcr", pcr).string("text", word);
    if !secret.is_empty() {
        parameters = parameters.base64("secret", secret);
    }
    pcrextend_call(
        &format!("'{word}' into PCR {pcr}"),
        parameters.string("eventType", event),
    )
}

pub fn pcrextend_nvpcr_now(nvpcr: &str, word: &str, event: &str) -> Result {
    let parameters = Builder::new()
        .string("nvpcr", nvpcr)
        .string("text", word)
        .string("eventType", event);
    pcrextend_call(&format!("'{word}' into NvPCR '{nvpcr}'"), parameters)
}

dlsym_table! {
    /// The word has fields that only libblkid itself has the same way for every file system.
    struct LibBlkid("libblkid.so.1") {
        blkid_new_probe: fn() -> *mut c_void,
        blkid_free_probe: fn(*mut c_void),
        blkid_probe_set_device: fn(*mut c_void, c_int, i64, i64) -> c_int,
        blkid_probe_enable_superblocks: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_set_superblocks_flags: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_enable_partitions: fn(*mut c_void, c_int) -> c_int,
        blkid_probe_set_partitions_flags: fn(*mut c_void, c_int) -> c_int,
        blkid_do_safeprobe: fn(*mut c_void) -> c_int,
        blkid_probe_lookup_value: fn(*mut c_void, *const c_char, *mut *const c_char, *mut usize) -> c_int,
    }
}

const BLKID_SUBLKS_LABEL: c_int = 1 << 1;
const BLKID_SUBLKS_UUID: c_int = 1 << 3;
const BLKID_SUBLKS_TYPE: c_int = 1 << 5;
const BLKID_PARTS_ENTRY_DETAILS: c_int = 1 << 2;

struct Probe {
    lib: &'static LibBlkid,
    probe: *mut c_void,
}

impl Drop for Probe {
    fn drop(&mut self) {
        // SAFETY: nobody else has the probe, and it is not used after this.
        unsafe { (self.lib.blkid_free_probe)(self.probe) }
    }
}

impl Probe {
    fn value(&self, field: &CStr) -> String {
        let mut v = std::ptr::null();
        // SAFETY: the probe is valid as long as `self` is, and both pointers are to something that outlives the call.
        // The size may be left out.
        unsafe {
            (self.lib.blkid_probe_lookup_value)(
                self.probe,
                field.as_ptr(),
                &raw mut v,
                std::ptr::null_mut(),
            );
        }
        if v.is_null() {
            return String::new();
        }
        // SAFETY: the value is a string of the probe, which changes nothing before it is copied.
        unsafe { CStr::from_ptr(v) }.to_string_lossy().into_owned()
    }

    /// Looks at the whole device for a file system and its entry in the partition table.
    fn new(lib: &'static LibBlkid, fd: BorrowedFd<'_>) -> Result<Self> {
        // SAFETY: the function takes nothing, and what it returns is checked.
        let probe = unsafe { (lib.blkid_new_probe)() };
        if probe.is_null() {
            return Err(Errno::ENOMEM);
        }
        let b = Self { lib, probe };

        Errno::clear();
        // SAFETY: the probe is valid, and the caller keeps the descriptor open as long as it.
        if unsafe { (lib.blkid_probe_set_device)(b.probe, fd.as_raw_fd(), 0, 0) } != 0 {
            return Err(errno_or(Errno::ENOMEM));
        }
        let superblocks = BLKID_SUBLKS_TYPE | BLKID_SUBLKS_UUID | BLKID_SUBLKS_LABEL;
        for (set, value) in [
            (lib.blkid_probe_enable_superblocks, 1),
            (lib.blkid_probe_set_superblocks_flags, superblocks),
            (lib.blkid_probe_enable_partitions, 1),
            (
                lib.blkid_probe_set_partitions_flags,
                BLKID_PARTS_ENTRY_DETAILS,
            ),
        ] {
            // SAFETY: the probe is valid, and all four functions take any number.
            unsafe { set(b.probe, value) };
        }

        Errno::clear();
        // SAFETY: the probe is valid and has a device.
        match unsafe { (lib.blkid_do_safeprobe)(b.probe) } {
            -1 => Err(errno_or(Errno::EIO)),
            0 => Ok(b),
            // Ambiguous, or not found
            _ => Err(Errno::ENOPKG),
        }
    }
}

/// `errno_or_else()`, since the library does not always set it.
fn errno_or(e: Errno) -> Errno {
    if Errno::last_raw() > 0 {
        Errno::last()
    } else {
        e
    }
}

fn device_get_file_system_word(d: &Device, prefix: &str) -> Result<String> {
    let lib = LibBlkid::get(LOG_DEBUG)?;
    let block_fd = d.open(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
    let probe = Probe::new(lib, block_fd.as_fd())?;

    // There are always seven components, whatever is missing.
    let mut word = prefix.to_owned();
    for field in [
        c"TYPE",
        c"UUID",
        c"LABEL",
        c"PART_ENTRY_UUID",
        c"PART_ENTRY_TYPE",
        c"PART_ENTRY_NAME",
    ] {
        word.push(':');
        word.push_str(&xescape(probe.value(field), ":"));
    }
    Ok(word)
}

/// The block device that a file system is on, `ENOTBLK` if there is none.
fn backing_device(fd: BorrowedFd<'_>) -> Result<Device> {
    let devnum = match get_block_device_fd(fd)? {
        Some(d) if libc::major(d) != 0 => d,
        _ => return Err(Errno::ENOTBLK),
    };
    Device::new_from_devnum('b', devnum)
}

/// What identifies the file system mounted at `path`, and the normalized path.
pub fn pcrextend_file_system_word(path: &str) -> Result<(String, String)> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let (normalized_path, dfd) = chase_and_open_full(path, None, ChaseFlags::empty(), flags)
        .map_err(|e| log_error_errno!(e, "Failed to open path '{path}'"))?;
    let is_mount_point = is_mount_point_at(dfd.as_fd(), "", 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine if path '{normalized_path}' is mount point"
        )
    })?;
    if !is_mount_point {
        return Err(log_error_synthetic!(
            Errno::ENOTDIR,
            "Specified path '{normalized_path}' is not a mount point, refusing."
        ));
    }

    let prefix = format!("file-system:{}", xescape(&normalized_path, ":"));
    let word = match backing_device(dfd.as_fd()) {
        Err(e) => {
            log_notice_errno!(
                e,
                "Unable to determine backing block device of '{path}', using generic fallback file system identity string"
            );
            format!("{prefix}::::::")
        }
        Ok(d) => device_get_file_system_word(&d, &prefix).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to get file system identifier string for '{path}'"
            )
        })?,
    };
    Ok((word, normalized_path))
}

pub fn pcrextend_machine_id_word() -> Result<String> {
    let mid =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to acquire machine ID"))?;
    Ok(format!("machine-id:{mid}"))
}

pub fn pcrextend_product_id_word() -> Result<String> {
    match id128_get_product() {
        Ok(pid) => Ok(format!("product-id:{pid}")),
        Err(Errno::ENOENT | Errno::EADDRNOTAVAIL) => Ok("product-id:missing".to_owned()),
        Err(e) => Err(log_error_errno!(e, "Failed to acquire product ID")),
    }
}

/// The parts of a user record that identify the user on this host. Passwords, signatures and whatever changes with the
/// state are left out.
pub fn pcrextend_login_word(ur: &UserRecord) -> Result<String> {
    type F = UserRecordLoadFlags;
    let user_name = ur.user_name.as_deref().unwrap_or_default();
    let mask = F::REQUIRE_REGULAR
        | F::ALLOW_PER_MACHINE
        | F::ALLOW_BINDING
        | F::STRIP_PRIVILEGED
        | F::STRIP_SECRET
        | F::STRIP_STATUS
        | F::STRIP_SIGNATURE
        | F::PERMISSIVE;
    let (mut v, _) = user_group_record_mangle(&ur.json, mask)
        .map_err(|e| log_error_errno!(e, "Failed to reduce user record of '{user_name}'"))?;
    // The order of the fields must not depend on where the record came from.
    normalize(&mut v)
        .map_err(|e| log_error_errno!(e, "Failed to normalize user record of '{user_name}'"))?;
    let text = format(&v, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format user record of '{user_name}'"))?;
    Ok(format!("login:{}:{text}", xescape(user_name, ":")))
}

const IMDS_USERDATA_TRUNCATED_MAX: usize = 256;

/// The hash is what protects the data, the beginning of it is there for debugging.
pub fn pcrextend_imds_userdata_word(data: &[u8]) -> String {
    let truncated = &data[..data.len().min(IMDS_USERDATA_TRUNCATED_MAX)];
    format!(
        "imds-userdata:{}:{}",
        sha256_direct_hex(data),
        base64mem(truncated)
    )
}

pub fn pcrextend_imds_userdata_now(data: &[u8]) -> Result {
    pcrextend_pcr_now(
        TPM2_PCR_KERNEL_CONFIG,
        &pcrextend_imds_userdata_word(data),
        &[],
        "imds_userdata",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imds_userdata() {
        let long = vec![b'x'; 300];
        let word = pcrextend_imds_userdata_word(&long);
        assert_eq!(word.len(), "imds-userdata:".len() + 64 + 1 + 344);
        assert_eq!(
            pcrextend_imds_userdata_word(b"a"),
            "imds-userdata:ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb:YQ=="
        );
    }

    #[test]
    fn not_a_mount_point() {
        assert_eq!(pcrextend_file_system_word("/usr/bin"), Err(Errno::ENOTDIR));
        assert_eq!(
            pcrextend_file_system_word("/no/such/path"),
            Err(Errno::ENOENT)
        );
    }
}
