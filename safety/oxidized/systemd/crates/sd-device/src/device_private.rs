//! `src/libsystemd/sd-device/device-private.c`: what udevd needs beyond the
//! public API, and devices out of messages.

use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use sd_basic::errno::errno_of;
use sd_basic::escape::cescape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fs_util::touch_file;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_util::{safe_atou, safe_atou64};
use sd_basic::path_util::path_join;
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::string_util::NEWLINE;
use sd_basic::time::{USEC_INFINITY, Usec, now};
use sd_basic::tmpfile_util::fopen_temporary;
use sd_basic::user_util::{parse_gid, parse_uid};
use sd_basic::{Errno, Result, log_debug};

use crate::sd_device::LATEST_UDEV_DATABASE_VERSION;
use crate::{Device, DeviceAction};

/// Properties without which the device would not be the one it claims to be,
/// or which have a type. An invalid value is an error, not ignored.
const TYPED_PROPERTIES: [&str; 19] = [
    "ACTION",
    "CURRENT_TAGS",
    "DEVGID",
    "DEVLINKS",
    "DEVMODE",
    "DEVNAME",
    "DEVPATH",
    "DEVTYPE",
    "DEVUID",
    "DISKSEQ",
    "DRIVER",
    "IFINDEX",
    "SEQNUM",
    "SUBSYSTEM",
    "TAGS",
    "UDEV_DATABASE_VERSION",
    "USEC_INITIALIZED",
    "MAJOR",
    "MINOR",
];

fn unlink_if_exists(path: &str) -> Result {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(errno_of(&e)),
        _ => Ok(()),
    }
}

impl Device {
    /// Sets a property, and unless it starts with a dot also the one to be
    /// saved in the database.
    pub fn add_property(&self, key: &str, value: Option<&str>) -> Result {
        self.add_property_aux(key, value, false)?;
        if key.starts_with('.') {
            Ok(())
        } else {
            self.add_property_aux(key, value, true)
        }
    }

    pub fn set_devlink_priority(&self, priority: i32) {
        self.0.borrow_mut().devlink_priority = priority;
    }

    pub fn set_is_initialized(&self) {
        self.0.borrow_mut().is_initialized = true;
    }

    /// Takes over the time from an earlier object of the same device.
    pub fn ensure_usec_initialized(&self, device_old: Option<&Self>) -> Result {
        let when = device_old.map_or(0, |d| d.0.borrow().usec_initialized);
        self.set_usec_initialized(if when > 0 {
            when
        } else {
            now(libc::CLOCK_MONOTONIC)
        })
    }

    pub fn properties_generation(&self) -> u64 {
        self.0.borrow().properties_generation
    }

    pub fn tags_generation(&self) -> u64 {
        self.0.borrow().tags_generation
    }

    pub fn devlinks_generation(&self) -> u64 {
        self.0.borrow().devlinks_generation
    }

    pub fn devnode_mode(&self) -> Result<libc::mode_t> {
        self.read_uevent_file()?;
        self.read_db()?;
        Some(self.0.borrow().devmode)
            .filter(|m| *m != MODE_INVALID)
            .ok_or(Errno::ENOENT)
    }

    pub fn devnode_uid(&self) -> Result<libc::uid_t> {
        self.read_uevent_file()?;
        self.read_db()?;
        Some(self.0.borrow().devuid)
            .filter(|u| *u != u32::MAX)
            .ok_or(Errno::ENOENT)
    }

    pub fn devnode_gid(&self) -> Result<libc::gid_t> {
        self.read_uevent_file()?;
        self.read_db()?;
        Some(self.0.borrow().devgid)
            .filter(|g| *g != u32::MAX)
            .ok_or(Errno::ENOENT)
    }

    pub(crate) fn set_devuid(&self, uid: &str) -> Result {
        let u = parse_uid(uid)?;
        self.add_property_internal("DEVUID", Some(uid))?;
        self.0.borrow_mut().devuid = u;
        Ok(())
    }

