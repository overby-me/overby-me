//! `src/core/device.c`: units for the devices that udev tags with `systemd`,
//! and for those that are mounted or used as swap space.

use std::fmt::Write;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use bitflags::bitflags;
use indexmap::IndexSet;
use sd_basic::errno::strerror;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fdset::FdSet;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, LogContext, log_context_enabled};
use sd_basic::path_util::{
    path_equal, path_equal_opt, path_is_absolute, path_is_safe, path_join, path_simplify,
    path_startswith, path_startswith_set,
};
use sd_basic::sd_messages::SD_MESSAGE_DEVICE_PATH_NOT_SUITABLE;
use sd_basic::serialize::serialize_item;
use sd_basic::string_util::strna;
use sd_basic::strv::strv_split_full;
use sd_basic::unit_def::{DeviceState, JobMode, UnitActiveState, UnitDependency, UnitType};
use sd_basic::unit_name::{
    UnitNameFlags, UnitNameMangle, unit_name_from_path, unit_name_is_valid, unit_name_mangle,
    unit_name_path_escape, unit_name_replace_instance, unit_name_to_path,
};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_struct};
use sd_device::{
    DeviceAction, DeviceEnumerator, log_device_debug, log_device_debug_errno,
    log_device_error_errno, log_device_uevent, log_device_warning, log_device_warning_errno,
    udev_available,
};
use sd_event::SourceId;

use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::job::{JobResult, JobType};
use crate::manager::{
    Manager, manager_add_job_by_name, manager_dispatch_load_queue, manager_propagate_reload,
};
use crate::swap::{swap_process_device_new, swap_process_device_remove};
use crate::unit::{
    UnitDependencyMask, UnitIdx, UnitKind, UnitStatusMessageFormats, UnitVTable,
    unit_acquire_invocation_id, unit_active_state, unit_add_dependency,
    unit_add_dependency_by_name, unit_add_to_dbus_queue, unit_add_to_load_queue,
    unit_load_fragment_and_dropin, unit_new_for_name, unit_notify, unit_remove_dependencies,
    unit_set_description,
};

/// A device as udev knows it, upstream's `sd_device`.
pub use sd_device::Device as UdevDevice;

bitflags! {
    /// Who has seen the device.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DeviceFound: u32 {
        const UDEV = 1 << 0;
        /// In /proc/self/mountinfo.
        const MOUNT = 1 << 1;
        /// In /proc/swaps.
        const SWAP = 1 << 2;
    }
}

const FOUND_NAMES: [(DeviceFound, &str); 3] = [
    (DeviceFound::UDEV, "found-udev"),
    (DeviceFound::MOUNT, "found-mount"),
    (DeviceFound::SWAP, "found-swap"),
];

pub struct Device {
    /// Units of the same device find each other under this path in
    /// [`Manager::devices_by_sysfs`].
    pub sysfs: Option<String>,
    pub deserialized_sysfs: Option<String>,

    /// The path the unit is named after.
    pub path: Option<String>,

    pub state: DeviceState,
    /// `None` if there is nothing to restore.
    pub deserialized_state: Option<DeviceState>,
    pub found: DeviceFound,
    pub deserialized_found: DeviceFound,
    pub enumerated_found: DeviceFound,

    /// Whether udev has finished with the device, i.e. it has a database entry.
    pub processed: bool,
    pub bind_mounts: bool,

    /// The last value of the udev properties SYSTEMD_WANTS= and
    /// SYSTEMD_USER_WANTS=.
    pub wants_property: Vec<String>,
}

/// Receives the events udevd sends out.
pub struct DeviceMonitor {
    monitor: sd_device::DeviceMonitor,
    source: Option<SourceId>,
}

type Units = IndexSet<UnitIdx>;

impl Default for Device {
    fn default() -> Self {
        Self {
            sysfs: None,
            deserialized_sysfs: None,
            path: None,
            state: DeviceState::Dead,
            deserialized_state: None,
            found: DeviceFound::empty(),
            deserialized_found: DeviceFound::empty(),
            enumerated_found: DeviceFound::empty(),
            processed: false,
            bind_mounts: false,
            wants_property: Vec::new(),
        }
    }
}

fn state_translation(state: DeviceState) -> UnitActiveState {
    match state {
        DeviceState::Dead => UnitActiveState::Inactive,
        DeviceState::Tentative => UnitActiveState::Activating,
        DeviceState::Plugged => UnitActiveState::Active,
    }
}

