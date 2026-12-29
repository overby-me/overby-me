//! `src/shar    j.error(Errno::EACCES).is_some()d/journal-util.c`

use nix::unistd::{geteuid, getuid};
use sd_basic::acl_util::acl_search_groups;
use sd_basic::fs_util::access_nofollow;
use sd_basic::strv::strv_sort_uniq;
use sd_basic::user_util::in_group;
use sd_basic::{
    Errno, Result, log_error, log_error_errno, log_error_errno_field, log_notice, log_warning,
    log_warning_errno, log_warning_errno_field,
};
use sd_bus::Bus;

use crate::sd_journal::{JOURNAL_FILES_MAX, Journal, JournalFlags, sd_journal_open_directory_fd};

/// Tells people that they do not see everything, if they are not in a group that does.
fn access_check_var_log_journal(want_other_users: bool) -> Result {
    if getuid().is_root()
        || in_group("systemd-journal").map_err(|e| {
            log_error_errno!(
                e,
                "Failed to check if we are in the 'systemd-journal' group"
            )
        })?
    {
        return Ok(());
    }

    // The default ACL of the directory generally allows access to most journal files.
    let dir = if access_nofollow("/run/log/journal", libc::F_OK).is_ok() {
        "/run/log/journal"
    } else {
        "/var/log/journal"
    };
    let (member, mut groups) =
        acl_search_groups(dir).map_err(|e| log_error_errno!(e, "Failed to search journal ACL"))?;
    if member {
        return Ok(());
    }

    let from = if want_other_users {
        "other users and the system"
    } else {
        "the system"
    };
    if groups.is_empty() {
        log_notice!(
            "Hint: You are currently not seeing messages from {from}.\n      \
             Users in the 'systemd-journal' group can see all messages. Pass -q to\n      \
             turn off this notice."
        );
    } else {
        groups.push("systemd-journal".to_owned());
        strv_sort_uniq(&mut groups);
        log_notice!(
            "Hint: You are currently not seeing messages from {from}.\n      \
             Users in groups '{}' can see all messages.\n      \
             Pass -q to turn off this notice.",
            groups.join("', '")
        );
    }
    Ok(())
}

pub fn journal_access_blocked(j: &Journal) -> bool {
    j.error(Errno::EACCES).is_some()
}

/// Logs what went wrong when the files were opened. Fails if that leaves nothing to read.
pub fn journal_access_check_and_warn(j: &Journal, quiet: bool, want_other_users: bool) -> Result {
    if j.errors.is_empty() {
        if j.files.is_empty() && !quiet {
            log_notice!("No journal files were found.");
        }
        return Ok(());
    }

    let mut r = Ok(());
    if journal_access_blocked(j) {
        if !quiet {
            let _ = access_check_var_log_journal(want_other_users);
        }
        if j.files.is_empty() {
            log_error_errno_field!(
                Errno::EACCES,
                "No journal files were opened due to insufficient permissions."
            );
            r = Err(Errno::EACCES);
        }
    }

    for (e, path) in &j.errors {
        let path = path.as_deref().unwrap_or("(null)");
        match e {
            Errno::EACCES => {}
            Errno::ENODATA => {
                log_warning_errno_field!(
                    Errno::ENODATA,
                    "Journal file {path} is truncated, ignoring file."
                );
            }
            Errno::EPROTONOSUPPORT => log_warning!(
                "Journal file {path} uses an unsupported feature, ignoring file.\n\
                 Use SYSTEMD_LOG_LEVEL=debug journalctl --file={path} to see the details."
            ),
            Errno::EBADMSG => {
                log_warning_errno_field!(
                    Errno::EBADMSG,
                    "Journal file {path} corrupted, ignoring file."
                );
            }
            Errno::ETOOMANYREFS => {
                log_warning_errno_field!(
                    Errno::ETOOMANYREFS,
                    "Too many journal files (limit is at {JOURNAL_FILES_MAX}) in scope, ignoring file '{path}'."
                );
            }
            e => {
                log_warning_errno!(
                    e,
                    "An error was encountered while opening journal file or directory {path}, ignoring file"
                );
            }
        }
    }
    r
}

/// Without `LOCAL_ONLY` and the like: `flags` are added to those that a container needs.
pub fn journal_open_machine(machine: &str, flags: JournalFlags) -> Result<Journal> {
    if !geteuid().is_root() {
        // The descriptor that OpenMachineRootDirectory() returns belongs to users and groups of the container.
        log_error!("Using the --machine= switch requires root privileges.");
        return Err(Errno::EPERM);
    }

    let bus = Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to open system bus"))?;
    let reply = bus
        .call_method(
            Some("org.freedesktop.machine1"),
            "/org/freedesktop/machine1",
            Some("org.freedesktop.machine1.Manager"),
            "OpenMachineRootDirectory",
            &(machine,),
        )
        .map_err(|e| {
            log_error_errno_field!(
                e,
                "Failed to open root directory of machine '{machine}': {}",
                e.bus_error_message()
            );
            e.errno()
        })?;
    let fd: std::os::fd::BorrowedFd<'_> = reply
        .read()
        .map_err(|e| log_error_errno!(e, "Failed to parse bus message"))?;
    let fd = fd
        .try_clone_to_owned()
        .map_err(|e| log_error_errno!(e, "Failed to duplicate file descriptor"))?;

    sd_journal_open_directory_fd(fd, JournalFlags::OS_ROOT | flags)
        .map_err(|e| log_error_errno!(e, "Failed to open journal in machine '{machine}'"))
}
