//! Namespaces, system call filters, directories, credentials and what else the processes of a unit
//! get to see.

use sd_basic::conf_parser::{ParseContext, config_parse_enum, config_parse_value};
use sd_basic::creds_util::{credential_glob_valid, credential_name_valid};
use sd_basic::escape::{UnescapeFlags, cunescape_bytes};
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::filesystems::filesystem_set_find;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::image_policy::ImagePolicy;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, SyntaxLocation};
use sd_basic::mount_options::MountOptions;
use sd_basic::mountpoint_util::mount_propagation_flag_from_string;
use sd_basic::nsflags::{
    NAMESPACE_FLAGS_ALL, NAMESPACE_FLAGS_INITIAL, namespace_flags_from_string,
};
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_boolean, parse_errno, parse_size};
use sd_basic::path_util::{path_is_absolute, path_is_normalized, path_startswith};
use sd_basic::pcre2_util::{PatternCompileCase, pattern_compile_and_log};
use sd_basic::percent_util::{parse_permyriad, uint32_scale_from_permyriad};
use sd_basic::seccomp_util::{
    SeccompParseFlags, parse_syscall_and_errno, seccomp_arch_from_string,
    seccomp_parse_syscall_filter,
};
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, log_error_errno};

use indexmap::{IndexMap, IndexSet};

use super::util::{Field, INVALID_SYNTAX, expanded_unquoted, next_word};
use crate::exec_credential::{
    exec_context_put_import_credential, exec_context_put_load_credential,
    exec_context_put_set_credential,
};
use crate::execute::{
    ExecContext, ExecDirectory, ExecDirectoryFlags, ExecQuotaLimit, SECCOMP_ERROR_NUMBER_KILL,
    exec_directory_add,
};
use crate::manager::Manager;
use crate::namespace::{
    BindMount, MountImage, MountImageType, PrivateBPF, PrivatePIDs, PrivateTmp, PrivateUsers,
    ProcSubset, ProtectControlGroups, ProtectHome, ProtectHostname, ProtectProc, ProtectSystem,
    TemporaryFileSystem, bpf_delegate_attachments_from_string, bpf_delegate_commands_from_string,
    bpf_delegate_maps_from_string, bpf_delegate_programs_from_string,
};
use crate::unit::UnitIdx;
use crate::unit_printf::{
    unit_cred_printf, unit_full_printf, unit_full_printf_full, unit_path_printf,
};

const LINUX_HOST_NAME_MAX: usize = 64;
const CLONE_NEWUSER: u64 = libc::CLONE_NEWUSER as u64;

macro_rules! enum_parsers {
    ($($name:ident $type:ty, $from_string:expr;)*) => {
        $(pub fn $name(c: &ParseContext<'_>, data: &mut $type) -> Result<bool> {
            config_parse_enum(c, data, $from_string)
        })*
    };
}

enum_parsers! {
    config_parse_protect_proc ProtectProc, ProtectProc::from_string;
    config_parse_proc_subset ProcSubset, ProcSubset::from_string;
    config_parse_private_bpf PrivateBPF, |s| PrivateBPF::from_string_with_boolean(s, PrivateBPF::Yes);
    config_parse_private_tmp PrivateTmp, |s| PrivateTmp::from_string_with_boolean(s, PrivateTmp::Connected);
    config_parse_private_users PrivateUsers, |s| PrivateUsers::from_string_with_boolean(s, PrivateUsers::OnlySelf);
    config_parse_private_pids PrivatePIDs, |s| PrivatePIDs::from_string_with_boolean(s, PrivatePIDs::Yes);
    config_parse_protect_control_groups ProtectControlGroups,
        |s| ProtectControlGroups::from_string_with_boolean(s, ProtectControlGroups::Yes);
    config_parse_protect_home ProtectHome, |s| ProtectHome::from_string_with_boolean(s, ProtectHome::Yes);
    config_parse_protect_system ProtectSystem, |s| ProtectSystem::from_string_with_boolean(s, ProtectSystem::Yes);
}