fn device_by_path(m: &Manager, path: &str) -> Result<UnitIdx> {
    m.unit(&unit_name_from_path(path, ".device")?)
        .ok_or(Errno::ENOENT)
}

fn device_unset_sysfs(m: &mut Manager, u: UnitIdx) {
    let Some(sysfs) = m[u].device_mut().sysfs.take() else {
        return;
    };
    let key = path_simplify(&sysfs);
    if let Some(units) = m.devices_by_sysfs.get_mut(&key) {
        units.retain(|other| *other != u);
        if units.is_empty() {
            m.devices_by_sysfs.remove(&key);
        }
    }
}

fn device_set_sysfs(m: &mut Manager, u: UnitIdx, sysfs: &str) {
    if path_equal_opt(m[u].device().sysfs.as_deref(), Some(sysfs)) {
        return;
    }
    device_unset_sysfs(m, u);
    m.devices_by_sysfs
        .entry(path_simplify(sysfs))
        .or_default()
        .insert(0, u);
    m[u].device_mut().sysfs = Some(sysfs.to_owned());
    unit_add_to_dbus_queue(m, u);
}

/// All units for a path in sysfs, the last one that was added first.
fn devices_with_sysfs(m: &Manager, sysfs: &str) -> Vec<UnitIdx> {
    m.devices_by_sysfs
        .get(&path_simplify(sysfs))
        .cloned()
        .unwrap_or_default()
}

fn device_init(m: &mut Manager, u: UnitIdx) {
    // Other than the start of everything else, waiting for a device has no
    // timeout of its own.
    m[u].job_running_timeout = m.defaults.device_timeout_usec;
    m[u].ignore_on_isolate = true;
}

fn device_load(m: &mut Manager, u: UnitIdx) -> Result {
    unit_load_fragment_and_dropin(m, u, false)?;
    if m[u].description.is_none() {
        // Until udev has a better one.
        match unit_name_to_path(&m[u].id) {
            Ok(path) => m[u].description = Some(path),
            Err(e) => {
                log_unit_debug_errno!(m, u, e, "Failed to unescape name");
            }
        }
    }
    Ok(())
}

fn device_set_state(m: &mut Manager, u: UnitIdx, state: DeviceState) {
    let old_state = m[u].device().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].device_mut().state = state;
    if state == DeviceState::Dead {
        device_unset_sysfs(m, u);
    }
    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        true,
    );
}

fn device_found_changed(m: &mut Manager, u: UnitIdx, previous: DeviceFound, now: DeviceFound) {
    if previous.is_empty() && !now.is_empty() {
        let _ = unit_acquire_invocation_id(m, u);
    }
    let state = if now.contains(DeviceFound::UDEV) {
        DeviceState::Plugged
    } else if !now.is_empty() && !previous.contains(DeviceFound::UDEV) {
        // The kernel knows it, and udev might soon.
        DeviceState::Tentative
    } else {
        // Including one that udev has seen the end of, while the kernel still refers to it.
        DeviceState::Dead
    };
    device_set_state(m, u, state);
}

/// Copies the bits of `mask` from `found`.
fn device_update_found_one(m: &mut Manager, u: UnitIdx, found: DeviceFound, mask: DeviceFound) {
    let is_running = m.is_running();
    let d = m[u].device_mut();
    let merge = |old: DeviceFound| (old & !mask) | (found & mask);
    if !is_running {
        // device_catchup() takes it from there.
        d.enumerated_found = merge(d.enumerated_found);
        return;
    }
    let previous = d.found;
    let now = merge(previous);
    if now != previous {
        d.found = now;
        device_found_changed(m, u, previous, now);
    }
}

fn device_update_found_by_sysfs(
    m: &mut Manager,
    sysfs: &str,
    found: DeviceFound,
    mask: DeviceFound,
) {
    if mask.is_empty() {
        return;
    }
    for u in devices_with_sysfs(m, sysfs) {
        device_update_found_one(m, u, found, mask);
    }
}

fn device_update_found_by_name(m: &mut Manager, path: &str, found: DeviceFound, mask: DeviceFound) {
    if !mask.is_empty()
        && let Ok(u) = device_by_path(m, path)
    {
        device_update_found_one(m, u, found, mask);
    }
}

