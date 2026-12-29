//! Commands, and the settings about execution that are not about sandboxing.

use sd_basic::capability_util::{CAP_MASK_UNSET, parse_capability_set};
use sd_basic::conf_parser::{
    ParseContext, config_parse_enum, config_parse_enum_with_default, config_parse_value,
    config_parse_warn_compat,
};
use sd_basic::config::{HAVE_APPARMOR, HAVE_SELINUX};
use sd_basic::coredump_util::coredump_filter_mask_from_string;
use sd_basic::cpu_set_util::{CpuSet, config_parse_cpu_set};
use sd_basic::env_util::{
    env_assignment_is_valid, env_name_is_valid, sc_arg_max, strv_env_replace,
};
use sd_basic::escape::{UnescapeFlags, cunescape_bytes};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fd_util::fdname_is_valid;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::hexdecoct::{unbase64mem, unhexmem};
use sd_basic::ioprio_util::{
    IOPRIO_DEFAULT_CLASS_AND_PRIO, ioprio_class_from_string, ioprio_normalize,
    ioprio_parse_priority, ioprio_prio_class, ioprio_prio_data, ioprio_prio_value,
};
use sd_basic::log::{LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::mount_options::MountOptions;
use sd_basic::numa_util::{Mpol, numa_mask_add_all};
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_nice, parse_oom_score_adjust, safe_atoi};
use sd_basic::path_util::{
    filename_or_absolute_path_is_valid, path_implies_directory, path_is_absolute, path_simplify,
};
use sd_basic::process_util::{
    sched_get_priority_max_safe, sched_get_priority_min_safe, sched_policy_from_string,
    sched_policy_supported,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_messages::SD_MESSAGE_NOBODY_USER_UNSUITABLE;
use sd_basic::securebits_util::secure_bits_from_string;
use sd_basic::specifier::{
    Specifier, common_creds_specifiers, common_system_specifiers, common_tmp_specifiers,
    specifier_printf, specifier_user_home, specifier_user_shell,
};
use sd_basic::string_util::{StringSafeFlags, WHITESPACE, string_is_safe};
use sd_basic::strv::{strv_extend_strv, strv_split_colon_pairs};
use sd_basic::syslog_util::{journal_field_valid, log_namespace_name_valid};
use sd_basic::user_util::{NOBODY_USER_NAME, ValidUserFlags, valid_user_group_name};
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, log_struct};

use super::util::{
    Field, INVALID_SYNTAX, expanded, expanded_unquoted, next_assignment, next_word,
    next_word_and_warn,
};
use crate::execute::{
    CAP_MASK_ALL, EXEC_STDIN_DATA_MAX, ExecCommand, ExecCommandFlags, ExecContext, ExecInput,
    ExecKeyringMode, ExecMemoryThp, ExecOutput, ExecPreserveMode, ExecUtmpMode,
};
use crate::manager::Manager;
use crate::unit::{LOG_EXTRA_FIELDS_MAX, UnitIdx};
use crate::unit_printf::{
    unit_fd_printf, unit_full_printf, unit_full_printf_full, unit_path_printf,
};

/// `_PATH_BSHELL`
const DEFAULT_SHELL: &str = "/bin/sh";
const ROOT_HASH_MIN: usize = 16;

pub fn config_parse_exec_secure_bits(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    config_parse_value(c, data, |s| Ok(secure_bits_from_string(s)))
}

pub fn config_parse_exec_keyring_mode(
    c: &ParseContext<'_>,
    data: &mut ExecKeyringMode,
) -> Result<bool> {
    config_parse_enum(c, data, ExecKeyringMode::from_string)
}

pub fn config_parse_exec_utmp_mode(c: &ParseContext<'_>, data: &mut ExecUtmpMode) -> Result<bool> {
    config_parse_enum(c, data, ExecUtmpMode::from_string)
}

pub fn config_parse_exec_memory_thp(
    c: &ParseContext<'_>,
    data: &mut ExecMemoryThp,
) -> Result<bool> {
    config_parse_enum(c, data, ExecMemoryThp::from_string)
}

pub fn config_parse_exec_preserve_mode(
    c: &ParseContext<'_>,
    data: &mut ExecPreserveMode,
) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        ExecPreserveMode::from_string_with_boolean(s, ExecPreserveMode::Yes)
    })
}

