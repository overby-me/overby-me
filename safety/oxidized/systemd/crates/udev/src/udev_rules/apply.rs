//! From [`UdevRules`] and a uevent to what is to be done about the device.

use std::fmt;
use std::fs::File;
use std::io::BufReader;
use std::os::fd::AsFd;

use nix::dir::Dir;
use nix::fcntl::{AT_FDCWD, AtFlags, OFlag};
use nix::sys::stat::{Mode, stat};
use nix::unistd::{AccessFlags, faccessat};
use sd_basic::architecture::uname_architecture;
use sd_basic::chase::ChaseFlags;
use sd_basic::confidential_virt::detect_confidential_virtualization;
use sd_basic::dirent_util::read_entries_all;
use sd_basic::errno::{errno_is_device_absent, errno_is_privilege};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::glob_util::fnmatch;
use sd_basic::log::{Cause, LOG_DEBUG, LOG_INFO, log_set_max_level};
use sd_basic::parse_util::parse_mode;
use sd_basic::path_util::{path_is_absolute, path_join};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key_optional};
use sd_basic::sd_messages::SD_MESSAGE_SYSTEM_ACCOUNT_REQUIRED;
use sd_basic::socket_util::ifname_valid_char;
use sd_basic::stat_util::{MODE_INVALID, fd_verify_regular, verify_regular_at};
use sd_basic::string_util::{NEWLINE, WHITESPACE, delete_trailing_chars, strna, strstrip};
use sd_basic::strv::strv_split_newlines_full;
use sd_basic::sysctl_util::{sysctl_normalize, sysctl_read, sysctl_write};
use sd_basic::syslog_util::log_level_to_string_alloc;
use sd_basic::uid_classification::{gid_is_system, uid_is_system};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, strerror_group, strerror_user};
use sd_basic::virt::detect_virtualization;
use sd_basic::{Errno, Result, log_struct, log_warning_errno};
use sd_device::{
    Device, DeviceAction, log_device_info, log_device_internal, log_device_uevent,
    udev_replace_chars,
};
use sd_net_shared::netif_naming_scheme::{NamingSchemeFlags, naming_scheme_has};

use super::parse::{resolve_group, resolve_user};
use super::{
    ERROR, LineType, MatchKind, Operator, SubstituteType, TokenData, TokenType, UdevRuleFile,
    UdevRuleLine, UdevRuleToken, UdevRules, WARNING,
};
use crate::udev_builtin::{udev_builtin_name, udev_builtin_run, udev_builtin_run_once};
use crate::udev_def::{
    EventMode, UDEV_LINE_SIZE, UDEV_NAME_SIZE, UDEV_PATH_SIZE, UdevRuleEscapeType,
};
use crate::udev_dump::{dump_event, event_cache_written_sysattr, event_cache_written_sysctl};
use crate::udev_event::{RunCommand, UdevEvent};
use crate::udev_format::{
    UDEV_ALLOWED_CHARS_INPUT, into_string, udev_event_apply_format, udev_resolve_subsys_kernel,
    udev_resolve_subsys_kernel_value,
};
use crate::udev_node::static_node_apply_permissions;
use crate::udev_spawn::udev_event_spawn;
use crate::udev_trace::device_trace_point;

/// A token and where it comes from.
#[derive(Clone, Copy)]
struct Token<'a> {
    file: &'a UdevRuleFile,
    line: &'a UdevRuleLine,
    token: &'a UdevRuleToken,
}

impl std::ops::Deref for Token<'_> {
    type Target = UdevRuleToken;

    fn deref(&self) -> &UdevRuleToken {
        self.token
    }
}

impl Token<'_> {
    /// Whether the operator is satisfied by a value that matches or not.
    fn passes(&self, is_match: bool) -> bool {
        (self.op == Operator::Match) == is_match
    }

    /// The device that messages are about.
    fn device<'e>(&self, event: &'e UdevEvent) -> Option<&'e Device> {
        if self.r#type.is_for_parents() {
            event.dev_parent.as_ref()
        } else {
            Some(&event.dev)
        }
    }
}

fn log_event(
    token: Token,
    event: &UdevEvent,
    level: i32,
    error: impl Into<Cause>,
    message: fmt::Arguments<'_>,
) {
    log_device_internal(
        token.device(event),
        level,
        error,
        (file!(), line!(), module_path!()),
        format_args!(
            "{}:{} {}: {message}",
            token.file.filename, token.line.line_number, token.token_str
        ),
    );
}

fn log_event_line(
    event: &UdevEvent,
    file: &UdevRuleFile,
    line: &UdevRuleLine,
    message: fmt::Arguments<'_>,
) {
    if event.trace {
        log_device_internal(
            Some(&event.dev),
            LOG_DEBUG,
            None,
            (file!(), line!(), module_path!()),
            format_args!("{}:{} {message}", file.filename, line.line_number),
        );
    }
}

macro_rules! log_event_debug {
    ($event:expr, $token:expr, $($arg:tt)+) => {
        log_event($token, &*$event, LOG_DEBUG, None, format_args!($($arg)+))
    };
}

macro_rules! log_event_trace {
    ($event:expr, $token:expr, $($arg:tt)+) => {
        if $event.trace {
            log_event($token, &*$event, LOG_DEBUG, None, format_args!($($arg)+));
        }
    };
}

macro_rules! log_event_warning {
    ($event:expr, $token:expr, $($arg:tt)+) => {
        log_event($token, &*$event, WARNING, None, format_args!($($arg)+))
    };
}

macro_rules! log_event_debug_errno {
    ($event:expr, $token:expr, $error:expr, $($arg:tt)+) => {
        log_event($token, &*$event, LOG_DEBUG, Some($error), format_args!($($arg)+))
    };
}

macro_rules! log_event_warning_errno {
    ($event:expr, $token:expr, $error:expr, $($arg:tt)+) => {
        log_event($token, &*$event, WARNING, Some($error), format_args!($($arg)+))
    };
}

macro_rules! log_event_error_errno {
    ($event:expr, $token:expr, $error:expr, $($arg:tt)+) => {{
        let error: Errno = $error;
        log_event($token, &*$event, ERROR, Some(error), format_args!($($arg)+));
        error
    }};
}

fn log_event_result(event: &UdevEvent, token: Token, result: bool) -> bool {
    log_event_trace!(event, token, "{}", if result { "PASS" } else { "FAIL" });
    result
}

fn log_event_done(event: &UdevEvent, token: Token) {
    log_event_trace!(event, token, "DONE");
}

