//! `src/libsystemd/sd-device/device-enumerator.c`

use std::cmp::Ordering;

use indexmap::{IndexMap, IndexSet};
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::glob_util::fnmatch;
use sd_basic::path_util::{path_compare, path_extract_directory, path_join};
use sd_basic::strv::strv_fnmatch;
use sd_basic::{Errno, Result, log_debug_errno};

use crate::Device;
use crate::device_filter::{MatchMap, set_fnmatch, update_match_strv};
use crate::sd_device::read_names;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchInitializedType {
    /// Only devices without a database entry.
    No,
    /// Only devices with one.
    Yes,
    All,
    /// Those with one, or with neither device node nor network interface.
    Compat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnumerationType {
    Devices,
    Subsystems,
    All,
}

// What to check of a device.
const MATCH_BASIC: u32 = 1 << 0;
const MATCH_SYSNAME: u32 = 1 << 1;
const MATCH_SUBSYSTEM: u32 = 1 << 2;
const MATCH_PARENT: u32 = 1 << 3;
const MATCH_TAG: u32 = 1 << 4;
const MATCH_ALL: u32 = (1 << 5) - 1;

/// Finds devices, `sd_device_enumerator`. The names and values to match are
/// shell patterns.
pub struct DeviceEnumerator {
    /// What the last scan was for, `None` before the first one.
    scanned: Option<EnumerationType>,
    scan_uptodate: bool,
    sorted: bool,
    devices_by_syspath: IndexMap<String, Device>,
    devices: Vec<Device>,

    prioritized_subsystems: Vec<String>,
    match_subsystem: IndexSet<String>,
    nomatch_subsystem: IndexSet<String>,
    match_sysattr: MatchMap,
    nomatch_sysattr: MatchMap,
    match_property: MatchMap,
    match_property_required: MatchMap,
    match_sysname: IndexSet<String>,
    nomatch_sysname: IndexSet<String>,
    match_tag: IndexSet<String>,
    match_parent: IndexSet<String>,
    match_initialized: MatchInitializedType,
    parent_match_flags: u32,
}

impl Default for DeviceEnumerator {
    fn default() -> Self {
        Self {
            scanned: None,
            scan_uptodate: false,
            sorted: false,
            devices_by_syspath: IndexMap::new(),
            devices: Vec::new(),
            prioritized_subsystems: Vec::new(),
            match_subsystem: IndexSet::new(),
            nomatch_subsystem: IndexSet::new(),
            match_sysattr: MatchMap::new(),
            nomatch_sysattr: MatchMap::new(),
            match_property: MatchMap::new(),
            match_property_required: MatchMap::new(),
            match_sysname: IndexSet::new(),
            nomatch_sysname: IndexSet::new(),
            match_tag: IndexSet::new(),
            match_parent: IndexSet::new(),
            match_initialized: MatchInitializedType::Compat,
            parent_match_flags: MATCH_ALL,
        }
    }
}

/// Upstream's `sound_device_compare()` is missing: it is meant to put the
/// control device of a sound card last, but looks for the end of the name of
/// the card at the start of the path, and hence never finds a difference.
fn device_compare(a: &Device, b: &Device) -> Ordering {
    let is_late_block =
        |devpath: &str| devpath.contains("/block/md") || devpath.contains("/block/dm-");
    let (a, b) = (a.devpath(), b.devpath());
    is_late_block(&a)
        .cmp(&is_late_block(&b))
        .then_with(|| path_compare(&a, &b))
}

/// The entries of a directory that can stand for a kernel object. None if the
/// directory is gone, which can always happen.
fn read_sysfs_dir(path: &str) -> Result<Vec<(String, u8)>> {
    match Dir::open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Err(Errno::ENOENT) => Ok(Vec::new()),
        Err(e) => Err(log_debug_errno!(
            e,
            "sd-device-enumerator: Failed to open directory '{path}'"
        )),
        Ok(mut dir) => {
            let mut names = read_names(&mut dir)?;
            names.retain(|(name, _)| !name.starts_with('.'));
            Ok(names)
        }
    }
}