/// Restores the state from before a reload, a reexecution or a switch of the
/// root directory. By then device_enumerate() has set `enumerated_found`,
/// which device_catchup() applies once the manager is running.
///
/// The database of udev does not survive the switch of the root directory,
/// except for devices with the option `db_persist`, and the rules may differ.
/// So nothing is enumerated then, while udevd is going to process all devices
/// again soon. Hence what udev said is ignored, but the unit does not go down
/// in between.
fn device_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let d = m[u].device();
    debug_assert_eq!(d.state, DeviceState::Dead, "coldplugged twice");
    let Some(mut state) = d.deserialized_state else {
        return Ok(());
    };
    let mut found = d.deserialized_found;

    if m.switching_root && !d.enumerated_found.contains(DeviceFound::UDEV) {
        found &= !DeviceFound::UDEV;
        if state == DeviceState::Plugged {
            state = DeviceState::Tentative;
        }
        // If the device is gone nobody would notice, as udev will not mention it again.
        if d.deserialized_sysfs
            .as_deref()
            .is_some_and(|p| UdevDevice::new_from_syspath(p).is_err())
        {
            state = DeviceState::Dead;
        }
    }

    if d.found == found && d.state == state {
        return Ok(());
    }
    m[u].device_mut().found = found;
    device_set_state(m, u, state);
    Ok(())
}

fn device_catchup(m: &mut Manager, u: UnitIdx) {
    let d = m[u].device_mut();
    // A device that was not up before and that udevd is still busy with is set
    // up when that is done. One that was up stays up: it may be processed
    // again because of systemd-udev-trigger.service.
    if !d.found.contains(DeviceFound::UDEV) && !d.processed {
        d.enumerated_found &= !DeviceFound::UDEV;
    }
    let found = d.enumerated_found;
    device_update_found_one(m, u, found, DeviceFound::all());
}

fn device_found_to_string_many(flags: DeviceFound) -> String {
    let names: Vec<&str> = FOUND_NAMES
        .iter()
        .filter(|(f, _)| flags.contains(*f))
        .map(|(_, name)| *name)
        .collect();
    names.join(",")
}

fn device_found_from_string_many(name: &str) -> Result<DeviceFound> {
    let mut p = Some(name);
    let mut flags = DeviceFound::empty();
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())? {
        flags |= FOUND_NAMES
            .iter()
            .find(|(_, name)| *name == word)
            .ok_or(Errno::EINVAL)?
            .0;
    }
    Ok(flags)
}

fn device_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, _fds: &mut FdSet) -> Result {
    let d = m[u].device();
    let _ = serialize_item(f, "sysfs", d.sysfs.as_deref());
    let _ = serialize_item(f, "path", d.path.as_deref());
    let _ = serialize_item(f, "state", d.state.as_str());
    let found = device_found_to_string_many(d.found);
    let _ = serialize_item(f, "found", Some(found.as_str()).filter(|s| !s.is_empty()));
    Ok(())
}

