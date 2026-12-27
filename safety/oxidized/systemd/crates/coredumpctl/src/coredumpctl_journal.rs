//! `src/coredump/coredumpctl-journal.c`

use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::parse_util::parse_pid;
use sd_basic::path_util::{is_path, path_make_absolute_cwd};
use sd_basic::sd_messages::{SD_MESSAGE_BACKTRACE, SD_MESSAGE_COREDUMP};
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_journal::journal_util::journal_access_check_and_warn;
use sd_journal::sd_journal::{
    Journal, JournalFlags, journal_add_match_pair, journal_make_match_string, sd_journal_add_match,
    sd_journal_open, sd_journal_open_directory, sd_journal_open_files, sd_journal_previous,
    sd_journal_seek_tail,
};
use sd_shared::log_error_synthetic;

use crate::Args;

/// `FIELD=value`, a path, a PID or the name of a program.
fn add_match(j: &mut Journal, m: &str) -> Result {
    let mut value = m.to_owned();
    let field = if m.contains('=') {
        None
    } else if is_path(m) {
        value = path_make_absolute_cwd(m)
            .map_err(|e| log_error_errno!(e, "path_make_absolute_cwd(\"{m}\")"))?;
        Some("COREDUMP_EXE")
    } else if parse_pid(m).is_ok() {
        Some("COREDUMP_PID")
    } else {
        Some("COREDUMP_COMM")
    };

    let whole = field.map_or(value.clone(), |f| format!("{f}={value}"));
    log_debug!("Adding match: {whole}");
    match field {
        Some(field) => journal_add_match_pair(j, field, &value),
        None => sd_journal_add_match(j, value.as_bytes()),
    }
    .map_err(|e| log_error_errno!(e, "Failed to add match \"{whole}\""))
}

fn add_matches(j: &mut Journal, matches: &[String]) -> Result {
    for id in [SD_MESSAGE_COREDUMP, SD_MESSAGE_BACKTRACE] {
        let m = format!("MESSAGE_ID={id}");
        sd_journal_add_match(j, m.as_bytes())
            .map_err(|e| log_error_errno!(e, "Failed to add match \"{m}\""))?;
    }
    matches.iter().try_for_each(|m| add_match(j, m))
}

pub fn acquire_journal(args: &Args, matches: &[String]) -> Result<Journal> {
    let immutable = JournalFlags::ASSUME_IMMUTABLE;
    let mut j = if let Some(directory) = &args.directory {
        sd_journal_open_directory(directory, immutable)
            .map_err(|e| log_error_errno!(e, "Failed to open journals in directory: {directory}"))?
    } else if let Some(root) = &args.root {
        sd_journal_open_directory(root, JournalFlags::OS_ROOT | immutable)
            .map_err(|e| log_error_errno!(e, "Failed to open journals in root directory: {root}"))?
    } else if !args.file.is_empty() {
        sd_journal_open_files(&args.file, immutable)
            .map_err(|e| log_error_errno!(e, "Failed to open journal files"))?
    } else {
        let flags = if args.all {
            JournalFlags::empty()
        } else {
            JournalFlags::LOCAL_ONLY | immutable
        };
        sd_journal_open(flags).map_err(|e| log_error_errno!(e, "Failed to open journal"))?
    };

    journal_access_check_and_warn(&j, args.quiet, true)?;
    add_matches(&mut j, matches)?;
    if log_enabled(LOG_DEBUG) {
        log_debug!("Journal filter: {}", journal_make_match_string(&j));
    }
    Ok(j)
}

/// Goes to the newest entry.
pub fn focus(j: &mut Journal) -> Result {
    let found = sd_journal_seek_tail(j)
        .and_then(|()| sd_journal_previous(j))
        .map_err(|e| log_error_errno!(e, "Failed to search journal"))?;
    if !found {
        return Err(log_error_synthetic!(Errno::ESRCH, "No match found."));
    }
    Ok(())
}
