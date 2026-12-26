//! `src/libsystemd/sd-id128/`: 128-bit IDs, also known as UUIDs.

use std::fmt;
use std::os::fd::{AsFd, BorrowedFd};
use std::str::FromStr;
use std::sync::Mutex;

use nix::fcntl::OFlag;

use crate::chase::{ChaseFlags, chase_and_open, chase_and_openat};
use crate::env_util::secure_getenv;
use crate::errno::{errno_is_not_supported, errno_is_privilege};
use crate::fd_util::AT_FDCWD;
use crate::fs_util::{XOpenFlags, xopenat, xopenat_full};
use crate::hexdecoct::unhexchar;
use crate::hmac::hmac_sha256;
use crate::io_util::{loop_read, loop_write};
use crate::path_util::empty_or_root;
use crate::random_util::random_bytes;
use crate::sha256::sha256_direct;
use crate::stat_util::{dir_fd_is_root_or_cwd, proc_mounted};
use crate::string_util::startswith_no_case;
use crate::sync_util::fsync_full;
use crate::user_util::{parse_gid, parse_uid};
use crate::virt::in_container;
use crate::{Errno, Result};

/// Displayed as 32 hexadecimal digits. The order is that of the bytes.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id128 {
    pub bytes: [u8; 16],
}

impl Id128 {
    pub const NULL: Self = Self { bytes: [0; 16] };
    pub const ALLF: Self = Self { bytes: [0xff; 16] };
    /// Of the plain and the UUID format, without a terminating NUL byte.
    pub const STRING_LEN: usize = 32;
    pub const UUID_STRING_LEN: usize = 36;

    /// For constants, upstream's `SD_ID128_MAKE()`.
    ///
    /// # Panics
    ///
    /// Unless there are 32 lower case hexadecimal digits. For a constant that is a compile time error.
    pub const fn make(s: &str) -> Self {
        #[expect(
            clippy::panic,
            reason = "how a constant with a typing error is refused at compile time"
        )]
        const fn digit(c: u8) -> u8 {
            match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                _ => panic!("not a lower case hexadecimal digit"),
            }
        }
        let s = s.as_bytes();
        assert!(s.len() == Self::STRING_LEN, "not 32 digits");
        let mut bytes = [0; 16];
        let mut i = 0;
        while i < 16 {
            bytes[i] = digit(s[2 * i]) << 4 | digit(s[2 * i + 1]);
            i += 1;
        }
        Self { bytes }
    }

    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self { bytes }
    }

    pub fn is_null(self) -> bool {
        self == Self::NULL
    }

    pub fn is_allf(self) -> bool {
        self == Self::ALLF
    }

    /// With dashes, big endian no matter which variant the ID claims to be.
    pub fn to_uuid_string(self) -> String {
        let s = self.to_string();
        format!(
            "{}-{}-{}-{}-{}",
            &s[..8],
            &s[8..12],
            &s[12..16],
            &s[16..20],
            &s[20..]
        )
    }
}

impl fmt::Display for Id128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.bytes.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Id128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Id128 {
    type Err = Errno;

    fn from_str(s: &str) -> Result<Self> {
        sd_id128_from_string(s)
    }
}

/// Accepts both formats, the one with dashes also after `urn:uuid:`.
pub fn sd_id128_from_string(s: &str) -> Result<Id128> {
    let urn = startswith_no_case(s, "urn:uuid:");
    let mut is_guid = urn.is_some();
    let s = urn.unwrap_or(s).as_bytes();
    let mut bytes = [0; 16];
    let (mut n, mut i) = (0, 0);
    while n < bytes.len() {
        if s.get(i) == Some(&b'-') {
            match i {
                8 => is_guid = true,
                13 | 18 | 23 if is_guid => {}
                _ => return Err(Errno::EINVAL),
            }
            i += 1;
            continue;
        }
        let digit = |i: usize| s.get(i).and_then(|c| unhexchar(*c)).ok_or(Errno::EINVAL);
        bytes[n] = digit(i)? << 4 | digit(i + 1)?;
        i += 2;
        n += 1;
    }
    let len = if is_guid {
        Id128::UUID_STRING_LEN
    } else {
        Id128::STRING_LEN
    };
    if i != len || s.len() != len {
        return Err(Errno::EINVAL);
    }
    Ok(Id128 { bytes })
}