fn device_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    _fds: &mut FdSet,
) -> Result {
    let d = m[u].device_mut();
    match key {
        "sysfs" => {
            d.deserialized_sysfs.get_or_insert_with(|| value.to_owned());
        }
        "path" => {
            d.path.get_or_insert_with(|| value.to_owned());
        }
        "state" => match DeviceState::from_string(value) {
            Some(state) => d.deserialized_state = Some(state),
            None => log_unit_debug!(m, u, "Failed to parse state value, ignoring: {value}"),
        },
        "found" => match device_found_from_string_many(value) {
            Ok(found) => d.deserialized_found = found,
            Err(e) => {
                log_unit_debug_errno!(m, u, e, "Failed to parse found value '{value}', ignoring");
            }
        },
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn device_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let d = m[u].device();
    let found = device_found_to_string_many(d.found);
    let _ = write!(
        f,
        "{prefix}Device State: {}\n\
         {prefix}Device Path: {}\n\
         {prefix}Sysfs Path: {}\n\
         {prefix}Found: {}\n",
        d.state,
        strna(d.path.as_deref()),
        strna(d.sysfs.as_deref()),
        strna(Some(found.as_str()).filter(|s| !s.is_empty())),
    );
    for i in &d.wants_property {
        let _ = writeln!(f, "{prefix}udev SYSTEMD_WANTS: {i}");
    }
}

fn device_update_description(m: &mut Manager, u: UnitIdx, dev: Option<&UdevDevice>, path: &str) {
    let description = dev.and_then(|dev| {
        let model = dev.model_string().ok()?;
        let label = ["ID_FS_LABEL", "ID_PART_ENTRY_NAME", "ID_PART_ENTRY_NUMBER"]
            .into_iter()
            .find_map(|property| dev.property_value(property).ok());
        Some(match label {
            Some(label) => format!("{model} {label}"),
            None => model,
        })
    });
    unit_set_description(m, u, description.as_deref().unwrap_or(path));
}

fn device_add_udev_wants(m: &mut Manager, u: UnitIdx, dev: &UdevDevice) -> Result {
    let property = if m.is_user() {
        "SYSTEMD_USER_WANTS"
    } else {
        "SYSTEMD_WANTS"
    };
    let Ok(wants) = dev.property_value(property) else {
        return Ok(());
    };

    let mut added = Vec::new();
    let mut p = Some(wants.as_str());
    loop {
        let word = extract_first_word(
            &mut p,
            None,
            ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
        )
        .map_err(|e| {
            let rest = p.unwrap_or_default();
            log_unit_error_errno!(
                m,
                u,
                e,
                "Failed to parse property {property} with value {rest}"
            )
        })?;
        let Some(word) = word else { break };

        let sysfs = m[u]
            .device()
            .sysfs
            .clone()
            .filter(|_| unit_name_is_valid(&word, UnitNameFlags::TEMPLATE));
        let k = match sysfs {
            // The device is the instance of a template.
            Some(sysfs) => {
                let escaped = unit_name_path_escape(&sysfs)
                    .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to escape {sysfs}"))?;
                unit_name_replace_instance(&word, &escaped).map_err(|e| {
                    log_unit_error_errno!(
                        m,
                        u,
                        e,
                        "Failed to build {escaped} instance of template {word}"
                    )
                })?
            }
            None => unit_name_mangle(&word, UnitNameMangle::WARN).map_err(|e| {
                log_unit_error_errno!(m, u, e, "Failed to mangle unit name \"{word}\"")
            })?,
        };
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::Wants,
            &k,
            true,
            UnitDependencyMask::UDEV,
        )
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to add Wants= dependency"))?;
        added.push(k);
    }

    if m[u].device().state != DeviceState::Dead {
        // The property changed while the device is up, for which the usual
        // dependency logic does nothing. That happens when the rules of the
        // host are run for the first time, after the ones of the initrd.
        for i in &added {
            let was_listed = m[u].device().wants_property.contains(i);
            if was_listed
                && let Some(v) = m.unit(i)
                && unit_active_state(m, v).is_active_or_reloading()
            {
                continue;
            }
            if let Err(e) = manager_add_job_by_name(m, JobType::Start, i, JobMode::Fail) {
                let level = if e.has_name(sd_bus::names::BUS_ERROR_NO_SUCH_UNIT) {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_unit_full_errno_field!(
                    m,
                    u,
                    level,
                    e,
                    "Failed to enqueue {property} job, ignoring: {}",
                    e.bus_error_message()
                );
            }
        }
    }

    m[u].device_mut().wants_property = added;
    Ok(())
}

/// Whether mounts of the device are to be bound to it.
fn device_is_bound_by_mounts(m: &mut Manager, u: UnitIdx, dev: &UdevDevice) -> bool {
    let bind_mounts = match dev.property_bool("SYSTEMD_MOUNT_DEVICE_BOUND") {
        Ok(b) => b,
        Err(Errno::ENOENT) => false,
        Err(e) => {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to parse SYSTEMD_MOUNT_DEVICE_BOUND= udev property, ignoring"
            );
            false
        }
    };
    m[u].device_mut().bind_mounts = bind_mounts;
    bind_mounts
}

/// Turns the Requires= of mounts that were loaded before we knew that they
/// are to be bound to the device into BindsTo=.
fn device_upgrade_mount_deps(m: &mut Manager, u: UnitIdx) {
    let others: Vec<UnitIdx> = m[u]
        .dependencies
        .get(&UnitDependency::RequiredBy)
        .into_iter()
        .flat_map(|d| d.keys().copied())
        .collect();
    for other in others {
        if m[other].unit_type() != UnitType::Mount {
            continue;
        }
        if let Err(e) = unit_add_dependency(
            m,
            other,
            UnitDependency::BindsTo,
            u,
            true,
            UnitDependencyMask::UDEV,
        ) {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to add BindsTo= dependency between device and mount unit, ignoring"
            );
        }
    }
}