fn is_dir_or_link(kind: u8) -> bool {
    matches!(kind, libc::DT_DIR | libc::DT_LNK)
}

/// Scans go on after an error, and report the last one.
fn note(r: &mut Result, k: Result) {
    if k.is_err() {
        *r = k;
    }
}

impl DeviceEnumerator {
    pub fn new() -> Self {
        Self::default()
    }

    fn changed(&mut self, changed: bool) -> bool {
        self.scan_uptodate &= !changed;
        changed
    }

    /// `device_enumerator_add_prioritized_subsystem()`: lists these devices
    /// and their parents first.
    pub fn add_prioritized_subsystem(&mut self, subsystem: &str) -> bool {
        let is_new = !self.prioritized_subsystems.iter().any(|s| s == subsystem);
        if is_new {
            self.prioritized_subsystems.push(subsystem.to_owned());
        }
        self.changed(is_new)
    }

    /// Like the following functions, returns whether that is a new condition.
    /// One of all those with `match_` has to be met, and none of the others.
    pub fn add_match_subsystem(&mut self, subsystem: &str, match_: bool) -> bool {
        let set = if match_ {
            &mut self.match_subsystem
        } else {
            &mut self.nomatch_subsystem
        };
        let is_new = set.insert(subsystem.to_owned());
        self.changed(is_new)
    }

    /// No value stands for any.
    pub fn add_match_sysattr(&mut self, sysattr: &str, value: Option<&str>, match_: bool) -> bool {
        let map = if match_ {
            &mut self.match_sysattr
        } else {
            &mut self.nomatch_sysattr
        };
        let is_new = update_match_strv(map, sysattr, value, true);
        self.changed(is_new)
    }

    /// One of the properties has to match.
    pub fn add_match_property(&mut self, property: &str, value: Option<&str>) -> bool {
        let is_new = update_match_strv(&mut self.match_property, property, value, false);
        self.changed(is_new)
    }

    /// All of the properties have to match.
    pub fn add_match_property_required(&mut self, property: &str, value: Option<&str>) -> bool {
        let is_new = update_match_strv(&mut self.match_property_required, property, value, false);
        self.changed(is_new)
    }

    pub fn add_match_sysname(&mut self, sysname: &str) -> bool {
        let is_new = self.match_sysname.insert(sysname.to_owned());
        self.changed(is_new)
    }

    pub fn add_nomatch_sysname(&mut self, sysname: &str) -> bool {
        let is_new = self.nomatch_sysname.insert(sysname.to_owned());
        self.changed(is_new)
    }

    pub fn add_match_tag(&mut self, tag: &str) -> bool {
        let is_new = self.match_tag.insert(tag.to_owned());
        self.changed(is_new)
    }

    pub fn add_match_parent_incremental(&mut self, parent: &Device) -> bool {
        let is_new = self.match_parent.insert(parent.syspath());
        self.changed(is_new)
    }

    /// Only devices below this one, and no other.
    pub fn add_match_parent(&mut self, parent: &Device) -> bool {
        self.match_parent.clear();
        self.add_match_parent_incremental(parent)
    }

    pub fn allow_uninitialized(&mut self) {
        self.add_match_is_initialized(MatchInitializedType::All);
    }

    /// Includes all parents of the devices, whether they match or not.
    pub fn add_all_parents(&mut self) {
        self.parent_match_flags = 0;
        self.scan_uptodate = false;
    }

    pub fn add_match_is_initialized(&mut self, t: MatchInitializedType) {
        self.match_initialized = t;
        self.scan_uptodate = false;
    }