/// `ENXIO` for the null ID.
pub fn id128_from_string_nonzero(s: &str) -> Result<Id128> {
    let id = sd_id128_from_string(s)?;
    if id.is_null() {
        Err(Errno::ENXIO)
    } else {
        Ok(id)
    }
}

/// Whether the string, in either format, is the ID.
pub fn sd_id128_string_equal(s: &str, id: Id128) -> Result<bool> {
    Ok(sd_id128_from_string(s)? == id)
}

/// Stricter than [`sd_id128_from_string`]: neither a prefix nor incomplete dashes.
pub fn id128_is_valid(s: &str) -> bool {
    match s.len() {
        Id128::STRING_LEN => s.bytes().all(|b| b.is_ascii_hexdigit()),
        Id128::UUID_STRING_LEN => s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        }),
        _ => false,
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Id128Flags: u32 {
        const FORMAT_PLAIN = 1 << 0;
        const FORMAT_UUID = 1 << 1;
        const FORMAT_ANY = Self::FORMAT_PLAIN.bits() | Self::FORMAT_UUID.bits();
        const SYNC_ON_WRITE = 1 << 2;
        /// Fail with `ENOMEDIUM` for the null ID.
        const REFUSE_NULL = 1 << 3;
    }
}

/// Reads a file that holds nothing but an ID and optionally a newline. `ENOMEDIUM` if it is empty,
/// `ENOPKG` if it says "uninitialized", `EUCLEAN` for other contents.
pub fn id128_read_fd(fd: BorrowedFd<'_>, f: Id128Flags) -> Result<Id128> {
    const PLAIN: usize = Id128::STRING_LEN;
    const PLAIN_NL: usize = PLAIN + 1;
    const UUID: usize = Id128::UUID_STRING_LEN;
    const UUID_NL: usize = UUID + 1;

    let mut buffer = [0; UUID_NL + 1];
    let l = loop_read(fd, &mut buffer, false)?;
    let contents = &buffer[..l];
    let (needed, id) = match l {
        0 => return Err(Errno::ENOMEDIUM),
        13 | 14 => {
            return Err(if b"uninitialized\n".starts_with(contents) {
                Errno::ENOPKG
            } else {
                Errno::EINVAL
            });
        }
        PLAIN => (Id128Flags::FORMAT_PLAIN, contents),
        PLAIN_NL if contents[PLAIN] == b'\n' => (Id128Flags::FORMAT_PLAIN, &contents[..PLAIN]),
        UUID => (Id128Flags::FORMAT_UUID, contents),
        UUID_NL if contents[UUID] == b'\n' => (Id128Flags::FORMAT_UUID, &contents[..UUID]),
        _ => return Err(Errno::EUCLEAN),
    };
    if !f.contains(needed) {
        return Err(Errno::EUCLEAN);
    }
    let id = std::str::from_utf8(id)
        .map_err(|_e| Errno::EUCLEAN)
        .and_then(|s| sd_id128_from_string(s).map_err(|_e| Errno::EUCLEAN))?;
    if f.contains(Id128Flags::REFUSE_NULL) && id.is_null() {
        return Err(Errno::ENOMEDIUM);
    }
    Ok(id)
}

pub fn id128_read_at(dir_fd: BorrowedFd<'_>, path: &str, f: Id128Flags) -> Result<Id128> {
    let fd = xopenat(
        dir_fd,
        path,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
    )?;
    id128_read_fd(fd.as_fd(), f)
}

pub fn id128_read(path: &str, f: Id128Flags) -> Result<Id128> {
    id128_read_at(AT_FDCWD, path, f)
}

pub fn id128_write_fd(fd: BorrowedFd<'_>, f: Id128Flags, id: Id128) -> Result {
    if f.contains(Id128Flags::REFUSE_NULL) && id.is_null() {
        return Err(Errno::ENOMEDIUM);
    }
    let s = if f.contains(Id128Flags::FORMAT_PLAIN) {
        id.to_string()
    } else {
        id.to_uuid_string()
    };
    loop_write(fd, s + "\n")?;
    if f.contains(Id128Flags::SYNC_ON_WRITE) {
        fsync_full(fd)?;
    }
    Ok(())
}

pub fn id128_write_at(dir_fd: BorrowedFd<'_>, path: &str, f: Id128Flags, id: Id128) -> Result {
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_TRUNC;
    let fd = xopenat_full(dir_fd, path, flags, XOpenFlags::empty(), 0o444)?;
    id128_write_fd(fd.as_fd(), f, id)
}