pub fn config_parse_exec_mount_propagation_flag(
    c: &ParseContext<'_>,
    data: &mut u64,
) -> Result<bool> {
    config_parse_value(c, data, |s| {
        mount_propagation_flag_from_string(s).map(|flags| flags.bits())
    })
}

pub fn config_parse_bpf_delegate_commands(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    config_parse_value(c, data, bpf_delegate_commands_from_string)
}

pub fn config_parse_bpf_delegate_maps(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    config_parse_value(c, data, bpf_delegate_maps_from_string)
}

pub fn config_parse_bpf_delegate_programs(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    config_parse_value(c, data, bpf_delegate_programs_from_string)
}

pub fn config_parse_bpf_delegate_attachments(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    config_parse_value(c, data, bpf_delegate_attachments_from_string)
}

pub fn config_parse_image_policy(
    c: &ParseContext<'_>,
    data: &mut Option<ImagePolicy>,
) -> Result<bool> {
    sd_basic::image_policy::config_parse_image_policy(c.at(), c.rvalue, data).map(|()| true)
}

/// Splits off the `~` that inverts the meaning of a list. The other value is for messages, which do
/// not have it either.
fn strip_invert<'a>(c: &ParseContext<'a>) -> (bool, ParseContext<'a>) {
    let (invert, rvalue) = c
        .rvalue
        .strip_prefix('~')
        .map_or((false, c.rvalue), |s| (true, s));
    (invert, ParseContext { rvalue, ..*c })
}

pub fn config_parse_syscall_filter(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.syscall_filter.clear();
        data.syscall_filter_set = false;
        data.syscall_allow_list = false;
        return Ok(false);
    }
    let (invert, c) = strip_invert(c);
    if !data.syscall_filter_set {
        data.syscall_filter_set = true;
        data.syscall_allow_list = !invert;
        if data.syscall_allow_list {
            // Without these hardly any program would start.
            let flags = SeccompParseFlags::PERMISSIVE | SeccompParseFlags::ALLOW_LIST;
            let at = sd_basic::log::SyntaxLocation {
                config_file: None,
                config_line: 0,
                ..c.at()
            };
            seccomp_parse_syscall_filter("@default", -1, &mut data.syscall_filter, flags, at)?;
        }
    }

    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(&c, &mut p, ExtractFlags::empty(), INVALID_SYNTAX) {
        let (name, num) = match parse_syscall_and_errno(&word) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    &c,
                    LOG_WARNING,
                    e,
                    "Failed to parse syscall:errno, ignoring: {word}"
                );
                continue;
            }
        };
        if !invert && num >= 0 {
            conf_log!(
                &c,
                LOG_WARNING,
                "Allow-listed system calls cannot take error number, ignoring: {word}"
            );
            continue;
        }
        parse_syscall(
            &c,
            &name,
            num,
            &mut data.syscall_filter,
            invert,
            data.syscall_allow_list,
        )?;
    }
    Ok(false)
}

fn parse_syscall(
    c: &ParseContext<'_>,
    name: &str,
    num: i32,
    filter: &mut IndexMap<i32, i32>,
    invert: bool,
    allow_list: bool,
) -> Result {
    let mut flags = SeccompParseFlags::LOG | SeccompParseFlags::PERMISSIVE;
    flags.set(SeccompParseFlags::INVERT, invert);
    flags.set(SeccompParseFlags::ALLOW_LIST, allow_list);
    seccomp_parse_syscall_filter(name, num, filter, flags, c.at())
}

pub fn config_parse_syscall_log(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.syscall_log.clear();
        data.syscall_log_set = false;
        data.syscall_log_allow_list = false;
        return Ok(false);
    }
    let (invert, c) = strip_invert(c);
    if !data.syscall_log_set {
        data.syscall_log_set = true;
        data.syscall_log_allow_list = !invert;
    }
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(&c, &mut p, ExtractFlags::empty(), INVALID_SYNTAX) {
        parse_syscall(
            &c,
            &word,
            -1,
            &mut data.syscall_log,
            invert,
            data.syscall_log_allow_list,
        )?;
    }
    Ok(false)
}