    fn sort_devices(&mut self) -> Result {
        if self.sorted {
            return Ok(());
        }
        let mut rest = self.devices_by_syspath.clone();
        let mut devices = Vec::with_capacity(rest.len());

        for subsystem in &self.prioritized_subsystems {
            let mut group = Vec::new();
            loop {
                let mut found = None;
                for (syspath, device) in &rest {
                    if device.in_subsystem(&[subsystem])? {
                        found = Some(syspath.clone());
                        break;
                    }
                }
                let Some(mut path) = found else { break };
                group.extend(rest.swap_remove(&path));
                loop {
                    path = match path_extract_directory(&path) {
                        Err(Errno::EADDRNOTAVAIL) => break,
                        r => r?,
                    };
                    group.extend(rest.swap_remove(&path));
                }
            }
            group.sort_by(device_compare);
            devices.append(&mut group);
        }

        let mut rest: Vec<Device> = rest.into_values().collect();
        rest.sort_by(device_compare);
        devices.append(&mut rest);

        self.devices = devices;
        self.sorted = true;
        Ok(())
    }

    /// Adds a device regardless of the conditions. Returns false if it is
    /// there already.
    pub fn add_device(&mut self, device: &Device) -> bool {
        let syspath = device.syspath();
        if self.devices_by_syspath.contains_key(&syspath) {
            return false;
        }
        self.devices_by_syspath.insert(syspath, device.clone());
        self.sorted = false;
        true
    }

    fn matches_properties(patterns: &MatchMap, device: &Device, match_all: bool) -> bool {
        if patterns.is_empty() {
            return true;
        }
        let properties = device.properties();
        let mut matches = patterns.iter().map(|(property_pattern, value_patterns)| {
            properties.iter().any(|(property, value)| {
                fnmatch(property_pattern, property, 0) && strv_fnmatch(value_patterns, value)
            })
        });
        if match_all {
            matches.all(|m| m)
        } else {
            matches.any(|m| m)
        }
    }

    fn matches_sysname(&self, sysname: &str) -> bool {
        set_fnmatch(&self.match_sysname, &self.nomatch_sysname, sysname)
    }

    fn matches_subsystem(&self, subsystem: &str) -> bool {
        set_fnmatch(&self.match_subsystem, &self.nomatch_subsystem, subsystem)
    }

    fn matches_initialized(&self, device: &Device) -> Result<bool> {
        if self.match_initialized == MatchInitializedType::All {
            return Ok(true);
        }
        let initialized = match device.is_initialized() {
            Err(Errno::ENOENT) => return Ok(false),
            r => r?,
        };
        Ok(match self.match_initialized {
            MatchInitializedType::Compat => {
                initialized || (device.devnum().is_err() && device.ifindex().is_err())
            }
            MatchInitializedType::No => !initialized,
            _ => initialized,
        })
    }

    fn test_matches(&self, device: &Device, flags: u32) -> Result<bool> {
        if flags & MATCH_SYSNAME != 0 && !self.matches_sysname(&device.sysname()?) {
            return Ok(false);
        }
        if flags & MATCH_SUBSYSTEM != 0 {
            let subsystem = match device.subsystem() {
                Err(Errno::ENOENT) => return Ok(false),
                r => r?,
            };
            if !self.matches_subsystem(&subsystem) {
                return Ok(false);
            }
        }
        if flags & MATCH_PARENT != 0 && !device.match_parent(&self.match_parent, &IndexSet::new()) {
            return Ok(false);
        }
        if flags & MATCH_TAG != 0 && !self.match_tag.iter().all(|tag| device.has_tag(tag)) {
            return Ok(false);
        }
        Ok(flags & MATCH_BASIC == 0
            || (self.matches_initialized(device)?
                && Self::matches_properties(&self.match_property, device, false)
                && Self::matches_properties(&self.match_property_required, device, true)
                && device.match_sysattr(&self.match_sysattr, &self.nomatch_sysattr)))
    }

    fn add_parent_devices_full(&mut self, device: &Device, flags: u32) -> Result {
        let mut device = device.clone();
        loop {
            device = match device.parent() {
                Err(Errno::ENOENT) => return Ok(()),
                r => r?,
            };
            // The parents of one that is there already are there as well.
            if self.test_matches(&device, flags)? && !self.add_device(&device) {
                return Ok(());
            }
        }
    }

    pub fn add_parent_devices(&mut self, device: &Device) -> Result {
        self.add_parent_devices_full(device, MATCH_ALL & !MATCH_PARENT)
    }

