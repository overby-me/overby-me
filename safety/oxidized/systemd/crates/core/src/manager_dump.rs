//! `src/core/manager-dump.c`: the state of the manager for developers. This is
//! not meant to be parsed, or to be the same in the next version.

use std::fmt::Write;

use sd_basic::Result;
use sd_basic::build::{PROJECT_VERSION_FULL, SYSTEMD_FEATURES};
use sd_basic::strv::strv_fnmatch_or_empty;
use sd_basic::time::{format_timespan, format_timestamp, timestamp_is_set};

use crate::job::job_dump;
use crate::manager::{Manager, ManagerTimestamp};
use crate::unit_serialize::unit_dump;

fn matches_patterns(patterns: &[String], name: &str) -> bool {
    strv_fnmatch_or_empty(patterns, name, libc::FNM_NOESCAPE)
}

pub fn manager_dump_jobs(m: &mut Manager, f: &mut String, patterns: &[String], prefix: &str) {
    for j in m.jobs.values().copied().collect::<Vec<_>>() {
        if matches_patterns(patterns, &m[m[j].unit].id) {
            job_dump(m, j, f, prefix);
        }
    }
}

pub fn manager_get_dump_jobs_string(m: &mut Manager, patterns: &[String], prefix: &str) -> String {
    let mut f = String::new();
    manager_dump_jobs(m, &mut f, patterns, prefix);
    f
}

pub fn manager_dump_units(m: &mut Manager, f: &mut String, patterns: &[String], prefix: &str) {
    for u in m.all_units() {
        if matches_patterns(patterns, &m[u].id) {
            unit_dump(m, u, f, prefix);
        }
    }
}

fn manager_dump_header(m: &Manager, f: &mut String, prefix: &str) {
    let _ = writeln!(
        f,
        "{prefix}Manager: systemd {PROJECT_VERSION_FULL} ({PROJECT_VERSION_FULL})"
    );
    let _ = writeln!(f, "{prefix}Features: {SYSTEMD_FEATURES}");
    for q in ManagerTimestamp::ALL {
        let t = &m.timestamps[*q as usize];
        if !t.is_set() {
            continue;
        }
        let when = if timestamp_is_set(t.realtime) {
            format_timestamp(t.realtime).unwrap_or_default()
        } else {
            format_timespan(t.monotonic, 1)
        };
        let _ = writeln!(f, "{prefix}Timestamp {q}: {when}");
    }
    for name in m.bus.subscribed.iter().flat_map(|t| t.names()) {
        let _ = writeln!(f, "{prefix}Subscribed: {name}");
    }
}

/// Without patterns this is about the manager itself, too.
pub fn manager_dump(m: &mut Manager, f: &mut String, patterns: &[String], prefix: &str) {
    if patterns.is_empty() {
        manager_dump_header(m, f, prefix);
    }
    manager_dump_units(m, f, patterns, prefix);
    manager_dump_jobs(m, f, patterns, prefix);
}

pub fn manager_get_dump_string(m: &mut Manager, patterns: &[String]) -> Result<String> {
    let mut f = String::new();
    manager_dump(m, &mut f, patterns, "");
    Ok(f)
}

pub fn manager_test_summary(m: &mut Manager) {
    let mut f = "-> By units:\n".to_owned();
    manager_dump_units(m, &mut f, &[], "\t");
    f.push_str("-> By jobs:\n");
    manager_dump_jobs(m, &mut f, &[], "\t");
    print!("{f}");
}
