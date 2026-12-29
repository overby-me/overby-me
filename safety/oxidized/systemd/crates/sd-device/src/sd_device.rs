//! `src/libsystemd/sd-device/sd-device.c`

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag, open};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use sd_basic::chase::{ChaseFlags, chase, chase_and_stat_full};
use sd_basic::devnum_util::{
    device_major_valid, device_minor_valid, device_path_parse_major_minor, format_devnum,
    parse_devnum,
};
use sd_basic::dirent_util::{Dirent, read_entries_all};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::errno::{errno_is_device_absent, errno_is_privilege};
use sd_basic::escape::cescape;
use sd_basic::fd_util::{fd_get_diskseq, fd_reopen};
use sd_basic::fileio::{read_full_file, read_virtual_file_at};
use sd_basic::filesystems::SYSFS_MAGIC;
use sd_basic::fs_util::readlink_value;
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_randomize};
use sd_basic::io_util::loop_write_full;
use sd_basic::log::LOG_DEBUG;
use sd_basic::parse_util::{
    SAFE_ATO_REFUSE_LEADING_WHITESPACE, SAFE_ATO_REFUSE_PLUS_MINUS, parse_boolean, parse_ifindex,
    safe_atoi, safe_atou, safe_atou_full, safe_atou8_full, safe_atou16_full, safe_atou64,
};
use sd_basic::path_util::{
    filename_is_valid, last_path_component, path_equal, path_extract_directory,
    path_extract_filename_full, path_find_last_component, path_is_absolute, path_is_normalized,
    path_is_safe, path_join, path_make_relative, path_simplify, path_startswith,
    path_startswith_set,
};
use sd_basic::socket_util::ifname_valid;
use sd_basic::stat_util::{MODE_INVALID, fd_is_fs_type};
use sd_basic::string_util::{
    ALPHANUMERICAL, DIGITS, NEWLINE, StringSafeFlags, delete_trailing_chars, in_charset,
    string_is_safe, strnull, strspn_from_end,
};
use sd_basic::time::{USEC_INFINITY, Usec, now};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, string_table};

use sd_netlink::netlink_util::{
    ResolveInterfaceNameFlags, rtnl_get_ifname, rtnl_resolve_ifname_full,
};

const OLDEST_UDEV_DATABASE_VERSION: u32 = 1;
/// What the udev database supports, its V field. Version 1, of systemd 247,
/// distinguishes the current tags from those the device had at any time.
pub const LATEST_UDEV_DATABASE_VERSION: u32 = 1;

const ID_INVALID: u32 = u32::MAX;

string_table! {
    /// What a uevent says.
    pub enum DeviceAction {
        Add = "add",
        Remove = "remove",
        Change = "change",
        Move = "move",
        Online = "online",
        Offline = "offline",
        Bind = "bind",
        Unbind = "unbind",
    }
}

/// An attribute that was read before, or the error that got us.
pub(crate) type SysattrCacheEntry = Result<Vec<u8>>;

pub(crate) struct Inner {
    /// Set as soon as the device is fully constructed.
    pub syspath: Option<String>,
    /// With `!` replaced by `/`.
    pub sysname: Option<String>,
    /// Where the number at the end of `sysname` starts, if there is one.
    pub sysnum: Option<usize>,

    // Only for devices that came through a monitor.
    pub action: Option<DeviceAction>,
    pub seqnum: u64,

    pub subsystem: Option<String>,
    /// Only for the subsystem `drivers`.
    pub driver_subsystem: Option<String>,
    pub driver: Option<String>,
    pub devtype: Option<String>,

    pub devname: Option<String>,
    pub devnum: libc::dev_t,
    pub devmode: libc::mode_t,
    pub devuid: libc::uid_t,
    pub devgid: libc::gid_t,

    pub diskseq: u64,
    pub ifindex: i32,

    /// Determined by the device number, network interface index, subsystem and name.
    pub device_id: Option<String>,

    /// By normalized path relative to the device.
    pub sysattr_values: HashMap<String, SysattrCacheEntry>,
    pub sysattrs: Option<Vec<String>>,

    pub database_version: u32,
    /// When udevd processed the device first, 0 if not known.
    pub usec_initialized: Usec,

    pub properties: IndexMap<String, String>,
    /// Changes whenever they do, like the ones below.
    pub properties_generation: u64,
    /// Those that belong into the database.
    pub properties_db: IndexMap<String, String>,

    pub all_tags: IndexSet<String>,
    pub current_tags: IndexSet<String>,
    pub tags_generation: u64,

    pub devlinks: IndexSet<String>,
    pub devlinks_generation: u64,
    pub devlink_priority: i32,

    /// `None` until somebody asked, then whether there is one.
    pub parent: Option<Option<Device>>,
    pub children: Option<IndexMap<String, Device>>,

    pub property_tags_outdated: bool,
    pub property_devlinks_outdated: bool,
    pub subsystem_set: bool,
    pub driver_set: bool,
    pub uevent_loaded: bool,
    pub db_loaded: bool,
    pub is_initialized: bool,
    /// Do not read more from the uevent file and the database.
    pub sealed: bool,
    /// Keep the database entry when switching from the initrd to the real root.
    pub db_persist: bool,
}

/// A device in sysfs, `sd_device`. Clones refer to the same object.
#[derive(Clone)]
pub struct Device(pub(crate) Rc<RefCell<Inner>>);

impl Device {
    /// The same for all clones of one object, and different for others as long as it exists.
    pub fn as_ptr(&self) -> *const () {
        Rc::as_ptr(&self.0).cast()
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Device({})", strnull(self.0.borrow().syspath.as_deref()))
    }
}

/// Properties are saved to the database file and parsed again, so characters
/// that would confuse the parser are refused.
fn property_is_valid(key: &str, value: &str) -> bool {
    if key.is_empty() || !in_charset(key, &format!("{ALPHANUMERICAL}_.")) {
        return false;
    }
    value.is_empty()
        || string_is_safe(
            value,
            StringSafeFlags::ALLOW_BACKSLASHES
                | StringSafeFlags::ALLOW_QUOTES
                | StringSafeFlags::ALLOW_GLOBS,
        )
}

/// Up to the first NUL, where a C string ends.
fn until_nul(b: &[u8]) -> &[u8] {
    &b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]
}

fn is_newline(b: u8) -> bool {
    NEWLINE.as_bytes().contains(&b)
}

fn mangle_devname(p: &str) -> Result<String> {
    if !path_is_safe(p) {
        return Err(Errno::EINVAL);
    }
    // An absolute path must be below /dev/, and not /dev/ itself.
    if path_is_absolute(p) {
        if path_startswith(p, "/dev/").is_none_or(str::is_empty) {
            return Err(Errno::EINVAL);
        }
        return Ok(path_simplify(p));
    }
    Ok(path_simplify(&path_join(&["/dev/", p])))
}

fn is_valid_tag(tag: &str) -> bool {
    in_charset(tag, &format!("{ALPHANUMERICAL}-_")) && filename_is_valid(tag)
}

fn major(devnum: libc::dev_t) -> u32 {
    libc::major(devnum)
}

// Creation

