//! `src/udev/udev-event.c`

use std::rc::Rc;

use indexmap::IndexMap;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, log_get_max_level};
use sd_basic::path_util::{filename_is_valid, path_extract_directory, path_is_safe, path_join};
use sd_basic::socket_util::ifname_valid;
use sd_basic::stat_util::MODE_INVALID;
use sd_basic::time::{Usec, now};
use sd_basic::user_util::{GID_INVALID, UID_INVALID};
use sd_basic::{Errno, Result};
use sd_device::{
    Device, DeviceAction, log_device_debug, log_device_debug_errno, log_device_error_errno,
    log_device_full_errno, log_device_info, log_device_warning, log_device_warning_errno,
};
use sd_net_shared::netif_naming_scheme::{NamingSchemeFlags, naming_scheme_has};
use sd_netlink::Netlink;
use sd_netlink::netlink_util::{rtnl_append_link_alternative_names, rtnl_set_link_name};

use crate::udev_def::{EventMode, UdevBuiltinCommand, UdevRuleEscapeType};
use crate::udev_node::{udev_node_apply_permissions, udev_node_remove, udev_node_update};
use crate::udev_rules::{UdevRules, udev_rules_apply_to_event};
use crate::udev_trace::device_trace_point;
use crate::udev_worker::UdevWorker;

/// What `RUN=` adds, by command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunCommand {
    Program,
    Builtin(UdevBuiltinCommand),
}

/// One uevent of a device while the rules are applied to it.
pub struct UdevEvent {
    pub worker: Option<Rc<UdevWorker>>,
    /// Opened when somebody needs it.
    pub rtnl: Option<Netlink>,
    pub dev: Device,
    pub dev_parent: Option<Device>,
    /// The device as the database had it before the event.
    pub dev_db_clone: Option<Device>,
    pub name: Option<String>,
    pub altnames: Vec<String>,
    pub program_result: Option<String>,
    pub mode: libc::mode_t,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
    pub seclabel_list: IndexMap<String, String>,
    pub run_list: IndexMap<String, RunCommand>,
    pub written_sysattrs: IndexMap<String, String>,
    pub written_sysctls: IndexMap<String, String>,
    pub birth_usec: Usec,
    /// Builtins that ran, by [`UdevBuiltinCommand`], and those of them that failed.
    pub builtin_run: u32,
    pub builtin_ret: u32,
    pub esc: UdevRuleEscapeType,
    pub inotify_watch: bool,
    pub inotify_watch_final: bool,
    pub group_final: bool,
    pub owner_final: bool,
    pub mode_final: bool,
    pub name_final: bool,
    pub devlink_final: bool,
    pub run_final: bool,
    pub trace: bool,
    pub log_level_was_debug: bool,
    pub default_log_level: i32,
    pub event_mode: EventMode,
}

impl UdevEvent {
    pub fn new(dev: &Device, worker: Option<Rc<UdevWorker>>, mode: EventMode) -> Self {
        let log_level = worker
            .as_ref()
            .map_or_else(log_get_max_level, |w| w.config.log_level);
        Self {
            rtnl: worker.as_ref().and_then(|w| w.rtnl.borrow().clone()),
            worker,
            dev: dev.clone(),
            dev_parent: None,
            dev_db_clone: None,
            name: None,
            altnames: Vec::new(),
            program_result: None,
            mode: MODE_INVALID,
            uid: UID_INVALID,
            gid: GID_INVALID,
            seclabel_list: IndexMap::new(),
            run_list: IndexMap::new(),
            written_sysattrs: IndexMap::new(),
            written_sysctls: IndexMap::new(),
            birth_usec: now(libc::CLOCK_MONOTONIC),
            builtin_run: 0,
            builtin_ret: 0,
            esc: UdevRuleEscapeType::Unset,
            inotify_watch: false,
            inotify_watch_final: false,
            group_final: false,
            owner_final: false,
            mode_final: false,
            name_final: false,
            devlink_final: false,
            run_final: false,
            trace: false,
            log_level_was_debug: log_level == LOG_DEBUG,
            default_log_level: log_level,
            event_mode: mode,
        }
    }