pub fn config_parse_exec_nice(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.nice_set = false;
        return Ok(false);
    }
    match parse_nice(c.rvalue) {
        Ok(priority) => {
            data.nice = priority;
            data.nice_set = true;
        }
        Err(Errno::ERANGE) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ERANGE,
                "Nice priority out of range, ignoring: {}",
                c.rvalue
            );
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse nice priority '{}', ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_exec_oom_score_adjust(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.oom_score_adjust_set = false;
        return Ok(false);
    }
    match parse_oom_score_adjust(c.rvalue) {
        Ok(oa) => {
            data.oom_score_adjust = oa;
            data.oom_score_adjust_set = true;
        }
        Err(Errno::ERANGE) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ERANGE,
                "OOM score adjust value out of range, ignoring: {}",
                c.rvalue
            );
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse the OOM score adjust value '{}', ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_exec_coredump_filter(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.coredump_filter = 0;
        data.coredump_filter_set = false;
        return Ok(false);
    }
    match coredump_filter_mask_from_string(c.rvalue) {
        Ok(f) => {
            data.coredump_filter |= f;
            data.coredump_filter_set = true;
        }
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse the CoredumpFilter={}, ignoring",
                c.rvalue
            );
        }
    }
    Ok(false)
}

/// Removes the modifiers in front of the path of a command. The last two values tell whether the
/// next word is argv[0], and whether the obsolete `!!` was used.
fn strip_command_prefixes(mut f: &str) -> (&str, ExecCommandFlags, bool, bool) {
    use ExecCommandFlags as F;
    let privileges = F::FULLY_PRIVILEGED | F::NO_SETUID;
    let mut flags = F::empty();
    let mut separate_argv0 = false;
    let mut ambient_hack = false;
    while let Some(prefix) = f.bytes().next() {
        match prefix {
            b'-' if !flags.contains(F::IGNORE_FAILURE) => flags |= F::IGNORE_FAILURE,
            b'@' if !separate_argv0 => separate_argv0 = true,
            b':' if !flags.contains(F::NO_ENV_EXPAND) => flags |= F::NO_ENV_EXPAND,
            b'|' if !flags.contains(F::VIA_SHELL) => flags |= F::VIA_SHELL,
            b'+' if !flags.intersects(privileges) && !ambient_hack => flags |= F::FULLY_PRIVILEGED,
            b'!' if !flags.intersects(privileges) && !ambient_hack => flags |= F::NO_SETUID,
            b'!' if !flags.contains(F::FULLY_PRIVILEGED) && !ambient_hack => {
                // On kernels without ambient capabilities !! never had an effect.
                flags -= F::NO_SETUID;
                ambient_hack = true;
            }
            _ => break,
        }
        f = &f[1..];
    }
    (f, flags, separate_argv0, ambient_hack)
}

/// Whether `s` begins with a word that consists of `token` only.
fn strip_token<'a>(s: &'a str, token: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(token)?;
    let ends = rest.chars().next().is_none_or(|b| WHITESPACE.contains(b));
    ends.then(|| rest.trim_start_matches(|b| WHITESPACE.contains(b)))
}