impl Device {
    /// `device_new_aux()`
    pub(crate) fn new_aux() -> Self {
        Self(Rc::new(RefCell::new(Inner {
            syspath: None,
            sysname: None,
            sysnum: None,
            action: None,
            seqnum: 0,
            subsystem: None,
            driver_subsystem: None,
            driver: None,
            devtype: None,
            devname: None,
            devnum: 0,
            devmode: MODE_INVALID,
            devuid: ID_INVALID,
            devgid: ID_INVALID,
            diskseq: 0,
            ifindex: 0,
            device_id: None,
            sysattr_values: HashMap::new(),
            sysattrs: None,
            database_version: OLDEST_UDEV_DATABASE_VERSION,
            usec_initialized: 0,
            properties: IndexMap::new(),
            properties_generation: 0,
            properties_db: IndexMap::new(),
            all_tags: IndexSet::new(),
            current_tags: IndexSet::new(),
            tags_generation: 0,
            devlinks: IndexSet::new(),
            devlinks_generation: 0,
            devlink_priority: 0,
            parent: None,
            children: None,
            property_tags_outdated: false,
            property_devlinks_outdated: false,
            subsystem_set: false,
            driver_set: false,
            uevent_loaded: false,
            db_loaded: false,
            is_initialized: false,
            sealed: false,
            db_persist: false,
        })))
    }

    /// `device_set_syspath()`. Without `verify` the caller has to know that
    /// the path is right, e.g. because the kernel said so.
    pub fn set_syspath(&self, path: &str, verify: bool) -> Result {
        let syspath = if verify {
            verify_syspath(path)?
        } else {
            if path_startswith(path, "/sys/").is_none() {
                return Err(sd_basic::log_full_synthetic!(
                    LOG_DEBUG,
                    Errno::EINVAL,
                    "sd-device: Syspath '{path}' is not a subdirectory of /sys"
                ));
            }
            path_simplify(path)
        };

        let devpath = syspath.strip_prefix("/sys").unwrap_or_default();
        if !devpath.starts_with('/') {
            log_debug!("sd-device: \"/sys\" alone is not a valid device path.");
            return Err(Errno::ENODEV);
        }
        self.add_property_internal("DEVPATH", Some(devpath))
            .map_err(|e| {
                log_debug_errno!(
                    e,
                    "sd-device: Failed to add \"DEVPATH\" property for device \"{syspath}\""
                )
            })?;

        let mut d = self.0.borrow_mut();
        d.syspath = Some(syspath);
        // Assigned when requested.
        d.sysname = None;
        d.sysnum = None;
        Ok(())
    }

    fn new_from_syspath_full(syspath: &str, strict: bool) -> Result<Self> {
        if strict && path_startswith(syspath, "/sys/").is_none() {
            return Err(Errno::EINVAL);
        }
        let device = Self::new_aux();
        device.set_syspath(syspath, true)?;
        Ok(device)
    }

    pub fn new_from_syspath(syspath: &str) -> Result<Self> {
        Self::new_from_syspath_full(syspath, true)
    }

    pub fn new_from_mode_and_devnum(mode: libc::mode_t, devnum: libc::dev_t) -> Result<Self> {
        let is_block = match mode & libc::S_IFMT {
            libc::S_IFCHR => false,
            libc::S_IFBLK => true,
            _ => return Err(Errno::ENOTTY),
        };
        if major(devnum) == 0 {
            return Err(Errno::ENODEV);
        }
        let t = if is_block { "block" } else { "char" };
        let dev = Self::new_from_syspath(&format!("/sys/dev/{t}/{}", format_devnum(devnum)))?;
        let n = dev
            .devnum()
            .map_err(|e| if e == Errno::ENOENT { Errno::ENXIO } else { e })?;
        if n != devnum || dev.in_subsystem(&["block"])? != is_block {
            return Err(Errno::ENXIO);
        }
        Ok(dev)
    }

    /// The type is `b` or `c`.
    pub fn new_from_devnum(t: char, devnum: libc::dev_t) -> Result<Self> {
        match t {
            'b' => Self::new_from_mode_and_devnum(libc::S_IFBLK, devnum),
            'c' => Self::new_from_mode_and_devnum(libc::S_IFCHR, devnum),
            _ => Err(Errno::EINVAL),
        }
    }

    fn new_from_main_ifname(ifname: &str) -> Result<Self> {
        Self::new_from_syspath(&format!("/sys/class/net/{ifname}"))
    }

    pub fn new_from_ifname(ifname: &str) -> Result<Self> {
        if ifname_valid(ifname)
            && let Ok(device) = Self::new_from_main_ifname(ifname)
        {
            return Ok(device);
        }
        let flags = ResolveInterfaceNameFlags::ALTERNATIVE | ResolveInterfaceNameFlags::NUMERIC;
        Self::new_from_main_ifname(&rtnl_resolve_ifname_full(&mut None, flags, ifname)?.name)
    }

    pub fn new_from_ifindex(ifindex: i32) -> Result<Self> {
        if ifindex <= 0 {
            return Err(Errno::EINVAL);
        }
        let dev = Self::new_from_main_ifname(&rtnl_get_ifname(&mut None, ifindex)?)?;
        let i = dev
            .ifindex()
            .map_err(|e| if e == Errno::ENOENT { Errno::ENXIO } else { e })?;
        if i == ifindex {
            Ok(dev)
        } else {
            Err(Errno::ENXIO)
        }
    }

    /// `sysname` has `/` where the directory has `!`.
    pub fn new_from_subsystem_sysname(subsystem: &str, sysname: &str) -> Result<Self> {
        if !path_is_normalized(subsystem) || !path_is_normalized(sysname) {
            return Err(Errno::EINVAL);
        }
        let name = sysname.replace('/', "!");
        let mut device = None;
        let mut try_path = |subsystem, driver_subsystem, sysname, parts: &[&str]| {
            new_from_path_join(
                &mut device,
                subsystem,
                driver_subsystem,
                sysname,
                &path_join(parts),
            )
        };

        match subsystem {
            "subsystem" => {
                for s in ["/sys/bus/", "/sys/class/"] {
                    try_path(Some(subsystem), None, sysname, &[s, &name])?;
                }
            }
            "module" => try_path(Some(subsystem), None, sysname, &["/sys/module/", &name])?,
            "drivers" => {
                if let Some((subsys, driver)) = name
                    .split_once(':')
                    .filter(|(_, driver)| !driver.is_empty())
                {
                    if driver == "drivers" {
                        // The directory of all drivers is meant.
                        try_path(
                            Some(subsystem),
                            Some(subsys),
                            driver,
                            &["/sys/bus/", subsys, "/drivers"],
                        )?;
                    } else {
                        let sysname = &sysname[subsys.len() + 1..];
                        try_path(
                            Some(subsystem),
                            Some(subsys),
                            sysname,
                            &["/sys/bus/", subsys, "/drivers/", driver],
                        )?;
                    }
                }
            }
            _ => {}
        }

        try_path(
            Some(subsystem),
            None,
            sysname,
            &["/sys/bus/", subsystem, "/devices/", &name],
        )?;
        try_path(
            Some(subsystem),
            None,
            sysname,
            &["/sys/class/", subsystem, &name],
        )?;
        // Devices in /sys/firmware/ do not have a subsystem.
        try_path(None, None, sysname, &["/sys/firmware/", subsystem, &name])?;
        device.ok_or(Errno::ENODEV)
    }

    pub fn new_from_stat_rdev(st: &FileStat) -> Result<Self> {
        Self::new_from_mode_and_devnum(st.st_mode, st.st_rdev)
    }

    fn new_from_devname_full(devname: &str, strict: bool) -> Result<Self> {
        let below_dev = |p| path_startswith(p, "/dev/").is_some_and(|rest| !rest.is_empty());
        if strict && !below_dev(devname) {
            return Err(Errno::EINVAL);
        }
        // /dev/block/MAJOR:MINOR does not have to exist for this, i.e. it works without udevd.
        if let Ok((mode, devnum)) = device_path_parse_major_minor(devname) {
            return Self::new_from_mode_and_devnum(mode, devnum);
        }
        let (resolved, st) =
            chase_and_stat_full(devname, None, ChaseFlags::empty()).map_err(|e| {
                if errno_is_device_absent(e) {
                    Errno::ENODEV
                } else {
                    e
                }
            })?;
        if !below_dev(&resolved) {
            return Err(Errno::EINVAL);
        }
        Self::new_from_stat_rdev(&st)
    }

