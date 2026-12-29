//! `src/core/unit-serialize.c`: the state of a unit across a reload.

use std::fmt::Write;

use sd_basic::cgroup_util::{CGroupMask, cg_mask_to_string};
use sd_basic::condition::{assert_type_to_string, condition_dump_list, condition_type_to_string};
use sd_basic::errno::strerror;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fdset::FdSet;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::sd_id128_from_string;
use sd_basic::parse_util::parse_boolean;
use sd_basic::serialize::{
    deserialize_dual_timestamp, deserialize_ratelimit, serialize_bool, serialize_dual_timestamp,
    serialize_item, serialize_item_format, serialize_ratelimit,
};
use sd_basic::string_util::{strna, strnull, yes_no};
use sd_basic::time::{DualTimestamp, USEC_INFINITY, format_timespan, format_timestamp};
use sd_basic::unit_def::{FreezerState, UnitDependency, UnitLoadState, UnitMarker};
use sd_basic::user_util::{parse_gid, parse_uid};
use sd_basic::{Errno, Result};

use crate::cgroup::{
    cgroup_runtime_deserialize_one, cgroup_runtime_serialize, unit_get_delegate_mask,
    unit_get_members_mask, unit_get_own_mask, unit_invalidate_cgroup,
    unit_invalidate_cgroup_bpf_firewall, unit_release_cgroup,
};
use crate::dbus::bus_track_serialize;
use crate::emergency_action::EmergencyAction;
use crate::execute::exec_shared_runtime_deserialize_compat;
use crate::job::{
    job_deserialize, job_dump, job_free, job_install_deserialized, job_new_raw, job_serialize,
};
use crate::manager::Manager;
use crate::unit::{
    Unit, UnitDependencyInfo, UnitDependencyMask, UnitIdx, UnitMountDependencyType,
    unit_active_state, unit_description, unit_following, unit_following_set, unit_may_gc,
    unit_need_daemon_reload, unit_ref_uid_gid, unit_set_invocation_id, unit_slice_name,
    unit_vtable,
};