/// Creates or updates the unit for one of the names of a device. `main` is
/// true for the path in sysfs.
fn device_setup_unit(
    m: &mut Manager,
    dev: Option<&UdevDevice>,
    path: &str,
    main: bool,
) -> Result<UnitIdx> {
    let e = unit_name_from_path(path, ".device").inspect_err(|e| {
        log_struct!(
            LOG_WARNING,
            ["MESSAGE_ID" => SD_MESSAGE_DEVICE_PATH_NOT_SUITABLE, "DEVICE" => path],
            "Failed to generate valid unit name from device path '{path}', ignoring device: {}",
            strerror(*e)
        );
    })?;

    let u = match m.unit(&e) {
        Some(u) => {
            // It may be left from before the device was unplugged, because a
            // mount refers to it. All that comes from udev is set again below.
            unit_remove_dependencies(m, u, UnitDependencyMask::UDEV);
            u
        }
        None => {
            let u = unit_new_for_name(m, &e).map_err(|error| {
                log_device_error_errno!(dev, error, "Failed to allocate device unit {e}")
            })?;
            unit_add_to_load_queue(m, u);
            u
        }
    };
    m[u].device_mut()
        .path
        .get_or_insert_with(|| path.to_owned());

    if let Some(dev) = dev {
        // Always, since a symlink can move on to another device.
        device_set_sysfs(m, u, &dev.syspath());
        if main {
            let _ = device_add_udev_wants(m, u, dev);
        }
    }
    device_update_description(m, u, dev, path);

    if let Some(dev) = dev
        && device_is_bound_by_mounts(m, u, dev)
    {
        device_upgrade_mount_deps(m, u);
    }
    Ok(u)
}

fn device_is_ready(dev: &UdevDevice) -> bool {
    if dev.is_for_action(DeviceAction::Remove) {
        return false;
    }
    match dev.is_renaming() {
        Err(e) => {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to check if device is renaming, assuming device is not renaming"
            );
        }
        Ok(true) => {
            log_device_debug!(dev, "Device busy: device is renaming");
            return false;
        }
        Ok(false) => {}
    }
    if !dev.has_current_tag("systemd") {
        log_device_debug!(dev, "Device busy: device is not tagged with \"systemd\"");
        return false;
    }
    match dev.property_bool("SYSTEMD_READY") {
        Ok(true) | Err(Errno::ENOENT) => true,
        Ok(false) => {
            log_device_debug!(
                dev,
                "Device busy: SYSTEMD_READY property from device is false"
            );
            false
        }
        Err(e) => {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to get device SYSTEMD_READY property, assuming device does not have \"SYSTEMD_READY\" property"
            );
            true
        }
    }
}

/// Where the symlink leads to may have changed, so that is looked up.
fn device_setup_devlink_unit_one(
    m: &mut Manager,
    devlink: &str,
    ready: &mut Units,
    not_ready: &mut Units,
) {
    if let Ok(dev) = UdevDevice::new_from_devname(devlink)
        && device_is_ready(&dev)
    {
        // There will be an event once udevd is done with it. When enumerating
        // the unit is set up nevertheless, see device_catchup().
        if !m.is_running() || dev.is_processed() == Ok(true) {
            ready.extend(device_setup_unit(m, Some(&dev), devlink, false));
        }
        return;
    }
    not_ready.extend(device_by_path(m, devlink));
}