pub fn config_parse_syscall_archs(c: &ParseContext<'_>, data: &mut IndexSet<u32>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p, ExtractFlags::UNQUOTE, INVALID_SYNTAX) {
        match seccomp_arch_from_string(&word) {
            Ok(arch) => {
                data.insert(arch);
            }
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse system call architecture \"{word}\", ignoring"
                );
            }
        }
    }
    Ok(false)
}

pub fn config_parse_syscall_errno(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    if c.rvalue.is_empty() || c.rvalue == "kill" {
        *data = SECCOMP_ERROR_NUMBER_KILL;
        return Ok(false);
    }
    match parse_errno(c.rvalue) {
        Ok(0) => conf_log!(
            c,
            LOG_WARNING,
            "Invalid error number, ignoring: {}",
            c.rvalue
        ),
        Ok(e) => *data = e,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse error number, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

pub fn config_parse_address_families(c: &ParseContext<'_>, data: &mut ExecContext) -> Result<bool> {
    let ExecContext {
        address_families,
        address_families_allow_list,
        ..
    } = data;
    if let Err(e) = sd_basic::parse_helpers::parse_address_families(
        c.rvalue,
        address_families,
        address_families_allow_list,
    ) {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to parse address family, ignoring: {}",
            c.rvalue
        );
    }
    Ok(false)
}

/// RestrictNamespaces= is stored as the namespaces that are not restricted, DelegateNamespaces= as
/// the ones that are delegated. The user namespace cannot be one of the latter.
pub fn config_parse_namespace_flags(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    let delegate = c.lvalue == "DelegateNamespaces";
    let restrict = c.lvalue == "RestrictNamespaces";
    let all = if delegate {
        NAMESPACE_FLAGS_ALL & !CLONE_NEWUSER
    } else {
        NAMESPACE_FLAGS_ALL
    };

    if c.rvalue.is_empty() {
        *data = NAMESPACE_FLAGS_INITIAL;
        return Ok(false);
    }
    // This overrides everything before.
    if let Ok(b) = parse_boolean(c.rvalue) {
        *data = if b == restrict { 0 } else { all };
        return Ok(false);
    }

    let (invert, c) = &strip_invert(c);
    let f = match namespace_flags_from_string(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse namespace type string, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let f = match (*data == NAMESPACE_FLAGS_INITIAL, invert) {
        (true, true) => !f & all,
        (true, false) => f,
        (false, true) => *data & !f,
        (false, false) => *data | f,
    };
    if f & CLONE_NEWUSER != 0 && delegate {
        conf_log!(
            c,
            LOG_WARNING,
            "The user namespace cannot be delegated with DelegateNamespaces=, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *data = f;
    Ok(false)
}

/// Adds a file system, or all of a group, or removes them if the list is of the other kind than the
/// assignment.
pub fn bpf_restrict_fs_parse_filesystem(
    at: SyntaxLocation<'_>,
    name: &str,
    data: &mut ExecContext,
    invert: bool,
    log: bool,
) {
    if name.starts_with('@') {
        let Some(set) = filesystem_set_find(name) else {
            let level = if log { LOG_WARNING } else { LOG_DEBUG };
            conf_log!(
                at,
                level,
                "bpf-restrict-fs: Unknown filesystem group, ignoring: {name}"
            );
            return;
        };
        for name in set.value {
            // Trouble with our own table is not for the user to hear of.
            bpf_restrict_fs_parse_filesystem(at, name, data, invert, false);
        }
    } else if invert != data.restrict_filesystems_allow_list {
        data.restrict_filesystems_set = true;
        data.restrict_filesystems.insert(name.into());
    } else {
        data.restrict_filesystems.shift_remove(name);
    }
}

pub fn config_parse_restrict_filesystems(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.restrict_filesystems.clear();
        data.restrict_filesystems_set = false;
        data.restrict_filesystems_allow_list = false;
        return Ok(false);
    }
    let (invert, c) = strip_invert(c);
    if !data.restrict_filesystems_set {
        data.restrict_filesystems_allow_list = !invert;
    }
    let mut p = Some(c.rvalue);
    let complaint = format!("Trailing garbage in {}", c.lvalue);
    while let Some(word) = next_word(&c, &mut p, ExtractFlags::UNQUOTE, &complaint) {
        bpf_restrict_fs_parse_filesystem(c.at(), &word, data, invert, true);
    }
    Ok(false)
}

const TUPLE: ExtractFlags = ExtractFlags::CUNESCAPE.union(ExtractFlags::UNESCAPE_SEPARATORS);
const FIELDS: ExtractFlags = TUPLE.union(ExtractFlags::DONT_COALESCE_SEPARATORS);

/// The next group of words that are separated by colons, to be split later.
fn next_tuple(p: &mut Option<&str>) -> Result<Option<String>> {
    extract_first_word(p, None, ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE)
}

/// The text with its specifiers replaced, or `None` if that failed, with the quotes of these settings.
fn expanded_double_quoted(c: &ParseContext<'_>, r: Result<String>, text: &str) -> Option<String> {
    r.map_err(|e| {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to resolve unit specifiers in \"{text}\", ignoring"
        )
    })
    .ok()
}

/// The destinations of the mounts, whose message has another wording than the one of the sources.
fn expanded_destination(c: &ParseContext<'_>, r: Result<String>, text: &str) -> Option<String> {
    r.map_err(|e| {
        conf_log_errno!(
            c,
            LOG_WARNING,
            e,
            "Failed to resolve specifiers in \"{text}\", ignoring"
        )
    })
    .ok()
}

pub fn exec_directory_flags_from_string(s: &str) -> Option<ExecDirectoryFlags> {
    match s {
        "" => Some(ExecDirectoryFlags::empty()),
        "ro" => Some(ExecDirectoryFlags::READ_ONLY),
        _ => None,
    }
}

/// Tuples of the directory, and optionally a symlink to create to it and flags.
pub fn config_parse_exec_directories(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<ExecDirectory>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).items.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let tuple = match next_tuple(&mut p) {
            Ok(Some(tuple)) => tuple,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid syntax {}={}, ignoring",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
        };
        let r = extract_many_words(&mut Some(&*tuple), Some(":"), FIELDS);
        let Ok([Some(src), dest, flags]) = r else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "Invalid syntax in {}=, ignoring: {tuple}",
                c.lvalue
            );
            return Ok(false);
        };

        let Some(source) = expanded_double_quoted(c, unit_path_printf(m, u, &src), &src) else {
            continue;
        };
        let relative = PathSimplifyWarnFlags::CHECK_RELATIVE;
        let Ok(source) = path_simplify_and_warn(&source, relative, c, c.lvalue) else {
            continue;
        };
        if path_startswith(&source, "private").is_some() {
            conf_log!(
                c,
                LOG_WARNING,
                "{}= path can't be 'private', ignoring assignment: {tuple}",
                c.lvalue
            );
            continue;
        }

        let mut symlink = None;
        if let Some(dest) = dest.filter(|dest| !dest.is_empty()) {
            if c.lvalue == "ConfigurationDirectory" {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Additional parameter is not supported for ConfigurationDirectory, ignoring: {tuple}"
                );
                continue;
            }
            let Some(dest) = expanded_double_quoted(c, unit_path_printf(m, u, &dest), &dest) else {
                continue;
            };
            let Ok(dest) = path_simplify_and_warn(&dest, relative, c, c.lvalue) else {
                continue;
            };
            symlink = Some(dest);
        }

        let flags = flags.unwrap_or_default();
        let Some(flags) = exec_directory_flags_from_string(&flags) else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid flags for {}=, ignoring: {flags}",
                c.lvalue
            );
            continue;
        };
        exec_directory_add(field(&mut m[u]), &source, symlink.as_deref(), flags)?;
    }
}

