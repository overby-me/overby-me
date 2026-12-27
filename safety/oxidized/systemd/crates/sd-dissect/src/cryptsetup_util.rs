//! dm-verity as libcryptsetup does it: the superblock of the hash device, and activation by root hash, which the
//! kernel verifies the signature of if there is one.

use std::cell::RefCell;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat, major, minor, stat};
use nix::sys::uio::pread;
use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::id128::Id128;
use sd_basic::stat_util::stat_verify_block;
use sd_basic::{Errno, Result};

use crate::blkid_util::{bytes_at, le32, le64};
use crate::dm_util::{DmTarget, dm_create_readonly, dm_table};
use crate::loop_util::{LoopDevice, loop_device_make_by_path, loop_device_relinquish};

const OPTION_SIGNATURE: &str = "root_hash_sig_key_desc";

enum Hashes {
    Device(libc::dev_t),
    /// Its loop device is only made for activation, which is not needed if the volume is active already.
    File(String, RefCell<Option<Rc<LoopDevice>>>),
}

impl Hashes {
    fn device(&self) -> Result<libc::dev_t> {
        match self {
            Self::Device(d) => Ok(*d),
            Self::File(path, l) => {
                let mut l = l.borrow_mut();
                if l.is_none() {
                    *l = Some(loop_device_make_by_path(
                        path,
                        Some(OFlag::O_RDONLY),
                        0,
                        0,
                        libc::LOCK_UN,
                    )?);
                }
                l.as_ref().map(|l| l.devno).ok_or(Errno::ENODEV)
            }
        }
    }
}

/// Data and hashes of a verity volume, not necessarily activated.
pub(crate) struct Verity {
    uuid: Id128,
    hash_type: u32,
    algorithm: String,
    data_block_size: u32,
    hash_block_size: u32,
    data_blocks: u64,
    salt: Vec<u8>,
    data_device: libc::dev_t,
    hashes: Hashes,
}

fn device_number(node: &str) -> Result<libc::dev_t> {
    let st = stat(node)?;
    stat_verify_block(&st)?;
    Ok(st.st_rdev)
}

impl Verity {
    /// `crypt_load()` and `crypt_set_data_device()`. The hashes can be in a file, the data has to be on a device.
    pub(crate) fn load(hash_path: &str, data_node: &str) -> Result<Self> {
        let fd = open(
            hash_path,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
            Mode::empty(),
        )?;
        let mut sb = [0u8; 512];
        if pread(&fd, &mut sb, 0)? != sb.len() {
            return Err(Errno::EINVAL);
        }
        let hash_type = le32(&sb, 12);
        let (data_block_size, hash_block_size) = (le32(&sb, 64), le32(&sb, 68));
        let valid_size = |s: u32| s.is_power_of_two() && (512..=512 * 1024).contains(&s);
        let salt_size = usize::from(u16::from_le_bytes([sb[80], sb[81]]));
        let algorithm = str::from_utf8(sb[32..64].split(|b| *b == 0).next().unwrap_or_default());
        let algorithm = algorithm
            .ok()
            .filter(|a| !a.is_empty() && a.bytes().all(|c| c.is_ascii_graphic()));
        let (Some(algorithm), b"verity\0\0", 1, 0 | 1, true, true, 0..=256) = (
            algorithm,
            &sb[..8],
            le32(&sb, 8),
            hash_type,
            valid_size(data_block_size),
            valid_size(hash_block_size),
            salt_size,
        ) else {
            log_debug!("Verity superblock on {hash_path} is not valid.");
            return Err(Errno::EINVAL);
        };

        let st = fstat(&fd)?;
        let hashes = if stat_verify_block(&st).is_ok() {
            Hashes::Device(st.st_rdev)
        } else {
            Hashes::File(hash_path.to_owned(), RefCell::new(None))
        };
        Ok(Self {
            uuid: Id128::from_bytes(bytes_at(&sb, 16)),
            hash_type,
            algorithm: algorithm.to_owned(),
            data_block_size,
            hash_block_size,
            data_blocks: le64(&sb, 72),
            salt: sb[88..88 + salt_size].to_vec(),
            data_device: device_number(data_node)?,
            hashes,
        })
    }