    /// `device_get_property_value_with_fallback()` for the device: the global properties count as well.
    pub fn property_value_with_fallback(&self, key: &str) -> Result<String> {
        match self.dev.property_value(key) {
            Err(Errno::ENOENT) => self
                .worker
                .as_ref()
                .and_then(|w| w.properties.get(key))
                .cloned()
                .ok_or(Errno::ENOENT),
            r => r,
        }
    }

    /// `EVENT_MODE_DESTRUCTIVE()`: whether the system may be changed.
    pub fn is_destructive(&self) -> bool {
        matches!(
            self.event_mode,
            EventMode::UdevWorker | EventMode::TestRuleRunner
        )
    }
}

fn device_rename(device: &Device, name: &str) -> Result {
    if !filename_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    let new_syspath = path_join(&[&path_extract_directory(&device.syspath())?, name]);
    if !path_is_safe(&new_syspath) {
        return Err(Errno::EINVAL);
    }
    // The renamed device may not exist yet.
    device.set_syspath(&new_syspath, false)?;

    let Ok(ifname) = device.ifname() else {
        return Ok(());
    };
    // Like DEVPATH_OLD, INTERFACE_OLD is not saved to the database, but only stays around for this event.
    device.add_property_internal("INTERFACE_OLD", Some(&ifname))?;
    device.add_property_internal("INTERFACE", Some(name))
}

/// Returns whether the interface was renamed.
fn rename_netif(event: &mut UdevEvent) -> Result<bool> {
    if !event.is_destructive() {
        return Ok(false);
    }
    let Some(name) = event.name.clone() else {
        return Ok(false);
    };
    let dev = event.dev.clone();

    let ifindex = match dev.ifindex() {
        Err(Errno::ENOENT) => return Ok(false),
        r => r.map_err(|e| log_device_warning_errno!(&dev, e, "Failed to get ifindex"))?,
    };

    if naming_scheme_has(NamingSchemeFlags::REPLACE_STRICTLY) && !ifname_valid(&name) {
        log_device_warning!(&dev, "Invalid network interface name, ignoring: {name}");
        return Ok(false);
    }

    let old_sysname = dev
        .ifname()
        .map_err(|e| log_device_warning_errno!(&dev, e, "Failed to get ifname"))?;
    if name == old_sysname {
        return Ok(false);
    }
    let old_syspath = dev.syspath();
    let clone = event.dev_db_clone.clone().ok_or(Errno::EINVAL)?;

    // Messages are about the clone, as `dev` has the new name already, where 'networkctl status INTERFACE' would
    // not find them.
    let mut rename = || -> Result<bool> {
        device_rename(&dev, &name).map_err(|e| {
            log_device_warning_errno!(
                &clone,
                e,
                "Failed to update properties with new name '{name}'"
            )
        })?;

        // Dropped again when the move uevent is processed.
        dev.add_property("ID_RENAMING", Some("1")).map_err(|e| {
            log_device_warning_errno!(&clone, e, "Failed to add 'ID_RENAMING' property")
        })?;

        // In the database before the kernel is told, since clients like networkd may get the RTM_NEWLINK message first.
        clone.add_property("ID_RENAMING", Some("1")).map_err(|e| {
            log_device_warning_errno!(&clone, e, "Failed to add 'ID_RENAMING' property")
        })?;
        clone
            .add_property("ID_PROCESSING", Some("1"))
            .map_err(|e| {
                log_device_warning_errno!(&clone, e, "Failed to add 'ID_PROCESSING' property")
            })?;
        clone.update_db().map_err(|e| {
            log_device_debug_errno!(&clone, e, "Failed to update database under /run/udev/data/")
        })?;

        match rtnl_set_link_name(&mut event.rtnl, ifindex, Some(&name), &event.altnames) {
            Ok(()) => {}
            Err(Errno::EBUSY) => {
                log_device_info!(
                    &clone,
                    "Network interface '{old_sysname}' is already up, cannot rename to '{name}'."
                );
                return Ok(false);
            }
            Err(e) => {
                return Err(log_device_error_errno!(
                    &clone,
                    e,
                    "Failed to rename network interface {ifindex} from '{old_sysname}' to '{name}'"
                ));
            }
        }
        log_device_debug!(
            &dev,
            "Network interface {ifindex} is renamed from '{old_sysname}' to '{name}'"
        );
        Ok(true)
    };

    let r = rename();
    if r == Ok(true) {
        return r;
    }

    let _ = clone.add_property("ID_RENAMING", None);
    let _ = clone.add_property("ID_PROCESSING", None);
    let _ = clone.update_db();

    let _ = dev.set_syspath(&old_syspath, false);
    if let Ok(old) = dev.property_value("INTERFACE_OLD") {
        let _ = dev.add_property_internal("INTERFACE", Some(&old));
        let _ = dev.add_property_internal("INTERFACE_OLD", None);
    }
    let _ = dev.add_property("ID_RENAMING", None);

    // After an error the caller does not get to the point where it writes the database, and what the rules set would
    // be lost.
    if r.is_err() {
        let _ = dev.update_db();
    }
    r
}

