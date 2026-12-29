//! `src/home/homectl-prompts.c`

use sd_basic::chase::{ChaseFlags, chase_and_access};
use sd_basic::errno::errno_is_privilege;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::parse_util::safe_atou;
use sd_basic::prompt_util::{Prompt, PromptFlags, prompt_loop};
use sd_basic::strv::strv_sort_uniq;
use sd_basic::terminal_util::{GetCompletionsFlags, ask_string_full, show_menu};
use sd_basic::user_util::{ValidUserFlags, valid_shell, valid_user_group_name};
use sd_basic::{
    Errno, Result, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_error_errno_field, log_info, log_notice, log_warning_errno,
};
use sd_userdb::user_record::disposition_bit;
use sd_userdb::userdb::{
    UserDBFlags, groupdb_all, groupdb_by_name, groupdb_iterator_get, userdb_by_name,
};
use sd_userdb::{UserDBMatch, UserDisposition};

/// All groups but those that belong to a regular user and have the user's name.
fn acquire_group_list() -> Result<Vec<String>> {
    let m = UserDBMatch {
        disposition_mask: disposition_bit(UserDisposition::Regular)
            | disposition_bit(UserDisposition::System),
        ..Default::default()
    };
    let user_match = UserDBMatch {
        disposition_mask: disposition_bit(UserDisposition::Regular),
        ..Default::default()
    };

    let mut iterator = match groupdb_all(Some(&m), UserDBFlags::SUPPRESS_SHADOW) {
        Ok(iterator) => iterator,
        Err(Errno::ENOLINK) => {
            log_debug_errno_field!(
                Errno::ENOLINK,
                "No groups found. (Didn't check via Varlink.)"
            );
            return Ok(Vec::new());
        }
        Err(Errno::ESRCH) => {
            log_debug_errno_field!(Errno::ESRCH, "No groups found.");
            return Ok(Vec::new());
        }
        Err(e) => return Err(log_debug_errno!(e, "Failed to enumerate groups, ignoring")),
    };

    let mut groups = Vec::new();
    loop {
        let gr = match groupdb_iterator_get(&mut iterator, Some(&m)) {
            Err(Errno::ESRCH) => break,
            r => r.map_err(|e| log_debug_errno!(e, "Failed to acquire next group"))?,
        };
        let name = gr.group_name.clone().unwrap_or_default();
        if gr.disposition() == Some(UserDisposition::Regular) {
            match userdb_by_name(&name, Some(&user_match), UserDBFlags::SUPPRESS_SHADOW) {
                Ok(ur) if ur.gid() == gr.gid => continue,
                Ok(_) | Err(Errno::ESRCH) => {}
                Err(e) => {
                    return Err(log_debug_errno!(
                        e,
                        "Failed to check if matching user exists for group '{name}'"
                    ));
                }
            }
        }
        groups.push(name);
    }
    groups.sort();
    Ok(groups)
}

pub fn prompt_groups(username: &str) -> Result<Vec<String>> {
    // Empty as long as they were not asked for.
    let mut available: Vec<String> = Vec::new();
    let mut groups: Vec<String> = Vec::new();
    loop {
        strv_sort_uniq(&mut groups);
        if !groups.is_empty() {
            log_info!("Currently selected groups: {}", groups.join(", "));
        }

        let mut completions = |_: &str, flags: GetCompletionsFlags| {
            if available.is_empty() {
                match acquire_group_list() {
                    Ok(l) => available = l,
                    Err(e) => {
                        log_debug_errno!(e, "Failed to enumerate available groups, ignoring");
                    }
                }
            }
            let mut l = available.clone();
            if !flags.contains(GetCompletionsFlags::PRESELECT) {
                l.push("list".into());
            }
            Ok(l)
        };
        let question = format!(
            "{} Please enter an auxiliary group for user {username} (empty to continue, \"list\" to list available groups): ",
            glyph(Glyph::Label)
        );
        let s = ask_string_full(None, Some(&mut completions), &question)
            .map_err(|e| log_error_errno!(e, "Failed to query user for auxiliary group"))?;

        if s.is_empty() {
            return Ok(groups);
        }

        if s == "list" {
            if available.is_empty() {
                match acquire_group_list() {
                    Ok(l) if l.is_empty() => {
                        log_notice!("Did not find any available groups");
                        continue;
                    }
                    Ok(l) => available = l,
                    Err(e) => {
                        log_warning_errno!(e, "Failed to enumerate available groups, ignoring");
                        continue;
                    }
                }
            }
            show_menu(&available, Some(3), Some(20), 60, None, true)
                .map_err(|e| log_error_errno!(e, "Failed to show menu"))?;
            println!();
            continue;
        }

        if !available.is_empty()
            && let Ok(u) = safe_atou(&s)
        {
            let Some(group) = (u as usize).checked_sub(1).and_then(|i| available.get(i)) else {
                log_error!("Specified entry number out of range.");
                continue;
            };
            log_info!("Selected '{group}'.");
            groups.push(group.clone());
            continue;
        }

        if !valid_user_group_name(&s, ValidUserFlags::empty()) {
            log_notice!("Specified group name is not a valid UNIX group name, try again: {s}");
            continue;
        }
        match groupdb_by_name(
            &s,
            None,
            UserDBFlags::SUPPRESS_SHADOW | UserDBFlags::EXCLUDE_DYNAMIC_USER,
        ) {
            Ok(_) => {}
            Err(Errno::ESRCH) => {
                log_notice!("Specified auxiliary group does not exist, try again: {s}");
                continue;
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to check if specified group '{s}' already exists"
                ));
            }
        }
        log_info!("Selected '{s}'.");
        groups.push(s);
    }
}

fn shell_is_ok(path: &str) -> Result<bool> {
    if !valid_shell(path) {
        log_error!("String '{path}' is not a valid path to a shell, refusing.");
        return Ok(false);
    }
    match chase_and_access(path, None, ChaseFlags::MUST_BE_REGULAR, libc::X_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => {
            log_error_errno_field!(Errno::ENOENT, "Shell '{path}' does not exist, try again.");
            Ok(false)
        }
        Err(e) if errno_is_privilege(e) => {
            log_error_errno_field!(e, "File '{path}' is not executable, try again.");
            Ok(false)
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to check if shell '{path}' exists and is executable"
        )),
    }
}

pub fn prompt_shell(username: &str) -> Result<Option<String>> {
    prompt_loop(Prompt {
        text: &format!("Please enter the shell to use for user {username}"),
        emoji: Some(Glyph::Shell),
        n_columns: Some(3),
        column_width: Some(20),
        is_valid: Some(&mut shell_is_ok),
        flags: PromptFlags::MAY_SKIP | PromptFlags::SILENT_VALIDATE,
        ..Default::default()
    })
}
