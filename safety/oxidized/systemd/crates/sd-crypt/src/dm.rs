//! The ioctls of the device mapper, after the kernel's `include/uapi/linux/dm-ioctl.h` and its documentation.

use std::os::fd::{AsRawFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, SFlag, major, minor, mknod};
use sd_basic::memory_util::Erased;
use sd_basic::time::usleep_safe;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno};

use crate::cookie::{Cookie, UdevFlags};
use crate::device;

const fn dm_request(nr: libc::Ioctl) -> libc::Ioctl {
    0xC138_FD00 | nr
}
const DM_VERSION: libc::Ioctl = dm_request(0);
const DM_DEV_CREATE: libc::Ioctl = dm_request(3);
const DM_DEV_REMOVE: libc::Ioctl = dm_request(4);
const DM_DEV_SUSPEND: libc::Ioctl = dm_request(6);
const DM_DEV_STATUS: libc::Ioctl = dm_request(7);
const DM_TABLE_LOAD: libc::Ioctl = dm_request(9);
const DM_TABLE_CLEAR: libc::Ioctl = dm_request(10);
const DM_TABLE_STATUS: libc::Ioctl = dm_request(12);
const DM_LIST_VERSIONS: libc::Ioctl = dm_request(13);
const DM_TARGET_MSG: libc::Ioctl = dm_request(14);
const DM_GET_TARGET_VERSION: libc::Ioctl = dm_request(17);

const DM_READONLY_FLAG: u32 = 1 << 0;
const DM_SUSPEND_FLAG: u32 = 1 << 1;
const DM_PERSISTENT_DEV_FLAG: u32 = 1 << 3;
const DM_STATUS_TABLE_FLAG: u32 = 1 << 4;
const DM_ACTIVE_PRESENT_FLAG: u32 = 1 << 5;
const DM_BUFFER_FULL_FLAG: u32 = 1 << 8;
const DM_SKIP_LOCKFS_FLAG: u32 = 1 << 10;
const DM_NOFLUSH_FLAG: u32 = 1 << 11;
const DM_UEVENT_GENERATED_FLAG: u32 = 1 << 13;
/// The kernel erases its copies of the buffer.
const DM_SECURE_DATA_FLAG: u32 = 1 << 15;
const DM_DEFERRED_REMOVE: u32 = 1 << 17;

const NAME_LEN: usize = 128;
const UUID_LEN: usize = 129;

pub const DM_DIR: &str = "/dev/mapper";

/// `struct dm_ioctl`
#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    version: [u32; 3],
    data_size: u32,
    data_start: u32,
    target_count: u32,
    open_count: i32,
    flags: u32,
    event_nr: u32,
    padding: u32,
    dev: u64,
    name: [u8; NAME_LEN],
    uuid: [u8; UUID_LEN],
    data: [u8; 7],
}

const HEADER: usize = size_of::<Header>();
const _: () = assert!(HEADER == 312, "the size of struct dm_ioctl");
/// `struct dm_target_spec`
const TARGET_SPEC: usize = 40;

impl Header {
    fn new() -> Self {
        Self {
            version: [4, 0, 0],
            data_size: 0,
            data_start: 0,
            target_count: 0,
            open_count: 0,
            flags: 0,
            event_nr: 0,
            padding: 0,
            dev: 0,
            name: [0; NAME_LEN],
            uuid: [0; UUID_LEN],
            data: [0; 7],
        }
    }

    fn named(name: &str) -> Result<Self> {
        let mut h = Self::new();
        if name.is_empty() || name.len() >= NAME_LEN || name.contains(['/', '\0']) {
            return Err(Errno::EINVAL);
        }
        h.name[..name.len()].copy_from_slice(name.as_bytes());
        Ok(h)
    }
}

fn from_nul(s: &[u8]) -> String {
    let end = s.iter().position(|b| *b == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).into_owned()
}

/// One line of a table.
#[derive(Clone, Debug)]
pub struct Target {
    /// In sectors, like the size
    pub start: u64,
    pub size: u64,
    pub kind: String,
    /// Has the key in it, if the target is `crypt`.
    pub params: Erased,
}

impl Target {
    pub fn new(start: u64, size: u64, kind: &str, params: Erased) -> Self {
        Self {
            start,
            size,
            kind: kind.to_owned(),
            params,
        }
    }

    /// `None` if it is not text, which the kernel's always are.
    pub fn text(&self) -> Option<&str> {
        str::from_utf8(&self.params).ok()
    }
}