pub fn config_parse_exec_quota(c: &ParseContext<'_>, data: &mut ExecQuotaLimit) -> Result<bool> {
    data.quota_enforce = match c.rvalue {
        "" | "off" => {
            (data.quota_absolute, data.quota_scale) = (u64::MAX, u32::MAX);
            false
        }
        rvalue => {
            (data.quota_absolute, data.quota_scale) = if let Ok(r) = parse_permyriad(rvalue) {
                (u64::MAX, uint32_scale_from_permyriad(r))
            } else {
                match parse_size(rvalue, 1024) {
                    Ok(size) => (size, u32::MAX),
                    Err(e) => {
                        conf_log_errno_field!(
                            c,
                            LOG_WARNING,
                            e,
                            "Failed to parse disk quota value, ignoring: {rvalue}"
                        );
                        return Ok(false);
                    }
                }
            };
            true
        }
    };
    Ok(false)
}

/// The name in front of the colon, with its specifiers replaced, and what follows. `None` if there is
/// something wrong with it, which was logged.
fn parse_credential_name(
    c: &ParseContext<'_>,
    m: &Manager,
    u: UnitIdx,
    word: &str,
    what: &str,
    valid: fn(&str) -> bool,
) -> Option<String> {
    let id = expanded_double_quoted(c, unit_cred_printf(m, u, word), word)?;
    if !valid(&id) {
        conf_log!(c, LOG_WARNING, "{what} \"{id}\" not valid, ignoring.");
        return None;
    }
    Some(id)
}