/// `field` is the list of commands to add to. Multiple commands in one line, separated by
/// semicolons, are for compatibility with old unit files.
pub fn config_parse_exec(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<ExecCommand>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }

    let words = ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE;
    let mut rvalue = c.rvalue;
    let mut p = Some(rvalue);
    loop {
        let mut semicolon = false;
        let Ok(Some(firstword)) = next_word_and_warn(c, &mut p, words, rvalue) else {
            return Ok(false);
        };
        if firstword == ";" {
            continue;
        }

        let (f, flags, separate_argv0, ambient_hack) = strip_command_prefixes(&firstword);
        if ambient_hack {
            conf_log!(
                c,
                LOG_NOTICE,
                "The !! modifier for {}= lines is no longer supported and is now ignored. Please update your unit files and remove the modifier.",
                c.lvalue
            );
        }

        let ignore = flags.contains(ExecCommandFlags::IGNORE_FAILURE);
        let level = if ignore { LOG_WARNING } else { LOG_ERR };
        let ignoring = if ignore { ", ignoring" } else { "" };
        let bad = if ignore {
            Ok(false)
        } else {
            Err(Errno::ENOEXEC)
        };

        let mut args = Vec::new();
        let path = if flags.contains(ExecCommandFlags::VIA_SHELL) {
            // The shell of the user cannot be looked up in PID 1. This one is for the properties, and
            // the SELinux label, which most shells share.
            args.push(if separate_argv0 { "-sh" } else { "sh" }.to_string());
            if !f.is_empty() {
                args.push(f.to_string());
            }
            DEFAULT_SHELL.to_string()
        } else {
            let path = match unit_path_printf(m, u, f) {
                Ok(path) => path,
                Err(e) => {
                    conf_log_errno!(
                        c,
                        level,
                        e,
                        "Failed to resolve unit specifiers in '{f}'{ignoring}"
                    );
                    return bad;
                }
            };
            if path.is_empty() {
                conf_log!(c, level, "Empty path in command line{ignoring}: {rvalue}");
                return bad;
            }
            if !string_is_safe(&path, StringSafeFlags::empty()) {
                conf_log!(
                    c,
                    level,
                    "Executable path contains special characters{ignoring}: {path}"
                );
                return bad;
            }
            if path_implies_directory(&path) {
                conf_log!(
                    c,
                    level,
                    "Executable path specifies a directory{ignoring}: {path}"
                );
                return bad;
            }
            if !filename_or_absolute_path_is_valid(&path) {
                conf_log!(
                    c,
                    level,
                    "Neither a valid executable name nor an absolute path{ignoring}: {path}"
                );
                return bad;
            }
            if !separate_argv0 {
                args.push(path.clone());
            }
            path
        };

        while let Some(rest) = p.filter(|p| !p.is_empty()) {
            if let Some(rest) = strip_token(rest, ";") {
                p = Some(rest);
                semicolon = true;
                break;
            }
            // The words \; and "\;" and \; would all come out the same below.
            if let Some(rest) = strip_token(rest, r"\;") {
                p = Some(rest);
                args.push(";".into());
                continue;
            }
            let word = match next_word_and_warn(c, &mut p, words, rvalue) {
                Ok(Some(word)) => word,
                Ok(None) => break,
                Err(_) => return bad,
            };
            match unit_full_printf(m, u, &word) {
                Ok(resolved) => args.push(resolved),
                Err(e) => {
                    conf_log_errno!(
                        c,
                        level,
                        e,
                        "Failed to resolve unit specifiers in '{word}'{ignoring}"
                    );
                    return bad;
                }
            }
        }

        if args.is_empty() {
            conf_log!(
                c,
                level,
                "Empty executable name or zeroeth argument{ignoring}: {rvalue}"
            );
            return bad;
        }
        let command = ExecCommand {
            path: path_simplify(&path),
            argv: args,
            flags,
            ..Default::default()
        };
        field(&mut m[u]).push(command);

        if !semicolon {
            return Ok(false);
        }
        rvalue = p.unwrap_or_default();
    }
}

/// The name of a descriptor. `Some(None)` if it is empty, `None` if it is invalid, which was logged.
fn resolve_fdname(c: &ParseContext<'_>, resolved: String) -> Option<Option<String>> {
    if !resolved.is_empty() && !fdname_is_valid(&resolved) {
        conf_log!(
            c,
            LOG_WARNING,
            "Invalid file descriptor name, ignoring: {resolved}"
        );
        return None;
    }
    Some(Some(resolved).filter(|s| !s.is_empty()))
}

fn simplify_stdio_path(c: &ParseContext<'_>, path: &str) -> Option<String> {
    let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::CHECK_FATAL;
    path_simplify_and_warn(path, flags, c, c.lvalue).ok()
}

pub fn config_parse_exec_input(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let input = if let Some(n) = c.rvalue.strip_prefix("fd:") {
        let Some(resolved) = expanded(c, unit_fd_printf(m, u, n), n) else {
            return Ok(false);
        };
        let Some(name) = resolve_fdname(c, resolved) else {
            return Ok(false);
        };
        m[u].exec_mut().stdio_fdname[0] = name;
        ExecInput::NamedFd
    } else if let Some(n) = c.rvalue.strip_prefix("file:") {
        let Some(resolved) = expanded(c, unit_path_printf(m, u, n), n) else {
            return Ok(false);
        };
        let Some(path) = simplify_stdio_path(c, &resolved) else {
            return Ok(false);
        };
        m[u].exec_mut().stdio_file[0] = Some(path);
        ExecInput::File
    } else {
        let Some(input) = ExecInput::from_string(c.rvalue) else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Failed to parse input specifier, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        };
        input
    };
    m[u].exec_mut().std_input = input;
    Ok(false)
}