fn assign_altnames(event: &mut UdevEvent) -> Result {
    if !event.is_destructive() || event.altnames.is_empty() {
        return Ok(());
    }
    let dev = event.dev.clone();
    let ifindex = match dev.ifindex() {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_device_warning_errno!(&dev, e, "Failed to get ifindex"))?,
    };
    let ifname = dev
        .ifname()
        .map_err(|e| log_device_warning_errno!(&dev, e, "Failed to get ifname"))?;
    event.altnames.retain(|n| *n != ifname);

    if let Err(e) = rtnl_append_link_alternative_names(&mut event.rtnl, ifindex, &event.altnames) {
        log_device_full_errno!(
            &dev,
            if e == Errno::EOPNOTSUPP {
                LOG_DEBUG
            } else {
                LOG_WARNING
            },
            e,
            "Could not set AlternativeName= or apply AlternativeNamesPolicy=, ignoring"
        );
    }
    Ok(())
}

fn update_devnode(event: &mut UdevEvent) -> Result {
    if !event.is_destructive() {
        return Ok(());
    }
    let dev = event.dev.clone();
    match dev.devnum() {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_device_error_errno!(&dev, e, "Failed to get devnum"))?,
    };

    let fallback = |r: Result<u32>, unset: u32, what: &str| match r {
        Err(Errno::ENOENT) => Ok(unset),
        r => r.map_err(|e| log_device_error_errno!(&dev, e, "Failed to get devnode {what}")),
    };
    if event.uid == UID_INVALID {
        event.uid = fallback(dev.devnode_uid(), UID_INVALID, "UID")?;
    }
    if event.gid == GID_INVALID {
        event.gid = fallback(dev.devnode_gid(), GID_INVALID, "GID")?;
    }
    if event.mode == MODE_INVALID {
        event.mode = fallback(dev.devnode_mode(), MODE_INVALID, "mode")?;
    }

    let apply_mac = dev.is_for_action(DeviceAction::Add);
    udev_node_apply_permissions(
        &dev,
        apply_mac,
        event.mode,
        event.uid,
        event.gid,
        &event.seclabel_list,
    )
    .map_err(|e| log_device_error_errno!(&dev, e, "Failed to apply devnode permissions"))?;

    udev_node_update(&dev, event.dev_db_clone.as_ref())
}