/// `ltype` tells whether the credential is encrypted, as for the following one.
pub fn config_parse_set_credential(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().set_credentials.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    let word = match extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to extract credential name, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let (Some(word), Some(p)) = (word, p.filter(|p| !p.is_empty())) else {
        conf_log!(c, LOG_WARNING, "{INVALID_SYNTAX}, ignoring: {}", c.rvalue);
        return Ok(false);
    };
    let Some(id) = parse_credential_name(c, m, u, &word, "Credential name", credential_name_valid)
    else {
        return Ok(false);
    };

    let encrypted = c.ltype != 0;
    let data = if encrypted {
        unbase64mem(p).map_err(|e| {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Encrypted credential data not valid Base64 data, ignoring"
            )
        })
    } else {
        // With escapes the data can end in a newline.
        cunescape_bytes(p, UnescapeFlags::ACCEPT_NUL)
            .map_err(|e| conf_log_errno!(c, LOG_WARNING, e, "Can't unescape \"{p}\", ignoring"))
    };
    let Ok(data) = data else { return Ok(false) };
    exec_context_put_set_credential(m[u].exec_mut(), &id, data, encrypted)
        .map_err(|e| log_error_errno!(e, "Failed to store set credential '{}'", c.rvalue))?;
    Ok(false)
}

pub fn config_parse_load_credential(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().load_credentials.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    let r = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS);
    let Ok(Some(word)) = r else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            r,
            "{INVALID_SYNTAX}, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    };
    let Some(id) = parse_credential_name(c, m, u, &word, "Credential name", credential_name_valid)
    else {
        return Ok(false);
    };

    let path = match p.filter(|p| !p.is_empty()) {
        // The credential of the same name that was passed to the manager.
        None => id.clone(),
        Some(p) => {
            let Some(path) = expanded_double_quoted(c, unit_path_printf(m, u, p), p) else {
                return Ok(false);
            };
            let valid = if path_is_absolute(&path) {
                path_is_normalized(&path)
            } else {
                credential_name_valid(&path)
            };
            if !valid {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Credential source \"{path}\" not valid, ignoring."
                );
                return Ok(false);
            }
            path
        }
    };
    exec_context_put_load_credential(m[u].exec_mut(), &id, &path, c.ltype != 0)
        .map_err(|e| log_error_errno!(e, "Failed to store load credential '{}'", c.rvalue))?;
    Ok(false)
}