    /// From a device node below /dev/, or a symlink to one.
    pub fn new_from_devname(devname: &str) -> Result<Self> {
        Self::new_from_devname_full(devname, true)
    }

    /// From a device node, a path in sysfs, or a symlink to either.
    pub fn new_from_path(path: &str) -> Result<Self> {
        Self::new_from_devname_full(path, false)
            .or_else(|_| Self::new_from_syspath_full(path, false))
    }

    /// The opposite of [`Self::device_id`].
    pub fn new_from_device_id(id: &str) -> Result<Self> {
        if let Some(id) = id.strip_prefix('b') {
            Self::new_from_devnum('b', parse_devnum(id)?)
        } else if let Some(id) = id.strip_prefix('c') {
            Self::new_from_devnum('c', parse_devnum(id)?)
        } else if let Some(id) = id.strip_prefix('n') {
            Self::new_from_ifindex(parse_ifindex(id)?)
        } else if let Some(id) = id.strip_prefix('+') {
            let (subsystem, name) = id
                .split_once(':')
                .filter(|(_, name)| !name.is_empty())
                .ok_or(Errno::EINVAL)?;
            Self::new_from_subsystem_sysname(subsystem, &name.replace('!', "/"))
        } else {
            Err(Errno::EINVAL)
        }
    }

    /// The device at the path `suffix` below this one.
    pub fn new_child(&self, suffix: &str) -> Result<Self> {
        if !path_is_safe(suffix) {
            return Err(Errno::EINVAL);
        }
        if let Some(child) = self
            .0
            .borrow()
            .children
            .as_ref()
            .and_then(|c| c.get(&path_simplify(suffix)))
        {
            return Ok(child.clone());
        }
        Self::new_from_syspath(&path_join(&[&self.syspath(), suffix]))
    }
}

fn verify_syspath(path: &str) -> Result<String> {
    // The path may be a symlink from outside of /sys, like /proc/device-tree.
    let chased = match chase(path, None, ChaseFlags::empty()) {
        Err(Errno::ENOENT) => return Err(Errno::ENODEV),
        r => r.map_err(|e| log_debug_errno!(e, "sd-device: Failed to get target of '{path}'"))?,
    };
    let mut syspath = chased.path;
    let fd = chased.fd.ok_or(Errno::ENODEV)?;

    if path_startswith(&syspath, "/sys").is_none() {
        // /sys may be a symlink to where sysfs is mounted.
        let real_sys = chase("/sys", None, ChaseFlags::empty())
            .map_err(|e| log_debug_errno!(e, "sd-device: Failed to chase symlink /sys"))?
            .path;
        let Some(p) = path_startswith(&syspath, &real_sys) else {
            log_debug!(
                "sd-device: Canonicalized path '{syspath}' does not starts with sysfs mount point '{real_sys}'"
            );
            return Err(Errno::ENODEV);
        };
        syspath = path_simplify(&path_join(&["/sys", p]));
    }

    if path_startswith(&syspath, "/sys/devices/").is_some() {
        // Proper devices have a uevent file. Everything else only needs to be a directory.
        match fstatat(&fd, "uevent", AtFlags::empty()) {
            Ok(_) => {}
            // This is common when enumerating, hence not worth a message.
            Err(Errno::ENOENT) => return Err(Errno::ENODEV),
            Err(Errno::ENOTDIR) => {
                log_debug!("sd-device: the syspath \"{syspath}\" is not a directory.");
                return Err(Errno::ENODEV);
            }
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "sd-device: cannot find uevent file for {syspath}"
                ));
            }
        }
    } else {
        let st = fstat(&fd).map_err(|e| {
            log_debug_errno!(
                e,
                "sd-device: failed to check if syspath \"{syspath}\" is a directory"
            )
        })?;
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            log_debug!("sd-device: the syspath \"{syspath}\" is not a directory.");
            return Err(Errno::ENODEV);
        }
    }

    // What is mounted below, e.g. in /sys/fs/cgroup/, does not consist of kernel objects.
    let verify = secure_getenv_bool("SYSTEMD_DEVICE_VERIFY_SYSFS").unwrap_or_else(|e| {
        if e != Errno::ENXIO {
            log_debug_errno!(e, "Failed to parse $SYSTEMD_DEVICE_VERIFY_SYSFS value");
        }
        true
    });
    if verify {
        let is_sysfs = fd_is_fs_type(fd.as_fd(), SYSFS_MAGIC).inspect_err(|e| {
            log_debug_errno_field!(
                e,
                "sd-device: failed to check if syspath \"{syspath}\" is backed by sysfs."
            );
        })?;
        if !is_sysfs {
            log_debug!("sd-device: the syspath \"{syspath}\" is outside of sysfs, refusing.");
            return Err(Errno::ENODEV);
        }
    }
    Ok(syspath)
}

/// Looks for a device at `path`, which has to be the same as the one found
/// already: pairs of subsystem and name are not unique, e.g. /sys/bus/gpio
/// and /sys/class/gpio have different devices of the same name.
fn new_from_path_join(
    device: &mut Option<Device>,
    subsystem: Option<&str>,
    driver_subsystem: Option<&str>,
    sysname: &str,
    path: &str,
) -> Result {
    let new = match Device::new_from_syspath(path) {
        Err(Errno::ENODEV) => return Ok(()),
        r => r?,
    };
    if !new.in_subsystem(subsystem.as_slice())?
        || new.driver_subsystem().ok().as_deref() != driver_subsystem
        || new.sysname()? != sysname
    {
        return Ok(());
    }
    let Some(old) = device else {
        *device = Some(new);
        return Ok(());
    };
    let (old, new) = (old.devpath(), new.devpath());
    if old != new {
        log_debug!(
            "sd-device: found multiple devices for subsystem={} and sysname={sysname}, refusing: {old}, {new}",
            strnull(subsystem)
        );
        return Err(Errno::ETOOMANYREFS);
    }
    Ok(())
}

// Properties of the kernel

impl Device {
    /// `device_add_property_aux()`. No value, or an empty one, removes the
    /// property. `db` selects the ones to save instead of the ones to show.
    pub(crate) fn add_property_aux(&self, key: &str, value: Option<&str>, db: bool) -> Result {
        let value = value.unwrap_or_default();
        if !property_is_valid(key, value) {
            log_device_debug!(
                self,
                "sd-device: Refusing invalid property: {}={}",
                cescape(key),
                cescape(value)
            );
            return Err(Errno::EINVAL);
        }
        let mut d = self.0.borrow_mut();
        let properties = if db {
            &mut d.properties_db
        } else {
            &mut d.properties
        };
        if value.is_empty() {
            properties.shift_remove(key);
        } else {
            properties.insert(key.to_owned(), value.to_owned());
        }
        if !db {
            d.properties_generation += 1;
        }
        Ok(())
    }

    pub fn add_property_internal(&self, key: &str, value: Option<&str>) -> Result {
        self.add_property_aux(key, value, false)
    }

    pub(crate) fn set_devtype(&self, devtype: &str) -> Result {
        self.add_property_internal("DEVTYPE", Some(devtype))?;
        self.0.borrow_mut().devtype = Some(devtype.to_owned());
        Ok(())
    }

    pub(crate) fn set_ifindex(&self, name: &str) -> Result {
        let ifindex = parse_ifindex(name)?;
        self.add_property_internal("IFINDEX", Some(name))?;
        self.0.borrow_mut().ifindex = ifindex;
        Ok(())
    }