fn event_execute_rules_on_remove(event: &mut UdevEvent, rules: &UdevRules) -> Result {
    let dev = event.dev.clone();
    if let Err(e) = dev.read_db_internal(true) {
        log_device_debug_errno!(&dev, e, "Failed to read database under /run/udev/data/");
    }

    if event.is_destructive() {
        if let Err(e) = dev.tag_index(false) {
            log_device_debug_errno!(
                &dev,
                e,
                "Failed to remove corresponding tag files under /run/udev/tag/, ignoring"
            );
        }
        if let Err(e) = dev.delete_db() {
            log_device_debug_errno!(
                &dev,
                e,
                "Failed to delete database under /run/udev/data/, ignoring"
            );
        }
    }

    let r = udev_rules_apply_to_event(rules, event);

    if event.is_destructive() && dev.devnum().is_ok() {
        let _ = udev_node_remove(&dev);
    }
    r
}

fn update_clone(event: &UdevEvent) -> Result {
    if !event.is_destructive() {
        return Ok(());
    }
    let dev = event.dev_db_clone.as_ref().ok_or(Errno::EINVAL)?;

    // So that IMPORT{db}="ID_RENAMING" does not work. If an interface is renamed in the initrd, udevd may lose the
    // move uevent while switching root. The property is not persistent usually, but a user may have made it so.
    dev.add_property("ID_RENAMING", None)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to remove 'ID_RENAMING' property"))?;

    // Tells others that the device is being processed.
    if dev.has_db() == Ok(true) {
        dev.add_property("ID_PROCESSING", Some("1")).map_err(|e| {
            log_device_warning_errno!(dev, e, "Failed to add 'ID_PROCESSING' property")
        })?;
        dev.update_db().map_err(|e| {
            log_device_warning_errno!(dev, e, "Failed to update database under /run/udev/data/")
        })?;
    }
    Ok(())
}

pub fn udev_event_execute_rules(event: &mut UdevEvent, rules: &UdevRules) -> Result {
    let dev = event.dev.clone();
    let action = dev
        .action()
        .map_err(|e| log_device_error_errno!(&dev, e, "Failed to get ACTION"))?;
    if action == DeviceAction::Remove {
        return event_execute_rules_on_remove(event, rules);
    }

    event.dev_db_clone = Some(
        dev.clone_with_db()
            .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to clone sd_device object"))?,
    );

    if let Err(e) = dev.copy_all_tags(event.dev_db_clone.as_ref()) {
        log_device_warning_errno!(
            &dev,
            e,
            "Failed to copy all tags from old database entry, ignoring"
        );
    }

    update_clone(event)?;

    device_trace_point!(rules_start, &dev);

    udev_rules_apply_to_event(rules, event)
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to apply udev rules"))?;

    device_trace_point!(rules_finished, &dev);

    if action == DeviceAction::Add && !rename_netif(event)? {
        let _ = assign_altnames(event);
    }

    update_devnode(event)?;

    // The old time, or a new one.
    dev.ensure_usec_initialized(event.dev_db_clone.as_ref())
        .map_err(|e| log_device_debug_errno!(&dev, e, "Failed to set initialization timestamp"))?;

    if event.is_destructive() {
        dev.tag_index(true).map_err(|e| {
            log_device_debug_errno!(&dev, e, "Failed to update tags under /run/udev/tag/")
        })?;
    }

    // The commands of RUN= are invoked after the database was written, and the device counts as being processed until
    // they are done. See issue #30056.
    if dev.should_have_db() && !event.run_list.is_empty() {
        dev.add_property("ID_PROCESSING", Some("1")).map_err(|e| {
            log_device_warning_errno!(&dev, e, "Failed to add 'ID_PROCESSING' property")
        })?;
    }

    if event.is_destructive() {
        dev.update_db().map_err(|e| {
            log_device_debug_errno!(&dev, e, "Failed to update database under /run/udev/data/")
        })?;
    }

    dev.set_is_initialized();
    Ok(())
}