    pub(crate) fn set_devgid(&self, gid: &str) -> Result {
        let g = parse_gid(gid)?;
        self.add_property_internal("DEVGID", Some(gid))?;
        self.0.borrow_mut().devgid = g;
        Ok(())
    }

    pub fn set_action(&self, action: DeviceAction) -> Result {
        self.add_property_internal("ACTION", Some(action.as_str()))?;
        self.0.borrow_mut().action = Some(action);
        Ok(())
    }

    fn set_seqnum(&self, s: &str) -> Result {
        let seqnum = safe_atou64(s)?;
        if seqnum == 0 {
            return Err(Errno::EINVAL);
        }
        self.add_property_internal("SEQNUM", Some(s))?;
        self.0.borrow_mut().seqnum = seqnum;
        Ok(())
    }

    /// `device_amend()`
    fn amend(&self, key: &str, value: &str) -> Result {
        let set = |what: &str, r: Result| {
            r.map_err(|e| {
                log_device_debug_errno!(self, e, "sd-device: Failed to set {what} to '{value}'")
            })
        };
        match key {
            // The kernel, or somebody we trust, has said so.
            "DEVPATH" => {
                let path = format!("/sys{value}");
                self.set_syspath(&path, false).map_err(|e| {
                    log_device_debug_errno!(self, e, "sd-device: Failed to set syspath to '{path}'")
                })
            }
            "SUBSYSTEM" => set("subsystem", self.set_subsystem(Some(value))),
            "DEVTYPE" => set("devtype", self.set_devtype(value)),
            "DEVNAME" => set("devname", self.set_devname(value)),
            "USEC_INITIALIZED" => {
                let t: Usec = safe_atou64(value).map_err(|e| {
                    log_device_debug_errno!(
                        self,
                        e,
                        "sd-device: Failed to parse timestamp '{value}'"
                    )
                })?;
                set("usec-initialized", self.set_usec_initialized(t))
            }
            "DRIVER" => set("driver", self.set_driver(Some(value))),
            "IFINDEX" => set("ifindex", self.set_ifindex(value)),
            "DEVMODE" => set("devmode", self.set_devmode(value)),
            "DEVUID" => set("devuid", self.set_devuid(value)),
            "DEVGID" => set("devgid", self.set_devgid(value)),
            "ACTION" => set(
                "action",
                DeviceAction::from_string(value)
                    .ok_or(Errno::EINVAL)
                    .and_then(|a| self.set_action(a)),
            ),
            "SEQNUM" => set("SEQNUM", self.set_seqnum(value)),
            "DISKSEQ" => set("DISKSEQ", self.set_diskseq(value)),
            "DEVLINKS" => {
                // Rules may have escaped something, which has to stay that way.
                let mut p = Some(value);
                while let Some(word) =
                    extract_first_word(&mut p, None, ExtractFlags::RETAIN_ESCAPE)?
                {
                    self.add_devlink(&word).map_err(|e| {
                        log_device_debug_errno!(
                            self,
                            e,
                            "sd-device: Failed to add devlink '{word}'"
                        )
                    })?;
                }
                Ok(())
            }
            "TAGS" | "CURRENT_TAGS" => {
                for word in value.split(':').filter(|w| !w.is_empty()) {
                    self.add_tag(word, key == "CURRENT_TAGS").map_err(|e| {
                        log_device_debug_errno!(self, e, "sd-device: Failed to add tag '{word}'")
                    })?;
                }
                Ok(())
            }
            "UDEV_DATABASE_VERSION" => {
                let version = safe_atou(value).map_err(|e| {
                    log_device_debug_errno!(
                        self,
                        e,
                        "sd-device: Failed to parse udev database version '{value}'"
                    )
                })?;
                self.0.borrow_mut().database_version = version;
                Ok(())
            }
            _ => {
                if let Err(e) = self.add_property_internal(key, Some(value)) {
                    self.log_ignored_property(key.as_bytes(), value.as_bytes(), e);
                }
                Ok(())
            }
        }
    }