fn markers_to_string(markers: u32) -> String {
    let set = UnitMarker::ALL
        .iter()
        .filter(|marker| markers & (1 << **marker as u32) != 0);
    set.map(|marker| marker.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn deserialize_markers(m: &mut Manager, u: UnitIdx, value: &str) -> Result {
    let mut rest = Some(value);
    while let Some(word) = extract_first_word(&mut rest, None, ExtractFlags::empty())? {
        match UnitMarker::from_string(&word) {
            Some(marker) => m[u].markers |= 1 << marker as u32,
            None => {
                log_unit_debug_errno_field!(
                    m,
                    u,
                    Errno::EINVAL,
                    "Unknown unit marker \"{word}\", ignoring."
                );
            }
        }
    }
    Ok(())
}

type Field<T> = fn(&mut Unit) -> &mut T;

const TIMESTAMPS: [(&str, Field<DualTimestamp>); 7] = [
    ("state-change-timestamp", |u| &mut u.state_change_timestamp),
    ("inactive-exit-timestamp", |u| {
        &mut u.inactive_exit_timestamp
    }),
    ("active-enter-timestamp", |u| &mut u.active_enter_timestamp),
    ("active-exit-timestamp", |u| &mut u.active_exit_timestamp),
    ("inactive-enter-timestamp", |u| {
        &mut u.inactive_enter_timestamp
    }),
    ("condition-timestamp", |u| &mut u.condition_timestamp),
    ("assert-timestamp", |u| &mut u.assert_timestamp),
];

const RESULTS: [(&str, Field<bool>); 2] = [
    ("condition-result", |u| &mut u.condition_result),
    ("assert-result", |u| &mut u.assert_result),
];

const FLAGS: [(&str, Field<bool>); 8] = [
    ("transient", |u| &mut u.transient),
    ("in-audit", |u| &mut u.in_audit),
    ("debug-invocation", |u| &mut u.debug_invocation),
    ("exported-invocation-id", |u| &mut u.exported_invocation_id),
    ("exported-log-level-max", |u| &mut u.exported_log_level_max),
    ("exported-log-extra-fields", |u| {
        &mut u.exported_log_extra_fields
    }),
    ("exported-log-rate-limit-interval", |u| {
        &mut u.exported_log_ratelimit_interval
    }),
    ("exported-log-rate-limit-burst", |u| {
        &mut u.exported_log_ratelimit_burst
    }),
];

pub fn unit_serialize_state(
    m: &mut Manager,
    u: UnitIdx,
    f: &mut String,
    fds: &mut FdSet,
    switching_root: bool,
) -> Result {
    let vtable = unit_vtable(m, u);
    if switching_root && vtable.exclude_from_switch_root_serialization {
        // The paths of mounts and automounts are different in the new root,
        // and there are no units for the API file systems, which are moved.
        log_unit_debug!(m, u, "not serializing before switch-root");
        return Ok(());
    }

    // The name starts the unit, an empty line ends it.
    let _ = writeln!(f, "{}", m[u].id);

    if let Some(serialize) = vtable.serialize {
        serialize(m, u, f, fds)?;
    }

    // One item that is too long is no reason to lose the others.
    for (key, field) in TIMESTAMPS {
        let _ = serialize_dual_timestamp(f, key, field(&mut m[u]));
    }
    let _ = serialize_ratelimit(f, "start-ratelimit", &m[u].start_ratelimit);
    let _ = serialize_ratelimit(
        f,
        "auto-start-stop-ratelimit",
        &m[u].auto_start_stop_ratelimit,
    );

    if m[u].condition_timestamp.is_set() {
        let _ = serialize_bool(f, "condition-result", m[u].condition_result);
    }
    if m[u].assert_timestamp.is_set() {
        let _ = serialize_bool(f, "assert-result", m[u].assert_result);
    }
    for (key, field) in FLAGS {
        let _ = serialize_bool(f, key, *field(&mut m[u]));
    }

    let _ = cgroup_runtime_serialize(m, u, f, fds);

    let unit = &m[u];
    if let Some(uid) = unit.ref_uid {
        let _ = serialize_item_format(f, "ref-uid", uid);
    }
    if let Some(gid) = unit.ref_gid {
        let _ = serialize_item_format(f, "ref-gid", gid);
    }
    if !unit.invocation_id.is_null() {
        let _ = serialize_item_format(f, "invocation-id", unit.invocation_id);
    }
    let _ = serialize_item(f, "freezer-state", unit.freezer_state.as_str());
    if unit.markers != 0 {
        let _ = writeln!(f, "markers={}", markers_to_string(unit.markers));
    }
    bus_track_serialize(unit.bus_track.as_ref(), f, "ref");

    if !switching_root {
        for j in [unit.job, unit.nop_job].into_iter().flatten() {
            f.push_str("job\n");
            job_serialize(m, j, f);
        }
    }

    f.push('\n');
    Ok(())
}

fn unit_deserialize_job<'a>(
    m: &mut Manager,
    u: UnitIdx,
    lines: &mut impl Iterator<Item = &'a str>,
) -> Result {
    let j = job_new_raw(m, u);
    let r = job_deserialize(m, j, lines).and_then(|()| job_install_deserialized(m, j));
    if r.is_err() {
        job_free(m, j);
    }
    r
}

/// Returns false if the key is not one of those that all units have.
fn deserialize_generic_item(m: &mut Manager, u: UnitIdx, key: &str, value: &str) -> bool {
    if let Some((_, field)) = TIMESTAMPS.iter().find(|(k, _)| *k == key) {
        if let Ok(t) = deserialize_dual_timestamp(value) {
            *field(&mut m[u]) = t;
        }
        return true;
    }
    if let Some((_, field)) = RESULTS.iter().chain(&FLAGS).find(|(k, _)| *k == key) {
        match parse_boolean(value) {
            Ok(b) => *field(&mut m[u]) = b,
            Err(e) => {
                log_unit_debug_errno_field!(
                    m,
                    u,
                    e,
                    "Failed to parse \"{key}={value}\", ignoring."
                );
            }
        }
        return true;
    }

    match key {
        "start-ratelimit" => deserialize_ratelimit(&mut m[u].start_ratelimit, key, value),
        "auto-start-stop-ratelimit" => {
            deserialize_ratelimit(&mut m[u].auto_start_stop_ratelimit, key, value)
        }
        "ref-uid" => match parse_uid(value) {
            Ok(uid) => {
                let _ = unit_ref_uid_gid(m, u, Some(uid), None);
            }
            Err(_) => log_unit_debug!(m, u, "Failed to parse \"{key}={value}\", ignoring."),
        },
        "ref-gid" => match parse_gid(value) {
            Ok(gid) => {
                let _ = unit_ref_uid_gid(m, u, None, Some(gid));
            }
            Err(_) => log_unit_debug!(m, u, "Failed to parse \"{key}={value}\", ignoring."),
        },
        "ref" => m[u].deserialized_refs.push(value.to_owned()),
        "invocation-id" => match sd_id128_from_string(value) {
            Ok(id) => {
                if let Err(e) = unit_set_invocation_id(m, u, id) {
                    log_unit_warning_errno!(m, u, e, "Failed to set invocation ID for unit");
                }
            }
            Err(_) => log_unit_debug!(m, u, "Failed to parse \"{key}={value}\", ignoring."),
        },
        "freezer-state" => match FreezerState::from_string(value) {
            Some(state) => m[u].freezer_state = state,
            None => {
                log_unit_debug_errno_field!(
                    m,
                    u,
                    Errno::EINVAL,
                    "Failed to parse \"{key}={value}\", ignoring."
                );
            }
        },
        "markers" => {
            if let Err(e) = deserialize_markers(m, u, value) {
                log_unit_debug_errno!(m, u, e, "Failed to deserialize \"{key}={value}\", ignoring");
            }
        }
        _ => return false,
    }
    true
}

/// Reads up to and including the empty line that ends the unit.
pub fn unit_deserialize_state<'a>(
    m: &mut Manager,
    u: UnitIdx,
    lines: &mut impl Iterator<Item = &'a str>,
    fds: &mut FdSet,
) -> Result {
    while let Some(line) = lines.next().filter(|l| !l.is_empty()) {
        let (key, value) = line.split_once('=').unwrap_or((line, ""));

        if key == "job" {
            if value.is_empty() {
                unit_deserialize_job(m, u, lines)?;
            } else {
                log_unit_warning!(
                    m,
                    u,
                    "Update from too old systemd versions are unsupported, cannot deserialize job: {value}"
                );
            }
            continue;
        }
        if deserialize_generic_item(m, u, key, value) {
            continue;
        }

        match exec_shared_runtime_deserialize_compat(m, u, key, value, fds) {
            Ok(false) => {}
            Ok(true) => continue,
            Err(_) => {
                log_unit_warning!(
                    m,
                    u,
                    "Failed to deserialize runtime parameter '{key}', ignoring."
                );
                continue;
            }
        }
        match cgroup_runtime_deserialize_one(m, u, key, value, fds) {
            Ok(false) => {}
            Ok(true) => continue,
            Err(_) => {
                log_unit_warning!(
                    m,
                    u,
                    "Failed to deserialize cgroup runtime parameter '{key}, ignoring."
                );
                continue;
            }
        }
        if let Some(deserialize_item) = unit_vtable(m, u).deserialize_item
            && deserialize_item(m, u, key, value, fds).is_err()
        {
            log_unit_warning!(
                m,
                u,
                "Failed to deserialize unit parameter '{key}', ignoring."
            );
        }
    }

    // The settings may have changed, so they have to be applied once more.
    if let Some(rt) = m[u]
        .cgroup_runtime
        .as_ref()
        .filter(|rt| rt.cgroup_path.is_some())
    {
        // Before v258 there could be a path without a cgroup.
        if rt.deserialized_cgroup_realized == Some(false) {
            unit_release_cgroup(m, u, false);
        } else {
            unit_invalidate_cgroup(m, u, CGroupMask::all());
            unit_invalidate_cgroup_bpf_firewall(m, u);
        }
    }
    Ok(())
}

