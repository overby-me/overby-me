//! `src/journal/journalctl-filter.c`: the options and arguments as matches.

use sd_basic::chase::{ChaseFlags, chase_and_stat_full};
use sd_basic::fileio::script_get_shebang_interpreter;
use sd_basic::glob_util::string_is_glob;
use sd_basic::id128::Id128;
use sd_basic::log::{LOG_DEBUG, LOG_EMERG, log_enabled};
use sd_basic::path_util::{path_extract_filename, path_is_absolute};
use sd_basic::stat_util::is_symlink;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno};
use sd_device::Device;
use sd_journal::logs_show::{
    MatchUnitFlag, add_match_boot_id, add_matches_for_invocation_id, add_matches_for_unit_full,
    add_matches_for_user_unit_full,
};
use sd_journal::sd_journal::*;

use crate::journalctl::Args;
use crate::journalctl_util::{
    SYSTEM_UNITS_FULL, USER_UNITS_FULL, get_possible_units, journal_acquire_boot,
    journal_acquire_invocation,
};

const TASK_COMM_LEN: usize = 16;

/// Whether the options limit what is listed, which -F and -N do not support.
pub fn field_list_has_scope_options(args: &Args) -> bool {
    args.boot_filter
        || args.invocation
        || args.dmesg
        || args.cursor.is_some()
        || args.after_cursor.is_some()
        || args.cursor_file.is_some()
        || !args.system_units.is_empty()
        || !args.user_units.is_empty()
        || !args.syslog_identifier.is_empty()
        || !args.exclude_identifier.is_empty()
        || args.priorities != 0
        || !args.facilities.is_empty()
        || args.since.is_some()
        || args.until.is_some()
        || args.pattern.is_some()
}

fn add_invocation(args: &Args, j: &mut Journal) -> Result {
    if !args.invocation {
        return Ok(());
    }
    add_matches_for_invocation_id(j, args.invocation_id)?;
    sd_journal_add_conjunction(j)
}

fn add_boot(args: &Args, j: &mut Journal) -> Result {
    if args.boot != Some(true) {
        return Ok(());
    }
    add_match_boot_id(j, args.boot_id)?;
    sd_journal_add_conjunction(j)
}

fn add_dmesg(args: &Args, j: &mut Journal) -> Result {
    if !args.dmesg {
        return Ok(());
    }
    sd_journal_add_match(j, b"_TRANSPORT=kernel")?;
    sd_journal_add_conjunction(j)
}

/// `ENODATA` if there are patterns, but no units that match them: without any match added the caller would
/// get everything.
pub fn journal_add_unit_matches(
    j: &mut Journal,
    flags: MatchUnitFlag,
    mangle_flags: UnitNameMangle,
    system_units: &[String],
    uid: libc::uid_t,
    user_units: &[String],
) -> Result {
    if system_units.is_empty() && user_units.is_empty() {
        return Ok(());
    }

    let mut added = false;
    for (units, fields, user) in [
        (system_units, SYSTEM_UNITS_FULL, false),
        (user_units, USER_UNITS_FULL, true),
    ] {
        let mut add = |j: &mut Journal, u: &str| -> Result {
            if user {
                add_matches_for_user_unit_full(j, flags, uid, u)?;
            } else {
                add_matches_for_unit_full(j, flags, u)?;
            }
            sd_journal_add_disjunction(j)?;
            added = true;
            Ok(())
        };

        let mut patterns = Vec::new();
        for i in units {
            let u = unit_name_mangle(i, UnitNameMangle::GLOB | mangle_flags)?;
            if string_is_glob(&u) {
                patterns.push(u);
            } else {
                add(j, &u)?;
            }
        }
        if !patterns.is_empty() {
            for u in get_possible_units(j, fields, &patterns)? {
                add(j, &u)?;
            }
        }
    }

    if !added {
        return Err(Errno::ENODATA);
    }
    sd_journal_add_conjunction(j)
}

fn add_units(args: &Args, j: &mut Journal) -> Result {
    let mut flags = MatchUnitFlag::all();

    // The journal may come from another system, where the systemd-coredump user has another UID than here.
    if args.directory.is_some()
        || args.root.is_some()
        || args.file_stdin
        || !args.file.is_empty()
        || args.machine.is_some()
    {
        flags.remove(MatchUnitFlag::COREDUMP_UID);
    }

    let mangle = if args.quiet {
        UnitNameMangle::empty()
    } else {
        UnitNameMangle::WARN
    };
    journal_add_unit_matches(
        j,
        flags,
        mangle,
        &args.system_units,
        UID_INVALID,
        &args.user_units,
    )
}

fn add_syslog_identifier(args: &Args, j: &mut Journal) -> Result {
    if args.syslog_identifier.is_empty() {
        return Ok(());
    }
    for i in &args.syslog_identifier {
        journal_add_match_pair(j, "SYSLOG_IDENTIFIER", i)?;
        sd_journal_add_disjunction(j)?;
    }
    sd_journal_add_conjunction(j)
}

fn add_priorities(args: &Args, j: &mut Journal) -> Result {
    if args.priorities == 0 {
        return Ok(());
    }
    for i in LOG_EMERG..=LOG_DEBUG {
        if args.priorities & (1 << i) != 0 {
            sd_journal_add_match(j, format!("PRIORITY={i}").as_bytes())?;
        }
    }
    sd_journal_add_conjunction(j)
}