/// Units for symlinks and aliases, both those that the device has and those
/// that it had.
fn device_setup_extra_units(
    m: &mut Manager,
    dev: &UdevDevice,
    ready: &mut Units,
    not_ready: &mut Units,
) {
    let syspath = dev.syspath();
    let devname = dev.devname().ok();

    for devlink in dev.devlinks() {
        // These say nothing that anybody could rely on.
        if path_startswith_set(&devlink, &["/dev/block/", "/dev/char/"]).is_none() {
            device_setup_devlink_unit_one(m, &devlink, ready, not_ready);
        }
    }

    let mut aliases = Vec::new();
    if device_is_ready(dev) {
        match dev.property_value("SYSTEMD_ALIAS") {
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_device_warning_errno!(dev, e, "Failed to get SYSTEMD_ALIAS property, ignoring");
            }
            Ok(s) => match strv_split_full(&s, None, ExtractFlags::UNQUOTE) {
                Ok(l) => aliases = l,
                Err(e) => {
                    log_device_warning_errno!(
                        dev,
                        e,
                        "Failed to parse SYSTEMD_ALIAS property, ignoring"
                    );
                }
            },
        }
    }
    for alias in &aliases {
        if !path_is_absolute(alias) {
            log_device_warning!(
                dev,
                "The alias \"{alias}\" specified in SYSTEMD_ALIAS is not an absolute path, ignoring."
            );
        } else if !path_is_safe(alias) {
            log_device_warning!(
                dev,
                "The alias \"{alias}\" specified in SYSTEMD_ALIAS is not safe, ignoring."
            );
        } else {
            // Even below /dev/block/, LVM depends on that.
            ready.extend(device_setup_unit(m, Some(dev), alias, false));
        }
    }

    for u in devices_with_sysfs(m, &syspath) {
        let Some(path) = m[u].device().path.clone() else {
            continue;
        };
        if path_equal(&path, &syspath)
            || devname.as_deref().is_some_and(|d| path_equal(&path, d))
            || dev.has_devlink(&path)
            || aliases.contains(&path)
        {
            continue;
        }
        if path_startswith(&path, "/dev/").is_some() {
            // May belong to another device now.
            device_setup_devlink_unit_one(m, &path, ready, not_ready);
        } else {
            not_ready.insert(u);
        }
    }
}

/// Creates and updates all units of the device. Returns those that are up,
/// and those that are not.
fn device_setup_units(m: &mut Manager, dev: &UdevDevice) -> Result<(Units, Units)> {
    let (mut ready, mut not_ready) = (Units::new(), Units::new());
    let syspath = dev.syspath();

    // If the device is removed, its own units go together with everything else
    // of the same sysfs path. The symlinks may lead to another device now.
    if !dev.is_for_action(DeviceAction::Remove) {
        let devname = dev.devname().ok();
        if device_is_ready(dev) {
            // All others follow this one, so there is no point in them without it.
            ready.insert(device_setup_unit(m, Some(dev), &syspath, true)?);
            ready.extend(
                devname.and_then(|devname| device_setup_unit(m, Some(dev), &devname, false).ok()),
            );
        } else {
            not_ready.extend(device_by_path(m, &syspath));
            not_ready.extend(devname.and_then(|devname| device_by_path(m, &devname).ok()));
        }
    }

    device_setup_extra_units(m, dev, &mut ready, &mut not_ready);

    for u in &not_ready {
        if ready.shift_remove(u) {
            log_unit_error!(
                m,
                *u,
                "Cannot activate and deactivate the unit simultaneously. Deactivating."
            );
        }
    }
    Ok((ready, not_ready))
}

/// The unit named after the path in sysfs is the one that others follow.
fn device_following(m: &Manager, u: UnitIdx) -> Option<UnitIdx> {
    let is_main = |u: UnitIdx| m[u].id.starts_with("sys-");
    if is_main(u) {
        return None;
    }
    let units = m
        .devices_by_sysfs
        .get(&path_simplify(m[u].device().sysfs.as_deref()?))?;
    let at = units.iter().position(|other| *other == u)?;
    let (before, after) = (&units[..at], &units[at + 1..]);
    after
        .iter()
        .chain(before.iter().rev())
        .copied()
        .find(|other| is_main(*other))
        .or(before.first().copied())
}

fn device_following_set(m: &Manager, u: UnitIdx) -> Vec<UnitIdx> {
    let Some(sysfs) = &m[u].device().sysfs else {
        return Vec::new();
    };
    devices_with_sysfs(m, sysfs)
        .into_iter()
        .filter(|other| *other != u)
        .collect()
}

fn device_shutdown(m: &mut Manager) {
    if let Some(mut monitor) = m.device_monitor.take() {
        m.event.drop_source(&mut monitor.source);
    }
    m.devices_by_sysfs.clear();
}

fn device_setup_monitor(m: &mut Manager) -> Result {
    let mut monitor = sd_device::DeviceMonitor::new()
        .map_err(|e| log_error_errno!(e, "Failed to allocate device monitor"))?;
    monitor.filter_add_match_tag("systemd");
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;

    let fd = monitor.fd().as_raw_fd();
    let source = m
        .event
        .add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, _, _| device_monitor_event_handler(m)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    m.event.set_description(source, "sd-device-monitor");
    m.device_monitor = Some(DeviceMonitor {
        monitor,
        source: Some(source),
    });
    Ok(())
}