    fn log_ignored_property(&self, key: &[u8], value: &[u8], e: Errno) {
        log_device_debug_errno!(
            self,
            e,
            "sd-device: Failed to add property '{}={}', ignoring",
            cescape(key),
            cescape(value)
        );
    }

    /// `device_seal()`: from now on the device only knows what it is told.
    pub fn seal(&self) {
        self.0.borrow_mut().sealed = true;
    }

    fn verify(&self) -> Result {
        let is_complete = {
            let d = self.0.borrow();
            d.syspath.is_some() && d.subsystem.is_some() && d.action.is_some() && d.seqnum != 0
        };
        if !is_complete {
            log_device_debug!(
                self,
                "sd-device: Device created from strv or nulstr lacks devpath, subsystem, action or seqnum."
            );
            return Err(Errno::EINVAL);
        }
        let is_driver = self.in_subsystem(&["drivers"]).map_err(|e| {
            log_device_debug_errno!(
                self,
                e,
                "sd-device: Failed to check if the device is a driver"
            )
        })?;
        if is_driver {
            self.set_drivers_subsystem().map_err(|e| {
                log_device_debug_errno!(self, e, "sd-device: Failed to set driver subsystem")
            })?;
        }
        Ok(())
    }

    fn new_from_entries<'a>(entries: impl Iterator<Item = &'a [u8]>) -> Result<Self> {
        let device = Self::new_aux();
        device.seal();

        let (mut major, mut minor) = (None, None);
        for entry in entries {
            let Some(eq) = entry.iter().position(|b| *b == b'=') else {
                log_device_debug!(
                    &device,
                    "sd-device: Not a key-value pair: '{}'",
                    String::from_utf8_lossy(entry)
                );
                return Err(Errno::EINVAL);
            };
            let (key, value) = (&entry[..eq], &entry[eq + 1..]);
            match (std::str::from_utf8(key), std::str::from_utf8(value)) {
                (Ok("MAJOR"), Ok(value)) => major = Some(value),
                (Ok("MINOR"), Ok(value)) => minor = Some(value),
                (Ok(key), Ok(value)) => device.amend(key, value)?,
                (Ok(key), Err(_)) if TYPED_PROPERTIES.contains(&key) => {
                    log_device_debug!(
                        &device,
                        "sd-device: Failed to set {key} to '{}'",
                        cescape(value)
                    );
                    return Err(Errno::EINVAL);
                }
                _ => device.log_ignored_property(key, value, Errno::EINVAL),
            }
        }

        if let Some(major) = major {
            device.set_devnum(major, minor).map_err(|e| {
                let minor = minor.unwrap_or("(null)");
                log_device_debug_errno!(
                    &device,
                    e,
                    "sd-device: Failed to set devnum {major}:{minor}"
                )
            })?;
        }
        device.verify()?;
        Ok(device)
    }

    /// From `KEY=value` strings, e.g. the environment of a program udevd runs.
    pub fn new_from_strv<T: AsRef<[u8]>>(strv: &[T]) -> Result<Self> {
        Self::new_from_entries(strv.iter().map(AsRef::as_ref))
    }

    /// From NUL terminated `KEY=value` strings, as in a uevent.
    pub fn new_from_nulstr(nulstr: &[u8]) -> Result<Self> {
        if nulstr.last().is_some_and(|b| *b != 0) {
            log_debug!("sd-device: Failed to parse nulstr");
            return Err(Errno::EINVAL);
        }
        let entries = nulstr.split_inclusive(|b| *b == 0).map(|entry| {
            // Some drivers leave a newline in the value. Nothing after it counts.
            let end = entry
                .iter()
                .position(|b| *b == 0 || NEWLINE.as_bytes().contains(b))
                .unwrap_or(entry.len());
            &entry[..end]
        });
        Self::new_from_entries(entries)
    }

    /// The opposite of [`Self::new_from_strv`].
    pub fn properties_strv(&self) -> Vec<String> {
        let version = format!("UDEV_DATABASE_VERSION={LATEST_UDEV_DATABASE_VERSION}");
        std::iter::once(version)
            .chain(
                self.properties()
                    .into_iter()
                    .map(|(k, v)| format!("{k}={v}")),
            )
            .collect()
    }

    /// The opposite of [`Self::new_from_nulstr`].
    pub fn properties_nulstr(&self) -> Vec<u8> {
        self.properties_strv()
            .into_iter()
            .flat_map(|p| [p.into_bytes(), vec![0]])
            .flatten()
            .collect()
    }

    pub fn devlink_priority(&self) -> Result<i32> {
        self.read_db()?;
        Ok(self.0.borrow().devlink_priority)
    }

    /// `device_clone_with_db()`: a new object with what is known by now, and
    /// what the database says. Does not look into sysfs, as the device may be
    /// gone already.
    pub fn clone_with_db(&self) -> Result<Self> {
        let dest = Self::new_aux();
        dest.seal();
        // For the names to be there, whatever the order of the properties is.
        dest.set_syspath(&self.syspath(), false)?;

        let (properties, driver_subsystem) = {
            let d = self.0.borrow();
            (d.properties.clone(), d.driver_subsystem.clone())
        };
        for (key, value) in &properties {
            match key.as_str() {
                "MINOR" => {}
                "MAJOR" => dest.set_devnum(value, properties.get("MINOR").map(String::as_str))?,
                _ => dest.amend(key, value)?,
            }
            if key == "SUBSYSTEM" && value == "drivers" {
                dest.0
                    .borrow_mut()
                    .driver_subsystem
                    .clone_from(&driver_subsystem);
            }
        }
        dest.read_db_internal(true)?;
        Ok(dest)
    }

    pub fn copy_all_tags(&self, src: Option<&Self>) -> Result {
        src.map(Self::tags)
            .unwrap_or_default()
            .iter()
            .try_for_each(|tag| self.add_tag(tag, false))
    }

    /// Drops all tags, except that those of `original` are kept as the ones
    /// the device had once.
    pub fn cleanup_tags(&self, original: Option<&Self>) -> Result {
        let saved = {
            let mut d = self.0.borrow_mut();
            d.current_tags.clear();
            d.property_tags_outdated = true;
            d.tags_generation += 1;
            std::mem::take(&mut d.all_tags)
        };
        self.copy_all_tags(original)
            .inspect_err(|_| self.0.borrow_mut().all_tags = saved)
    }

    pub fn cleanup_devlinks(&self) {
        let mut d = self.0.borrow_mut();
        d.devlinks.clear();
        d.property_devlinks_outdated = true;
        d.devlinks_generation += 1;
    }

    /// The device still had the tag once.
    pub fn remove_tag(&self, tag: &str) {
        let mut d = self.0.borrow_mut();
        d.current_tags.shift_remove(tag);
        d.property_tags_outdated = true;
        d.tags_generation += 1;
    }

    /// Adds the device to the index of tags that enumerators use, or removes
    /// it. Returns the first error.
    pub fn tag_index(&self, add: bool) -> Result {
        let tag_one = |tag: &String| {
            let path = format!("/run/udev/tags/{tag}/{}", self.device_id()?);
            if add {
                touch_file(&path, true, USEC_INFINITY, u32::MAX, u32::MAX, 0o444)
            } else {
                unlink_if_exists(&path)
            }
        };
        self.tags().iter().map(tag_one).fold(Ok(()), Result::and)
    }

    fn has_info(&self) -> bool {
        let d = self.0.borrow();
        !d.devlinks.is_empty()
            || d.devlink_priority != 0
            || !d.properties_db.is_empty()
            || !d.all_tags.is_empty()
            || !d.current_tags.is_empty()
    }

    pub fn should_have_db(&self) -> bool {
        self.has_info() || {
            let d = self.0.borrow();
            libc::major(d.devnum) != 0 || d.ifindex != 0
        }
    }

    pub fn set_db_persist(&self) {
        self.0.borrow_mut().db_persist = true;
    }

    fn db_path(&self) -> Result<String> {
        Ok(path_join(&["/run/udev/data/", &self.device_id()?]))
    }

    pub fn has_db(&self) -> Result<bool> {
        Ok(std::fs::exists(self.db_path()?).unwrap_or(false))
    }

    fn db_text(&self) -> String {
        let mut f = String::new();
        if !self.has_info() {
            return f;
        }
        let mut line = |key: char, value: &str| {
            f.push(key);
            f.push(':');
            f.push_str(value);
            f.push('\n');
        };
        let (devlinks, tags) = (self.devlinks(), self.tags());
        let d = self.0.borrow();
        if libc::major(d.devnum) > 0 {
            for devlink in &devlinks {
                line('S', devlink.strip_prefix("/dev/").unwrap_or(devlink));
            }
            if d.devlink_priority != 0 {
                line('L', &d.devlink_priority.to_string());
            }
        }
        if d.usec_initialized > 0 {
            line('I', &d.usec_initialized.to_string());
        }
        for (key, value) in &d.properties_db {
            line('E', &format!("{key}={value}"));
        }
        for tag in &tags {
            line('G', tag);
        }
        for tag in &d.current_tags {
            line('Q', tag);
        }
        line('V', &LATEST_UDEV_DATABASE_VERSION.to_string());
        f
    }

    /// Writes the database file, or removes it if there is nothing to tell.
    pub fn update_db(&self) -> Result {
        if !self.should_have_db() {
            return self.delete_db();
        }
        let path = self.db_path()?;
        // An outdated file must not stay after a failure.
        self.write_db(&path).inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })?;
        log_device_debug!(
            self,
            "sd-device: Created database file '{path}' for '{}'.",
            self.devpath()
        );
        Ok(())
    }

    fn write_db(&self, path: &str) -> Result {
        mkdir_parents(path, 0o755).map_err(|e| {
            log_device_debug_errno!(
                self,
                e,
                "sd-device: Failed to create parent directories of '{path}'"
            )
        })?;
        let (mut f, path_tmp) = fopen_temporary(path).map_err(|e| {
            log_device_debug_errno!(
                self,
                e,
                "sd-device: Failed to create temporary file for database file '{path}'"
            )
        })?;

        let mut write = || {
            // With the sticky bit the entry survives the transition from the initrd to the real root.
            let mode = if self.0.borrow().db_persist {
                0o1644
            } else {
                0o644
            };
            f.set_permissions(Permissions::from_mode(mode))
                .map_err(|e| {
                    log_device_debug_errno!(
                        self,
                        e,
                        "sd-device: Failed to chmod temporary database file '{path_tmp}'"
                    )
                })?;
            f.write_all(self.db_text().as_bytes()).map_err(|e| {
                log_device_debug_errno!(
                    self,
                    e,
                    "sd-device: Failed to flush temporary database file '{path_tmp}'"
                )
            })?;
            std::fs::rename(&path_tmp, path).map_err(|e| {
                log_device_debug_errno!(
                    self,
                    e,
                    "sd-device: Failed to rename temporary database file '{path_tmp}' to '{path}'"
                )
            })
        };
        write().inspect_err(|_| {
            let _ = std::fs::remove_file(&path_tmp);
        })
    }

    pub fn delete_db(&self) -> Result {
        unlink_if_exists(&self.db_path()?)
    }

    pub fn read_db_internal(&self, force: bool) -> Result {
        {
            let d = self.0.borrow();
            if d.db_loaded || (!force && d.sealed) {
                return Ok(());
            }
        }
        self.read_db_internal_filename(&self.db_path()?)
    }

    pub(crate) fn read_db(&self) -> Result {
        self.read_db_internal(false)
    }
}