pub fn config_parse_import_credential(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().import_credentials.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    let r = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS);
    let Ok(Some(word)) = r else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            r,
            "{INVALID_SYNTAX}, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    };
    let Some(glob) = parse_credential_name(
        c,
        m,
        u,
        &word,
        "Credential name or glob",
        credential_glob_valid,
    ) else {
        return Ok(false);
    };
    let rename = p.filter(|p| !p.is_empty());
    if let Some(p) = rename
        && !credential_name_valid(p)
    {
        conf_log!(
            c,
            LOG_WARNING,
            "Credential name \"{p}\" not valid, ignoring."
        );
        return Ok(false);
    }
    exec_context_put_import_credential(m[u].exec_mut(), &glob, rename)
        .map_err(|e| log_error_errno!(e, "Failed to store import credential '{}'", c.rvalue))?;
    Ok(false)
}

/// The paths keep their modifiers: `-` if they may be missing, `+` if they are relative to the root
/// directory of the unit.
pub fn config_parse_namespace_path_strv(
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
    while let Some(word) = next_word(
        c,
        &mut p,
        ExtractFlags::UNQUOTE,
        "Failed to extract first word",
    ) {
        let (ignore_enoent, w) = word.strip_prefix('-').map_or(("", &*word), |w| ("-", w));
        let (shall_prefix, w) = w.strip_prefix('+').map_or(("", w), |w| ("+", w));
        let resolved = match unit_path_printf(m, u, w) {
            Ok(resolved) => resolved,
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to resolve unit specifiers in {w}"
                );
                continue;
            }
        };
        let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
        let Ok(resolved) = path_simplify_and_warn(&resolved, flags, c, c.lvalue) else {
            continue;
        };
        field(&mut m[u]).push(format!("{ignore_enoent}{shall_prefix}{resolved}"));
    }
    Ok(false)
}

pub fn config_parse_temporary_filesystems(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().temporary_filesystems.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(
        c,
        &mut p,
        ExtractFlags::UNQUOTE,
        "Failed to extract first word",
    ) {
        let mut w = Some(&*word);
        let path =
            match extract_first_word(&mut w, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS) {
                Ok(Some(path)) => path,
                Ok(None) => {
                    conf_log!(c, LOG_WARNING, "{INVALID_SYNTAX}, ignoring: {word}");
                    continue;
                }
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to extract first word, ignoring: {word}"
                    );
                    continue;
                }
            };
        let Some(resolved) = expanded_unquoted(c, unit_path_printf(m, u, &path), &path) else {
            continue;
        };
        let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
        let Ok(path) = path_simplify_and_warn(&resolved, flags, c, c.lvalue) else {
            continue;
        };
        let options = w.filter(|w| !w.is_empty()).map(Into::into);
        m[u].exec_mut()
            .temporary_filesystems
            .push(TemporaryFileSystem { path, options });
    }
    Ok(false)
}

pub fn config_parse_bind_paths(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().bind_mounts.clear();
        return Ok(false);
    }
    let absolute = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
    let mut p = Some(c.rvalue);
    loop {
        let tuple = match next_tuple(&mut p) {
            Ok(Some(tuple)) => tuple,
            Ok(None) => return Ok(false),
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
        let [source, destination, options, extra] =
            match extract_many_words(&mut Some(&*tuple), Some(":"), FIELDS) {
                Ok(words) if words[0].is_some() => words,
                r => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        r,
                        "Failed to parse {}=, ignoring: {tuple}",
                        c.lvalue
                    );
                    continue;
                }
            };
        if extra.is_some() {
            conf_log!(
                c,
                LOG_WARNING,
                "Too many parameters in {}=, ignoring: {tuple}",
                c.lvalue
            );
            continue;
        }

        let source = source.unwrap_or_default();
        let Some(resolved) = expanded_double_quoted(c, unit_path_printf(m, u, &source), &source)
        else {
            continue;
        };
        let (s, ignore_enoent) = resolved
            .strip_prefix('-')
            .map_or((&*resolved, false), |s| (s, true));
        let Ok(source) = path_simplify_and_warn(s, absolute, c, c.lvalue) else {
            continue;
        };

        let destination = match destination {
            None => source.clone(),
            Some(destination) => {
                let r = unit_path_printf(m, u, &destination);
                let Some(resolved) = expanded_destination(c, r, &destination) else {
                    continue;
                };
                let Ok(d) = path_simplify_and_warn(&resolved, absolute, c, c.lvalue) else {
                    continue;
                };
                d
            }
        };

        let recursive = match options.as_deref() {
            None | Some("" | "rbind") => true,
            Some("norbind") => false,
            Some(options) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Invalid option string, ignoring setting: {options}"
                );
                continue;
            }
        };
        m[u].exec_mut().bind_mounts.push(BindMount {
            source,
            destination,
            read_only: c.lvalue.contains("ReadOnly"),
            recursive,
            ignore_enoent,
            ..Default::default()
        });
    }
}