    fn scan_dir_and_add_devices(
        &mut self,
        basedir: &str,
        subdir1: Option<&str>,
        subdir2: Option<&str>,
    ) -> Result {
        let mut path = format!("/sys/{basedir}/");
        for subdir in [subdir1, subdir2].into_iter().flatten() {
            path.push_str(subdir);
            path.push('/');
        }
        let mut r = Ok(());
        for (name, kind) in read_sysfs_dir(&path)? {
            if !is_dir_or_link(kind) || !self.matches_sysname(&name) {
                continue;
            }
            let device = match Device::new_from_syspath(&format!("{path}{name}")) {
                Ok(device) => device,
                Err(e) => {
                    if !errno_is_device_absent(e) {
                        r = Err(e);
                    }
                    continue;
                }
            };
            match self.test_matches(&device, MATCH_ALL & !MATCH_SYSNAME) {
                Ok(true) => {}
                k => {
                    note(&mut r, k.map(drop));
                    continue;
                }
            }
            self.add_device(&device);
            // The root of a bus, e.g. /sys/devices/pci0000:00/, has no link in /sys/class/ or /sys/bus/.
            let k = self.add_parent_devices_full(&device, self.parent_match_flags);
            note(&mut r, k);
        }
        r
    }

    fn scan_dir(&mut self, basedir: &str, subdir: Option<&str>, subsystem: Option<&str>) -> Result {
        let mut r = Ok(());
        for (name, kind) in read_sysfs_dir(&format!("/sys/{basedir}"))? {
            if is_dir_or_link(kind) && self.matches_subsystem(subsystem.unwrap_or(&name)) {
                let k = self.scan_dir_and_add_devices(basedir, Some(&name), subdir);
                note(&mut r, k);
            }
        }
        r
    }

    fn scan_devices_tag(&mut self, tag: &str) -> Result {
        let mut r = Ok(());
        for (name, _) in read_sysfs_dir(&format!("/run/udev/tags/{tag}"))? {
            let device = match Device::new_from_device_id(&name) {
                Ok(device) => device,
                Err(e) => {
                    if !errno_is_device_absent(e) {
                        r = Err(e);
                    }
                    continue;
                }
            };
            match self.test_matches(&device, MATCH_ALL & !MATCH_TAG) {
                Ok(true) => {
                    self.add_device(&device);
                }
                k => note(&mut r, k.map(drop)),
            }
        }
        r
    }

    fn scan_devices_tags(&mut self) -> Result {
        let mut r = Ok(());
        for tag in self.match_tag.clone() {
            let k = self.scan_devices_tag(&tag);
            note(&mut r, k);
        }
        r
    }

    fn parent_add_child(&mut self, path: &str, flags: u32) -> Result {
        let device = match Device::new_from_syspath(path) {
            Err(e) if errno_is_device_absent(e) => return Ok(()),
            r => r?,
        };
        if self.test_matches(&device, flags)? {
            self.add_device(&device);
        }
        Ok(())
    }

    fn parent_crawl_children(&mut self, path: &str, stack: &mut Vec<String>) -> Result {
        let mut r = Ok(());
        for (name, kind) in read_sysfs_dir(path)? {
            if kind != libc::DT_DIR {
                continue;
            }
            let child = path_join(&[path, &name]);
            // The name first, since all else needs an object, which is more expensive.
            if self.matches_sysname(&name) {
                let k = self.parent_add_child(&child, MATCH_ALL & !(MATCH_SYSNAME | MATCH_PARENT));
                note(&mut r, k);
            }
            stack.push(child);
        }
        r
    }

    fn scan_devices_children(&mut self) -> Result {
        let mut r = Ok(());
        let mut stack = Vec::new();
        for path in self.match_parent.clone() {
            let k = self.parent_add_child(&path, MATCH_ALL & !MATCH_PARENT);
            note(&mut r, k);
            stack.push(path);
        }
        while let Some(path) = stack.pop() {
            let k = self.parent_crawl_children(&path, &mut stack);
            note(&mut r, k);
        }
        r
    }