fn log_event_final_set(event: &UdevEvent, token: Token) {
    let what = if token.op == Operator::Remove {
        "modification"
    } else {
        "assignment"
    };
    log_event_trace!(
        event,
        token,
        "Already assigned final value, ignoring further {what}."
    );
}

fn log_not_a_system_account(event: &UdevEvent, token: Token, kind: &str, name: &str) {
    let sysname = token
        .device(event)
        .and_then(|d| d.sysname().ok())
        .unwrap_or_default();
    log_struct!(
        WARNING,
        ["MESSAGE_ID" => SD_MESSAGE_SYSTEM_ACCOUNT_REQUIRED, "DEVICE" => sysname],
        "{}:{} {}:{} {name} configured to own a device node is not a system {kind}. \
         Support for device node ownership by non-system accounts is deprecated and will be removed in the future.",
        token.file.filename,
        token.line.line_number,
        token.token_str,
        if kind == "user" { "User" } else { "Group" }
    );
}

/// `None` if the result does not fit into `size` bytes, which was logged then.
fn apply_format(
    event: &UdevEvent,
    token: Token,
    format: &str,
    size: usize,
    replace_whitespace: bool,
    what: &str,
) -> Option<String> {
    let (result, truncated) = udev_event_apply_format(event, format, size, replace_whitespace);
    if truncated {
        if token.r#type.is_match() {
            log_event_debug!(
                event,
                token,
                "The {what} is truncated while substituting into \"{format}\", assuming the token fails."
            );
        } else {
            log_event_warning!(
                event,
                token,
                "The {what} is truncated while substituting into \"{format}\", refusing to apply the token."
            );
        }
        return None;
    }
    if event.trace && format != result {
        log_event_debug!(
            event,
            token,
            "Format substitution: \"{format}\" -> \"{result}\""
        );
    }
    Some(result)
}

fn apply_format_value(event: &UdevEvent, token: Token, size: usize, what: &str) -> Option<String> {
    apply_format(event, token, &token.token.value, size, false, what)
}

fn apply_format_attr(event: &UdevEvent, token: Token, size: usize, what: &str) -> Option<String> {
    apply_format(event, token, token.token.attribute(), size, false, what)
}

fn token_match_string(event: &UdevEvent, token: Token, s: Option<&str>, log_result: bool) -> bool {
    let s = s.unwrap_or_default();
    let Some(kind) = token.match_type.kind else {
        return false;
    };
    let ci = token.match_type.case_insensitive;
    let is_same = |a: &str| {
        if ci {
            a.eq_ignore_ascii_case(s)
        } else {
            a == s
        }
    };
    let is_glob_match = |a: &str| fnmatch(a, s, if ci { libc::FNM_CASEFOLD } else { 0 });
    let any = |f: &dyn Fn(&str) -> bool| token.token.alternatives.iter().any(|a| f(a));

    let is_match = match kind {
        MatchKind::Empty => s.is_empty(),
        MatchKind::Subsystem => ["subsystem", "class", "bus"].into_iter().any(is_same),
        MatchKind::PlainWithEmpty | MatchKind::GlobWithEmpty if s.is_empty() => true,
        MatchKind::Plain | MatchKind::PlainWithEmpty => any(&is_same),
        MatchKind::Glob | MatchKind::GlobWithEmpty => any(&is_glob_match),
    };
    let result = token.passes(is_match);

    if event.trace {
        let end = match (log_result, result) {
            (false, _) => ".",
            (true, true) => ": PASS",
            (true, false) => ": FAIL",
        };
        match kind {
            MatchKind::Empty => {
                log_event_debug!(
                    event,
                    token,
                    "String \"{s}\" is{} empty{end}",
                    if is_match { "" } else { " not" }
                );
            }
            MatchKind::Subsystem => log_event_debug!(
                event,
                token,
                "String \"{s}\" matches {} of \"subsystem\", \"class\", or \"bus\"{end}",
                if is_match { "one" } else { "neither" }
            ),
            _ => {
                let empty = matches!(kind, MatchKind::PlainWithEmpty | MatchKind::GlobWithEmpty);
                let list: Vec<String> = empty
                    .then(|| "\"\"".to_owned())
                    .into_iter()
                    .chain(token.token.alternatives.iter().map(|a| format!("\"{a}\"")))
                    .collect();
                let what = match (is_match, list.len() > 1) {
                    (true, true) => "matches one of",
                    (true, false) => "matches",
                    (false, true) => "matches neither of",
                    (false, false) => "does not match",
                };
                log_event_debug!(
                    event,
                    token,
                    "String \"{s}\" {what} {}{end}",
                    list.join(", ")
                );
            }
        }
    }
    result
}

fn trim_end(s: &str) -> &str {
    delete_trailing_chars(s, WHITESPACE)
}

/// The start of `s` that fits into a buffer of `size` bytes.
fn limited(s: &str, size: usize) -> &str {
    let end = (0..=s.len().min(size - 1))
        .rev()
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(0);
    &s[..end]
}

fn token_match_attr(event: &UdevEvent, token: Token, dev: &Device) -> bool {
    let trim = token.match_type.remove_trailing_whitespace;
    let name = token.token.attribute();

    if token.attr_subst_type == Some(SubstituteType::Subsys) {
        return match udev_resolve_subsys_kernel_value(name, UDEV_NAME_SIZE) {
            Err(e) => {
                if event.trace {
                    log_event_debug_errno!(event, token, e, "Cannot read sysfs attribute");
                }
                false
            }
            Ok(value) => {
                let value = into_string(value);
                token_match_string(
                    event,
                    token,
                    Some(if trim { trim_end(&value) } else { &value }),
                    true,
                )
            }
        };
    }

    let formatted;
    let mut name = name;
    let mut shown = String::new();
    if token.attr_subst_type == Some(SubstituteType::Format) {
        let Some(n) = apply_format_attr(event, token, UDEV_NAME_SIZE, "sysfs attribute name")
        else {
            return false;
        };
        formatted = n;
        name = &formatted;
        shown = format!(" \"{name}\"");
    }
    match dev.sysattr_value(name) {
        Err(e) => {
            if event.trace {
                log_event_debug_errno!(event, token, e, "Cannot read sysfs attribute{shown}");
            }
            false
        }
        Ok(value) => {
            // Whitespace at the end only counts if the rule has some.
            let value = if trim {
                trim_end(limited(&value, UDEV_NAME_SIZE))
            } else {
                &value
            };
            token_match_string(event, token, Some(value), true)
        }
    }
}