/// The rest of the description of an image: `partition:options` pairs, or the options for the root
/// partition only. `Err` if the syntax is bad, which was logged.
fn parse_image_options(
    c: &ParseContext<'_>,
    m: &Manager,
    u: UnitIdx,
    mut q: Option<&str>,
    first: Option<&str>,
) -> std::result::Result<Option<MountOptions>, ()> {
    let mut options: Option<MountOptions> = None;
    let mut set = |designator, value| {
        options
            .get_or_insert_with(MountOptions::default)
            .set(designator, Some(value));
    };
    loop {
        let rest = q.unwrap_or_default();
        let r = extract_many_words(&mut q, Some(":"), TUPLE);
        let Ok([partition, mount_options]) = r else {
            conf_log_errno_field!(c, LOG_WARNING, r, "{INVALID_SYNTAX}, ignoring: {rest}");
            return Err(());
        };
        let Some(partition) = partition else {
            return Ok(options);
        };
        let Some(mount_options) = mount_options else {
            let r = unit_full_printf(m, u, &partition);
            if let Some(resolved) = expanded_unquoted(c, r, first.unwrap_or(&partition)) {
                set(PartitionDesignator::Root, resolved);
            }
            return Ok(options);
        };
        let Some(designator) = PartitionDesignator::from_string(&partition) else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                first.map(|_| Errno::EINVAL),
                "Invalid partition name {partition}, ignoring"
            );
            continue;
        };
        let r = unit_full_printf(m, u, &mount_options);
        let Some(resolved) = expanded_unquoted(c, r, &mount_options) else {
            continue;
        };
        set(designator, resolved);
    }
}

pub fn config_parse_mount_images(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().mount_images.clear();
        return Ok(false);
    }
    let flags =
        PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::CHECK_NON_API_VFS_DEV_OK;
    let mut p = Some(c.rvalue);
    loop {
        let tuple = match next_tuple(&mut p) {
            Ok(Some(tuple)) => tuple,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid syntax {}={}, ignoring",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
        };
        let mut q = Some(&*tuple);
        let r = extract_many_words(&mut q, Some(":"), TUPLE);
        let Ok([first, second]) = r else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "Invalid syntax in {}=, ignoring: {tuple}",
                c.lvalue
            );
            return Ok(false);
        };
        let Some(first) = first else { continue };

        let (s, ignore_enoent) = first
            .strip_prefix('-')
            .map_or((&*first, false), |s| (s, true));
        let Some(source) = expanded_double_quoted(c, unit_path_printf(m, u, s), s) else {
            continue;
        };
        let Ok(source) = path_simplify_and_warn(&source, flags, c, c.lvalue) else {
            continue;
        };

        let Some(second) = second.filter(|s| !s.is_empty()) else {
            conf_log!(
                c,
                LOG_WARNING,
                "Missing destination in {}, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
            continue;
        };
        let Some(destination) = expanded_destination(c, unit_path_printf(m, u, &second), &second)
        else {
            continue;
        };
        let Ok(destination) = path_simplify_and_warn(&destination, flags, c, c.lvalue) else {
            continue;
        };

        let Ok(mount_options) = parse_image_options(c, m, u, q, Some(&first)) else {
            return Ok(false);
        };
        m[u].exec_mut().mount_images.push(MountImage {
            source,
            destination: Some(destination),
            mount_options,
            ignore_enoent,
            kind: MountImageType::Discrete,
        });
    }
}

