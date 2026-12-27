//! `src/journal/journalctl-util.c`

use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use indexmap::IndexSet;
use sd_basic::glob_util::string_is_glob;
use sd_basic::hostname_util::split_user_at_host;
use sd_basic::id128::Id128;
use sd_basic::strv::strv_fnmatch_full;
use sd_basic::time::{TimestampStyle, Usec, format_timestamp, format_timestamp_style};
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle};
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_info};
use sd_journal::journal_util::{journal_access_check_and_warn, journal_open_machine};
use sd_journal::logs_show::{
    LogIdType, id128_get_boot_for_machine, journal_browse_prepare, journal_find_boot,
    journal_find_log_id,
};
use sd_journal::sd_journal::*;

use crate::journalctl::Args;

// Supersets of the unit names that the matches of add_matches_for_unit() and add_matches_for_user_unit()
// may be about.
pub const SYSTEM_UNITS: &[&str] = &["_SYSTEMD_UNIT", "UNIT", "OBJECT_SYSTEMD_UNIT"];
pub const SYSTEM_UNITS_FULL: &[&str] = &[
    "_SYSTEMD_UNIT",
    "UNIT",
    "OBJECT_SYSTEMD_UNIT",
    "COREDUMP_UNIT",
    "_SYSTEMD_SLICE",
];
pub const USER_UNITS: &[&str] = &[
    "_SYSTEMD_USER_UNIT",
    "USER_UNIT",
    "OBJECT_SYSTEMD_USER_UNIT",
];
pub const USER_UNITS_FULL: &[&str] = &[
    "_SYSTEMD_USER_UNIT",
    "USER_UNIT",
    "OBJECT_SYSTEMD_USER_UNIT",
    "COREDUMP_USER_UNIT",
    "_SYSTEMD_USER_SLICE",
];

/// A timestamp that is not set is shown the way printf() shows a null pointer, like upstream does.
pub fn format_timestamp_maybe_utc(args: &Args, t: Usec) -> String {
    if args.utc {
        format_timestamp_style(t, TimestampStyle::Utc)
    } else {
        format_timestamp(t)
    }
    .unwrap_or_else(|| "(null)".to_owned())
}

pub fn acquire_journal(args: &Args) -> Result<Journal> {
    journal_browse_prepare();

    let additional = args.journal_additional_open_flags;
    let j = if let Some(directory) = &args.directory {
        sd_journal_open_directory(directory, args.journal_type | additional)
    } else if let Some(root) = &args.root {
        sd_journal_open_directory(root, args.journal_type | additional | JournalFlags::OS_ROOT)
    } else if args.file_stdin {
        std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| sd_basic::errno::errno_of(&e))
            .and_then(|fd: OwnedFd| sd_journal_open_files_fd(vec![fd], additional))
    } else if !args.file.is_empty() {
        sd_journal_open_files(&args.file, additional)
    } else if let Some(machine) = &args.machine {
        let (u, h) = split_user_at_host(machine).map_err(|e| {
            log_error_errno!(e, "Failed to split machine specification '{machine}'")
        })?;
        if !matches!(u, None | Some("" | "root")) {
            log_error!("Connecting to a machine as non-root is not supported.");
            return Err(Errno::EOPNOTSUPP);
        }
        journal_open_machine(h.unwrap_or(".host"), additional)
    } else {
        let local = if args.merge {
            JournalFlags::empty()
        } else {
            JournalFlags::LOCAL_ONLY
        };
        let flags = local | args.namespace_flags | args.journal_type | additional;
        sd_journal_open_namespace(args.namespace.as_deref(), flags)
    };
    let j = j.map_err(|e| {
        let files = if args.file.is_empty() {
            "journal"
        } else {
            "files"
        };
        let what = args.directory.as_deref().unwrap_or(files);
        log_error_errno!(e, "Failed to open {what}")
    })?;

    let only_own = args.journal_type == JournalFlags::CURRENT_USER || !args.user_units.is_empty();
    journal_access_check_and_warn(&j, args.quiet, !only_own)?;
    Ok(j)
}

pub fn journal_boot_has_effect(args: &Args, j: &Journal) -> bool {
    if args.boot_offset != 0
        && sd_journal_has_runtime_files(j)
        && !sd_journal_has_persistent_files(j)
    {
        log_info!(
            "Specifying boot ID or boot offset has no effect, no persistent journal was found."
        );
        return false;
    }
    true
}

fn describe(id: Id128, offset: i32) -> String {
    let id = if id.is_null() {
        String::new()
    } else {
        id.to_string()
    };
    format!("{id}{offset:+}")
}