/// Skips a unit that is not to be restored, including its jobs, which end with
/// an empty line of their own.
pub fn unit_deserialize_state_skip<'a>(lines: &mut impl Iterator<Item = &'a str>) {
    while let Some(line) = lines.next().filter(|l| !l.is_empty()) {
        if line == "job" {
            lines.find(|l| l.is_empty());
        }
    }
}

fn dependency_mask_to_strings(kind: &str, mask: UnitDependencyMask) -> Vec<String> {
    use UnitDependencyMask as M;

    [
        (M::FILE, "file"),
        (M::IMPLICIT, "implicit"),
        (M::DEFAULT, "default"),
        (M::UDEV, "udev"),
        (M::PATH, "path"),
        (M::MOUNT_FILE, "mount-file"),
        (M::MOUNTINFO, "mountinfo"),
        (M::PROC_SWAP, "proc-swap"),
        (M::SLICE_PROPERTY, "slice-property"),
    ]
    .into_iter()
    .filter(|(m, _)| mask.contains(*m))
    .map(|(_, name)| format!("{kind}-{name}"))
    .collect()
}

fn dependency_info_to_string(info: &UnitDependencyInfo) -> String {
    let mut l = dependency_mask_to_strings("origin", info.origin_mask);
    l.extend(dependency_mask_to_strings(
        "destination",
        info.destination_mask,
    ));
    l.join(" ")
}