fn add_facilities(args: &Args, j: &mut Journal) -> Result {
    if args.facilities.is_empty() {
        return Ok(());
    }
    for p in &args.facilities {
        sd_journal_add_match(j, format!("SYSLOG_FACILITY={p}").as_bytes())?;
    }
    sd_journal_add_conjunction(j)
}

fn add_matches_for_executable(j: &mut Journal, path: &str) -> Result {
    let mut exe = path.to_owned();
    if let Ok(interpreter) = script_get_shebang_interpreter(path) {
        let mut comm = path_extract_filename(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename of '{path}'"))?
            .into_bytes();
        comm.truncate(TASK_COMM_LEN - 1);
        sd_journal_add_match(j, &[b"_COMM=", &comm[..]].concat())
            .map_err(|e| log_error_errno!(e, "Failed to add match"))?;

        // If the interpreter is a link then where that points to may be another program by now.
        if is_symlink(&interpreter) == Ok(true) {
            return Ok(());
        }
        exe = interpreter;
    }
    journal_add_match_pair(j, "_EXE", &exe).map_err(|e| log_error_errno!(e, "Failed to add match"))
}

/// Matches the device and all that it is part of.
fn add_matches_for_device(j: &mut Journal, devpath: &str) -> Result {
    let mut device = Some(
        Device::new_from_devname(devpath)
            .map_err(|e| log_error_errno!(e, "Failed to get device '{devpath}'"))?,
    );

    while let Some(d) = device {
        if let Ok(subsystem) = d.subsystem()
            && let Ok(sysname) = d.sysname()
        {
            sd_journal_add_match(
                j,
                format!("_KERNEL_DEVICE=+{subsystem}:{sysname}").as_bytes(),
            )
            .map_err(|e| log_error_errno!(e, "Failed to add match"))?;

            if let Ok(devnum) = d.devnum() {
                let t = if subsystem == "block" { 'b' } else { 'c' };
                let (major, minor) = (libc::major(devnum), libc::minor(devnum));
                sd_journal_add_match(j, format!("_KERNEL_DEVICE={t}{major}:{minor}").as_bytes())
                    .map_err(|e| log_error_errno!(e, "Failed to add match"))?;
            }
        }
        device = d.parent().ok();
    }

    add_match_boot_id(j, Id128::NULL)
}

fn add_matches_for_path(args: &Args, j: &mut Journal, path: &str) -> Result {
    if args.root.is_some() || args.machine.is_some() {
        log_error!(
            "An extra path in match filter is currently not supported with --root, --image, or -M/--machine."
        );
        return Err(Errno::EOPNOTSUPP);
    }

    let (p, st) = chase_and_stat_full(path, None, ChaseFlags::empty())
        .map_err(|e| log_error_errno!(e, "Couldn't canonicalize path '{path}'"))?;
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG if st.st_mode & 0o111 != 0 => add_matches_for_executable(j, &p),
        libc::S_IFCHR | libc::S_IFBLK => add_matches_for_device(j, &p),
        _ => {
            log_error!("File is neither a device node nor executable: {p}");
            Err(Errno::EINVAL)
        }
    }
}

fn add_matches(args: &Args, j: &mut Journal, matches: &[String]) -> Result {
    if matches.is_empty() {
        return Ok(());
    }

    let mut have_term = false;
    for i in matches {
        if i == "+" {
            if !have_term {
                break;
            }
            sd_journal_add_disjunction(j)
                .map_err(|e| log_error_errno!(e, "Failed to add disjunction"))?;
            have_term = false;
        } else if path_is_absolute(i) {
            add_matches_for_path(args, j, i)?;
            have_term = true;
        } else {
            sd_journal_add_match(j, i.as_bytes())
                .map_err(|e| log_error_errno!(e, "Failed to add match '{i}'"))?;
            have_term = true;
        }
    }

    if !have_term {
        log_error!("\"+\" can only be used between terms.");
        return Err(Errno::EINVAL);
    }
    Ok(())
}

pub fn add_filters(args: &mut Args, j: &mut Journal, matches: &[String]) -> Result {
    fn filter(what: &str, r: Result) -> Result {
        r.map_err(|e| log_error_errno!(e, "Failed to add filter for {what}"))
    }

    // Looking for the boot or invocation sets and flushes matches and seeks, hence that comes first.
    journal_acquire_boot(args, j)?;
    journal_acquire_invocation(args, j)?;
    sd_journal_flush_matches(j);

    let args = &*args;
    if args.invocation {
        // Implies the boot and the unit.
        filter("invocation", add_invocation(args, j))?;
    } else {
        filter("boot", add_boot(args, j))?;
        filter("units", add_units(args, j))?;
    }
    filter("dmesg", add_dmesg(args, j))?;
    filter("syslog identifiers", add_syslog_identifier(args, j))?;
    j.exclude_syslog_identifiers = args.exclude_identifier.iter().cloned().collect();
    filter("priorities", add_priorities(args, j))?;
    filter("facilities", add_facilities(args, j))?;
    add_matches(args, j, matches)?;

    if log_enabled(LOG_DEBUG) {
        log_debug!("Journal filter: {}", journal_make_match_string(j));
    }
    Ok(())
}