pub fn config_parse_exec_input_text(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().stdin_data.clear();
        return Ok(false);
    }
    let unescaped = match cunescape_bytes(c.rvalue, UnescapeFlags::empty()) {
        Ok(unescaped) => unescaped,
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to decode C escaped text '{}', ignoring",
                c.rvalue
            );
            return Ok(false);
        }
    };
    // Escapes can stand for any byte, specifiers are in the parts that are text.
    let mut resolved = Vec::with_capacity(unescaped.len() + 1);
    for chunk in unescaped.utf8_chunks() {
        let text = chunk.valid();
        let r = unit_full_printf_full(
            m,
            u,
            text,
            EXEC_STDIN_DATA_MAX.saturating_sub(resolved.len()),
        );
        let Some(s) = expanded(c, r, text) else {
            return Ok(false);
        };
        resolved.extend_from_slice(s.as_bytes());
        resolved.extend_from_slice(chunk.invalid());
    }

    let data = &mut m[u].exec_mut().stdin_data;
    let size = data.len() + resolved.len();
    if size + 1 > EXEC_STDIN_DATA_MAX {
        warn_stdin_data_too_large(c, size);
        return Ok(false);
    }
    data.append(&mut resolved);
    data.push(b'\n');
    Ok(false)
}

fn warn_stdin_data_too_large(c: &ParseContext<'_>, size: usize) {
    conf_log!(
        c,
        LOG_WARNING,
        "Standard input data too large ({size}), maximum of {EXEC_STDIN_DATA_MAX} permitted, ignoring."
    );
}

pub fn config_parse_exec_input_data(c: &ParseContext<'_>, data: &mut Vec<u8>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    let mut decoded = match unbase64mem(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to decode base64 data, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let size = data.len() + decoded.len();
    if size > EXEC_STDIN_DATA_MAX {
        warn_stdin_data_too_large(c, size);
        return Ok(false);
    }
    data.append(&mut decoded);
    Ok(false)
}

pub fn config_parse_exec_output(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    const FILES: [(&str, ExecOutput); 3] = [
        ("file:", ExecOutput::File),
        ("append:", ExecOutput::FileAppend),
        ("truncate:", ExecOutput::FileTruncate),
    ];

    let mut resolved = None;
    let output = if let Some(n) = c.rvalue.strip_prefix("fd:") {
        let name = match unit_fd_printf(m, u, n) {
            Ok(name) => name,
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to resolve unit specifiers in {n}"
                );
                return Ok(false);
            }
        };
        let Some(name) = resolve_fdname(c, name) else {
            return Ok(false);
        };
        resolved = name;
        ExecOutput::NamedFd
    } else if let Some((n, output)) = FILES
        .iter()
        .find_map(|(p, o)| Some((c.rvalue.strip_prefix(p)?, *o)))
    {
        let Some(path) = expanded_unquoted(c, unit_path_printf(m, u, n), n) else {
            return Ok(false);
        };
        let Some(path) = simplify_stdio_path(c, &path) else {
            return Ok(false);
        };
        resolved = Some(path);
        output
    } else {
        let (output, obsolete) = match c.rvalue {
            "syslog" => (ExecOutput::Journal, true),
            "syslog+console" => (ExecOutput::JournalAndConsole, true),
            s => {
                let Some(output) = ExecOutput::from_string(s) else {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        Errno::EINVAL,
                        "Failed to parse output specifier, ignoring: {s}"
                    );
                    return Ok(false);
                };
                (output, false)
            }
        };
        if obsolete {
            conf_log!(
                c,
                LOG_NOTICE,
                "Standard output type {} is obsolete, automatically updating to {output}. Please update your unit file, and consider removing the setting altogether.",
                c.rvalue
            );
        }
        output
    };

    let context = m[u].exec_mut();
    let fd = if c.lvalue == "StandardOutput" { 1 } else { 2 };
    if output == ExecOutput::NamedFd {
        context.stdio_fdname[fd] = resolved;
    } else {
        context.stdio_file[fd] = resolved;
    }
    *(if fd == 1 {
        &mut context.std_output
    } else {
        &mut context.std_error
    }) = output;
    Ok(false)
}