/// Key and value of a line `KEY=value`, where the value may be quoted. `None` for comments and empty lines.
fn get_property_from_string(line: &str) -> Result<Option<(&str, &str)>> {
    let line = line.trim_start_matches(|c| WHITESPACE.contains(c));
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (key, value) = line.split_once('=').ok_or(Errno::EINVAL)?;
    let (key, value) = (strstrip(key), strstrip(value));
    if key.is_empty() || value.is_empty() {
        return Err(Errno::EINVAL);
    }
    let value = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => value[1..].strip_suffix(quote).ok_or(Errno::EINVAL)?,
        _ => value,
    };
    Ok(Some((key, value)))
}

/// Replaces the first `/*/` in the path by the first directory entry that has the rest of the path.
fn attr_subst_subdir(path: &str) -> Result<String> {
    let Some((head, tail)) = path.split_once("/*/") else {
        return Ok(path.to_owned());
    };
    let mut dir = Dir::open(
        format!("{head}/").as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    for entry in read_entries_all(&mut dir)? {
        let Some(name) = entry.name().filter(|n| !n.starts_with('.')) else {
            continue;
        };
        let rest = format!("{name}/{tail}");
        if head.len() + 1 + rest.len() < UDEV_PATH_SIZE
            && faccessat(&dir, rest.as_str(), AccessFlags::F_OK, AtFlags::empty()).is_ok()
        {
            return Ok(format!("{head}/{rest}"));
        }
    }
    Err(Errno::ENOENT)
}

/// Returns how many characters were replaced.
fn udev_replace_ifname_strict(s: &mut [u8]) -> usize {
    let mut replaced = 0;
    for b in s.iter_mut().filter(|b| !ifname_valid_char(**b)) {
        *b = b'_';
        replaced += 1;
    }
    replaced
}

fn udev_replace_ifname(event: &UdevEvent, token: Token, s: String) -> String {
    let mut buf = s.into_bytes();
    let count = if naming_scheme_has(NamingSchemeFlags::REPLACE_STRICTLY) {
        udev_replace_ifname_strict(&mut buf)
    } else {
        udev_replace_chars(&mut buf, "/")
    };
    let s = into_string(buf);
    if count > 0 {
        log_event_trace!(
            event,
            token,
            "Replaced {count} character(s) from network interface name, results to \"{s}\""
        );
    }
    s
}

fn udev_replace_chars_and_log(
    event: &UdevEvent,
    token: Token,
    mut buf: Vec<u8>,
    allow: &str,
    what: &str,
) -> String {
    let count = udev_replace_chars(&mut buf, allow);
    let s = into_string(buf);
    if count > 0 {
        log_event_trace!(
            event,
            token,
            "Replaced {count} character(s) from {what}, results to \"{s}\""
        );
    }
    s
}

fn import_property(event: &UdevEvent, token: Token, key: &str, value: &str) -> bool {
    match event.dev.add_property(key, Some(value)) {
        Err(e) => {
            log_event_warning_errno!(
                event,
                token,
                e,
                "Failed to import property \"{key}={value}\", ignoring"
            );
            false
        }
        Ok(()) => {
            log_event_trace!(event, token, "Imported property \"{key}={value}\".");
            true
        }
    }
}

fn import_line(event: &UdevEvent, token: Token, line: &str, source: &str) {
    match get_property_from_string(line) {
        Ok(None) => {}
        Ok(Some((key, value))) => {
            import_property(event, token, key, value);
        }
        Err(e) => {
            // C splits the line in place, and shows what is left of it.
            let source = match source.split_once('=') {
                Some((key, _)) => delete_trailing_chars(key, WHITESPACE),
                None => source,
            };
            log_event_debug_errno!(
                event,
                token,
                e,
                "Failed to parse key and value from \"{source}\", ignoring"
            );
        }
    }
}

/// What a program wrote, as C reads it: up to the first NUL.
fn until_nul(mut output: Vec<u8>) -> Vec<u8> {
    output.truncate(output.iter().position(|b| *b == 0).unwrap_or(output.len()));
    output
}

/// An error is one that ends the processing of the event.
fn match_test(event: &UdevEvent, token: Token, dev: &Device) -> Result<bool> {
    let TokenData::TestMode(mode) = token.token.data else {
        return Ok(false);
    };
    let Some(mut path) = apply_format_value(event, token, UDEV_PATH_SIZE, "file name") else {
        return Ok(false);
    };
    if !path_is_absolute(&path) {
        path = match udev_resolve_subsys_kernel(&path, UDEV_PATH_SIZE) {
            Ok(p) => p,
            Err(_) => {
                let p = format!("{}/{path}", dev.syspath());
                if p.len() >= UDEV_PATH_SIZE {
                    return Ok(log_event_result(event, token, false));
                }
                p
            }
        };
    }

    path = match attr_subst_subdir(&path) {
        Err(Errno::ENOENT) => return Ok(log_event_result(event, token, token.passes(false))),
        r => r.map_err(|e| {
            log_event_error_errno!(
                event,
                token,
                e,
                "Failed to test for the existence of \"{path}\""
            )
        })?,
    };
    let is_match = match stat(path.as_str()) {
        Err(e) => {
            if e != Errno::ENOENT {
                log_event_warning_errno!(event, token, e, "Failed to stat \"{path}\", ignoring");
            }
            false
        }
        Ok(st) => mode.is_none_or(|mode| st.st_mode & mode > 0),
    };
    Ok(log_event_result(event, token, token.passes(is_match)))
}

/// The output of the program, `None` if it could not be run or failed.
fn run_program(
    event: &UdevEvent,
    token: Token,
    cmd: &str,
    ignoring: &str,
) -> Option<(Vec<u8>, bool)> {
    match udev_event_spawn(event, true, cmd, Some(UDEV_LINE_SIZE)) {
        Err(e) => {
            log_event_warning_errno!(event, token, e, "Failed to execute \"{cmd}\"{ignoring}");
            None
        }
        Ok(r) if r.status != 0 => {
            log_event_debug!(
                event,
                token,
                "Command \"{cmd}\" returned {} (error){ignoring}",
                r.status
            );
            None
        }
        Ok(r) => Some((until_nul(r.output), r.truncated)),
    }
}

fn match_program(event: &mut UdevEvent, token: Token) -> bool {
    event.program_result = None;
    let Some(cmd) = apply_format_value(event, token, UDEV_LINE_SIZE, "command") else {
        return false;
    };
    log_event_debug!(event, token, "Running command \"{cmd}\"");
    let Some((mut output, _)) = run_program(event, token, &cmd, "") else {
        return log_event_result(event, token, token.passes(false));
    };
    while output.pop_if(|b| *b == b'\n').is_some() {}
    let result = udev_replace_chars_and_log(
        event,
        token,
        output,
        UDEV_ALLOWED_CHARS_INPUT,
        "command output",
    );
    event.program_result = Some(result);
    log_event_result(event, token, token.passes(true))
}

fn import_file(event: &UdevEvent, token: Token) -> Result<bool> {
    let Some(path) = apply_format_value(event, token, UDEV_PATH_SIZE, "file name to be imported")
    else {
        return Ok(false);
    };
    log_event_debug!(event, token, "Importing properties from \"{path}\"");
    let mut f = match nix::fcntl::open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(f) => BufReader::new(File::from(f)),
        Err(Errno::ENOENT) => return Ok(log_event_result(event, token, token.passes(false))),
        Err(e) => {
            return Err(log_event_error_errno!(
                event,
                token,
                e,
                "Failed to open \"{path}\""
            ));
        }
    };
    loop {
        match read_line(&mut f, LONG_LINE_MAX) {
            Err(e) => {
                log_event_debug_errno!(event, token, e, "Failed to read \"{path}\", ignoring");
                return Ok(log_event_result(event, token, token.passes(false)));
            }
            Ok(None) => return Ok(log_event_result(event, token, token.passes(true))),
            Ok(Some(line)) => import_line(event, token, &line, &line),
        }
    }
}