fn device_enumerate(m: &mut Manager) {
    if m.device_monitor.is_none() && device_setup_monitor(m).is_err() {
        device_shutdown(m);
        return;
    }

    let mut e = DeviceEnumerator::new();
    e.add_match_tag("systemd");
    for dev in e.devices() {
        let syspath = dev.syspath();
        let processed = dev.is_processed().unwrap_or_else(|e| {
            log_device_debug_errno!(
                &dev,
                e,
                "Failed to check if device is processed by udevd, assuming not"
            );
            false
        });
        let Ok((ready, not_ready)) = device_setup_units(m, &dev) else {
            continue;
        };
        for u in ready {
            device_update_found_one(m, u, DeviceFound::UDEV, DeviceFound::UDEV);
            // A symlink may lead to another device than the one it was found with.
            let d = m[u].device_mut();
            if d.sysfs
                .as_deref()
                .is_some_and(|sysfs| path_equal(sysfs, &syspath))
            {
                d.processed = processed;
            }
        }
        for u in not_ready {
            device_update_found_one(m, u, DeviceFound::empty(), DeviceFound::UDEV);
        }
    }
}

fn device_propagate_reload(m: &mut Manager, u: UnitIdx) {
    if m[u].device().state == DeviceState::Dead {
        return;
    }
    if let Err(e) = manager_propagate_reload(m, u, JobMode::Replace) {
        log_unit_warning_errno!(m, u, e.errno(), "Failed to propagate reload, ignoring");
    }
}

fn device_remove_old_on_move(m: &mut Manager, dev: &UdevDevice) {
    match dev.property_value("DEVPATH_OLD") {
        Err(e) => {
            log_device_debug_errno!(
                dev,
                e,
                "Failed to get DEVPATH_OLD= property on 'move' uevent, ignoring"
            );
        }
        Ok(devpath_old) => {
            let syspath_old = path_join(&["/sys", &devpath_old]);
            device_update_found_by_sysfs(m, &syspath_old, DeviceFound::empty(), DeviceFound::all());
        }
    }
}

fn device_monitor_event_handler(m: &mut Manager) -> Result {
    let Some(monitor) = &mut m.device_monitor else {
        return Ok(());
    };
    if let Ok(Some(dev)) = monitor.monitor.receive() {
        let _context = log_context_enabled().then(|| LogContext::push(dev.make_log_fields()));
        device_dispatch_io(m, &dev);
    }
    Ok(())
}

/// If udevd failed, the properties cannot be trusted.
fn log_worker_failure(dev: &UdevDevice) {
    if let Ok(v) = dev.property_int("UDEV_WORKER_ERRNO") {
        let e = Errno::from_raw(v);
        log_device_warning_errno!(
            dev,
            e,
            "systemd-udevd failed to process the device, ignoring"
        );
    } else if let Ok(v) = dev.property_int("UDEV_WORKER_EXIT_STATUS") {
        log_device_warning!(
            dev,
            "systemd-udevd failed to process the device with exit status {v}, ignoring."
        );
    } else if let Ok(v) = dev.property_int("UDEV_WORKER_SIGNAL") {
        let s = dev.property_value("UDEV_WORKER_SIGNAL_NAME").ok();
        log_device_warning!(
            dev,
            "systemd-udevd failed to process the device with signal {v}({}), ignoring.",
            strna(s.as_deref())
        );
    } else {
        log_device_warning!(
            dev,
            "systemd-udevd failed to process the device with unknown result, ignoring."
        );
    }
}