pub fn config_parse_exec_io_class(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.ioprio_is_set = false;
        data.ioprio = IOPRIO_DEFAULT_CLASS_AND_PRIO;
        return Ok(false);
    }
    let class = match ioprio_class_from_string(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse IO scheduling class, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    data.ioprio = ioprio_normalize(ioprio_prio_value(class, ioprio_prio_data(data.ioprio)));
    data.ioprio_is_set = true;
    Ok(false)
}

pub fn config_parse_exec_io_priority(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.ioprio_is_set = false;
        data.ioprio = IOPRIO_DEFAULT_CLASS_AND_PRIO;
        return Ok(false);
    }
    let priority = match ioprio_parse_priority(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse IO priority, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    data.ioprio = ioprio_normalize(ioprio_prio_value(ioprio_prio_class(data.ioprio), priority));
    data.ioprio_is_set = true;
    Ok(false)
}

pub fn config_parse_exec_cpu_sched_policy(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.cpu_sched_set = false;
        data.cpu_sched_policy = libc::SCHED_OTHER;
        data.cpu_sched_priority = 0;
        return Ok(false);
    }
    let policy = match sched_policy_from_string(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse CPU scheduling policy, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if !sched_policy_supported(policy) {
        conf_log!(
            c,
            LOG_WARNING,
            "Unsupported CPU scheduling policy: {}",
            c.rvalue
        );
    }
    data.cpu_sched_policy = policy;
    // The range differs between real-time and other policies.
    let (min, max) = (
        sched_get_priority_min_safe(policy),
        sched_get_priority_max_safe(policy),
    );
    data.cpu_sched_priority = data.cpu_sched_priority.min(max).max(min);
    data.cpu_sched_set = true;
    Ok(false)
}

pub fn config_parse_exec_cpu_sched_prio(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    let priority = match safe_atoi(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse CPU scheduling priority, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    // The policy may be set later, so this checks the outer bounds only.
    if !(0..=99).contains(&priority) {
        conf_log!(
            c,
            LOG_WARNING,
            "CPU scheduling priority is out of range, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    data.cpu_sched_priority = priority;
    data.cpu_sched_set = true;
    Ok(false)
}

/// Returns whether the assignment had an effect.
pub fn config_parse_unit_cpu_set(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<CpuSet>,
) -> Result<bool> {
    let Some(k) = expanded(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    Ok(config_parse_cpu_set(c, c.lvalue, &k, field(&mut m[u])))
}

pub fn config_parse_exec_cpu_affinity(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue == "numa" {
        let context = m[u].exec_mut();
        context.cpu_affinity_from_numa = true;
        context.cpu_set = CpuSet::default();
        return Ok(false);
    }
    if config_parse_unit_cpu_set(c, m, u, |u| &mut u.exec_mut().cpu_set)? {
        m[u].exec_mut().cpu_affinity_from_numa = false;
    }
    Ok(false)
}

pub fn config_parse_numa_policy(c: &ParseContext<'_>, data: &mut Option<Mpol>) -> Result<bool> {
    config_parse_enum_with_default(c, data, |s| Mpol::from_string(s).map(Some), None)
}

/// Without a unit, for system.conf and user.conf.
pub fn config_parse_numa_mask(c: &ParseContext<'_>, data: &mut CpuSet) -> Result<bool> {
    if c.rvalue == "all" {
        numa_mask_all(c, data);
        return Ok(false);
    }
    Ok(config_parse_cpu_set(c, c.lvalue, c.rvalue, data))
}

pub fn config_parse_unit_numa_mask(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<CpuSet>,
) -> Result<bool> {
    if c.rvalue == "all" {
        numa_mask_all(c, field(&mut m[u]));
        return Ok(false);
    }
    config_parse_unit_cpu_set(c, m, u, field)
}

fn numa_mask_all(c: &ParseContext<'_>, data: &mut CpuSet) {
    let mut all = CpuSet::default();
    if let Err(e) = numa_mask_add_all(&mut all) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to create NUMA mask representing \"all\" NUMA nodes, ignoring"
        );
    }
    *data = all;
}

pub fn config_parse_root_image_options(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().root_image_options = None;
        return Ok(false);
    }
    let l = match strv_split_colon_pairs(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    let mut options = None;
    for pair in l.chunks(2) {
        // Either partition:options, or only the options for the root partition.
        let (partition, mount_options) = if pair[1].is_empty() {
            ("root", &pair[0])
        } else {
            (&*pair[0], &pair[1])
        };
        let Some(designator) = PartitionDesignator::from_string(partition) else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Invalid partition name {partition}, ignoring"
            );
            continue;
        };
        let r = unit_full_printf(m, u, mount_options);
        let Some(resolved) = expanded_unquoted(c, r, mount_options) else {
            continue;
        };
        options
            .get_or_insert_with(MountOptions::default)
            .set(designator, Some(resolved));
    }
    m[u].exec_mut().root_image_options = options.map(Box::new);
    Ok(false)
}