pub fn id128_write(path: &str, f: Id128Flags, id: Id128) -> Result {
    id128_write_at(AT_FDCWD, path, f, id)
}

/// Upstream's `ERRNO_IS_MACHINE_ID_UNSET()`.
pub fn errno_is_machine_id_unset(e: Errno) -> bool {
    matches!(e, Errno::ENOENT | Errno::ENOMEDIUM | Errno::ENOPKG)
}

/// An ID that is read once, unless that fails.
struct Saved(Mutex<Id128>);

impl Saved {
    const fn new() -> Self {
        Self(Mutex::new(Id128::NULL))
    }

    fn get(&self, read: impl FnOnce() -> Result<Id128>) -> Result<Id128> {
        let mut saved = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if saved.is_null() {
            *saved = read()?;
        }
        Ok(*saved)
    }
}

const MACHINE_ID: Id128Flags = Id128Flags::FORMAT_PLAIN.union(Id128Flags::REFUSE_NULL);

/// The contents of /etc/machine-id, remembered.
pub fn sd_id128_get_machine() -> Result<Id128> {
    static SAVED: Saved = Saved::new();
    SAVED.get(|| id128_read("/etc/machine-id", MACHINE_ID))
}

fn machine_id_open_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY
}

pub fn id128_get_machine_at(rfd: BorrowedFd<'_>) -> Result<Id128> {
    if dir_fd_is_root_or_cwd(rfd)? {
        return sd_id128_get_machine();
    }
    let fd = chase_and_openat(
        rfd,
        rfd,
        "/etc/machine-id",
        ChaseFlags::MUST_BE_REGULAR,
        machine_id_open_flags(),
    )?;
    id128_read_fd(fd.as_fd(), MACHINE_ID)
}

/// The machine ID of the system in another directory.
pub fn id128_get_machine(root: Option<&str>) -> Result<Id128> {
    if empty_or_root(root) {
        return sd_id128_get_machine();
    }
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::MUST_BE_REGULAR;
    let fd = chase_and_open("/etc/machine-id", root, flags, machine_id_open_flags())?;
    id128_read_fd(fd.as_fd(), MACHINE_ID)
}

/// Not remembered. `ENOSYS` without /proc.
pub fn id128_get_boot() -> Result<Id128> {
    let r = id128_read(
        "/proc/sys/kernel/random/boot_id",
        Id128Flags::FORMAT_UUID | Id128Flags::REFUSE_NULL,
    );
    if r == Err(Errno::ENOENT) && proc_mounted() == Ok(false) {
        return Err(Errno::ENOSYS);
    }
    r
}

/// Remembered.
pub fn sd_id128_get_boot() -> Result<Id128> {
    static SAVED: Saved = Saved::new();
    SAVED.get(id128_get_boot)
}

/// Only trusts a key that nobody but root can have set.
fn get_invocation_from_keyring() -> Result<Id128> {
    /// Viewing, reading and searching, for whoever possesses the key and for its owner.
    const MAX_PERMS: u64 = 0x0b0b_0000;

    // SAFETY: constant strings.
    let key = unsafe {
        let (kind, description) = (c"user".as_ptr(), c"invocation_id".as_ptr());
        libc::syscall(
            libc::SYS_request_key,
            kind,
            description,
            std::ptr::null::<libc::c_char>(),
            0,
        )
    };
    let key = match Errno::result(key) {
        Ok(key) => key,
        Err(e) if errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::ENOKEY => {
            return Err(Errno::ENXIO);
        }
        Err(e) => return Err(e),
    };

    // "type;uid;gid;perms;description"
    let description = keyring_describe(key)?;
    let mut fields = description.rsplitn(5, ';').skip(1);
    let mut field = || fields.next().ok_or(Errno::EUCLEAN);
    let perms = u64::from_str_radix(field()?, 16).map_err(|_e| Errno::EUCLEAN)?;
    if perms & !MAX_PERMS != 0 || parse_gid(field()?)? != 0 || parse_uid(field()?)? != 0 {
        return Err(Errno::EPERM);
    }

    let mut bytes = [0u8; 16];
    // SAFETY: the buffer is passed with its size.
    let c = unsafe {
        libc::syscall(
            libc::SYS_keyctl,
            libc::KEYCTL_READ,
            key,
            bytes.as_mut_ptr(),
            bytes.len(),
            0,
        )
    };
    if Errno::result(c)? != bytes.len() as libc::c_long {
        return Err(Errno::EUCLEAN);
    }
    Ok(Id128 { bytes })
}