fn import_program(event: &UdevEvent, token: Token) -> bool {
    let Some(cmd) = apply_format_value(event, token, UDEV_LINE_SIZE, "command") else {
        return false;
    };
    log_event_debug!(
        event,
        token,
        "Importing properties from results of \"{cmd}\""
    );
    let Some((mut output, truncated)) = run_program(event, token, &cmd, ", ignoring") else {
        return log_event_result(event, token, token.passes(false));
    };
    if truncated {
        log_event_debug!(
            event,
            token,
            "Result of \"{cmd}\" is too long and truncated, ignoring the last line of the result."
        );
        output.truncate(
            output
                .iter()
                .rposition(|b| NEWLINE.as_bytes().contains(b))
                .unwrap_or(0),
        );
    }
    match strv_split_newlines_full(
        &String::from_utf8_lossy(&output),
        ExtractFlags::RETAIN_ESCAPE,
    ) {
        Err(e) => {
            log_event_warning_errno!(
                event,
                token,
                e,
                "Failed to extract lines from result of command \"{cmd}\", ignoring"
            );
            return log_event_result(event, token, false);
        }
        Ok(lines) => lines
            .iter()
            .for_each(|line| import_line(event, token, line, line)),
    }
    log_event_result(event, token, token.passes(true))
}

fn import_builtin(event: &mut UdevEvent, token: Token) -> bool {
    let TokenData::Builtin(cmd) = token.token.data else {
        return false;
    };
    let mask = cmd.reload_flag().bits();
    if udev_builtin_run_once(cmd) {
        if event.builtin_run & mask != 0 {
            log_event_debug!(
                event,
                token,
                "Builtin command \"{}\" has already run, skipping.",
                udev_builtin_name(cmd)
            );
            // The result of the earlier run.
            return log_event_result(event, token, token.passes(event.builtin_ret & mask == 0));
        }
        event.builtin_run |= mask;
    }

    let Some(command) = apply_format_value(event, token, UDEV_LINE_SIZE, "builtin command") else {
        return false;
    };
    log_event_debug!(
        event,
        token,
        "Importing properties from results of builtin command \"{command}\"."
    );
    let r = udev_builtin_run(event, cmd, &command);
    if let Err(e) = r {
        log_event_debug_errno!(event, token, e, "Failed to run builtin \"{command}\"");
        event.builtin_ret |= mask;
    }
    log_event_result(event, token, token.passes(r.is_ok()))
}

fn import_db(event: &UdevEvent, token: Token) -> Result<bool> {
    let key = &token.token.value;
    let value = match event
        .dev_db_clone
        .as_ref()
        .map_or(Err(Errno::ENOENT), |d| d.property_value(key))
    {
        Err(Errno::ENOENT) => return Ok(log_event_result(event, token, token.passes(false))),
        r => r.map_err(|e| {
            log_event_error_errno!(
                event,
                token,
                e,
                "Failed to get property \"{key}\" from database"
            )
        })?,
    };
    import_property(event, token, key, &value);
    Ok(log_event_result(event, token, token.passes(true)))
}

fn import_cmdline(event: &UdevEvent, token: Token) -> Result<bool> {
    let key = &token.token.value;
    let value = proc_cmdline_get_key_optional(key, ProcCmdlineFlags::empty()).map_err(|e| {
        log_event_error_errno!(
            event,
            token,
            e,
            "Failed to read \"{key}\" option from /proc/cmdline"
        )
    })?;
    let Some(value) = value else {
        return Ok(log_event_result(event, token, token.passes(false)));
    };
    import_property(event, token, key, value.as_deref().unwrap_or("1"));
    Ok(log_event_result(event, token, token.passes(true)))
}

fn import_parent(event: &UdevEvent, token: Token) -> Result<bool> {
    let Some(pattern) = apply_format_value(event, token, UDEV_PATH_SIZE, "property name") else {
        return Ok(false);
    };
    let parent = match event.dev.parent() {
        Err(e) if errno_is_device_absent(e) => {
            return Ok(log_event_result(event, token, token.passes(false)));
        }
        r => {
            r.map_err(|e| log_event_error_errno!(event, token, e, "Failed to get parent device"))?
        }
    };
    let mut have = false;
    for (key, value) in parent.properties() {
        if fnmatch(&pattern, &key, 0) {
            have |= import_property(event, token, &key, &value);
        }
    }
    Ok(log_event_result(event, token, token.passes(have)))
}

fn assign_log_level(event: &mut UdevEvent, token: Token) {
    let TokenData::Int(level) = token.token.data else {
        return;
    };
    let level = if level < 0 {
        event.default_log_level
    } else {
        level
    };
    let is_worker = event.event_mode == EventMode::UdevWorker;
    if is_worker {
        log_set_max_level(level);
    } else {
        let level = log_level_to_string_alloc(level).ok();
        log_event_debug!(
            event,
            token,
            "Running in test mode, skipping changing maximum log level to {}.",
            strna(level.as_deref())
        );
    }
    if level == LOG_DEBUG && !event.log_level_was_debug {
        // What was not logged so far.
        if is_worker {
            log_device_uevent(
                &event.dev,
                "The log level is changed to 'debug' while processing device",
            );
        }
        event.log_level_was_debug = true;
    }
    log_event_done(event, token);
}