/// How a table is loaded and the device behaves towards udev.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableFlags {
    pub readonly: bool,
    /// Nobody but us is to look at the device: udev makes no more than its node.
    pub private: bool,
}

/// What `DM_TABLE_STATUS` says.
#[derive(Debug)]
pub struct Info {
    pub dev: libc::dev_t,
    pub open_count: i32,
    pub uuid: String,
    pub readonly: bool,
    pub suspended: bool,
    /// With the status or the table of each, whatever was asked for.
    pub targets: Vec<Target>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Remove {
    /// Goes away when the last user does.
    pub deferred: bool,
    /// Lets all I/O fail from now on, so that nobody can hold it up.
    pub force: bool,
}

/// `/dev/mapper/control`
pub struct Dm {
    control: OwnedFd,
}

/// The header and what follows it, as the kernel has left it.
struct Reply {
    header: Header,
    buffer: Erased,
}

impl Reply {
    fn payload(&self) -> &[u8] {
        let start = self.header.data_start as usize;
        let end = (self.header.data_size as usize).min(self.buffer.len());
        self.buffer.get(start..end).unwrap_or_default()
    }
}

fn header_bytes(h: &Header) -> [u8; HEADER] {
    // SAFETY: a structure of integers without padding between them, as its size shows.
    unsafe { std::mem::transmute::<Header, [u8; HEADER]>(*h) }
}

fn header_from(b: &[u8]) -> Header {
    let mut bytes = [0; HEADER];
    bytes.copy_from_slice(&b[..HEADER]);
    // SAFETY: as above, and every value is valid for an integer.
    unsafe { std::mem::transmute::<[u8; HEADER], Header>(bytes) }
}

/// Appends a `struct dm_target_spec` with its parameters.
fn push_target(buffer: &mut Vec<u8>, t: &Target) -> Result {
    if t.kind.len() >= 16 || t.params.contains(&0) {
        return Err(Errno::EINVAL);
    }
    let size = (TARGET_SPEC + t.params.len() + 1).next_multiple_of(8);
    let begin = buffer.len();
    buffer.extend(t.start.to_ne_bytes());
    buffer.extend(t.size.to_ne_bytes());
    buffer.extend(0i32.to_ne_bytes());
    buffer.extend(
        u32::try_from(size)
            .map_err(|_e| Errno::E2BIG)?
            .to_ne_bytes(),
    );
    buffer.extend(t.kind.bytes());
    buffer.resize(begin + TARGET_SPEC, 0);
    buffer.extend_from_slice(&t.params);
    buffer.resize(begin + size, 0);
    Ok(())
}

fn u32_at(b: &[u8], offset: usize) -> Option<u32> {
    b.get(offset..offset + 4)?
        .try_into()
        .ok()
        .map(u32::from_ne_bytes)
}

fn u64_at(b: &[u8], offset: usize) -> Option<u64> {
    b.get(offset..offset + 8)?
        .try_into()
        .ok()
        .map(u64::from_ne_bytes)
}

/// The targets in a reply. `next` counts from the beginning of the payload.
fn parse_targets(payload: &[u8], count: u32) -> Option<Vec<Target>> {
    let mut targets = Vec::new();
    let mut at = 0;
    for _ in 0..count {
        let spec = payload.get(at..)?;
        let params = spec.get(TARGET_SPEC..)?;
        let end = params.iter().position(|b| *b == 0)?;
        targets.push(Target {
            start: u64_at(spec, 0)?,
            size: u64_at(spec, 8)?,
            kind: from_nul(&spec[24..TARGET_SPEC]),
            params: Erased::from(params[..end].to_vec()),
        });
        at = u32_at(spec, 20)? as usize;
    }
    Some(targets)
}

/// The versions in a reply to `DM_LIST_VERSIONS`. Here `next` counts from the entry itself.
fn parse_versions(payload: &[u8]) -> Vec<(String, [u32; 3])> {
    let mut versions = Vec::new();
    let mut entry = payload;
    while let (Some(next), Some(a), Some(b), Some(c), Some(name)) = (
        u32_at(entry, 0),
        u32_at(entry, 4),
        u32_at(entry, 8),
        u32_at(entry, 12),
        entry.get(16..),
    ) {
        versions.push((from_nul(name), [a, b, c]));
        match entry.get(next as usize..) {
            Some(rest) if next > 0 => entry = rest,
            _ => break,
        }
    }
    versions
}

impl Dm {
    /// Opening the node loads the module. `ENODEV` or `ENOENT` if the kernel has no device mapper, `EACCES` if one is not root.
    pub fn open() -> Result<Self> {
        let control = open(
            "/dev/mapper/control",
            OFlag::O_RDWR | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let dm = Self { control };
        dm.run(DM_VERSION, Header::new(), &[], 0)?;
        Ok(dm)
    }

    /// Sends the payload, and has room for `reply` bytes that come back, or as many as it takes.
    fn run(
        &self,
        request: libc::Ioctl,
        mut header: Header,
        payload: &[u8],
        mut reply: usize,
    ) -> Result<Reply> {
        loop {
            let size = HEADER + payload.len().max(reply);
            header.data_size = u32::try_from(size).map_err(|_e| Errno::E2BIG)?;
            header.data_start = HEADER as u32;
            // The kernel aligns its copy itself.
            let mut buffer = Erased::from(vec![0u8; size]);
            buffer[..HEADER].copy_from_slice(&header_bytes(&header));
            buffer[HEADER..HEADER + payload.len()].copy_from_slice(payload);
            let p = buffer.as_mut_ptr();
            // SAFETY: the kernel reads and writes no more than `data_size`, which the buffer has.
            Errno::result(unsafe { libc::ioctl(self.control.as_raw_fd(), request, p) })?;
            let answer = header_from(&buffer);
            if answer.flags & DM_BUFFER_FULL_FLAG == 0 {
                return Ok(Reply {
                    header: answer,
                    buffer,
                });
            }
            reply = (size * 2).max(4096);
            if reply > 1 << 26 {
                return Err(Errno::E2BIG);
            }
        }
    }

    /// Of a target that the kernel has. Its module is loaded for that, if need be.
    pub fn target_version(&self, target: &str) -> Option<[u32; 3]> {
        // Before 4.41 the module is only loaded together with a table that wants it.
        let _ = Header::named(target).and_then(|h| self.run(DM_GET_TARGET_VERSION, h, &[], 512));
        let mut header = Header::new();
        header.version = [4, 1, 0];
        let reply = self.run(DM_LIST_VERSIONS, header, &[], 2048).ok()?;
        parse_versions(reply.payload())
            .into_iter()
            .find(|(name, _)| name == target)
            .map(|(_, v)| v)
    }

    fn info(&self, name: &str, flags: u32) -> Result<Info> {
        let mut header = Header::named(name)?;
        header.flags = flags;
        let reply = self.run(DM_TABLE_STATUS, header, &[], 16384)?;
        let h = &reply.header;
        let targets = parse_targets(reply.payload(), h.target_count).ok_or(Errno::EBADMSG)?;
        Ok(Info {
            dev: h.dev,
            open_count: h.open_count,
            uuid: from_nul(&h.uuid),
            readonly: h.flags & DM_READONLY_FLAG != 0,
            suspended: h.flags & DM_SUSPEND_FLAG != 0,
            targets: if h.flags & DM_ACTIVE_PRESENT_FLAG != 0 {
                targets
            } else {
                Vec::new()
            },
        })
    }

    /// The status of an active device, `None` if there is no such device or it has no table yet.
    pub fn status(&self, name: &str) -> Result<Option<Info>> {
        present(self.info(name, DM_NOFLUSH_FLAG))
    }

    /// The table of an active device, with the keys that are in it.
    pub fn table(&self, name: &str) -> Result<Option<Info>> {
        present(self.info(name, DM_STATUS_TABLE_FLAG | DM_SECURE_DATA_FLAG))
    }

    fn load(&self, header: Header, targets: &[Target], flags: TableFlags) -> Result {
        let mut header = header;
        header.flags |= DM_SECURE_DATA_FLAG;
        if flags.readonly {
            header.flags |= DM_READONLY_FLAG;
        }
        header.target_count = u32::try_from(targets.len()).map_err(|_e| Errno::E2BIG)?;
        // Sized in advance, since a vector that grows leaves copies of the key behind.
        let size = targets.iter().map(|t| TARGET_SPEC + t.params.len() + 8);
        let mut payload = Vec::with_capacity(size.sum());
        for t in targets {
            push_target(&mut payload, t)?;
        }
        self.run(DM_TABLE_LOAD, header, &Erased::from(payload), 0)
            .map(drop)
    }

    /// Makes the loaded table the active one, or ends a suspension. Waits until udev is done with the device.
    fn resume_with(&self, name: &str, flags: TableFlags, extra: u32) -> Result<libc::dev_t> {
        let cookie = Cookie::new(udev_flags(flags));
        let mut header = Header::named(name)?;
        header.event_nr = cookie.event_nr();
        header.flags = extra;
        if flags.readonly {
            header.flags |= DM_READONLY_FLAG;
        }
        let reply = self
            .run(DM_DEV_SUSPEND, header, &[], 0)
            .map_err(|e| log_error_errno!(e, "The device mapper cannot resume {name}"))?;
        cookie.wait(reply.header.flags & DM_UEVENT_GENERATED_FLAG != 0);
        Ok(reply.header.dev)
    }

    /// Makes a new device. There are only five kinds of errors, as with libcryptsetup: `EEXIST` if there is
    /// one with this name, `ENOKEY` if there is no usable key for
    /// the table, `ENODEV` if a device below it is gone, `EINVAL` if the name is not valid, and `EBUSY` for whatever else the
    /// kernel has against it.
    pub fn create(&self, name: &str, uuid: &str, targets: &[Target], flags: TableFlags) -> Result {
        if uuid.len() >= UUID_LEN || uuid.contains('\0') {
            return Err(Errno::EINVAL);
        }
        self.try_create(name, uuid, targets, flags)
            .map_err(|e| match e {
                Errno::EBUSY if matches!(self.status(name), Ok(Some(_))) => Errno::EEXIST,
                Errno::ENOKEY | Errno::EKEYEXPIRED | Errno::EKEYREVOKED => Errno::ENOKEY,
                Errno::ENXIO => Errno::ENODEV,
                _ => Errno::EBUSY,
            })
    }

    fn try_create(&self, name: &str, uuid: &str, targets: &[Target], flags: TableFlags) -> Result {
        let mut header = Header::named(name)?;
        header.uuid[..uuid.len()].copy_from_slice(uuid.as_bytes());
        log_debug!("Setting up {name} with the UUID {uuid}.");
        let created = self.run(DM_DEV_CREATE, header, &[], 0).map_err(|e| {
            log_error_errno!(e, "device-mapper: create ioctl on {name} {uuid} failed")
        })?;
        let dev = created.header.dev;

        let mut by_number = Header::new();
        by_number.dev = dev;
        by_number.flags = DM_PERSISTENT_DEV_FLAG;
        let r = self
            .load(by_number, targets, flags)
            .map_err(|e| {
                let (major, minor) = (major(dev), minor(dev));
                log_error_errno!(
                    e,
                    "device-mapper: reload ioctl on {name} ({major}:{minor}) failed"
                )
            })
            .and_then(|()| self.resume_with(name, flags, DM_SECURE_DATA_FLAG))
            .and_then(|dev| ensure_node(name, dev));
        if r.is_err() {
            let _ = self.remove(name, Remove::default());
        }
        r
    }

    /// Another table for an active device. I/O waits for as long as the change takes. With `quick` nothing is written before, which is
    /// right if everything that the old table had is in the new one too.
    pub fn reload(&self, name: &str, targets: &[Target], flags: TableFlags, quick: bool) -> Result {
        self.load(Header::named(name)?, targets, flags)
            .map_err(|e| {
                log_error_errno!(e, "The device mapper does not take the new table of {name}")
            })?;
        let extra = if quick {
            DM_SECURE_DATA_FLAG | DM_NOFLUSH_FLAG | DM_SKIP_LOCKFS_FLAG
        } else {
            DM_SECURE_DATA_FLAG
        };
        let r = self.resume_with(name, flags, extra);
        if r.is_err() {
            let _ = Header::named(name).and_then(|h| self.run(DM_TABLE_CLEAR, h, &[], 0));
        }
        r.map(drop)
    }

    /// I/O waits from now on. With `keep_filesystem` the file system is not brought into a consistent state first, and what is
    /// under way is not waited for.
    pub fn suspend(&self, name: &str, keep_filesystem: bool) -> Result {
        let mut header = Header::named(name)?;
        header.flags = DM_SUSPEND_FLAG;
        if keep_filesystem {
            header.flags |= DM_SKIP_LOCKFS_FLAG | DM_NOFLUSH_FLAG;
        }
        self.run(DM_DEV_SUSPEND, header, &[], 0).map(drop)
    }

    pub fn resume(&self, name: &str, flags: TableFlags) -> Result {
        self.resume_with(name, flags, 0).map(drop)
    }

    pub fn message(&self, name: &str, text: &[u8]) -> Result {
        let mut header = Header::named(name)?;
        header.flags = DM_SECURE_DATA_FLAG;
        // A struct dm_target_msg, whose first field is the sector 0.
        let mut payload = Vec::with_capacity(8 + text.len() + 1);
        payload.extend([0; 8]);
        payload.extend_from_slice(text);
        payload.push(0);
        self.run(DM_TARGET_MSG, header, &Erased::from(payload), 0)
            .map(drop)
    }

    /// How many have the device open, `None` if there is no such device.
    pub fn open_count(&self, name: &str) -> Result<Option<i32>> {
        let r = self.run(DM_DEV_STATUS, Header::named(name)?, &[], 0);
        Ok(present(r)?.map(|r| r.header.open_count))
    }

    /// Replaces the table by one that fails everything. Whoever has the device open can go on having it.
    fn fail_io(&self, name: &str, size: u64) -> Result {
        let error = Target::new(0, size, "error", Erased::default());
        self.load(Header::named(name)?, &[error], TableFlags::default())?;
        // Not flushed: what is below may be what hangs.
        self.suspend(name, true)?;
        self.resume(name, TableFlags::default())
    }

    /// `ENXIO` if there is no such device.
    pub fn remove(&self, name: &str, how: Remove) -> Result {
        let r = self.try_remove(name, how.deferred);
        if r != Err(Errno::EBUSY) || !how.force {
            return r;
        }
        if let Ok(Some(info)) = self.status(name) {
            let size = info.targets.iter().map(|t| t.start + t.size).max();
            if let Err(e) = self.fail_io(name, size.unwrap_or(0)) {
                log_debug_errno!(e, "Failed to replace the table of {name}, ignoring");
            }
        }
        self.try_remove(name, how.deferred)
    }

    fn try_remove(&self, name: &str, deferred: bool) -> Result {
        // udev or something that it starts may still have it open for a moment.
        let mut attempts = 25;
        loop {
            let cookie = Cookie::new(UdevFlags::DISABLE_LIBRARY_FALLBACK);
            let mut header = Header::named(name)?;
            header.event_nr = cookie.event_nr();
            if deferred {
                header.flags |= DM_DEFERRED_REMOVE;
            }
            match self.run(DM_DEV_REMOVE, header, &[], 0) {
                Ok(reply) => {
                    cookie.wait(reply.header.flags & DM_UEVENT_GENERATED_FLAG != 0);
                    if !crate::cookie::udev_has_device_mapper_rules() {
                        let _ = nix::unistd::unlink(node(name).as_str());
                    }
                    return Ok(());
                }
                Err(Errno::EBUSY) if attempts > 0 && !deferred => {
                    cookie.wait(false);
                    attempts -= 1;
                    let _ = usleep_safe(200_000);
                }
                Err(e) => {
                    cookie.wait(false);
                    if e != Errno::ENXIO {
                        log_error_errno!(e, "device-mapper: remove ioctl on {name}  failed");
                    }
                    return Err(e);
                }
            }
        }
    }
}

/// `EINVAL` for a name that the kernel would not take, with a message.
pub fn check_name(name: &str) -> Result {
    if name.contains('/') {
        log_error!("Name \"{name}\" invalid. It contains \"/\".");
    } else if name.len() >= NAME_LEN {
        log_error!("Name \"{name}\" too long.");
    } else if !name.is_empty() && !name.contains('\0') {
        return Ok(());
    }
    Err(Errno::EINVAL)
}

fn udev_flags(flags: TableFlags) -> UdevFlags {
    let common = UdevFlags::DISABLE_LIBRARY_FALLBACK | UdevFlags::PRIMARY_SOURCE;
    if flags.private {
        common
            | UdevFlags::DISABLE_SUBSYSTEM_RULES
            | UdevFlags::DISABLE_DISK_RULES
            | UdevFlags::DISABLE_OTHER_RULES
    } else {
        common
    }
}

fn present<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(Errno::ENXIO) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn node(name: &str) -> String {
    format!("{DM_DIR}/{name}")
}

/// Where nobody else does it, we make the node, as in a container.
fn ensure_node(name: &str, dev: libc::dev_t) -> Result {
    let path = node(name);
    if device::devnum_of(&path) == Ok(dev) {
        return Ok(());
    }
    let _ = nix::unistd::unlink(path.as_str());
    let mode = Mode::S_IRUSR | Mode::S_IWUSR;
    mknod(path.as_str(), SFlag::S_IFBLK, mode, dev).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to make the node {path} of {}:{}",
            major(dev),
            minor(dev)
        )
    })
}

#[cfg(test)]
#[path = "tests/dm.rs"]
mod tests;