    fn scan_devices_all(&mut self) -> Result {
        let mut r = Ok(());
        let k = self.scan_dir("bus", Some("devices"), None);
        note(
            &mut r,
            k.map_err(|e| log_debug_errno!(e, "sd-device-enumerator: Failed to scan /sys/bus")),
        );
        let k = self.scan_dir("class", None, None);
        note(
            &mut r,
            k.map_err(|e| log_debug_errno!(e, "sd-device-enumerator: Failed to scan /sys/class")),
        );
        r
    }

    fn scan_subsystems_all(&mut self) -> Result {
        let mut r = Ok(());
        if self.matches_subsystem("module") {
            let k = self.scan_dir_and_add_devices("module", None, None);
            note(
                &mut r,
                k.map_err(|e| log_debug_errno!(e, "sd-device-enumerator: Failed to scan modules")),
            );
        }
        // Only buses support coldplug.
        if self.matches_subsystem("subsystem") {
            let k = self.scan_dir_and_add_devices("bus", None, None);
            note(
                &mut r,
                k.map_err(|e| {
                    log_debug_errno!(e, "sd-device-enumerator: Failed to scan subsystems")
                }),
            );
        }
        if self.matches_subsystem("drivers") {
            let k = self.scan_dir("bus", Some("drivers"), Some("drivers"));
            note(
                &mut r,
                k.map_err(|e| log_debug_errno!(e, "sd-device-enumerator: Failed to scan drivers")),
            );
        }
        r
    }

    fn scan(&mut self, t: EnumerationType) -> Result {
        if self.scan_uptodate && self.scanned == Some(t) {
            return Ok(());
        }
        self.devices_by_syspath.clear();
        self.devices.clear();
        self.sorted = false;

        let by_tag_or_parent = !self.match_tag.is_empty() || !self.match_parent.is_empty();
        let mut r = Ok(());
        if t != EnumerationType::Subsystems {
            let k = if !self.match_tag.is_empty() {
                self.scan_devices_tags()
            } else if !self.match_parent.is_empty() {
                self.scan_devices_children()
            } else {
                self.scan_devices_all()
            };
            note(&mut r, k);
        }
        if t == EnumerationType::Subsystems || (t == EnumerationType::All && !by_tag_or_parent) {
            let k = self.scan_subsystems_all();
            note(&mut r, k);
        }

        self.scan_uptodate = true;
        self.scanned = Some(t);
        r
    }

    /// Looks for devices, unless that was done since the last change of the
    /// conditions. Some may be found despite an error.
    pub fn scan_devices(&mut self) -> Result {
        self.scan(EnumerationType::Devices)
    }

    /// Looks for modules, buses and drivers.
    pub fn scan_subsystems(&mut self) -> Result {
        self.scan(EnumerationType::Subsystems)
    }

    pub fn scan_devices_and_subsystems(&mut self) -> Result {
        self.scan(EnumerationType::All)
    }

    /// `device_enumerator_get_devices()`: what was found, and added with
    /// [`Self::add_device`], in the order in which udevd wants to see them.
    /// `None` without a scan before.
    pub fn found(&mut self) -> Option<Vec<Device>> {
        if !self.scan_uptodate {
            return None;
        }
        self.sort_devices().ok()?;
        Some(self.devices.clone())
    }

    /// What the devices that [`Self::found`] returned last were looked for. `None` if they are outdated.
    pub fn listed(&self) -> Option<EnumerationType> {
        self.scanned.filter(|_| self.scan_uptodate && self.sorted)
    }

    /// `FOREACH_DEVICE()`. Nothing if the scan failed anywhere.
    pub fn devices(&mut self) -> Vec<Device> {
        if self.scan_devices().is_err() {
            Vec::new()
        } else {
            self.found().unwrap_or_default()
        }
    }

    /// `FOREACH_SUBSYSTEM()`
    pub fn subsystems(&mut self) -> Vec<Device> {
        if self.scan_subsystems().is_err() {
            Vec::new()
        } else {
            self.found().unwrap_or_default()
        }
    }
}