fn dump_cgroup(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    if m[u].cgroup_context.is_none() {
        return;
    }
    let rt = m[u].cgroup_runtime.as_ref();
    let _ = write!(
        f,
        "{prefix}\tSlice: {}\n\
         {prefix}\tCGroup: {}\n",
        strna(unit_slice_name(m, u)),
        strna(rt.and_then(|rt| rt.cgroup_path.as_deref()))
    );
    let (realized, enabled) = rt.map_or((CGroupMask::empty(), CGroupMask::empty()), |rt| {
        (rt.cgroup_realized_mask, rt.cgroup_enabled_mask)
    });
    for (name, mask) in [
        ("realized", realized),
        ("enabled", enabled),
        ("own", unit_get_own_mask(m, u)),
        ("members", unit_get_members_mask(m, u)),
        ("delegate", unit_get_delegate_mask(m, u)),
    ] {
        if !mask.is_empty() {
            let _ = writeln!(
                f,
                "{prefix}\tCGroup {name} mask: {}",
                strnull(cg_mask_to_string(mask).as_deref())
            );
        }
    }
}

/// The part that comes from the files of the unit.
fn dump_settings(unit: &Unit, f: &mut String, prefix: &str) {
    if let Some(path) = &unit.fragment_path {
        let _ = writeln!(f, "{prefix}\tFragment Path: {path}");
    }
    if let Some(path) = &unit.source_path {
        let _ = writeln!(f, "{prefix}\tSource Path: {path}");
    }
    for path in &unit.dropin_paths {
        let _ = writeln!(f, "{prefix}\tDropIn Path: {path}");
    }

    for (name, action, status) in [
        (
            "Failure",
            unit.failure_action,
            unit.failure_action_exit_status,
        ),
        (
            "Success",
            unit.success_action,
            unit.success_action_exit_status,
        ),
    ] {
        if action != EmergencyAction::None {
            let _ = writeln!(f, "{prefix}\t{name} Action: {action}");
        }
        if let Some(status) = status {
            let _ = writeln!(f, "{prefix}\t{name} Action Exit Status: {status}");
        }
    }

    if unit.job_timeout != USEC_INFINITY {
        let _ = writeln!(
            f,
            "{prefix}\tJob Timeout: {}",
            format_timespan(unit.job_timeout, 0)
        );
    }
    if unit.job_timeout_action != EmergencyAction::None {
        let _ = writeln!(
            f,
            "{prefix}\tJob Timeout Action: {}",
            unit.job_timeout_action
        );
    }
    if let Some(arg) = &unit.job_timeout_reboot_arg {
        let _ = writeln!(f, "{prefix}\tJob Timeout Reboot Argument: {arg}");
    }

    let _ = condition_dump_list(&unit.conditions, f, prefix, condition_type_to_string);
    let _ = condition_dump_list(&unit.asserts, f, prefix, assert_type_to_string);
    for (name, timestamp, result) in [
        ("Condition", unit.condition_timestamp, unit.condition_result),
        ("Assert", unit.assert_timestamp, unit.assert_result),
    ] {
        if timestamp.is_set() {
            let _ = write!(
                f,
                "{prefix}\t{name} Timestamp: {}\n\
                 {prefix}\t{name} Result: {}\n",
                strna(format_timestamp(timestamp.realtime).as_deref()),
                yes_no(result)
            );
        }
    }
}

