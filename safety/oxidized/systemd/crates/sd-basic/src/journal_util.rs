//! `src/shared/journal-util.c`, as far as it does not need a journal: explains to users why they
//! see less than they might expect.

use crate::acl_util::acl_search_groups;
use crate::fs_util::access_nofollow;
use crate::strv::strv_sort_uniq;
use crate::user_util::in_group;
use crate::{Errno, Result};

const JOURNAL_FILES_MAX: usize = 7168;

/// Says who may see all messages, unless the user is one of them.
fn access_check_var_log_journal(want_other_users: bool) -> Result {
    if nix::unistd::getuid().is_root() {
        return Ok(());
    }
    let is_member = in_group("systemd-journal").map_err(|e| {
        crate::log_error_errno!(
            e,
            "Failed to check if we are in the 'systemd-journal' group"
        )
    })?;
    if is_member {
        return Ok(());
    }

    // The default ACL of the directory usually applies to the files too.
    let dir = if access_nofollow("/run/log/journal", libc::F_OK).is_ok() {
        "/run/log/journal"
    } else {
        "/var/log/journal"
    };
    let (is_member, mut groups) = acl_search_groups(dir)
        .map_err(|e| crate::log_error_errno!(e, "Failed to search journal ACL"))?;
    if is_member {
        return Ok(());
    }

    let whose = if want_other_users {
        "other users and the system"
    } else {
        "the system"
    };
    if groups.is_empty() {
        crate::log_notice!(
            "Hint: You are currently not seeing messages from {whose}.\n      \
             Users in the 'systemd-journal' group can see all messages. Pass -q to\n      \
             turn off this notice."
        );
    } else {
        groups.push("systemd-journal".to_owned());
        strv_sort_uniq(&mut groups);
        crate::log_notice!(
            "Hint: You are currently not seeing messages from {whose}.\n      \
             Users in groups '{}' can see all messages.\n      \
             Pass -q to turn off this notice.",
            groups.join("', '")
        );
    }
    Ok(())
}

/// Takes the errors that opening the files of a journal had, by path.
pub fn journal_access_blocked(errors: &[(String, Errno)]) -> bool {
    errors.iter().any(|(_, e)| *e == Errno::EACCES)
}

/// Logs why files are missing. Fails with `EACCES` if that is why there are none at all.
pub fn journal_access_check_and_warn(
    errors: &[(String, Errno)],
    have_files: bool,
    quiet: bool,
    want_other_users: bool,
) -> Result {
    if errors.is_empty() {
        if !have_files && !quiet {
            crate::log_notice!("No journal files were found.");
        }
        return Ok(());
    }

    let mut r = Ok(());
    if journal_access_blocked(errors) {
        if !quiet {
            let _ = access_check_var_log_journal(want_other_users);
        }
        if !have_files {
            crate::log_error_errno_field!(
                Errno::EACCES,
                "No journal files were opened due to insufficient permissions."
            );
            r = Err(Errno::EACCES);
        }
    }
    for (path, e) in errors {
        match e {
            Errno::EACCES => {}
            Errno::ENODATA => {
                crate::log_warning_errno_field!(
                    Errno::ENODATA,
                    "Journal file {path} is truncated, ignoring file."
                );
            }
            Errno::EPROTONOSUPPORT => crate::log_warning!(
                "Journal file {path} uses an unsupported feature, ignoring file.\n\
                 Use SYSTEMD_LOG_LEVEL=debug journalctl --file={path} to see the details."
            ),
            Errno::EBADMSG => {
                crate::log_warning_errno_field!(
                    Errno::EBADMSG,
                    "Journal file {path} corrupted, ignoring file."
                );
            }
            Errno::ETOOMANYREFS => {
                crate::log_warning_errno_field!(
                    Errno::ETOOMANYREFS,
                    "Too many journal files (limit is at {JOURNAL_FILES_MAX}) in scope, ignoring file '{path}'."
                );
            }
            _ => {
                crate::log_warning_errno!(
                    e,
                    "An error was encountered while opening journal file or directory {path}, ignoring file"
                );
            }
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lack_of_access_is_fatal() {
        let errors = |list: &[Errno]| {
            list.iter()
                .map(|e| ("/x".to_owned(), *e))
                .collect::<Vec<_>>()
        };
        let check = |list: &[Errno], have_files| {
            journal_access_check_and_warn(&errors(list), have_files, true, false)
        };
        assert_eq!(check(&[], false), Ok(()));
        assert_eq!(
            check(&[Errno::EBADMSG, Errno::EACCES], false),
            Err(Errno::EACCES)
        );
        assert_eq!(check(&[Errno::EACCES], true), Ok(()));
        assert_eq!(check(&[Errno::ENODATA, Errno::EIO], false), Ok(()));
    }
}