    pub(crate) fn set_devname(&self, devname: &str) -> Result {
        let t = mangle_devname(devname)?;
        self.add_property_internal("DEVNAME", Some(&t))?;
        self.0.borrow_mut().devname = Some(t);
        Ok(())
    }

    pub(crate) fn set_devmode(&self, devmode: &str) -> Result {
        let mode = safe_atou(devmode)?;
        if mode > 0o7777 {
            return Err(Errno::EINVAL);
        }
        self.add_property_internal("DEVMODE", Some(devmode))?;
        self.0.borrow_mut().devmode = mode;
        Ok(())
    }

    pub(crate) fn set_devnum(&self, major: &str, minor: Option<&str>) -> Result {
        let maj = safe_atou(major)?;
        if maj == 0 {
            return Ok(());
        }
        if !device_major_valid(maj) {
            return Err(Errno::EINVAL);
        }
        let min = minor.map_or(Ok(0), safe_atou)?;
        if !device_minor_valid(min) {
            return Err(Errno::EINVAL);
        }
        self.add_property_internal("MAJOR", Some(major))?;
        if minor.is_some() {
            self.add_property_internal("MINOR", minor)?;
        }
        self.0.borrow_mut().devnum = libc::makedev(maj, min);
        Ok(())
    }

    pub(crate) fn set_diskseq(&self, s: &str) -> Result {
        let diskseq = safe_atou64(s)?;
        if diskseq == 0 {
            return Err(Errno::EINVAL);
        }
        self.add_property_internal("DISKSEQ", Some(s))?;
        self.0.borrow_mut().diskseq = diskseq;
        Ok(())
    }

    pub(crate) fn set_subsystem(&self, subsystem: Option<&str>) -> Result {
        self.add_property_internal("SUBSYSTEM", subsystem)?;
        let mut d = self.0.borrow_mut();
        d.subsystem_set = true;
        d.subsystem = subsystem.map(str::to_owned);
        Ok(())
    }

    pub(crate) fn set_drivers_subsystem(&self) -> Result {
        let devpath = self.devpath();
        let drivers = devpath
            .find("/drivers/")
            .or_else(|| devpath.strip_suffix("/drivers").map(str::len))
            .ok_or(Errno::EINVAL)?;
        // The bus is the component before.
        let subsystem = path_find_last_component(&devpath, false, &mut Some(drivers))?
            .ok_or(Errno::EINVAL)?
            .name;
        self.set_subsystem(Some("drivers"))?;
        self.0.borrow_mut().driver_subsystem = Some(subsystem.to_owned());
        Ok(())
    }

    pub(crate) fn set_driver(&self, driver: Option<&str>) -> Result {
        self.add_property_internal("DRIVER", driver)?;
        let mut d = self.0.borrow_mut();
        d.driver_set = true;
        d.driver = driver.map(str::to_owned);
        Ok(())
    }

    fn handle_uevent_line(&self, key: &str, value: &str) -> Result {
        match key {
            "SUBSYSTEM" => self.set_subsystem(Some(value)),
            "DEVTYPE" => self.set_devtype(value),
            "IFINDEX" => self.set_ifindex(value),
            "DEVNAME" => self.set_devname(value),
            "DEVUID" => self.set_devuid(value),
            "DEVGID" => self.set_devgid(value),
            "DEVMODE" => self.set_devmode(value),
            "DISKSEQ" => self.set_diskseq(value),
            "DRIVER" => self.set_driver(Some(value)),
            _ => self.add_property_internal(key, Some(value)),
        }
    }

    /// `device_read_uevent_file()`
    pub(crate) fn read_uevent_file(&self) -> Result {
        {
            let mut d = self.0.borrow_mut();
            if d.uevent_loaded || d.sealed {
                return Ok(());
            }
            d.uevent_loaded = true;
        }

        let uevent = match self.sysattr_value_with_size("uevent") {
            // The file may be write-only, or there may be none, in particular if the device is gone.
            Err(e) if errno_is_privilege(e) || errno_is_device_absent(e) => return Ok(()),
            r => r.map_err(|e| {
                log_device_debug_errno!(self, e, "sd-device: Failed to read uevent file")
            })?,
        };

        let (mut major, mut minor) = (None, None);
        for line in until_nul(&uevent)
            .split(|b| is_newline(*b))
            .filter(|l| !l.is_empty())
        {
            let Some(eq) = line.iter().position(|b| *b == b'=') else {
                log_device_debug!(
                    self,
                    "sd-device: Invalid uevent line, ignoring: {}",
                    cescape(line)
                );
                continue;
            };
            let (key, value) = (&line[..eq], &line[eq + 1..]);
            let r = match (std::str::from_utf8(key), std::str::from_utf8(value)) {
                (Ok("MAJOR"), Ok(value)) => {
                    major = Some(value);
                    Ok(())
                }
                (Ok("MINOR"), Ok(value)) => {
                    minor = Some(value);
                    Ok(())
                }
                (Ok(key), Ok(value)) => self.handle_uevent_line(key, value),
                _ => Err(Errno::EINVAL),
            };
            if let Err(e) = r {
                log_device_debug_errno!(
                    self,
                    e,
                    "sd-device: Failed to handle uevent entry '{}={}', ignoring",
                    cescape(key),
                    cescape(value)
                );
            }
        }

        if let Some(major) = major
            && let Err(e) = self.set_devnum(major, minor)
        {
            log_device_debug_errno!(
                self,
                e,
                "sd-device: Failed to set 'MAJOR={}' and/or 'MINOR={}' from uevent, ignoring",
                cescape(major),
                minor.map_or_else(|| "n/a".to_owned(), cescape)
            );
        }

        match self.in_subsystem(&["drivers"]) {
            Err(e) => {
                log_device_debug_errno!(
                    self,
                    e,
                    "Failed to check if the device is a driver, ignoring"
                );
            }
            Ok(true) => {
                if let Err(e) = self.set_drivers_subsystem() {
                    log_device_debug_errno!(
                        self,
                        e,
                        "sd-device: Failed to set driver subsystem, ignoring"
                    );
                }
            }
            Ok(false) => {}
        }
        Ok(())
    }

    /// `ENOENT` if the device has none, as with all of the following.
    pub fn ifindex(&self) -> Result<i32> {
        self.read_uevent_file()?;
        Some(self.0.borrow().ifindex)
            .filter(|i| *i > 0)
            .ok_or(Errno::ENOENT)
    }

    /// The name of the network interface, which is not always the same as
    /// [`Self::sysname`].
    pub fn ifname(&self) -> Result<String> {
        self.ifindex()?;
        self.property_value("INTERFACE")
    }

    /// # Panics
    ///
    /// For a device that is still being put together, and has no path yet.
    #[expect(clippy::expect_used, reason = "C asserts this as well")]
    pub fn syspath(&self) -> String {
        self.0
            .borrow()
            .syspath
            .clone()
            .expect("device without a path")
    }

    /// [`Self::syspath`] without `/sys`.
    pub fn devpath(&self) -> String {
        self.syspath().split_off("/sys".len())
    }