pub(crate) fn device_dispatch_io(m: &mut Manager, dev: &UdevDevice) {
    log_device_uevent(dev, "Processing udev action");

    let sysfs = dev.syspath();
    let action = match dev.action() {
        Ok(action) => action,
        Err(e) => {
            log_device_warning_errno!(dev, e, "Failed to get udev action, ignoring");
            return;
        }
    };
    log_device_debug!(dev, "Got '{action}' action on syspath '{sysfs}'.");

    if action == DeviceAction::Move {
        device_remove_old_on_move(m, dev);
    }
    if dev.property_value("UDEV_WORKER_FAILED").is_ok() {
        log_worker_failure(dev);
        return;
    }

    // Any event can mean that a device becomes ready, by way of SYSTEMD_READY=.
    let is_ready = device_is_ready(dev);
    let (ready, not_ready) = device_setup_units(m, dev).unwrap_or_default();

    if action == DeviceAction::Remove {
        if let Err(e) = swap_process_device_remove(m, dev) {
            log_device_warning_errno!(
                dev,
                e,
                "Failed to process swap device remove event, ignoring"
            );
        }
    } else if is_ready && let Err(e) = swap_process_device_new(m, dev) {
        log_device_warning_errno!(dev, e, "Failed to process swap device new event, ignoring");
    }

    if !matches!(
        action,
        DeviceAction::Add | DeviceAction::Remove | DeviceAction::Move
    ) {
        for u in &ready {
            device_propagate_reload(m, *u);
        }
    }
    if !ready.is_empty() {
        manager_dispatch_load_queue(m);
    }

    if action == DeviceAction::Remove {
        // It is completely gone, whatever the kernel says. That is all units
        // which still refer to it.
        device_update_found_by_sysfs(m, &sysfs, DeviceFound::empty(), DeviceFound::all());
    }
    // Also after a removal, as symlinks may lead to other devices now.
    for u in ready {
        device_update_found_one(m, u, DeviceFound::UDEV, DeviceFound::UDEV);
    }
    // The kernel may still refer to these, so only udev's part is gone.
    for u in not_ready {
        device_update_found_one(m, u, DeviceFound::empty(), DeviceFound::UDEV);
    }
}

/// `node` was found, or is gone, in one of the places of `mask`: the list of
/// mounts or of swap areas. Udev may not have got to the device yet, in which
/// case the unit is tentative.
pub fn device_found_node(m: &mut Manager, node: &str, found: DeviceFound, mask: DeviceFound) {
    debug_assert!(
        !mask.contains(DeviceFound::UDEV),
        "udev finds its devices on its own"
    );
    if !udev_available() || mask.is_empty() {
        return;
    }

    if found.intersects(mask) {
        // It is fine if there is no such device node, but not if it is something else.
        let dev = match UdevDevice::new_from_devname(node) {
            Ok(dev) => Some(dev),
            Err(Errno::ENODEV) => {
                log_debug!("Could not find device for {node}, continuing without device node");
                None
            }
            // Not even the name of a device node, e.g. `tmpfs`.
            Err(Errno::EINVAL) => return,
            Err(e) => {
                log_error_errno!(e, "Failed to open {node} device, ignoring");
                return;
            }
        };
        let _ = device_setup_unit(m, dev.as_ref(), node, false);
    }
    device_update_found_by_name(m, node, found, mask);
}

pub fn device_shall_be_bound_by(m: &Manager, device: UnitIdx, u: UnitIdx) -> bool {
    m[u].unit_type() == UnitType::Mount && m[device].device().bind_mounts
}

pub static DEVICE_VTABLE: UnitVTable = UnitVTable {
    gc_jobs: true,
    init: Some(device_init),
    done: Some(device_unset_sysfs),
    coldplug: Some(device_coldplug),
    catchup: Some(device_catchup),
    serialize: Some(device_serialize),
    deserialize_item: Some(device_deserialize_item),
    dump: Some(device_dump),
    following: Some(device_following),
    following_set: Some(device_following_set),
    enumerate: Some(device_enumerate),
    shutdown: Some(device_shutdown),
    supported: Some(udev_available),
    status_message_formats: UnitStatusMessageFormats {
        starting: Some("Expecting device {}..."),
        stopping: Some("Waiting for device {} to disappear..."),
        finished_start_job: &[
            (JobResult::Done, "Found device {}."),
            (JobResult::Timeout, "Timed out waiting for device {}."),
        ],
        ..UnitStatusMessageFormats::DEFAULT
    },
    ..UnitVTable::base(
        &["Unit", "Device", "Install"],
        || UnitKind::Device(Box::default()),
        device_load,
        |m, u| state_translation(m[u].device().state),
        |m, u| m[u].device().state.as_str(),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn found_round_trip() {
        for flags in (0..8).map(DeviceFound::from_bits_retain) {
            assert_eq!(
                device_found_from_string_many(&device_found_to_string_many(flags)),
                Ok(flags)
            );
        }
        assert_eq!(
            device_found_to_string_many(DeviceFound::UDEV | DeviceFound::SWAP),
            "found-udev,found-swap"
        );
        assert_eq!(
            device_found_from_string_many("found-udev,foo"),
            Err(Errno::EINVAL)
        );
    }
}