fn dump_dependencies(m: &Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    for d in UnitDependency::ALL {
        for (other, info) in m[u].dependencies.get(*d).into_iter().flat_map(|l| l.iter()) {
            let _ = writeln!(
                f,
                "{prefix}\t{d}: {} ({})",
                m[other].id,
                dependency_info_to_string(info)
            );
        }
    }
    for t in UnitMountDependencyType::ALL {
        for (path, info) in &m[u].mounts_for[*t as usize] {
            let _ = writeln!(
                f,
                "{prefix}\t{t}: {path} ({})",
                dependency_info_to_string(info)
            );
        }
    }
}

pub fn unit_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let prefix2 = format!("{prefix}\t");
    let (may_gc, need_daemon_reload) = (unit_may_gc(m, u), unit_need_daemon_reload(m, u));

    let unit = &m[u];
    let _ = writeln!(f, "{prefix}{} Unit {}:", glyph(Glyph::ArrowRight), unit.id);
    for name in &unit.aliases {
        let _ = writeln!(f, "{prefix}\tAlias: {name}");
    }
    let timestamp =
        |t: DualTimestamp| format_timestamp(t.realtime).unwrap_or_else(|| "n/a".to_owned());
    let _ = write!(
        f,
        "{prefix}\tDescription: {}\n\
         {prefix}\tInstance: {}\n\
         {prefix}\tUnit Load State: {}\n\
         {prefix}\tUnit Active State: {}\n\
         {prefix}\tState Change Timestamp: {}\n\
         {prefix}\tInactive Exit Timestamp: {}\n\
         {prefix}\tActive Enter Timestamp: {}\n\
         {prefix}\tActive Exit Timestamp: {}\n\
         {prefix}\tInactive Enter Timestamp: {}\n\
         {prefix}\tMay GC: {}\n\
         {prefix}\tNeed Daemon Reload: {}\n\
         {prefix}\tTransient: {}\n\
         {prefix}\tPerpetual: {}\n\
         {prefix}\tGarbage Collection Mode: {}\n",
        unit_description(m, u),
        strna(unit.instance.as_deref()),
        unit.load_state,
        unit_active_state(m, u),
        timestamp(unit.state_change_timestamp),
        timestamp(unit.inactive_exit_timestamp),
        timestamp(unit.active_enter_timestamp),
        timestamp(unit.active_exit_timestamp),
        timestamp(unit.inactive_enter_timestamp),
        yes_no(may_gc),
        yes_no(need_daemon_reload),
        yes_no(unit.transient),
        yes_no(unit.perpetual),
        unit.collect_mode,
    );
    if unit.markers != 0 {
        let _ = writeln!(f, "{prefix}\tMarkers: {}", markers_to_string(unit.markers));
    }

    dump_cgroup(m, u, f, prefix);

    let unit = &m[u];
    if !unit.invocation_id.is_null() {
        let _ = writeln!(f, "{prefix}\tInvocation ID: {}", unit.invocation_id);
    }
    for uri in &unit.documentation {
        let _ = writeln!(f, "{prefix}\tDocumentation: {uri}");
    }
    if let Some(context) = &unit.access_selinux_context {
        let _ = writeln!(f, "{prefix}\tAccess SELinux Context: {context}");
    }
    if let Some(following) = unit_following(m, u) {
        let _ = writeln!(f, "{prefix}\tFollowing: {}", m[following].id);
    }
    for other in unit_following_set(m, u) {
        let _ = writeln!(f, "{prefix}\tFollowing Set Member: {}", m[other].id);
    }

    dump_settings(unit, f, prefix);
    dump_dependencies(m, u, f, prefix);

    match unit.load_state {
        UnitLoadState::Loaded => {
            let _ = write!(
                f,
                "{prefix}\tStopWhenUnneeded: {}\n\
                 {prefix}\tRefuseManualStart: {}\n\
                 {prefix}\tRefuseManualStop: {}\n\
                 {prefix}\tDefaultDependencies: {}\n\
                 {prefix}\tSurviveFinalKillSignal: {}\n\
                 {prefix}\tOnSuccessJobMode: {}\n\
                 {prefix}\tOnFailureJobMode: {}\n\
                 {prefix}\tIgnoreOnIsolate: {}\n",
                yes_no(unit.stop_when_unneeded),
                yes_no(unit.refuse_manual_start),
                yes_no(unit.refuse_manual_stop),
                yes_no(unit.default_dependencies),
                yes_no(unit.survive_final_kill_signal),
                unit.on_success_job_mode,
                unit.on_failure_job_mode,
                yes_no(unit.ignore_on_isolate),
            );
            if let Some(dump) = unit_vtable(m, u).dump {
                dump(m, u, f, &prefix2);
            }
        }
        UnitLoadState::Merged => {
            let into = unit.merged_into.map(|into| m[into].id.as_str());
            let _ = writeln!(f, "{prefix}\tMerged into: {}", strna(into));
        }
        UnitLoadState::Error => {
            let _ = writeln!(
                f,
                "{prefix}\tLoad Error Code: {}",
                strerror(unit.load_error.unwrap_or(Errno::UnknownErrno))
            );
        }
        _ => {}
    }

    for name in m[u].bus_track.iter().flat_map(|t| t.names()) {
        let _ = writeln!(f, "{prefix}\tBus Ref: {name}");
    }
    for j in [m[u].job, m[u].nop_job].into_iter().flatten() {
        job_dump(m, j, f, &prefix2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skipped_unit_takes_its_jobs_with_it() {
        let state = "state=dead\n\
                     job\n\
                     job-id=1\n\
                     job-type=start\n\
                     \n\
                     job\n\
                     job-id=2\n\
                     \n\
                     transient=no\n\
                     \n\
                     next.service\n";
        let mut lines = state.lines();
        unit_deserialize_state_skip(&mut lines);
        assert_eq!(lines.next(), Some("next.service"));
    }

    #[test]
    fn masks_are_dumped_in_order() {
        let info = UnitDependencyInfo {
            origin_mask: UnitDependencyMask::DEFAULT | UnitDependencyMask::FILE,
            destination_mask: UnitDependencyMask::SLICE_PROPERTY,
        };
        assert_eq!(
            dependency_info_to_string(&info),
            "origin-file origin-default destination-slice-property"
        );
    }

    #[test]
    fn markers_are_separated_by_spaces() {
        let markers = 1 << UnitMarker::NeedsReload as u32 | 1 << UnitMarker::NeedsStop as u32;
        assert_eq!(markers_to_string(markers), "needs-reload needs-stop");
    }
}