    pub fn subsystem(&self) -> Result<String> {
        self.read_uevent_file()?;
        if !self.0.borrow().subsystem_set {
            let devpath = self.devpath();
            let has_name = |p: Option<&str>| p.is_some_and(|rest| !rest.is_empty());
            let r = match self.sysattr_safe_string("subsystem") {
                Ok(subsystem) => self.set_subsystem(Some(&subsystem)),
                Err(Errno::ENOENT) if has_name(path_startswith(&devpath, "/module/")) => {
                    self.set_subsystem(Some("module"))
                }
                Err(Errno::ENOENT)
                    if devpath.contains("/drivers/") || devpath.ends_with("/drivers") =>
                {
                    self.set_drivers_subsystem()
                }
                Err(Errno::ENOENT)
                    if has_name(path_startswith_set(&devpath, &["/class/", "/bus/"])) =>
                {
                    self.set_subsystem(Some("subsystem"))
                }
                Err(Errno::ENOENT) => self.set_subsystem(None),
                Err(e) => {
                    return Err(log_device_debug_errno!(
                        self,
                        e,
                        "sd-device: Failed to read subsystem for {devpath}"
                    ));
                }
            };
            r.map_err(|e| {
                log_device_debug_errno!(self, e, "sd-device: Failed to set subsystem for {devpath}")
            })?;
        }
        self.0.borrow().subsystem.clone().ok_or(Errno::ENOENT)
    }

    /// The bus a driver is for, for devices of the subsystem `drivers`.
    pub fn driver_subsystem(&self) -> Result<String> {
        if !self.in_subsystem(&["drivers"])? {
            return Err(Errno::ENOENT);
        }
        self.0
            .borrow()
            .driver_subsystem
            .clone()
            .ok_or(Errno::ENOENT)
    }

    pub fn devtype(&self) -> Result<String> {
        self.read_uevent_file()?;
        self.0.borrow().devtype.clone().ok_or(Errno::ENOENT)
    }

    pub fn devnum(&self) -> Result<libc::dev_t> {
        self.read_uevent_file()?;
        Some(self.0.borrow().devnum)
            .filter(|n| major(*n) > 0)
            .ok_or(Errno::ENOENT)
    }

    pub fn driver(&self) -> Result<String> {
        self.read_uevent_file()?;
        if !self.0.borrow().driver_set {
            let driver = match self.sysattr_safe_string("driver") {
                Err(Errno::ENOENT) => None,
                r => Some(r.map_err(|e| {
                    log_device_debug_errno!(self, e, "sd-device: Failed to read driver")
                })?),
            };
            self.set_driver(driver.as_deref()).map_err(|e| {
                let driver = strnull(driver.as_deref());
                log_device_debug_errno!(self, e, "sd-device: Failed to set driver \"{driver}\"")
            })?;
        }
        self.0.borrow().driver.clone().ok_or(Errno::ENOENT)
    }

    /// The device node, below /dev/.
    pub fn devname(&self) -> Result<String> {
        self.read_uevent_file()?;
        self.0.borrow().devname.clone().ok_or(Errno::ENOENT)
    }

    fn set_sysname_and_sysnum(&self) -> Result {
        if self.0.borrow().sysname.is_some() {
            return Ok(());
        }
        let sysname = self.devpath_filename()?.replace('!', "/");
        let n = strspn_from_end(&sysname, DIGITS);
        let mut d = self.0.borrow_mut();
        // A name that is nothing but a number does not count.
        d.sysnum = (n > 0 && n < sysname.len()).then(|| sysname.len() - n);
        d.sysname = Some(sysname);
        Ok(())
    }

    fn devpath_filename(&self) -> Result<String> {
        let syspath = self.0.borrow().syspath.clone().ok_or(Errno::EINVAL)?;
        let (name, is_directory) = path_extract_filename_full(&syspath["/sys".len()..])?;
        if is_directory {
            Err(Errno::EINVAL)
        } else {
            Ok(name)
        }
    }

    /// The last component of the path, with `!` replaced by `/`.
    pub fn sysname(&self) -> Result<String> {
        self.set_sysname_and_sysnum()?;
        self.0.borrow().sysname.clone().ok_or(Errno::ENOENT)
    }

    /// The digits at the end of the name.
    pub fn sysnum(&self) -> Result<String> {
        self.set_sysname_and_sysnum()?;
        let d = self.0.borrow();
        let (Some(sysname), Some(at)) = (&d.sysname, d.sysnum) else {
            return Err(Errno::ENOENT);
        };
        Ok(sysname[at..].to_owned())
    }

    pub fn sysnum_unsigned(&self) -> Result<u32> {
        safe_atou_full(
            &self.sysnum()?,
            SAFE_ATO_REFUSE_PLUS_MINUS | SAFE_ATO_REFUSE_LEADING_WHITESPACE | 10,
        )
    }

    pub fn action(&self) -> Result<DeviceAction> {
        self.0.borrow().action.ok_or(Errno::ENOENT)
    }

    pub fn seqnum(&self) -> Result<u64> {
        Some(self.0.borrow().seqnum)
            .filter(|n| *n > 0)
            .ok_or(Errno::ENOENT)
    }

    /// The kernel counts what is attached to block devices, to tell apart
    /// successive uses of the same one.
    pub fn diskseq(&self) -> Result<u64> {
        self.read_uevent_file()?;
        Some(self.0.borrow().diskseq)
            .filter(|n| *n > 0)
            .ok_or(Errno::ENOENT)
    }

    /// A name for files about the device: `b259:131072`, `c254:0`, `n3` or
    /// `+pci:0000:00:1f.2`.
    pub fn device_id(&self) -> Result<String> {
        if let Some(id) = &self.0.borrow().device_id {
            return Ok(id.clone());
        }
        let id = if let Ok(devnum) = self.devnum() {
            let t = if self.in_subsystem(&["block"])? {
                'b'
            } else {
                'c'
            };
            format!("{t}{}", format_devnum(devnum))
        } else if let Ok(ifindex) = self.ifindex() {
            format!("n{ifindex}")
        } else {
            // Not sysname(), which has '!' translated.
            let name = self.devpath_filename()?;
            if self.in_subsystem(&["drivers"])? {
                // The real subsystem is needed as well.
                format!("+drivers:{}:{name}", self.driver_subsystem()?)
            } else {
                format!("+{}:{name}", self.subsystem()?)
            }
        };
        if !filename_is_valid(&id) {
            return Err(Errno::EINVAL);
        }
        self.0.borrow_mut().device_id = Some(id.clone());
        Ok(id)
    }
}

// Relatives