/// Replaces what was asked for by the ID of the boot.
pub fn journal_acquire_boot(args: &mut Args, j: &mut Journal) -> Result {
    if args.boot != Some(true) {
        return Ok(());
    }

    // The current boot ID is known without looking at the journal, unless that comes from somewhere else.
    if args.boot_offset == 0
        && args.boot_id.is_null()
        && args.directory.is_none()
        && args.file.is_empty()
        && !args.file_stdin
        && args.root.is_none()
    {
        let machine = args.machine.as_deref().filter(|m| !m.is_empty());
        args.boot_id = id128_get_boot_for_machine(machine).map_err(|e| {
            let (of, name) = machine.map_or(("", ""), |m| (" of container ", m));
            log_error_errno!(e, "Failed to get boot ID{of}{name}")
        })?;
        return Ok(());
    }

    let wanted = describe(args.boot_id, args.boot_offset);
    let found = journal_find_boot(j, args.boot_id, args.boot_offset).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to find journal entry for the specified boot ({wanted})"
        )
    })?;
    let Some(boot_id) = found else {
        log_error!("No journal boot entry found for the specified boot ({wanted}).");
        return Err(Errno::ENODATA);
    };
    log_debug!("Found boot {boot_id} for {wanted}");
    args.boot_id = boot_id;
    Ok(())
}

pub fn get_possible_units(
    j: &mut Journal,
    fields: &[&str],
    patterns: &[String],
) -> Result<IndexSet<String>> {
    let mut found = IndexSet::new();
    for field in fields {
        sd_journal_query_unique(j, field)?;
        sd_journal_restart_unique(j);
        while let Ok(Some(data)) = sd_journal_enumerate_available_unique(j) {
            let value = data
                .iter()
                .position(|b| *b == b'=')
                .map_or(&data[..], |eq| &data[eq + 1..]);
            let Ok(u) = std::str::from_utf8(value) else {
                continue;
            };
            let Some(i) = strv_fnmatch_full(patterns, u, libc::FNM_NOESCAPE) else {
                continue;
            };
            log_debug!("Matched {u} with pattern {field}={}", patterns[i]);
            if !found.contains(u) {
                found.insert(u.to_owned());
            }
        }
    }
    Ok(found)
}

/// The one unit that was specified, a pattern replaced by the unit that matches it.
pub fn acquire_unit(
    args: &mut Args,
    j: &mut Journal,
    option_name: &str,
) -> Result<(String, LogIdType)> {
    let n = args.system_units.len() + args.user_units.len();
    if n == 0 {
        log_error!(
            "Using {option_name} requires a unit. Please specify a unit name with -u/--unit=/--user-unit=."
        );
        return Err(Errno::EINVAL);
    }
    if n > 1 {
        log_error!("Using {option_name} with multiple units is not supported.");
        return Err(Errno::EINVAL);
    }

    let warn = if args.quiet {
        UnitNameMangle::empty()
    } else {
        UnitNameMangle::WARN
    };
    let (type_, fields, units) = if args.system_units.is_empty() {
        (
            LogIdType::UserUnitInvocationId,
            USER_UNITS,
            &mut args.user_units,
        )
    } else {
        (
            LogIdType::SystemUnitInvocationId,
            SYSTEM_UNITS,
            &mut args.system_units,
        )
    };

    let mut u = unit_name_mangle(&units[0], UnitNameMangle::GLOB | warn)
        .map_err(|e| log_error_errno!(e, "Failed to mangle unit name '{}'", units[0]))?;
    if string_is_glob(&u) {
        let s = get_possible_units(j, fields, std::slice::from_ref(&u))
            .map_err(|e| log_error_errno!(e, "Failed to get matching unit '{u}' from journal"))?;
        if s.len() > 1 {
            log_error!("Multiple matching units found for '{u}' in journal.");
            return Err(Errno::EINVAL);
        }
        let Some(found) = s.into_iter().next() else {
            log_error!("No matching unit found for '{u}' in journal.");
            return Err(Errno::EINVAL);
        };
        log_debug!("Found matching unit '{found}' for '{u}'.");
        u = found;
    }
    units[0].clone_from(&u);
    Ok((u, type_))
}

/// Replaces what was asked for by the invocation ID. To be called after [`journal_acquire_boot`].
pub fn journal_acquire_invocation(args: &mut Args, j: &mut Journal) -> Result {
    if !args.invocation {
        args.invocation_id = Id128::NULL;
        args.invocation_offset = 0;
        return Ok(());
    }

    // An ID without an offset does not need a unit, and it does not matter whether that would be one of the
    // system or of the user.
    let (mut unit, mut type_) = (None, LogIdType::SystemUnitInvocationId);
    if args.invocation_offset != 0 || args.invocation_id.is_null() {
        let (u, t) = acquire_unit(args, j, "-I/--invocation= with an offset")?;
        (unit, type_) = (Some(u), t);
    }

    let wanted = describe(args.invocation_id, args.invocation_offset);
    let found = journal_find_log_id(
        j,
        type_,
        args.boot_id,
        unit.as_deref(),
        args.invocation_id,
        args.invocation_offset,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to find journal entry for the invocation ({wanted})"
        )
    })?;
    let Some(id) = found else {
        log_error!("No journal entry found for the invocation ({wanted}).");
        return Err(Errno::ENODATA);
    };
    log_debug!("Found invocation ID {id} for {wanted}");
    args.invocation_id = id;
    Ok(())
}

pub fn is_tty(fd: impl AsFd) -> bool {
    // SAFETY: plain library call on an open descriptor.
    unsafe { libc::isatty(fd.as_fd().as_raw_fd()) != 0 }
}