fn assign_owner(event: &mut UdevEvent, token: Token) {
    let Some(owner) = apply_format_value(event, token, UDEV_NAME_SIZE, "user name") else {
        return;
    };
    match resolve_user(&owner) {
        Err(e) => log_event(
            token,
            event,
            ERROR,
            Cause::Field(e),
            format_args!(
                "Failed to resolve user \"{owner}\", ignoring: {}",
                strerror_user(e)
            ),
        ),
        Ok(uid) => {
            if !uid_is_system(uid) {
                log_not_a_system_account(event, token, "user", &owner);
            }
            event.uid = uid;
            log_event_debug!(event, token, "Set owner: {owner}({uid})");
        }
    }
}

fn assign_group(event: &mut UdevEvent, token: Token) {
    let Some(group) = apply_format_value(event, token, UDEV_NAME_SIZE, "group name") else {
        return;
    };
    match resolve_group(&group) {
        Err(e) => log_event(
            token,
            event,
            ERROR,
            Cause::Field(e),
            format_args!(
                "Failed to resolve group \"{group}\", ignoring: {}",
                strerror_group(e)
            ),
        ),
        Ok(gid) => {
            if !gid_is_system(gid) {
                log_not_a_system_account(event, token, "group", &group);
            }
            event.gid = gid;
            log_event_debug!(event, token, "Set group: {group}({gid})");
        }
    }
}

/// `%#o`, which does not put a zero in front of a zero.
fn format_mode(mode: libc::mode_t) -> String {
    if mode == 0 {
        "0".to_owned()
    } else {
        format!("0{mode:o}")
    }
}

fn assign_mode(event: &mut UdevEvent, token: Token) {
    let Some(mode) = apply_format_value(event, token, UDEV_NAME_SIZE, "mode") else {
        return;
    };
    match parse_mode(&mode) {
        Err(e) => {
            log_event_error_errno!(event, token, e, "Failed to parse mode \"{mode}\", ignoring");
        }
        Ok(mode) => {
            event.mode = mode;
            log_event_debug!(event, token, "Set mode: {}", format_mode(mode));
        }
    }
}

fn assign_seclabel(event: &mut UdevEvent, token: Token) -> Result {
    let name = token.token.attribute();
    let Some(label) = apply_format_value(event, token, UDEV_LINE_SIZE, "security label") else {
        return Ok(());
    };
    let label = if label.is_empty() {
        token.token.value.clone()
    } else {
        label
    };
    if token.op == Operator::Assign {
        event.seclabel_list.clear();
    }
    if event.seclabel_list.contains_key(name) {
        return Err(log_event_error_errno!(
            event,
            token,
            Errno::EEXIST,
            "Failed to store security label \"{name}={label}\""
        ));
    }
    log_event_debug!(event, token, "Set security label: {name}={label}");
    event.seclabel_list.insert(name.to_owned(), label);
    Ok(())
}

fn assign_env(event: &UdevEvent, token: Token) -> Result {
    let name = token.token.attribute();
    if token.token.value.is_empty() {
        if token.op == Operator::Add {
            log_event_done(event, token);
            return Ok(());
        }
        event.dev.add_property(name, None).map_err(|e| {
            log_event_error_errno!(event, token, e, "Failed to remove property \"{name}\"")
        })?;
        log_event_trace!(event, token, "Removed property \"{name}\".");
        return Ok(());
    }

    let mut value = String::new();
    if token.op == Operator::Add
        && let Ok(old) = event.property_value_with_fallback(name)
    {
        value = old + " ";
        if value.len() >= UDEV_NAME_SIZE {
            log_event_warning!(
                event,
                token,
                "The buffer for the property is full, refusing to append new property \"{name}={}\".",
                token.token.value
            );
            return Ok(());
        }
    }

    let Some(mut new) =
        apply_format_value(event, token, UDEV_NAME_SIZE - value.len(), "property value")
    else {
        return Ok(());
    };
    if event.esc == UdevRuleEscapeType::Replace {
        new = udev_replace_chars_and_log(event, token, new.into_bytes(), "", "property value");
    }
    value += &new;
    match event.dev.add_property(name, Some(&value)) {
        Err(e) => {
            log_event_warning_errno!(
                event,
                token,
                e,
                "Failed to set property \"{name}={value}\", ignoring"
            )
        }
        Ok(()) => log_event_trace!(event, token, "Set property \"{name}={value}\"."),
    }
    Ok(())
}

fn assign_tag(event: &UdevEvent, token: Token) {
    let dev = &event.dev;
    let Some(tag) = apply_format_value(event, token, UDEV_PATH_SIZE, "tag name") else {
        return;
    };
    if token.op == Operator::Remove {
        dev.remove_tag(&tag);
        log_event_trace!(event, token, "Removed tag \"{tag}\".");
        return;
    }
    let is_assign = token.op == Operator::Assign;
    if is_assign && let Err(e) = dev.cleanup_tags(event.dev_db_clone.as_ref()) {
        log_event_warning_errno!(
            event,
            token,
            e,
            "Failed to clear previously assigned tags, ignoring"
        );
    }
    match dev.add_tag(&tag, true) {
        Err(e) => log_event_warning_errno!(
            event,
            token,
            e,
            "Failed to {} tag \"{tag}\", ignoring",
            if is_assign { "set" } else { "add" }
        ),
        Ok(()) => {
            log_event_trace!(
                event,
                token,
                "{} tag \"{tag}\".",
                if is_assign { "Set" } else { "Added" }
            )
        }
    }
}

fn assign_name(event: &mut UdevEvent, token: Token) {
    if event.dev.ifindex().is_err() {
        log_event_warning!(
            event,
            token,
            "Only network interfaces can be renamed, ignoring."
        );
        return;
    }
    let Some(mut name) = apply_format_value(event, token, UDEV_PATH_SIZE, "network interface name")
    else {
        return;
    };
    if event.esc != UdevRuleEscapeType::None {
        name = udev_replace_ifname(event, token, name);
    }
    log_event_debug!(event, token, "Set network interface name: {name}");
    event.name = Some(name);
}