impl Device {
    fn enumerate_children_internal(
        &self,
        subdir: Option<&str>,
        stack: &mut Vec<String>,
        children: &mut IndexMap<String, Self>,
    ) -> Result {
        for (name, kind) in read_names(&mut self.opendir(subdir)?)? {
            if !matches!(kind, libc::DT_LNK | libc::DT_DIR) {
                continue;
            }
            let p = subdir.map_or_else(|| name.clone(), |s| path_join(&[s, &name]));
            match self.new_child(&p) {
                Ok(child) => {
                    children.insert(p, child);
                }
                // Following symlinks, e.g. to the subsystem, would never end.
                Err(Errno::ENODEV) if kind == libc::DT_LNK => {}
                Err(Errno::ENODEV) => stack.push(p),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The devices directly below, i.e. with no other device in between, by
    /// path relative to this one.
    pub fn children(&self) -> Result<Vec<(String, Self)>> {
        if self.0.borrow().children.is_none() {
            let mut children = IndexMap::new();
            let mut stack = Vec::new();
            self.enumerate_children_internal(None, &mut stack, &mut children)?;
            while let Some(subdir) = stack.pop() {
                self.enumerate_children_internal(Some(&subdir), &mut stack, &mut children)?;
            }
            self.0.borrow_mut().children = Some(children);
        }
        let d = self.0.borrow();
        Ok(d.children
            .iter()
            .flatten()
            .map(|(p, c)| (p.clone(), c.clone()))
            .collect())
    }

    fn new_from_child(&self) -> Result<Self> {
        let mut path = self.syspath();
        loop {
            path = path_extract_directory(&path)?;
            if path_equal(&path, "/sys") {
                return Err(Errno::ENODEV);
            }
            match Self::new_from_syspath(&path) {
                Err(Errno::ENODEV) => {}
                r => return r,
            }
        }
    }

    pub fn parent(&self) -> Result<Self> {
        if self.0.borrow().parent.is_none() {
            let parent = match self.new_from_child() {
                Err(Errno::ENODEV) => None,
                r => Some(r?),
            };
            self.0.borrow_mut().parent = Some(parent);
        }
        self.0
            .borrow()
            .parent
            .clone()
            .flatten()
            .ok_or(Errno::ENOENT)
    }

    /// The closest parent, grandparent and so on of that kind.
    pub fn parent_with_subsystem_devtype(
        &self,
        subsystem: &str,
        devtype: Option<&str>,
    ) -> Result<Self> {
        let mut device = self.parent()?;
        while !device.is_subsystem_devtype(Some(subsystem), devtype)? {
            device = device.parent()?;
        }
        Ok(device)
    }
}

// What udev knows

impl Device {
    /// `device_add_tag()`. The device keeps the tag for good, and has it
    /// currently as well with `both`.
    pub fn add_tag(&self, tag: &str, both: bool) -> Result {
        if !is_valid_tag(tag) {
            return Err(Errno::EINVAL);
        }
        let mut d = self.0.borrow_mut();
        d.all_tags.insert(tag.to_owned());
        if both {
            d.current_tags.insert(tag.to_owned());
        }
        d.tags_generation += 1;
        d.property_tags_outdated = true;
        Ok(())
    }

    /// Returns false if the device has it already.
    pub fn add_devlink(&self, devlink: &str) -> Result<bool> {
        let p = mangle_devname(devlink)?;
        let mut d = self.0.borrow_mut();
        let added = d.devlinks.insert(p);
        d.devlinks_generation += 1;
        d.property_devlinks_outdated = true;
        Ok(added)
    }

    /// Returns false if there is none of this name.
    pub fn remove_devlink(&self, devlink: &str) -> Result<bool> {
        let p = mangle_devname(devlink)?;
        let mut d = self.0.borrow_mut();
        if !d.devlinks.shift_remove(&p) {
            return Ok(false);
        }
        d.devlinks_generation += 1;
        d.property_devlinks_outdated = true;
        Ok(true)
    }

    /// Does not read the database, unlike [`Self::devlinks`].
    pub fn has_devlink(&self, devlink: &str) -> bool {
        self.0.borrow().devlinks.contains(&path_simplify(devlink))
    }

    pub(crate) fn set_usec_initialized(&self, when: Usec) -> Result {
        self.add_property_internal("USEC_INITIALIZED", Some(&when.to_string()))?;
        self.0.borrow_mut().usec_initialized = when;
        Ok(())
    }

    fn handle_db_line(&self, key: u8, value: &str) -> Result {
        match key {
            b'G' | b'Q' => self.add_tag(value, key == b'Q'),
            b'S' => self.add_devlink(&format!("/dev/{value}")).map(drop),
            b'E' => {
                let (key, value) = value.split_once('=').ok_or(Errno::EINVAL)?;
                self.add_property(key, Some(value))
            }
            b'I' => self.set_usec_initialized(safe_atou64(value)?),
            b'L' => {
                self.0.borrow_mut().devlink_priority = safe_atoi(value)?;
                Ok(())
            }
            // A watch handle, which means nothing to anybody else.
            b'W' => Ok(()),
            b'V' => {
                self.0.borrow_mut().database_version = safe_atou(value)?;
                Ok(())
            }
            _ => {
                log_device_debug!(
                    self,
                    "sd-device: Unknown key '{}' in device db, ignoring",
                    char::from(key)
                );
                Ok(())
            }
        }
    }

    /// `device_read_db_internal_filename()`
    pub(crate) fn read_db_internal_filename(&self, filename: &str) -> Result {
        let db = match read_full_file(filename) {
            Err(Errno::ENOENT) => return Ok(()),
            r => r.map_err(|e| {
                log_device_debug_errno!(self, e, "sd-device: Failed to read db '{filename}'")
            })?,
        };
        {
            // Devices with a database entry are initialized.
            let mut d = self.0.borrow_mut();
            d.is_initialized = true;
            d.db_loaded = true;
        }

        // A line without its newline is not complete.
        let end_of =
            |from: usize| Some(from + db.get(from..)?.iter().position(|b| is_newline(*b))?);
        let mut i = 0;
        while i < db.len() {
            let key = db[i];
            i += 1;
            if is_newline(key) {
                continue;
            }
            let Some(separator) = db.get(i) else { break };
            i += 1;
            if *separator != b':' {
                log_device_debug!(
                    self,
                    "sd-device: Invalid db entry with key '{}', ignoring",
                    char::from(key)
                );
                match end_of(i) {
                    Some(end) => i = end + 1,
                    None => break,
                }
                continue;
            }
            // The first character of the value may be anything, even a newline.
            let Some(end) = end_of(i + 1) else { break };
            let value = until_nul(&db[i..end]);
            i = end + 1;
            let r = match std::str::from_utf8(value) {
                Ok(v) => self.handle_db_line(key, v),
                Err(_) => Err(Errno::EINVAL),
            };
            if let Err(e) = r {
                log_device_debug_errno!(
                    self,
                    e,
                    "sd-device: Failed to handle db entry '{}:{}', ignoring",
                    char::from(key),
                    String::from_utf8_lossy(value)
                );
            }
        }
        Ok(())
    }

    /// Whether udevd has seen the device, though it may still be at it, see
    /// [`Self::is_processed`].
    pub fn is_initialized(&self) -> Result<bool> {
        match self.read_db() {
            // The device may be removed or renamed.
            Err(Errno::ENOENT) => Ok(false),
            r => r.map(|()| self.0.borrow().is_initialized),
        }
    }

    /// `EBUSY` if it is not, `ENODATA` if the time is not known.
    pub fn usec_initialized(&self) -> Result<Usec> {
        if !self.is_initialized()? {
            return Err(Errno::EBUSY);
        }
        Some(self.0.borrow().usec_initialized)
            .filter(|t| *t > 0)
            .ok_or(Errno::ENODATA)
    }

    pub fn usec_since_initialized(&self) -> Result<Usec> {
        let ts = self.usec_initialized()?;
        now(libc::CLOCK_MONOTONIC).checked_sub(ts).ok_or(Errno::EIO)
    }

    /// The tags the device has or had, `FOREACH_DEVICE_TAG()`.
    pub fn tags(&self) -> Vec<String> {
        let _ = self.read_db();
        self.0.borrow().all_tags.iter().cloned().collect()
    }

    pub fn current_tags(&self) -> Vec<String> {
        let _ = self.read_db();
        self.0.borrow().current_tags.iter().cloned().collect()
    }

    /// The symlinks to the device node, `FOREACH_DEVICE_DEVLINK()`.
    pub fn devlinks(&self) -> Vec<String> {
        let _ = self.read_db();
        self.0.borrow().devlinks.iter().cloned().collect()
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        let _ = self.read_db();
        self.0.borrow().all_tags.contains(tag)
    }

    pub fn has_current_tag(&self, tag: &str) -> bool {
        let _ = self.read_db();
        self.0.borrow().current_tags.contains(tag)
    }

    /// `device_properties_prepare()`: reads what there is to know, which may change [`Self::properties_generation`].
    pub fn properties_prepare(&self) -> Result {
        self.read_uevent_file()?;
        self.read_db()?;

        if self.0.borrow().property_devlinks_outdated {
            let devlinks = self
                .0
                .borrow()
                .devlinks
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            if !devlinks.is_empty() {
                self.add_property_internal("DEVLINKS", Some(&devlinks))?;
            }
            self.0.borrow_mut().property_devlinks_outdated = false;
        }

        if self.0.borrow().property_tags_outdated {
            let join =
                |tags: &IndexSet<String>| tags.iter().map(|t| format!(":{t}")).collect::<String>();
            let (all, current) = {
                let d = self.0.borrow();
                (join(&d.all_tags), join(&d.current_tags))
            };
            for (key, tags) in [("TAGS", all), ("CURRENT_TAGS", current)] {
                if !tags.is_empty() {
                    self.add_property_internal(key, Some(&format!("{tags}:")))?;
                }
            }
            self.0.borrow_mut().property_tags_outdated = false;
        }
        Ok(())
    }

    /// `FOREACH_DEVICE_PROPERTY()`, nothing if they could not be read.
    pub fn properties(&self) -> Vec<(String, String)> {
        if self.properties_prepare().is_err() {
            return Vec::new();
        }
        self.0
            .borrow()
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn property_value(&self, key: &str) -> Result<String> {
        self.properties_prepare()?;
        self.0
            .borrow()
            .properties
            .get(key)
            .cloned()
            .ok_or(Errno::ENOENT)
    }

    pub fn property_bool(&self, key: &str) -> Result<bool> {
        parse_boolean(&self.property_value(key)?)
    }

    pub fn property_int(&self, key: &str) -> Result<i32> {
        safe_atoi(&self.property_value(key)?)
    }

    pub fn property_uint(&self, key: &str) -> Result<u32> {
        safe_atou(&self.property_value(key)?)
    }

    /// The ID somebody attached to the uevent with [`Self::trigger_with_uuid`].
    /// `ENOENT` if it was the kernel's own, `ENODATA` if there was no ID.
    pub fn trigger_uuid(&self) -> Result<Id128> {
        let s = self.property_value("SYNTH_UUID")?;
        if s == "0" {
            Err(Errno::ENODATA)
        } else {
            sd_id128_from_string(&s)
        }
    }
}

// Attributes

impl Device {
    fn sysattrs_read_all_internal(
        &self,
        subdir: Option<&str>,
        stack: &mut Vec<String>,
        sysattrs: &mut IndexSet<String>,
    ) -> Result {
        let mut dir = match self.opendir(subdir) {
            // This may have been a child device that is removed already.
            Err(Errno::ENOENT) if subdir.is_some() => return Ok(()),
            r => r?,
        };
        if let Some(subdir) = subdir {
            match fstatat(&dir, "uevent", AtFlags::empty()) {
                // A child device.
                Ok(_) => return Ok(()),
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    log_device_debug_errno!(
                        self,
                        e,
                        "sd-device: Failed to access {subdir}/uevent, ignoring sub-directory {subdir}"
                    );
                    return Ok(());
                }
            }
        }
        for (name, kind) in read_names(&mut dir)? {
            if !matches!(kind, libc::DT_LNK | libc::DT_REG | libc::DT_DIR) {
                continue;
            }
            let p = subdir.map_or_else(|| name.clone(), |s| path_join(&[s, &name]));
            if kind == libc::DT_DIR {
                stack.push(p);
                continue;
            }
            let Ok(st) = fstatat(&dir, name.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) else {
                continue;
            };
            if st.st_mode & (libc::S_IRUSR | libc::S_IWUSR) != 0 {
                sysattrs.insert(p);
            }
        }
        Ok(())
    }

    /// The names of all attributes, `FOREACH_DEVICE_SYSATTR()`. Nothing if
    /// they could not be read.
    pub fn sysattrs(&self) -> Vec<String> {
        if let Some(sysattrs) = &self.0.borrow().sysattrs {
            return sysattrs.clone();
        }
        let mut sysattrs = IndexSet::new();
        let mut stack = Vec::new();
        if self
            .sysattrs_read_all_internal(None, &mut stack, &mut sysattrs)
            .is_err()
        {
            return Vec::new();
        }
        while let Some(subdir) = stack.pop() {
            if self
                .sysattrs_read_all_internal(Some(&subdir), &mut stack, &mut sysattrs)
                .is_err()
            {
                return Vec::new();
            }
        }
        let sysattrs: Vec<String> = sysattrs.into_iter().collect();
        self.0.borrow_mut().sysattrs = Some(sysattrs.clone());
        sysattrs
    }

    pub fn clear_sysattr_cache(&self) {
        self.0.borrow_mut().sysattr_values.clear();
    }

    /// `device_cache_sysattr_value()`, for a value the caller learned by
    /// other means. Never keeps `uevent`.
    pub fn cache_sysattr_value(&self, key: &str, value: Result<Vec<u8>>) {
        if last_path_component(key) != "uevent" {
            self.cache_sysattr_value_full(key, value);
        }
    }

    fn cache_sysattr_value_full(&self, key: &str, value: Result<Vec<u8>>) {
        self.0
            .borrow_mut()
            .sysattr_values
            .insert(path_simplify(key), value);
    }

    fn cached_sysattr_value(&self, key: &str) -> Option<Result<Vec<u8>>> {
        self.0
            .borrow()
            .sysattr_values
            .get(&path_simplify(key))
            .cloned()
    }

    /// `device_chase()`: resolves `path`, which is relative to the device
    /// unless it is absolute and `PREFIX_ROOT` is not given. The result is
    /// relative, but may refer to other devices.
    pub fn chase(&self, path: &str, mut flags: ChaseFlags) -> Result<(String, Option<OwnedFd>)> {
        let syspath = self.syspath();
        let prefixed;
        let mut path = path;
        if flags.contains(ChaseFlags::PREFIX_ROOT) || !path_is_absolute(path) {
            prefixed = path_join(&[&syspath, path]);
            path = &prefixed;
            flags.remove(ChaseFlags::PREFIX_ROOT);
        }
        let chased = chase(path, None, ChaseFlags::NO_AUTOFS | flags)?;
        if path_startswith(&chased.path, "/sys/").is_none() {
            return Err(Errno::EINVAL);
        }
        Ok((path_make_relative(&syspath, &chased.path)?, chased.fd))
    }

    /// The contents of an attribute as they are, with NUL bytes and the
    /// newline at the end.
    pub fn sysattr_value_with_size(&self, sysattr: &str) -> Result<Vec<u8>> {
        if let Some(value) = self.cached_sysattr_value(sysattr) {
            return value;
        }

        // For these links only the last component of the target matters.
        if matches!(sysattr, "driver" | "subsystem" | "module") {
            let value = readlink_value(&path_join(&[&self.syspath(), sysattr]));
            // EINVAL if it is not a symlink.
            if value != Err(Errno::EINVAL) {
                return self.remember_sysattr_value(sysattr, value.map(String::into_bytes));
            }
        }

        let (resolved, fd) = match self.chase(sysattr, ChaseFlags::PREFIX_ROOT) {
            Ok(r) => r,
            Err(e) => return self.remember_sysattr_value(sysattr, Err(e)),
        };
        if let Some(value) = self.cached_sysattr_value(&resolved) {
            return value;
        }
        let value = fd
            .ok_or(Errno::ENOENT)
            .and_then(|fd| Ok(read_virtual_file_at(fd.as_fd(), "", None)?.0));
        self.remember_sysattr_value(&resolved, value)
    }

    fn remember_sysattr_value(&self, key: &str, value: Result<Vec<u8>>) -> Result<Vec<u8>> {
        // Lack of memory may be over next time.
        if value != Err(Errno::ENOMEM) {
            self.cache_sysattr_value_full(key, value.clone());
        }
        value
    }

    /// The text of an attribute without newlines at the end. Whoever needs
    /// to know if it is valid UTF-8 uses [`Self::sysattr_value_with_size`] or
    /// [`Self::sysattr_safe_string`], as invalid characters are replaced.
    pub fn sysattr_value(&self, sysattr: &str) -> Result<String> {
        let value = self.sysattr_value_with_size(sysattr)?;
        let text = String::from_utf8_lossy(until_nul(&value));
        Ok(delete_trailing_chars(&text, NEWLINE).to_owned())
    }

    pub fn sysattr_streq(&self, sysattr: &str, expected: &str) -> Result<bool> {
        Ok(self.sysattr_value(sysattr)? == expected)
    }

    /// `ENXIO` if there are control characters in it.
    pub fn sysattr_safe_string(&self, sysattr: &str) -> Result<String> {
        let value = self.sysattr_value_with_size(sysattr)?;
        let value = until_nul(&value);
        let safe = std::str::from_utf8(value)
            .ok()
            .map(|v| delete_trailing_chars(v, NEWLINE))
            .filter(|v| {
                string_is_safe(
                    v,
                    StringSafeFlags::ALLOW_EMPTY
                        | StringSafeFlags::ALLOW_NEWLINES
                        | StringSafeFlags::ALLOW_BACKSLASHES
                        | StringSafeFlags::ALLOW_QUOTES
                        | StringSafeFlags::ALLOW_GLOBS,
                )
            });
        safe.map(str::to_owned).ok_or_else(|| {
            log_device_debug!(
                self,
                "sd-device: '{sysattr}' sysattr contains invalid characters, refusing: {}",
                cescape(
                    &value[..value
                        .iter()
                        .rposition(|b| !is_newline(*b))
                        .map_or(0, |i| i + 1)]
                )
            );
            Errno::ENXIO
        })
    }

    fn sysattr_parse<T>(&self, sysattr: &str, parse: impl Fn(&str) -> Result<T>) -> Result<T> {
        parse(&self.sysattr_value(sysattr)?)
            .map_err(|e| log_device_debug_errno!(self, e, "Failed to parse '{sysattr}' attribute"))
    }

    pub fn sysattr_int(&self, sysattr: &str) -> Result<i32> {
        self.sysattr_parse(sysattr, safe_atoi)
    }

    /// A base of 0 stands for what the prefix of the number says.
    pub fn sysattr_unsigned_full(&self, sysattr: &str, base: u32) -> Result<u32> {
        self.sysattr_parse(sysattr, |v| safe_atou_full(v, base))
    }

    pub fn sysattr_unsigned(&self, sysattr: &str) -> Result<u32> {
        self.sysattr_unsigned_full(sysattr, 0)
    }

    pub fn sysattr_u8(&self, sysattr: &str, base: u32) -> Result<u8> {
        self.sysattr_parse(sysattr, |v| safe_atou8_full(v, base))
    }

    pub fn sysattr_u16(&self, sysattr: &str, base: u32) -> Result<u16> {
        self.sysattr_parse(sysattr, |v| safe_atou16_full(v, base))
    }

    pub fn sysattr_u64(&self, sysattr: &str) -> Result<u64> {
        self.sysattr_parse(sysattr, safe_atou64)
    }

    pub fn sysattr_bool(&self, sysattr: &str) -> Result<bool> {
        parse_boolean(&self.sysattr_value(sysattr)?)
    }

    /// Writes an attribute. Without a value only forgets what it was.
    pub fn set_sysattr_value(&self, sysattr: &str, value: Option<impl AsRef<[u8]>>) -> Result {
        let forget = |key: &str| {
            self.0
                .borrow_mut()
                .sysattr_values
                .remove(&path_simplify(key));
        };
        let Some(value) = value else {
            let (resolved, _) =
                self.chase(sysattr, ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT)?;
            forget(&resolved);
            return Ok(());
        };

        let (resolved, fd) = self
            .chase(sysattr, ChaseFlags::PREFIX_ROOT)
            .inspect_err(|_| forget(sysattr))?;
        // A page is all that fits.
        let value = value.as_ref();
        let mut value = &value[..value.len().min(4096)];
        while let [rest @ .., last] = value
            && is_newline(*last)
        {
            value = rest;
        }

        let fd = fd.ok_or(Errno::ENOENT)?;
        let write = || {
            let oflags = OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_WRONLY;
            let fd = fd_reopen(fd.as_fd(), oflags)?;
            if value.is_empty() {
                return Ok(());
            }
            loop_write_full(fd.as_fd(), value, USEC_INFINITY)
        };
        // On failure the attribute may have any value.
        write().inspect_err(|_| forget(&resolved))?;
        self.cache_sysattr_value(&resolved, Ok(value.to_vec()));
        Ok(())
    }

    pub fn trigger(&self, action: DeviceAction) -> Result {
        self.trigger_with_uuid(action).map(drop)
    }

    /// Makes the kernel send a uevent, and returns the ID to recognize it by,
    /// see [`Self::trigger_uuid`].
    pub fn trigger_with_uuid(&self, action: DeviceAction) -> Result<Id128> {
        let id = sd_id128_randomize();
        self.set_sysattr_value("uevent", Some(&format!("{action} {}", id.to_uuid_string())))?;
        Ok(id)
    }

    /// Opens the device node, and makes sure that it is the one of this
    /// device. `ENOEXEC` if there is none.
    pub fn open(&self, flags: OFlag) -> Result<OwnedFd> {
        let is_path = flags.contains(OFlag::O_PATH);
        if flags.contains(OFlag::O_NOFOLLOW) && !is_path {
            return Err(Errno::EINVAL);
        }
        let missing = |e| {
            if e == Errno::ENOENT {
                Errno::ENOEXEC
            } else {
                e
            }
        };
        let devname = self.devname().map_err(missing)?;
        let devnum = self.devnum().map_err(missing)?;

        let pin_flags = if is_path {
            flags
        } else {
            OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_PATH
        };
        let fd = open(devname.as_str(), pin_flags, Mode::empty())?;
        let st = fstat(&fd)?;
        let kind = if self.in_subsystem(&["block"])? {
            libc::S_IFBLK
        } else {
            libc::S_IFCHR
        };
        if st.st_rdev != devnum || st.st_mode & libc::S_IFMT != kind {
            return Err(Errno::ENXIO);
        }
        if is_path {
            return Ok(fd);
        }

        // Whether to look at the sequence number is a property udev sets.
        let mut diskseq = None;
        if self.is_initialized()? {
            let ignore = match self.property_bool("ID_IGNORE_DISKSEQ") {
                Err(Errno::ENOENT) => false,
                r => r?,
            };
            if !ignore {
                diskseq = match self.diskseq() {
                    Err(Errno::ENOENT) => None,
                    r => Some(r?),
                };
            }
        }
        let fd = fd_reopen(fd.as_fd(), flags)?;
        if let Some(diskseq) = diskseq
            && fd_get_diskseq(fd.as_fd())? != diskseq
        {
            return Err(Errno::ENXIO);
        }
        Ok(fd)
    }

    /// `device_opendir()`
    pub fn opendir(&self, subdir: Option<&str>) -> Result<Dir> {
        let mut path = self.syspath();
        if let Some(subdir) = subdir {
            if !path_is_safe(subdir) {
                return Err(Errno::EINVAL);
            }
            path = path_join(&[&path, subdir]);
        }
        Dir::open(
            path.as_str(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
    }
}

/// All entries whose names are text, with their types.
pub(crate) fn read_names(dir: &mut Dir) -> Result<Vec<(String, u8)>> {
    let entries: Vec<Dirent> = read_entries_all(dir)?;
    Ok(entries
        .into_iter()
        .filter(|e| !e.is_dot_or_dot_dot())
        .filter_map(|e| Some((e.name()?.to_owned(), e.kind)))
        .collect())
}