pub fn config_parse_extension_images(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].exec_mut().extension_images.clear();
        return Ok(false);
    }
    let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::CHECK_NON_API_VFS;
    let mut p = Some(c.rvalue);
    loop {
        let tuple = match next_tuple(&mut p) {
            Ok(Some(tuple)) => tuple,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid syntax {}={}, ignoring",
                    c.lvalue,
                    c.rvalue
                );
                return Ok(false);
            }
        };
        let mut q = Some(&*tuple);
        let r = extract_first_word(&mut q, Some(":"), TUPLE);
        let Ok(source) = r else {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                r,
                "Invalid syntax in {}=, ignoring: {tuple}",
                c.lvalue
            );
            return Ok(false);
        };
        let Some(source) = source else { continue };

        let (s, ignore_enoent) = source
            .strip_prefix('-')
            .map_or((&*source, false), |s| (s, true));
        let Some(source) = expanded_double_quoted(c, unit_path_printf(m, u, s), s) else {
            continue;
        };
        let Ok(source) = path_simplify_and_warn(&source, flags, c, c.lvalue) else {
            continue;
        };

        let Ok(mount_options) = parse_image_options(c, m, u, q, None) else {
            return Ok(false);
        };
        m[u].exec_mut().extension_images.push(MountImage {
            source,
            destination: None,
            mount_options,
            ignore_enoent,
            kind: MountImageType::Extension,
        });
    }
}

pub fn config_parse_log_filter_patterns(
    c: &ParseContext<'_>,
    data: &mut ExecContext,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.log_filter_allowed_patterns.clear();
        data.log_filter_denied_patterns.clear();
        return Ok(false);
    }
    let (is_denylist, pattern) = c
        .rvalue
        .strip_prefix('~')
        .map_or((false, c.rvalue), |s| (true, s));
    if pattern.is_empty() {
        conf_log!(
            c,
            LOG_WARNING,
            "Regex pattern invalid, ignoring: {}={}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    if pattern_compile_and_log(pattern, PatternCompileCase::Auto).is_err() {
        return Ok(false);
    }
    let patterns = if is_denylist {
        &mut data.log_filter_denied_patterns
    } else {
        &mut data.log_filter_allowed_patterns
    };
    patterns.insert(pattern.into());
    Ok(false)
}

/// The mode, optionally with the name to set.
pub fn config_parse_protect_hostname(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let (mode, hostname) = if c.rvalue.is_empty() {
        (ProtectHostname::No, None)
    } else {
        let (mode, name) = c
            .rvalue
            .split_once(':')
            .map_or((c.rvalue, None), |(mode, name)| (mode, Some(name)));
        let hostname = match name {
            None => None,
            Some(name) => {
                let r = unit_full_printf_full(m, u, name, LINUX_HOST_NAME_MAX);
                let Some(h) = super::util::expanded(c, r, name) else {
                    return Ok(false);
                };
                if !hostname_is_valid(&h, ValidHostnameFlags::empty()) {
                    conf_log!(
                        c,
                        LOG_WARNING,
                        "Invalid hostname is specified to {}=, ignoring: {h}",
                        c.lvalue
                    );
                    return Ok(false);
                }
                Some(h)
            }
        };
        match ProtectHostname::from_string_with_boolean(mode, ProtectHostname::Yes) {
            Some(mode) if mode != ProtectHostname::No || hostname.is_none() => (mode, hostname),
            _ => return c.parse_error_full(None, false),
        }
    };
    let context = m[u].exec_mut();
    context.protect_hostname = mode;
    context.private_hostname = hostname;
    Ok(true)
}