fn assign_devlink(event: &mut UdevEvent, token: Token) {
    let dev = event.dev.clone();
    if dev.devnum().is_err() {
        log_event_debug!(
            event,
            token,
            "Device does not have device node, ignoring to manage device node symlink."
        );
        return;
    }
    if token.op == Operator::AssignFinal {
        event.devlink_final = true;
    }
    if matches!(token.op, Operator::Assign | Operator::AssignFinal) {
        dev.cleanup_devlinks();
    }

    let replace_whitespace = event.esc != UdevRuleEscapeType::None;
    let value = &token.token.value;
    let Some(mut links) = apply_format(
        event,
        token,
        value,
        UDEV_PATH_SIZE,
        replace_whitespace,
        "symbolic link path",
    ) else {
        return;
    };
    // Unless told otherwise there may be several links separated by spaces.
    let allow = match event.esc {
        UdevRuleEscapeType::Unset => Some("/ "),
        UdevRuleEscapeType::Replace => Some("/"),
        UdevRuleEscapeType::None => None,
    };
    if let Some(allow) = allow {
        links = udev_replace_chars_and_log(
            event,
            token,
            links.into_bytes(),
            allow,
            "device node symlink",
        );
    }

    let mut p = Some(links.as_str());
    loop {
        let path = match extract_first_word(&mut p, None, ExtractFlags::RETAIN_ESCAPE) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to extract first path in device node symlinks, ignoring"
                );
                return;
            }
            Ok(None) => return,
            Ok(Some(path)) => path,
        };
        if token.op == Operator::Remove {
            match dev.remove_devlink(&path) {
                Err(e) => log_event_warning_errno!(
                    event,
                    token,
                    e,
                    "Failed to remove device node symlink \"{path}\", ignoring"
                ),
                Ok(true) => {
                    log_event_debug!(event, token, "Removed device node symlink \"{path}\"")
                }
                Ok(false) => {}
            }
        } else {
            match dev.add_devlink(&path) {
                Err(e) => log_event_warning_errno!(
                    event,
                    token,
                    e,
                    "Failed to add device node symlink \"{path}\", ignoring"
                ),
                Ok(true) => log_event_debug!(event, token, "Added device node symlink \"{path}\"."),
                Ok(false) => {}
            }
        }
    }
}

fn assign_attr(event: &mut UdevEvent, token: Token) {
    let dev = event.dev.clone();
    let key = token.token.attribute();

    // Either "[SUBSYSTEM/KERNEL]ATTRIBUTE", or an attribute of the device whose path may have a '*' in it.
    let path = match udev_resolve_subsys_kernel(key, UDEV_PATH_SIZE) {
        Ok(path) => path,
        Err(e) if errno_is_device_absent(e) => {
            log_event_warning_errno!(
                event,
                token,
                e,
                "Failed to resolve sysfs attribute \"{key}\", ignoring"
            );
            return;
        }
        Err(_) => {
            let path = format!("{}/{key}", dev.syspath());
            if path.len() >= UDEV_PATH_SIZE {
                log_event_warning!(
                    event,
                    token,
                    "The path to the attribute \"{path}\" is too long, refusing to set the attribute."
                );
                return;
            }
            match attr_subst_subdir(&path) {
                Ok(path) => path,
                Err(e) => {
                    log_event_error_errno!(
                        event,
                        token,
                        e,
                        "Could not find file matches \"{path}\", ignoring"
                    );
                    return;
                }
            }
        }
    };

    // Relative to the device again. This also makes sure that it is inside of sysfs.
    let (resolved, fd) = match dev.chase(&path, ChaseFlags::empty()) {
        Ok(r) => r,
        Err(e) => {
            log_event_error_errno!(
                event,
                token,
                e,
                "Could not chase sysfs attribute \"{path}\", ignoring"
            );
            return;
        }
    };

    let Some(value) = apply_format_value(event, token, UDEV_NAME_SIZE, "attribute value") else {
        return;
    };

    if event.is_destructive() {
        log_event_debug!(
            event,
            token,
            "Writing \"{value}\" to sysfs attribute \"{resolved}\"."
        );
        if let Err(e) = dev.set_sysattr_value(&resolved, Some(&value)) {
            log_event_error_errno!(
                event,
                token,
                e,
                "Failed to write \"{value}\" to sysfs attribute \"{resolved}\", ignoring"
            );
        } else {
            event_cache_written_sysattr(event, &resolved, &value);
            log_event_done(event, token);
        }
        return;
    }

    log_event_debug!(
        event,
        token,
        "Running in test mode, skipping writing \"{value}\" to sysfs attribute \"{resolved}\"."
    );
    // A regular file is taken for writable, and the value kept for OPTIONS="dump" and later matches.
    match fd
        .as_ref()
        .map_or(Err(Errno::EBADF), |fd| fd_verify_regular(fd.as_fd()))
    {
        Err(e) if !errno_is_privilege(e) => {
            log_event_error_errno!(
                event,
                token,
                e,
                "Failed to verify sysfs attribute \"{resolved}\" is a regular file"
            );
        }
        _ => {
            event_cache_written_sysattr(event, &resolved, &value);
            dev.cache_sysattr_value(&resolved, Ok(value.into_bytes()));
        }
    }
}

fn assign_sysctl(event: &mut UdevEvent, token: Token) {
    let Some(name) = apply_format_attr(event, token, UDEV_PATH_SIZE, "sysctl entry name") else {
        return;
    };
    let Some(value) = apply_format_value(event, token, UDEV_NAME_SIZE, "sysctl value") else {
        return;
    };
    let name = sysctl_normalize(&name);

    if event.is_destructive() {
        log_event_debug!(
            event,
            token,
            "Writing \"{value}\" to sysctl entry \"{name}\"."
        );
        if let Err(e) = sysctl_write(&name, &value) {
            log_event_error_errno!(
                event,
                token,
                e,
                "Failed to write \"{value}\" to sysctl entry \"{name}\", ignoring"
            );
        } else {
            event_cache_written_sysctl(event, &name, &value);
            log_event_done(event, token);
        }
        return;
    }

    log_event_debug!(
        event,
        token,
        "Running in test mode, skipping writing \"{value}\" to sysctl entry \"{name}\"."
    );
    match verify_regular_at(AT_FDCWD, &path_join(&["/proc/sys/", &name]), true) {
        Err(e) if !errno_is_privilege(e) => {
            log_event_error_errno!(
                event,
                token,
                e,
                "Failed to verify sysctl entry \"{name}\" is a regular file"
            );
        }
        _ => event_cache_written_sysctl(event, &name, &value),
    }
}