fn keyring_describe(key: libc::c_long) -> Result<String> {
    let mut buf = vec![0u8; 64];
    loop {
        // SAFETY: the buffer is passed with its size.
        let c = unsafe {
            libc::syscall(
                libc::SYS_keyctl,
                libc::KEYCTL_DESCRIBE,
                key,
                buf.as_mut_ptr(),
                buf.len(),
                0,
            )
        };
        let c = Errno::result(c)? as usize;
        if c <= buf.len() {
            buf.truncate(c.saturating_sub(1));
            return String::from_utf8(buf).map_err(|_e| Errno::EUCLEAN);
        }
        buf.resize(c, 0);
    }
}

fn get_invocation_from_environment() -> Result<Id128> {
    let e = secure_getenv("INVOCATION_ID").ok_or(Errno::ENXIO)?;
    sd_id128_from_string(&e).map_err(|_e| Errno::EUCLEAN)
}

/// The invocation of the service we belong to, remembered. `ENXIO` if there is none.
pub fn sd_id128_get_invocation() -> Result<Id128> {
    static SAVED: Saved = Saved::new();
    SAVED.get(|| {
        // User services only have the variable, since the key gains nothing in trust there.
        let id = match get_invocation_from_environment() {
            Err(Errno::ENXIO) => get_invocation_from_keyring(),
            r => r,
        }?;
        if id.is_null() {
            Err(Errno::ENOMEDIUM)
        } else {
            Ok(id)
        }
    })
}

/// Marks the ID as random (version 4) one, as the kernel does.
pub fn id128_make_v4_uuid(mut id: Id128) -> Id128 {
    id.bytes[6] = (id.bytes[6] & 0x0f) | 0x40;
    id.bytes[8] = (id.bytes[8] & 0x3f) | 0x80;
    id
}

/// A new random ID.
pub fn sd_id128_randomize() -> Id128 {
    let mut bytes = [0; 16];
    random_bytes(&mut bytes);
    id128_make_v4_uuid(Id128 { bytes })
}

fn first_half(digest: [u8; 32]) -> Id128 {
    id128_make_v4_uuid(Id128 {
        bytes: std::array::from_fn(|i| digest[i]),
    })
}

/// Derives an ID that does not give `base` away. `ENXIO` if the application's ID is null.
pub fn sd_id128_get_app_specific(base: Id128, app_id: Id128) -> Result<Id128> {
    if app_id.is_null() {
        return Err(Errno::ENXIO);
    }
    Ok(first_half(hmac_sha256(base.bytes, app_id.bytes)))
}

pub fn sd_id128_get_machine_app_specific(app_id: Id128) -> Result<Id128> {
    sd_id128_get_app_specific(sd_id128_get_machine()?, app_id)
}

pub fn sd_id128_get_boot_app_specific(app_id: Id128) -> Result<Id128> {
    sd_id128_get_app_specific(sd_id128_get_boot()?, app_id)
}

pub fn sd_id128_get_invocation_app_specific(app_id: Id128) -> Result<Id128> {
    sd_id128_get_app_specific(sd_id128_get_invocation()?, app_id)
}

/// An ID for arbitrary data.
pub fn id128_digest(data: impl AsRef<[u8]>) -> Id128 {
    first_half(sha256_direct(data))
}

/// The UUID of the machine from DMI or the device tree, where virtual machine monitors put
/// theirs. `EADDRNOTAVAIL` if it is a dummy. In a container `ENOENT`, since it is the host's.
pub fn id128_get_product() -> Result<Id128> {
    if in_container() {
        return Err(Errno::ENOENT);
    }
    let mut r = Err(Errno::ENOENT);
    for path in [
        "/sys/class/dmi/id/product_uuid",
        "/proc/device-tree/vm,uuid",
        "/sys/hypervisor/uuid",
    ] {
        r = id128_read(path, Id128Flags::FORMAT_UUID);
        if r != Err(Errno::ENOENT) {
            break;
        }
    }
    let uuid = r?;
    if uuid.is_null() || uuid.is_allf() {
        Err(Errno::EADDRNOTAVAIL)
    } else {
        Ok(uuid)
    }
}

#[cfg(test)]
#[path = "tests/id128.rs"]
mod tests;