pub fn config_parse_exec_root_hash(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    if c.rvalue.is_empty() || path_is_absolute(c.rvalue) {
        data.root_hash_path = Some(c.rvalue).filter(|s| !s.is_empty()).map(Into::into);
        data.root_hash.clear();
        return Ok(false);
    }
    let decoded = match unhexmem(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to decode RootHash=, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if decoded.len() < ROOT_HASH_MIN {
        conf_log!(
            c,
            LOG_WARNING,
            "RootHash= is too short, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    data.root_hash = decoded;
    data.root_hash_path = None;
    Ok(false)
}

pub fn config_parse_exec_root_hash_sig(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    if c.rvalue.is_empty() || path_is_absolute(c.rvalue) {
        data.root_hash_sig_path = Some(c.rvalue).filter(|s| !s.is_empty()).map(Into::into);
        data.root_hash_sig.clear();
        return Ok(false);
    }
    let Some(value) = c.rvalue.strip_prefix("base64:") else {
        conf_log!(
            c,
            LOG_WARNING,
            "Failed to decode RootHashSignature=, not a path but doesn't start with 'base64:', ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    };
    let decoded = match unbase64mem(value) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to decode RootHashSignature=, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    data.root_hash_sig = decoded;
    data.root_hash_sig_path = None;
    Ok(false)
}

pub fn config_parse_capability_set(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    let initial = if c.lvalue == "CapabilityBoundingSet" {
        CAP_MASK_ALL
    } else {
        0
    };
    if let Err(e) = parse_capability_set(c.rvalue, initial, data) {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse {}= specifier '{}', ignoring",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    if *data == CAP_MASK_UNSET {
        *data = 0;
    }
    Ok(false)
}

/// The label of a security module, where a leading `-` permits that it cannot be set.
fn config_parse_label(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: fn(&mut ExecContext) -> (&mut Option<String>, &mut bool),
) -> Result<bool> {
    let (value, ignore) = c
        .rvalue
        .strip_prefix('-')
        .map_or((c.rvalue, false), |s| (s, true));
    let k = if c.rvalue.is_empty() {
        None
    } else {
        match unit_full_printf(m, u, value) {
            Ok(k) => Some(k),
            Err(e) => {
                let (level, suffix) = if ignore {
                    (LOG_WARNING, ", ignoring")
                } else {
                    (LOG_ERR, "")
                };
                conf_log_errno!(
                    c,
                    level,
                    e,
                    "Failed to resolve unit specifiers in '{value}'{suffix}"
                );
                return if ignore {
                    Ok(false)
                } else {
                    Err(Errno::ENOEXEC)
                };
            }
        }
    };
    let (label, label_ignore) = field(m[u].exec_mut());
    (*label, *label_ignore) = (k, ignore);
    Ok(false)
}

pub fn config_parse_exec_selinux_context(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if !HAVE_SELINUX {
        return config_parse_warn_compat(c, &mut ());
    }
    config_parse_label(c, m, u, |c| {
        (&mut c.selinux_context, &mut c.selinux_context_ignore)
    })
}

pub fn config_parse_exec_apparmor_profile(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if !HAVE_APPARMOR {
        return config_parse_warn_compat(c, &mut ());
    }
    config_parse_label(c, m, u, |c| {
        (&mut c.apparmor_profile, &mut c.apparmor_profile_ignore)
    })
}

pub fn config_parse_exec_smack_process_label(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    config_parse_label(c, m, u, |c| {
        (
            &mut c.smack_process_label,
            &mut c.smack_process_label_ignore,
        )
    })
}

/// Expands and checks a user or group. All errors make the unit bad: it must not run as another one.
fn resolve_user_group(c: &ParseContext<'_>, m: &Manager, u: UnitIdx, name: &str) -> Result<String> {
    let k = unit_full_printf(m, u, name).map_err(|e| {
        conf_log_errno!(c, LOG_ERR, e, "Failed to resolve unit specifiers in {name}");
        Errno::ENOEXEC
    })?;
    if !valid_user_group_name(
        &k,
        ValidUserFlags::ALLOW_NUMERIC | ValidUserFlags::RELAX | ValidUserFlags::WARN,
    ) {
        conf_log!(c, LOG_ERR, "Invalid user/group name or numeric ID: {k}");
        return Err(Errno::ENOEXEC);
    }
    Ok(k)
}

pub fn config_parse_user_group_compat(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Option<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *field(&mut m[u]) = None;
        return Ok(false);
    }
    let k = resolve_user_group(c, m, u, c.rvalue)?;
    if c.lvalue.contains("User") && k == NOBODY_USER_NAME {
        log_struct!(
            LOG_NOTICE,
            [
                "MESSAGE_ID" => SD_MESSAGE_NOBODY_USER_UNSUITABLE,
                "UNIT" => c.unit.unwrap_or_default(),
                "OFFENDING_USER" => k,
                "CONFIG_FILE" => c.filename,
                "CONFIG_LINE" => c.line,
            ],
            "{}:{}: Special user {k} configured, this is not safe!",
            c.filename,
            c.line
        );
    }
    *field(&mut m[u]) = Some(k);
    Ok(false)
}

pub fn config_parse_user_group_strv_compat(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let word =
            match sd_basic::extract_word::extract_first_word(&mut p, None, ExtractFlags::empty()) {
                Ok(Some(word)) => word,
                Ok(None) => return Ok(false),
                Err(e) => {
                    conf_log_errno_field!(c, LOG_ERR, e, "Invalid syntax: {}", c.rvalue);
                    return Err(Errno::ENOEXEC);
                }
            };
        let k = resolve_user_group(c, m, u, &word)?;
        field(&mut m[u]).push(k);
    }
}

pub fn config_parse_working_directory(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let (value, missing_ok) = c
        .rvalue
        .strip_prefix('-')
        .map_or((c.rvalue, false), |s| (s, true));
    let path = if c.rvalue.is_empty() || value == "~" {
        None
    } else {
        let bad = if missing_ok {
            Ok(false)
        } else {
            Err(Errno::ENOEXEC)
        };
        let k = match unit_path_printf(m, u, value) {
            Ok(k) => k,
            Err(e) => {
                let (level, suffix) = if missing_ok {
                    (LOG_WARNING, ", ignoring")
                } else {
                    (LOG_ERR, "")
                };
                conf_log_errno!(
                    c,
                    level,
                    e,
                    "Failed to resolve unit specifiers in working directory path '{value}'{suffix}"
                );
                return bad;
            }
        };
        let mut flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
        flags.set(PathSimplifyWarnFlags::CHECK_FATAL, !missing_ok);
        let Ok(k) = path_simplify_and_warn(&k, flags, c, c.lvalue) else {
            return bad;
        };
        Some(k)
    };
    let context = m[u].exec_mut();
    context.working_directory_home = value == "~";
    context.working_directory = path;
    context.working_directory_missing_ok = missing_ok;
    Ok(false)
}

pub fn config_parse_unit_env_file(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let Some(n) = expanded(c, unit_path_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    let (dash, path) = n.strip_prefix('-').map_or(("", &*n), |path| ("-", path));
    let Ok(path) = path_simplify_and_warn(path, PathSimplifyWarnFlags::CHECK_ABSOLUTE, c, c.lvalue)
    else {
        return Ok(false);
    };
    field(&mut m[u]).push(format!("{dash}{path}"));
    Ok(false)
}

/// Adds assignments, replacing earlier ones of the same variable. `resolve` replaces the specifiers.
fn parse_environ(
    c: &ParseContext<'_>,
    env: &mut Vec<String>,
    resolve: impl Fn(&str) -> Result<String>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        env.clear();
        return Ok(false);
    }
    const INVALID: &str = "Invalid environment assignment";
    let mut p = Some(c.rvalue);
    while let Some(word) = next_assignment(c, &mut p, INVALID_SYNTAX, INVALID) {
        let resolved = match resolve(&word) {
            Ok(resolved) => resolved,
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to resolve specifiers in {word}, ignoring"
                );
                continue;
            }
        };
        if !env_assignment_is_valid(&resolved) {
            conf_log!(c, LOG_WARNING, "{INVALID}, ignoring: {resolved}");
            continue;
        }
        strv_env_replace(env, &resolved)
            .map_err(|e| sd_basic::log_error_errno!(e, "Failed to update environment"))?;
    }
    Ok(false)
}

pub fn config_parse_environ(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    let mut env = std::mem::take(field(&mut m[u]));
    let r = parse_environ(c, &mut env, |s| unit_env_printf(m, u, s));
    *field(&mut m[u]) = env;
    r
}

/// For system.conf and user.conf, with the specifiers that make sense without a unit.
pub fn config_parse_manager_environ(
    c: &ParseContext<'_>,
    data: &mut Vec<String>,
    scope: RuntimeScope,
) -> Result<bool> {
    let mut table: Vec<Specifier<'_>> = Vec::new();
    table.extend(common_system_specifiers());
    table.extend(common_tmp_specifiers());
    table.extend(common_creds_specifiers(scope));
    table.push(Specifier::plain('h', specifier_user_home));
    table.push(Specifier::plain('s', specifier_user_shell));
    parse_environ(c, data, |s| {
        specifier_printf(s, sc_arg_max(), &table, None, &())
    })
}

fn unit_env_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    unit_full_printf_full(m, u, text, sc_arg_max())
}