fn assign_run(event: &mut UdevEvent, token: Token) {
    if matches!(token.op, Operator::Assign | Operator::AssignFinal) {
        event.run_list.clear();
    }
    let Some(cmd) = apply_format_value(event, token, UDEV_LINE_SIZE, "command") else {
        return;
    };
    let kind = match token.token.data {
        TokenData::Builtin(b) => RunCommand::Builtin(b),
        _ => RunCommand::Program,
    };
    // The same command as a program and as a builtin.
    if event.run_list.get(&cmd).is_some_and(|k| *k != kind) {
        log_event_error_errno!(
            event,
            token,
            Errno::EEXIST,
            "Failed to store command \"{cmd}\""
        );
        return;
    }
    log_event_debug!(event, token, "Set command: {cmd}");
    event.run_list.insert(cmd, kind);
}

fn dump(event: &UdevEvent, token: Token) {
    let TokenData::Format(flags) = token.token.data else {
        return;
    };
    log_event(
        token,
        event,
        LOG_INFO,
        None,
        format_args!("Dumping current state:"),
    );
    let mut buf = Vec::new();
    dump_event(event, flags, &mut buf);
    log_device_info!(&event.dev, "{}", String::from_utf8_lossy(&buf));
    log_event(token, event, LOG_INFO, None, format_args!("DONE"));
}

/// Assigns something that may have been declared final. Returns false if it was.
fn may_assign(
    event: &mut UdevEvent,
    token: Token,
    is_final: fn(&mut UdevEvent) -> &mut bool,
) -> bool {
    if *is_final(event) {
        log_event_final_set(event, token);
        return false;
    }
    if token.op == Operator::AssignFinal {
        *is_final(event) = true;
    }
    true
}

/// Whether the token matches, which assignments always do. An error is one that ends the processing of the event.
#[expect(
    clippy::too_many_lines,
    reason = "one function in C, an arm for each type of token"
)]
fn udev_rule_apply_token_to_event(
    event: &mut UdevEvent,
    token: Token,
    dev: &Device,
) -> Result<bool> {
    use TokenType as T;
    let critical = |event: &UdevEvent, e: Errno, what: &str| {
        log_event_error_errno!(event, token, e, "Failed to get {what}")
    };
    let optional = |event: &UdevEvent, r: Result<String>, what: &str| match r {
        Ok(v) => Ok(Some(v)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(critical(event, e, what)),
    };
    let id = if let TokenData::Id(id) = token.token.data {
        id
    } else {
        0
    };

    match token.r#type {
        T::MatchAction => {
            let a = dev
                .action()
                .map_err(|e| critical(event, e, "uevent action type"))?;
            return Ok(token_match_string(event, token, Some(a.as_str()), true));
        }
        T::MatchDevpath => return Ok(token_match_string(event, token, Some(&dev.devpath()), true)),
        T::MatchKernel | T::MatchParentsKernel => {
            let name = dev.sysname().map_err(|e| critical(event, e, "sysname"))?;
            return Ok(token_match_string(event, token, Some(&name), true));
        }
        T::MatchDevlink | T::MatchTag | T::MatchParentsTag => {
            // Whether any of them matches, or for != none of them.
            let values = if token.r#type == T::MatchDevlink {
                dev.devlinks()
                    .iter()
                    .map(|l| l.strip_prefix("/dev/").unwrap_or_default().to_owned())
                    .collect()
            } else {
                dev.current_tags()
            };
            let wanted = token.op == Operator::Match;
            let found = values
                .iter()
                .any(|v| token_match_string(event, token, Some(v), false) == wanted);
            return Ok(log_event_result(event, token, token.passes(found)));
        }
        T::MatchName => {
            return Ok(token_match_string(
                event,
                token,
                event.name.as_deref(),
                true,
            ));
        }
        T::MatchEnv => {
            let value = event
                .property_value_with_fallback(token.token.attribute())
                .ok();
            return Ok(token_match_string(event, token, value.as_deref(), true));
        }
        T::MatchConst => {
            let value = match token.token.attribute() {
                "arch" => Some(uname_architecture().as_str()),
                "virt" => detect_virtualization().ok().map(|v| v.as_str()),
                _ => Some(detect_confidential_virtualization().as_str()),
            };
            return Ok(token_match_string(event, token, value, true));
        }
        T::MatchSubsystem | T::MatchParentsSubsystem => {
            let value = optional(event, dev.subsystem(), "subsystem")?;
            return Ok(token_match_string(event, token, value.as_deref(), true));
        }
        T::MatchDriver | T::MatchParentsDriver => {
            let value = optional(event, dev.driver(), "driver")?;
            return Ok(token_match_string(event, token, value.as_deref(), true));
        }
        T::MatchAttr | T::MatchParentsAttr => return Ok(token_match_attr(event, token, dev)),
        T::MatchSysctl => {
            let Some(name) = apply_format_attr(event, token, UDEV_PATH_SIZE, "sysctl entry name")
            else {
                return Ok(false);
            };
            let name = sysctl_normalize(&name);
            let value = match sysctl_read(&name) {
                Err(Errno::ENOENT) => None,
                r => Some(r.map_err(|e| {
                    log_event_error_errno!(event, token, e, "Failed to read sysctl \"{name}\"")
                })?),
            };
            return Ok(token_match_string(
                event,
                token,
                value.as_deref().map(strstrip),
                true,
            ));
        }
        T::MatchTest => return match_test(event, token, dev),
        T::MatchProgram => return Ok(match_program(event, token)),
        T::ImportFile => return import_file(event, token),
        T::ImportProgram => return Ok(import_program(event, token)),
        T::ImportBuiltin => return Ok(import_builtin(event, token)),
        T::ImportDb => return import_db(event, token),
        T::ImportCmdline => return import_cmdline(event, token),
        T::ImportParent => return import_parent(event, token),
        T::MatchResult => {
            return Ok(token_match_string(
                event,
                token,
                event.program_result.as_deref(),
                true,
            ));
        }

        T::OptionsDump => dump(event, token),
        T::OptionsStringEscapeNone | T::OptionsStringEscapeReplace => {
            event.esc = if token.r#type == T::OptionsStringEscapeNone {
                UdevRuleEscapeType::None
            } else {
                UdevRuleEscapeType::Replace
            };
            log_event_done(event, token);
        }
        T::OptionsDbPersist => {
            dev.set_db_persist();
            log_event_done(event, token);
        }
        T::OptionsInotifyWatch => {
            if may_assign(event, token, |e| &mut e.inotify_watch_final) {
                event.inotify_watch = token.token.data == TokenData::Bool(true);
                log_event_done(event, token);
            }
        }
        T::OptionsDevlinkPriority => {
            if let TokenData::Int(priority) = token.token.data {
                dev.set_devlink_priority(priority);
            }
            log_event_done(event, token);
        }
        T::OptionsLogLevel => assign_log_level(event, token),
        T::AssignOwner => {
            if may_assign(event, token, |e| &mut e.owner_final) {
                assign_owner(event, token);
            }
        }
        T::AssignGroup => {
            if may_assign(event, token, |e| &mut e.group_final) {
                assign_group(event, token);
            }
        }
        T::AssignMode => {
            if may_assign(event, token, |e| &mut e.mode_final) {
                assign_mode(event, token);
            }
        }
        T::AssignOwnerId => {
            if may_assign(event, token, |e| &mut e.owner_final) {
                event.uid = id;
                log_event_debug!(event, token, "Set owner ID: {id}");
            }
        }
        T::AssignGroupId => {
            if may_assign(event, token, |e| &mut e.group_final) {
                event.gid = id;
                log_event_debug!(event, token, "Set group ID: {id}");
            }
        }
        T::AssignModeId => {
            if may_assign(event, token, |e| &mut e.mode_final) {
                event.mode = id;
                log_event_debug!(event, token, "Set mode: {}", format_mode(id));
            }
        }
        T::AssignSeclabel => assign_seclabel(event, token)?,
        T::AssignEnv => assign_env(event, token)?,
        T::AssignTag => assign_tag(event, token),
        T::AssignName => {
            if may_assign(event, token, |e| &mut e.name_final) {
                assign_name(event, token);
            }
        }
        T::AssignDevlink => {
            if event.devlink_final {
                log_event_final_set(event, token);
            } else {
                assign_devlink(event, token);
            }
        }
        T::AssignAttr => assign_attr(event, token),
        T::AssignSysctl => assign_sysctl(event, token),
        T::RunBuiltin | T::RunProgram => {
            if may_assign(event, token, |e| &mut e.run_final) {
                assign_run(event, token);
            }
        }
        // Not about events.
        T::OptionsStaticNode => {}
    }
    Ok(true)
}