    fn table(&self, root_hash: &[u8], signature_key: Option<&str>) -> Result<String> {
        let dev = |d: libc::dev_t| format!("{}:{}", major(d), minor(d));
        // The hashes start with the next block after the superblock.
        let hash_start = 512u32.div_ceil(self.hash_block_size);
        let salt = if self.salt.is_empty() {
            "-".to_owned()
        } else {
            hexmem(&self.salt)
        };
        let mut t = format!(
            "{} {} {} {} {} {} {hash_start} {} {} {salt}",
            self.hash_type,
            dev(self.data_device),
            dev(self.hashes.device()?),
            self.data_block_size,
            self.hash_block_size,
            self.data_blocks,
            self.algorithm,
            hexmem(root_hash),
        );
        if let Some(key) = signature_key {
            t.push_str(&format!(" 2 {OPTION_SIGNATURE} {key}"));
        }
        Ok(t)
    }

    /// `crypt_activate_by_volume_key()`, or with a signature `crypt_activate_by_signed_key()`. `ENOKEY` if the
    /// signature is by none that the kernel trusts, `EBUSY` if there is a device of that name.
    pub(crate) fn activate(
        &self,
        name: &str,
        root_hash: &[u8],
        signature: Option<&[u8]>,
    ) -> Result {
        let digest_size = match self.algorithm.as_str() {
            "sha1" => 20,
            "sha256" => 32,
            "sha512" => 64,
            _ => root_hash.len(),
        };
        if root_hash.len() != digest_size {
            log_debug!("Incorrect root hash specified for verity device.");
            return Err(Errno::EINVAL);
        }

        let uuid = self.uuid.to_uuid_string();
        let key = signature
            .map(|s| ThreadKey::new(format!("cryptsetup:{uuid}-{name}"), s))
            .transpose()?;
        let target = DmTarget {
            kind: "verity".to_owned(),
            params: self.table(root_hash, key.as_ref().map(|k| k.description.as_str()))?,
        };
        let sectors = self
            .data_blocks
            .checked_mul(u64::from(self.data_block_size) / 512)
            .ok_or(Errno::EINVAL)?;
        let dm_uuid = format!("CRYPT-VERITY-{}-{name}", uuid.replace('-', ""));
        dm_create_readonly(name, &dm_uuid, sectors, &target).map_err(|e| match e {
            Errno::EKEYREVOKED | Errno::EKEYEXPIRED => Errno::ENOKEY,
            e => e,
        })?;
        // The device mapper keeps it in use from now on.
        if let Hashes::File(_, l) = &self.hashes
            && let Some(l) = &*l.borrow()
        {
            loop_device_relinquish(l);
        }
        Ok(())
    }
}

/// A key in the keyring of this thread, where the kernel finds the signature by its description.
struct ThreadKey {
    description: String,
    serial: libc::c_long,
}

impl ThreadKey {
    fn new(description: String, data: &[u8]) -> Result<Self> {
        const KEY_SPEC_THREAD_KEYRING: libc::c_long = -1;
        let c_description = std::ffi::CString::new(description.as_str())
            .ok()
            .ok_or(Errno::EINVAL)?;
        // SAFETY: the strings and the data outlive the call.
        let serial = Errno::result(unsafe {
            libc::syscall(
                libc::SYS_add_key,
                c"user".as_ptr(),
                c_description.as_ptr(),
                data.as_ptr(),
                data.len(),
                KEY_SPEC_THREAD_KEYRING,
            )
        })
        .map_err(|e| log_debug_errno!(e, "Failed to load signature into the kernel keyring"))?;
        Ok(Self {
            description,
            serial,
        })
    }
}

impl Drop for ThreadKey {
    fn drop(&mut self) {
        const KEYCTL_REVOKE: libc::c_long = 3;
        // SAFETY: takes no pointers.
        unsafe { libc::syscall(libc::SYS_keyctl, KEYCTL_REVOKE, self.serial) };
    }
}

/// Whether an active device is for this root hash and has a signature or not as requested. `EINVAL` if not.
pub(crate) fn verity_can_reuse(name: &str, root_hash: &[u8], signed: bool) -> Result {
    let table = dm_table(name).map_err(|e| log_debug_errno!(e, "Error opening verity device"))?;
    let invalid = || {
        log_debug!("Error opening verity device, it is not a verity device.");
        Errno::EINVAL
    };
    let [target] = table.as_slice() else {
        return Err(invalid());
    };
    let fields: Vec<&str> = target.params.split(' ').collect();
    let digest = fields
        .get(8)
        .filter(|_| target.kind == "verity")
        .ok_or_else(invalid)?;
    if unhexmem(digest)? != root_hash {
        log_debug!("Error opening verity device, it already exists but root hashes are different.");
        return Err(Errno::EINVAL);
    }
    if signed != fields.contains(&OPTION_SIGNATURE) {
        log_debug!(
            "Error opening verity device, it already exists but signature settings are not the same."
        );
        return Err(Errno::EINVAL);
    }
    Ok(())
}