pub fn config_parse_pass_environ(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let mut n = Vec::new();
    let mut p = Some(c.rvalue);
    let complaint = format!("Trailing garbage in {}", c.lvalue);
    while let Some(word) = next_word(c, &mut p, ExtractFlags::UNQUOTE, &complaint) {
        match unit_env_printf(m, u, &word) {
            Ok(k) if env_name_is_valid(&k) => n.push(k),
            Ok(k) => conf_log!(
                c,
                LOG_WARNING,
                "Invalid environment name for {}, ignoring: {k}",
                c.lvalue
            ),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to resolve specifiers in {word}, ignoring"
                );
            }
        }
    }
    strv_extend_strv(field(&mut m[u]), &n, true);
    Ok(false)
}

pub fn config_parse_unset_environ(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let mut n = Vec::new();
    let mut p = Some(c.rvalue);
    let complaint = format!("Trailing garbage in {}", c.lvalue);
    let invalid = format!("Invalid environment name or assignment {}", c.lvalue);
    while let Some(word) = next_assignment(c, &mut p, &complaint, &invalid) {
        let Some(k) = expanded_unquoted(c, unit_env_printf(m, u, &word), &word) else {
            continue;
        };
        if !env_assignment_is_valid(&k) && !env_name_is_valid(&k) {
            conf_log!(c, LOG_WARNING, "{invalid}, ignoring: {k}");
            continue;
        }
        n.push(k);
    }
    strv_extend_strv(field(&mut m[u]), &n, true);
    Ok(false)
}