/// Whether the device or one of its parents fulfils all conditions about parents.
fn udev_rule_apply_parent_token_to_event(
    event: &mut UdevEvent,
    file: &UdevRuleFile,
    line: &UdevRuleLine,
) -> Result<bool> {
    let tokens = || line.tokens.iter().filter(|t| t.r#type.is_for_parents());
    if event.trace {
        let joined: Vec<&str> = tokens().map(|t| t.token_str.as_str()).collect();
        log_event_line(
            event,
            file,
            line,
            format_args!(
                "Checking conditions for parent devices (including self): {}",
                joined.join(", ")
            ),
        );
    }

    let mut dev = event.dev.clone();
    loop {
        event.dev_parent = Some(dev.clone());
        let mut is_match = true;
        for token in tokens() {
            is_match = udev_rule_apply_token_to_event(event, Token { file, line, token }, &dev)?;
            if !is_match {
                break;
            }
        }
        if is_match {
            log_event_line(
                event,
                file,
                line,
                format_args!(
                    "Parent device \"{}\" passed all parent conditions.",
                    dev.syspath()
                ),
            );
            return Ok(true);
        }
        dev = match dev.parent() {
            Ok(parent) => parent,
            Err(_) => {
                event.dev_parent = None;
                log_event_line(
                    event,
                    file,
                    line,
                    format_args!("No parent device passed parent conditions."),
                );
                return Ok(false);
            }
        };
    }
}

/// Returns the line to jump to.
fn udev_rule_apply_line_to_event(
    event: &mut UdevEvent,
    file: &UdevRuleFile,
    line: &UdevRuleLine,
) -> Result<Option<usize>> {
    let mut mask = LineType::HAS_GOTO | LineType::UPDATE_SOMETHING;
    let dev = event.dev.clone();
    if dev.action()? != DeviceAction::Remove {
        if dev.devnum().is_ok() {
            mask |= LineType::HAS_DEVLINK;
        }
        if dev.ifindex().is_ok() {
            mask |= LineType::HAS_NAME;
        }
    }
    if !line.r#type.intersects(mask) {
        return Ok(None);
    }

    event.esc = UdevRuleEscapeType::Unset;

    device_trace_point!(rules_apply_line, &dev, file.filename, line.line_number);

    let mut parents_done = false;
    for token in &line.tokens {
        if token.r#type.is_for_parents() {
            if !parents_done && !udev_rule_apply_parent_token_to_event(event, file, line)? {
                return Ok(None);
            }
            parents_done = true;
            continue;
        }
        if !udev_rule_apply_token_to_event(event, Token { file, line, token }, &dev)? {
            return Ok(None);
        }
    }

    if line.goto_line.is_some() {
        log_event_line(
            event,
            file,
            line,
            format_args!("GOTO={}", strna(line.goto_label.as_deref())),
        );
    }
    Ok(line.goto_line)
}

pub fn udev_rules_apply_to_event(rules: &UdevRules, event: &mut UdevEvent) -> Result {
    for file in &rules.files {
        let mut i = 0;
        while let Some(line) = file.lines.get(i) {
            i = udev_rule_apply_line_to_event(event, file, line)?.unwrap_or(i + 1);
        }
    }
    Ok(())
}

fn udev_rule_line_apply_static_dev_perms(line: &UdevRuleLine) -> Result {
    if !line.r#type.contains(LineType::HAS_STATIC_NODE) {
        return Ok(());
    }
    let (mut uid, mut gid, mut mode) = (UID_INVALID, GID_INVALID, MODE_INVALID);
    let mut tags = Vec::new();
    for token in &line.tokens {
        match (token.r#type, &token.data) {
            (TokenType::AssignOwnerId, TokenData::Id(id)) => uid = *id,
            (TokenType::AssignGroupId, TokenData::Id(id)) => gid = *id,
            (TokenType::AssignModeId, TokenData::Id(id)) => mode = *id,
            (TokenType::AssignTag, _) => tags.push(token.value.as_str()),
            (TokenType::OptionsStaticNode, _) => {
                static_node_apply_permissions(&token.value, mode, uid, gid, &tags)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Sets up the device nodes that kmod or the kernel created before their devices exist.
pub fn udev_rules_apply_static_dev_perms(rules: &UdevRules) -> Result {
    rules
        .files
        .iter()
        .flat_map(|f| &f.lines)
        .try_for_each(udev_rule_line_apply_static_dev_perms)
}