pub fn config_parse_log_extra_fields(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().log_extra_fields.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(
        c,
        &mut p,
        ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE,
        INVALID_SYNTAX,
    ) {
        let Some(k) = expanded_unquoted(c, unit_full_printf(m, u, &word), &word) else {
            continue;
        };
        let Some((name, _)) = k.split_once('=') else {
            conf_log!(
                c,
                LOG_WARNING,
                "Log field lacks '=' character, ignoring: {k}"
            );
            continue;
        };
        if !journal_field_valid(name, false) {
            conf_log!(c, LOG_WARNING, "Log field name is invalid, ignoring: {k}");
            continue;
        }
        let fields = &mut m[u].exec_mut().log_extra_fields;
        if fields.len() >= LOG_EXTRA_FIELDS_MAX {
            conf_log!(c, LOG_WARNING, "Too many extra log fields, ignoring some.");
            return Ok(false);
        }
        fields.push(k.into_bytes());
    }
    Ok(false)
}

pub fn config_parse_log_namespace(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().log_namespace = None;
        return Ok(false);
    }
    let r = unit_full_printf_full(m, u, c.rvalue, libc::NAME_MAX as usize);
    let Some(k) = expanded_unquoted(c, r, c.rvalue) else {
        return Ok(false);
    };
    if !log_namespace_name_valid(&k) {
        conf_log!(
            c,
            LOG_WARNING,
            "Specified log namespace name is not valid, ignoring: {k}"
        );
        return Ok(false);
    }
    m[u].exec_mut().log_namespace = Some(k);
    Ok(false)
}
