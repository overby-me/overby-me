//! The syntax of tmpfiles.d(5).

use std::sync::atomic::{AtomicBool, Ordering};

use sd_basic::acl_util::parse_acl;
use sd_basic::capability_util::{all_capabilities, capability_from_name};
use sd_basic::chattr_util::*;
use sd_basic::creds_util::{credential_name_valid, read_credential};
use sd_basic::devnum_util::parse_devnum;
use sd_basic::escape::{UnescapeFlags, cunescape_bytes};
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::fs_util::access_nofollow;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING, SyntaxLocation};
use sd_basic::parse_util::parse_mode;
use sd_basic::path_util::{
    empty_or_root, path_is_absolute, path_join, path_simplify, path_startswith,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::specifier::{
    Specifier, SpecifierData, common_creds_specifiers, common_system_specifiers,
    common_tmp_specifiers, specifier_printf, specifier_user_home,
};
use sd_basic::string_util::{WHITESPACE, empty_or_dash, in_charset, split_pair};
use sd_basic::time::parse_sec;
use sd_basic::user_util::{
    UserCredsFlags, get_group_creds, get_user_creds_uid, parse_gid, parse_uid, strerror_group,
    strerror_user,
};
use sd_basic::virt::running_in_chroot;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_full,
    log_full_errno, log_syntax, log_syntax_errno, log_syntax_errno_field, log_warning,
    log_warning_errno, log_warning_errno_field,
};
use sd_shared::log_error_synthetic;

use crate::item::{AgeBy, Attributes, FCapsUpdate, Item, ItemType, Setting};
use crate::offline_passwd::{name_to_gid_offline, name_to_uid_offline};
use crate::{Args, Context, ItemArray};

const PATH_MAX: usize = libc::PATH_MAX as usize;

/// Not an error: the system is not set up completely yet, or a variable is not set.
pub fn errno_is_noinfo(e: Errno) -> bool {
    matches!(
        e,
        Errno::EUNATCH | Errno::ENOMEDIUM | Errno::ENOPKG | Errno::ENXIO
    )
}

fn specifier_directory(
    c: char,
    _: SpecifierData<'_>,
    _: Option<&str>,
    scope: &RuntimeScope,
) -> Result<Option<String>> {
    let user = *scope == RuntimeScope::User;
    let (path, suffix) = match (c, user) {
        ('t', false) => (SdPath::SystemRuntime, None),
        ('t', true) => (SdPath::UserRuntime, None),
        ('S', false) => (SdPath::SystemStatePrivate, None),
        ('S', true) => (SdPath::UserStatePrivate, None),
        ('C', false) => (SdPath::SystemStateCache, None),
        ('C', true) => (SdPath::UserStateCache, None),
        ('L', false) => (SdPath::SystemStateLogs, None),
        ('L', true) => (SdPath::UserStatePrivate, Some("log")),
        (_, false) => (SdPath::SystemShared, None),
        (_, true) => (SdPath::UserShared, None),
    };
    sd_path_lookup(path, suffix).map(Some)
}

fn specifier_table(scope: RuntimeScope) -> Vec<Specifier<'static, RuntimeScope>> {
    let mut table = vec![Specifier::plain('h', specifier_user_home)];
    table.extend(['C', 'D', 'L', 'S', 't'].map(|c| Specifier::plain(c, specifier_directory)));
    table.extend(common_system_specifiers());
    table.extend(common_creds_specifiers(scope));
    table.extend(common_tmp_specifiers());
    table
}

/// Where we are, for messages.
#[derive(Clone, Copy)]
struct At<'a> {
    fname: &'a str,
    line: u32,
}

impl At<'_> {
    fn location(&self) -> SyntaxLocation<'_> {
        SyntaxLocation {
            unit: None,
            config_file: Some(self.fname),
            config_line: self.line,
        }
    }

    /// The user is only told once, and not at all if a tree is being set up which lacks it by nature.
    fn log_unresolvable_specifier(&self, args: &Args) {
        static NOTIFIED: AtomicBool = AtomicBool::new(false);

        let notified = NOTIFIED.swap(true, Ordering::Relaxed);
        let quiet = notified || args.root.is_some() || running_in_chroot() == Ok(true);
        let level = if quiet { LOG_DEBUG } else { LOG_NOTICE };
        log_syntax!(
            self.location(),
            level,
            "Failed to resolve specifier: {}, skipping.",
            if args.runtime_scope == RuntimeScope::User {
                "Required $XDG_... variable not defined"
            } else {
                "uninitialized /etc/ detected"
            }
        );
        if !notified {
            log_full!(
                level,
                "All rules containing unresolvable specifiers will be skipped."
            );
        }
    }
}

/// Logs at the position, marks the configuration as invalid and returns the error.
macro_rules! invalid {
    ($at:expr, $flag:expr, $($arg:tt)+) => {{
        *$flag = true;
        log_syntax!($at.location(), LOG_ERR, $($arg)+);
        return Err(Errno::EBADMSG);
    }};
}

fn parse_xattrs_from_arg(i: &mut Item) {
    let argument = i.arg().to_string();
    let mut p = Some(argument.as_str());
    loop {
        let flags = ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE;
        let xattr = match extract_first_word(&mut p, None, flags) {
            Ok(Some(xattr)) => xattr,
            Ok(None) => break,
            Err(e) => {
                let p = p.unwrap_or("");
                log_warning_errno!(e, "Failed to parse extended attribute '{p}', ignoring");
                break;
            }
        };
        match split_pair(&xattr, "=") {
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Failed to parse extended attribute, ignoring: {xattr}"
                );
            }
            Ok(("", _) | (_, "")) => {
                log_warning!("Malformed extended attribute found, ignoring: {xattr}")
            }
            Ok((name, value)) => i.xattrs.push((name.into(), value.into())),
        }
    }
}

fn parse_acls_from_arg(args: &Args, i: &mut Item) {
    // Without appending the list is not changed any more later, so it can have its mask now.
    match parse_acl(i.arg(), !i.append_or_force) {
        Ok(acl) => i.acl = acl,
        Err(e) => {
            let quiet = args.graceful && matches!(e, Errno::EINVAL | Errno::ENOENT | Errno::ESRCH);
            let level = if quiet { LOG_DEBUG } else { LOG_WARNING };
            log_full_errno!(level, e, "Failed to parse ACL \"{}\", ignoring", i.arg());
        }
    }
}

/// Something like `cap_net_raw,cap_dac_override=ep rootuid=1000`.
fn capability_vfs_from_string(s: &str) -> Result<FCapsUpdate> {
    let mut set = FCapsUpdate::default();
    let mut p = Some(s);
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RELAX;
    while let Some(word) = extract_first_word(&mut p, None, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to split words from '{s}'"))?
    {
        let Some(sep) = word.find(['=', '+', '-']) else {
            log_debug!("Failed to parse key/value '{word}'");
            return Err(Errno::EINVAL);
        };
        let (keys, value) = (&word[..sep], &word[sep + 1..]);
        let sep = word.as_bytes()[sep];

        if sep == b'=' && keys == "rootuid" {
            let uid = parse_uid(value)
                .map_err(|e| log_debug_errno!(e, "Failed to parse rootuid value '{value}'"))?;
            set.rootuid = Some(uid);
            continue;
        }
        if !in_charset(value, "eip") {
            log_debug!("Failed to parse value '{value}'");
            return Err(Errno::EINVAL);
        }

        let mut caps = 0;
        if keys.is_empty() {
            caps = all_capabilities();
        }
        for key in keys.split(',').filter(|k| !k.is_empty()) {
            if key == "all" {
                caps = all_capabilities();
            } else {
                caps |= 1
                    << capability_from_name(key)
                        .map_err(|e| log_debug_errno!(e, "Failed to parse capability '{key}'"))?;
            }
        }

        for (c, patch) in [
            ('p', &mut set.permitted),
            ('i', &mut set.inheritable),
            ('e', &mut set.effective),
        ] {
            let named = value.contains(c);
            if sep == b'=' || (sep == b'-' && named) {
                patch.mask |= caps;
            }
            if named {
                if sep == b'-' {
                    patch.set &= !caps
                } else {
                    patch.set |= caps
                }
            }
        }
    }
    Ok(set)
}

fn parse_caps_from_arg(args: &Args, i: &mut Item) {
    match capability_vfs_from_string(i.arg()) {
        Ok(fcaps) => i.fcaps = Some(fcaps),
        Err(e) => {
            let level = if args.graceful {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(
                level,
                e,
                "Failed to parse capabilities \"{}\", ignoring",
                i.arg()
            );
        }
    }
}

fn parse_attribute_from_arg(i: &mut Item) -> Result {
    /// As in chattr(1).
    const ATTRIBUTES: [(char, u32); 15] = [
        ('A', FS_NOATIME_FL),
        ('S', FS_SYNC_FL),
        ('D', FS_DIRSYNC_FL),
        ('a', FS_APPEND_FL),
        ('c', FS_COMPR_FL),
        ('d', FS_NODUMP_FL),
        ('e', FS_EXTENT_FL),
        ('i', FS_IMMUTABLE_FL),
        ('j', FS_JOURNAL_DATA_FL),
        ('s', FS_SECRM_FL),
        ('u', FS_UNRM_FL),
        ('t', FS_NOTAIL_FL),
        ('T', FS_TOPDIR_FL),
        ('C', FS_NOCOW_FL),
        ('P', FS_PROJINHERIT_FL),
    ];

    let p = i.arg();
    let (mode, p) = match p.chars().next() {
        Some(c @ ('+' | '-' | '=')) => (c, &p[1..]),
        _ => ('+', p),
    };
    if p.is_empty() && mode != '=' {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Setting file attribute on '{}' needs an attribute specification.",
            i.path
        ));
    }

    let mut a = Attributes { value: 0, mask: 0 };
    for c in p.chars() {
        let Some((_, v)) = ATTRIBUTES.iter().find(|(name, _)| *name == c) else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown file attribute '{c}' on '{}'.",
                i.path
            ));
        };
        if mode == '-' {
            a.value &= !v
        } else {
            a.value |= v
        }
        a.mask |= v;
    }
    if mode == '=' {
        a.mask |= CHATTR_ALL_FL;
    }
    i.attributes = Some(a);
    Ok(())
}

fn parse_age_by_from_arg(s: &str, i: &mut Item) -> Result {
    let (mut files, mut dirs) = (AgeBy::empty(), AgeBy::empty());
    for c in s.chars().filter(|c| !WHITESPACE.contains(*c)) {
        let flag = match c.to_ascii_lowercase() {
            'a' => AgeBy::ATIME,
            'b' => AgeBy::BTIME,
            'c' => AgeBy::CTIME,
            'm' => AgeBy::MTIME,
            _ => return Err(Errno::EINVAL),
        };
        // An uppercase letter is about directories.
        *(if c.is_ascii_uppercase() {
            &mut dirs
        } else {
            &mut files
        }) |= flag;
    }
    if files.is_empty() && dirs.is_empty() {
        return Err(Errno::EINVAL);
    }
    i.age_by_file = if files.is_empty() {
        AgeBy::DEFAULT_FILE
    } else {
        files
    };
    i.age_by_dir = if dirs.is_empty() {
        AgeBy::DEFAULT_DIR
    } else {
        dirs
    };
    Ok(())
}

fn should_include_path(args: &Args, path: &str) -> bool {
    let find = |prefixes: &[String]| {
        prefixes
            .iter()
            .find(|p| path_startswith(path, p).is_some())
            .cloned()
    };
    if let Some(prefix) = find(&args.exclude_prefixes) {
        log_debug!("Entry \"{path}\" matches exclude prefix \"{prefix}\", skipping.");
        return false;
    }
    if let Some(prefix) = find(&args.include_prefixes) {
        log_debug!("Entry \"{path}\" matches include prefix \"{prefix}\".");
        return true;
    }
    if args.include_prefixes.is_empty() {
        return true;
    }
    log_debug!("Entry \"{path}\" does not match any include prefix, skipping.");
    false
}

fn specifier_expansion_from_arg(
    args: &Args,
    table: &[Specifier<RuntimeScope>],
    i: &mut Item,
) -> Result {
    use ItemType::*;

    let Some(argument) = &i.argument else {
        return Ok(());
    };
    let expand =
        |s: &str, max| specifier_printf(s, max, table, args.root.as_deref(), &args.runtime_scope);
    match i.type_ {
        CopyFiles | CreateSymlink | CreateFile | TruncateFile | WriteFile => {
            let unescaped = cunescape_bytes(argument, UnescapeFlags::empty()).map_err(|e| {
                log_error_errno_field!(e, "Failed to unescape parameter to write: {argument}")
            })?;
            let mut expanded = Vec::with_capacity(unescaped.len());
            for chunk in unescaped.utf8_chunks() {
                expanded.extend(expand(chunk.valid(), PATH_MAX - 1)?.into_bytes());
                expanded.extend(chunk.invalid());
            }
            if expanded.len() >= PATH_MAX {
                return Err(Errno::ENAMETOOLONG);
            }
            match String::from_utf8(expanded) {
                Ok(argument) => i.argument = Some(argument),
                Err(e) if matches!(i.type_, CreateFile | TruncateFile | WriteFile) => {
                    i.binary_argument = Some(e.into_bytes());
                }
                Err(_) => return Err(Errno::EILSEQ),
            }
        }
        SetXattr | RecursiveSetXattr => {
            for (name, value) in &mut i.xattrs {
                *name = expand(name, usize::MAX)?;
                *value = expand(value, usize::MAX)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Lines that refer to the same file must have the same path, or conflicts between them go unnoticed.
/// We cannot resolve symlinks, which may not exist yet, but this one is well-known.
fn patch_var_run(at: At, path: String) -> String {
    match path_startswith(&path, "/var/run/") {
        None | Some("") => path,
        Some(k) => {
            let n = path_join(&["/run", k]);
            log_syntax!(
                at.location(),
                LOG_NOTICE,
                "Line references path below legacy directory /var/run/, updating {path} → {n}; please update the \
                 tmpfiles.d/ drop-in file accordingly."
            );
            n
        }
    }
}

fn find_uid(c: &Context, user: &str) -> Result<libc::uid_t> {
    if let Ok(uid) = parse_uid(user) {
        return Ok(uid);
    }
    match c.args.root.as_deref() {
        None => get_user_creds_uid(user, UserCredsFlags::empty()).map(|(_, uid)| uid),
        Some(_) if user == "root" => Ok(0),
        root => name_to_uid_offline(root, user, &c.uid_cache),
    }
}

fn find_gid(c: &Context, group: &str) -> Result<libc::gid_t> {
    if let Ok(gid) = parse_gid(group) {
        return Ok(gid);
    }
    match c.args.root.as_deref() {
        None => get_group_creds(group, UserCredsFlags::empty()).map(|(_, gid)| gid),
        Some(_) if group == "root" => Ok(0),
        root => name_to_gid_offline(root, group, &c.gid_cache),
    }
}

/// Whether two lines for the same path want the same.
fn item_compatible(a: &Item, b: &Item) -> bool {
    if !a.type_.takes_ownership() || !b.type_.takes_ownership() {
        return true;
    }
    a.data() == b.data()
        && a.uid == b.uid
        && a.gid == b.gid
        && (a.mode_set, a.mode, a.mode_only_create) == (b.mode_set, b.mode, b.mode_only_create)
        && a.age == b.age
        && (a.age_by_file, a.age_by_dir) == (b.age_by_file, b.age_by_dir)
        && a.mask_perms == b.mask_perms
        && a.keep_first_level == b.keep_first_level
        && a.major_minor == b.major_minor
}

fn is_duplicated_item(existing: &ItemArray, i: &Item) -> bool {
    // Several lines can append to a file.
    let appends = |i: &Item| i.type_ == ItemType::WriteFile && i.append_or_force;
    existing
        .items
        .iter()
        .any(|e| !item_compatible(e, i) && !(appends(e) && appends(i)))
}

#[expect(
    clippy::too_many_lines,
    reason = "the checks have to be in the order of C's parse_line(), which decides about the error"
)]
pub fn parse_line(
    c: &mut Context,
    fname: &str,
    line: u32,
    buffer: &str,
    invalid_config: &mut bool,
) -> Result {
    use ItemType::*;

    let at = At { fname, line };
    let table = specifier_table(c.args.runtime_scope);

    let mut rest = Some(buffer);
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::CUNESCAPE;
    let words = extract_many_words::<6>(&mut rest, None, flags).map_err(|e| {
        *invalid_config |= matches!(e, Errno::EINVAL | Errno::EBADSLT);
        log_syntax_errno!(at.location(), LOG_ERR, e, "Failed to parse line")
    })?;
    let [Some(action), Some(path), mode, user, group, age] = words else {
        invalid!(at, invalid_config, "Syntax error.");
    };
    let set = |s: Option<String>| s.filter(|s| !empty_or_dash(s));
    let argument = rest.map(str::to_string).filter(|a| !empty_or_dash(a));

    let Some(type_) = action.bytes().next().map(char::from) else {
        invalid!(at, invalid_config, "Command too short '{action}'.");
    };
    let mut seen = String::new();
    // The type is one byte, so what follows it can be the rest of a character.
    let modifiers = action.get(1..).unwrap_or("\u{fffd}");
    for m in modifiers.chars() {
        if !"!+-=~^$?".contains(m) || seen.contains(m) {
            invalid!(at, invalid_config, "Unknown modifiers in command: {action}");
        }
        seen.push(m);
    }
    let has = |m: char| seen.contains(m);
    let (unbase64, from_cred) = (has('~'), has('^'));

    if has('!') && !c.args.boot {
        log_syntax!(
            at.location(),
            LOG_DEBUG,
            "Ignoring entry {action} \"{path}\" because --boot is not specified."
        );
        return Ok(());
    }

    let root = c.args.root.clone();
    let path = match specifier_printf(
        &path,
        PATH_MAX - 1,
        &table,
        root.as_deref(),
        &c.args.runtime_scope,
    ) {
        Ok(path) => path,
        Err(e) if errno_is_noinfo(e) => {
            at.log_unresolvable_specifier(&c.args);
            return Ok(());
        }
        Err(e) => {
            *invalid_config |= matches!(e, Errno::EINVAL | Errno::EBADSLT);
            return Err(log_syntax_errno!(
                at.location(),
                LOG_ERR,
                e,
                "Failed to replace specifiers in '{path}'"
            ));
        }
    };
    let path = patch_var_run(at, path);
    if !path_is_absolute(&path) {
        invalid!(at, invalid_config, "Path '{path}' not absolute.");
    }

    let Some(type_) = u8::try_from(type_).ok().and_then(ItemType::new) else {
        invalid!(at, invalid_config, "Unknown command type '{type_}'.");
    };
    let mut i = Item::new(type_, path_simplify(&path));
    i.argument = argument;
    i.append_or_force = has('+');
    i.allow_failure = has('-');
    i.try_replace = has('=');
    i.purge = has('$');
    i.ignore_if_target_missing = has('?');

    // What the argument is, for types that need one, and why it cannot be encoded.
    let (required, no_base64) = match type_ {
        CreateDirectory
        | CreateSubvolume
        | CreateSubvolumeInheritQuota
        | CreateSubvolumeNewQuota
        | EmptyDirectory
        | TruncateDirectory
        | CreateFifo
        | IgnorePath
        | IgnoreDirectoryPath
        | RemovePath
        | RecursiveRemovePath
        | AdjustMode
        | RelabelPath
        | RecursiveRelabelPath => {
            if i.argument.is_some() {
                invalid!(
                    at,
                    invalid_config,
                    "{} lines don't take argument fields.",
                    type_.as_char()
                );
            }
            ("", "")
        }
        CreateFile | TruncateFile => ("", ""),
        CreateSymlink => ("", "symlink targets"),
        WriteFile => ("Write file", ""),
        CopyFiles => ("", "copy sources"),
        CreateCharDevice | CreateBlockDevice => ("Device file", "device node creation"),
        SetXattr | RecursiveSetXattr => ("Set extended attribute", "extended attributes"),
        SetAcl | RecursiveSetAcl => ("Set ACLs", "ACLs"),
        SetFcaps | RecursiveSetFcaps => ("Set capabilities", "capabilities"),
        SetAttribute | RecursiveSetAttribute => ("Set file attribute", "file attributes"),
    };
    if unbase64 && !no_base64.is_empty() {
        invalid!(
            at,
            invalid_config,
            "base64 decoding not supported for {no_base64}."
        );
    }
    if i.argument.is_none() && !required.is_empty() {
        invalid!(at, invalid_config, "{required} requires argument.");
    }

    match type_ {
        CreateCharDevice | CreateBlockDevice => {
            i.major_minor = parse_devnum(i.arg()).inspect_err(|e| {
                *invalid_config = true;
                log_syntax_errno_field!(
                    at.location(),
                    LOG_ERR,
                    e,
                    "Can't parse device file major/minor '{}'.",
                    i.arg()
                );
            })?;
        }
        SetXattr | RecursiveSetXattr => parse_xattrs_from_arg(&mut i),
        SetAcl | RecursiveSetAcl => parse_acls_from_arg(&c.args, &mut i),
        SetFcaps | RecursiveSetFcaps => parse_caps_from_arg(&c.args, &mut i),
        SetAttribute | RecursiveSetAttribute => {
            parse_attribute_from_arg(&mut i).inspect_err(|e| {
                *invalid_config |= matches!(e, Errno::EINVAL | Errno::EBADSLT);
            })?;
        }
        _ => {}
    }

    if i.purge && !type_.needs_purge() {
        invalid!(
            at,
            invalid_config,
            "Purge flag '$' combined with line type '{}' which does not support purging.",
            type_.as_char()
        );
    }
    if i.ignore_if_target_missing && !type_.supports_ignore_if_target_missing() {
        invalid!(
            at,
            invalid_config,
            "Modifier '?' combined with line type '{}' which does not support this modifier.",
            type_.as_char()
        );
    }
    if !should_include_path(&c.args, &i.path) {
        return Ok(());
    }

    if !unbase64 {
        match specifier_expansion_from_arg(&c.args, &table, &mut i) {
            Ok(()) => {}
            Err(e) if errno_is_noinfo(e) => {
                at.log_unresolvable_specifier(&c.args);
                return Ok(());
            }
            Err(e) => {
                *invalid_config |= matches!(e, Errno::EINVAL | Errno::EBADSLT);
                return Err(log_syntax_errno!(
                    at.location(),
                    LOG_ERR,
                    e,
                    "Failed to substitute specifiers in argument"
                ));
            }
        }
    }

    if matches!(type_, CreateSymlink | CopyFiles) && i.argument.is_none() {
        i.argument = Some(path_join(&["/usr/share/factory", &i.path]));
    }
    if type_ == CopyFiles {
        let mut source = i.arg().to_string();
        if !path_is_absolute(&source) {
            invalid!(
                at,
                invalid_config,
                "Source path '{source}' is not absolute."
            );
        }
        if let Some(root) = root.as_deref().filter(|r| !empty_or_root(Some(r))) {
            source = path_join(&[root, &source]);
        }
        source = path_simplify(&source);
        if access_nofollow(&source, libc::F_OK) == Err(Errno::ENOENT) {
            log_syntax!(
                at.location(),
                LOG_DEBUG,
                "Copy source path '{source}' does not exist, skipping line."
            );
            return Ok(());
        }
        i.argument = Some(source);
    }

    if from_cred {
        let Some(name) = i.argument.as_deref() else {
            log_syntax!(
                at.location(),
                LOG_ERR,
                "Reading from credential requested, but no credential name specified."
            );
            return Err(Errno::EINVAL);
        };
        if !credential_name_valid(name) {
            log_syntax!(at.location(), LOG_ERR, "Credential name not valid: {name}");
            return Err(Errno::EINVAL);
        }
        match read_credential(name) {
            Ok(data) => i.binary_argument = Some(data),
            Err(Errno::ENXIO | Errno::ENOENT) => {
                log_syntax!(
                    at.location(),
                    LOG_DEBUG,
                    "Credential '{name}' not specified, skipping line."
                );
                return Ok(());
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to read credential '{name}'")),
        }
    }

    if unbase64 && i.has_argument() {
        let data = unbase64mem(i.data()).map_err(|e| {
            log_syntax_errno!(
                at.location(),
                LOG_ERR,
                e,
                "Failed to base64 decode specified argument '{}'",
                i.arg()
            )
        })?;
        i.binary_argument = Some(data);
    }

    if let Some(root) = root.as_deref().filter(|r| !empty_or_root(Some(r))) {
        i.path = path_join(&[root, &i.path]);
    }

    let mut missing_user_or_group = false;
    let mut resolve = |name: Option<String>,
                       what: &str,
                       find: fn(&Context, &str) -> Result<u32>,
                       strerror: fn(Errno) -> String|
     -> Result<Option<Setting<u32>>> {
        let Some(name) = set(name) else {
            return Ok(None);
        };
        let (name, only_create) = name
            .strip_prefix(':')
            .map_or((name.as_str(), false), |n| (n, true));
        match find(c, name) {
            Ok(value) => Ok(Some(Setting { value, only_create })),
            Err(e @ Errno::ESRCH) if c.args.graceful => {
                log_syntax_errno!(
                    at.location(),
                    LOG_DEBUG,
                    e,
                    "{}: {what} '{name}' not found, not adjusting ownership.",
                    i.path
                );
                missing_user_or_group = true;
                Ok(None)
            }
            Err(e) => {
                *invalid_config = true;
                Err(log_syntax_errno_field!(
                    at.location(),
                    LOG_ERR,
                    e,
                    "Failed to resolve {what} '{name}': {}",
                    strerror(e)
                ))
            }
        }
    };
    let uid = resolve(user, "user", find_uid, strerror_user)?;
    let gid = resolve(group, "group", find_gid, strerror_group)?;
    (i.uid, i.gid) = (uid, gid);

    if let Some(mode) = set(mode) {
        let mm = mode.trim_start_matches(['~', ':']);
        let prefix = &mode[..mode.len() - mm.len()];
        i.mask_perms = prefix.contains('~');
        i.mode_only_create = prefix.contains(':');
        i.mode = parse_mode(mm).inspect_err(|e| {
            *invalid_config = true;
            log_syntax_errno_field!(at.location(), LOG_ERR, e, "Invalid mode '{mode}'.");
        })?;
        i.mode_set = true;
    } else {
        let directory = matches!(
            type_,
            CreateDirectory
                | TruncateDirectory
                | CreateSubvolume
                | CreateSubvolumeInheritQuota
                | CreateSubvolumeNewQuota
        );
        i.mode = if directory { 0o755 } else { 0o644 };
    }

    // Special bits have a meaning only together with the owner.
    if missing_user_or_group && i.mode & !0o777 != 0 {
        let adjusted = i.mode & 0o777;
        log_syntax!(
            at.location(),
            LOG_INFO,
            "Changing mode 0{:o} to 0{adjusted:o} because of changed ownership.",
            i.mode
        );
        i.mode = adjusted;
    }

    if let Some(age) = set(age) {
        let mut a = age.as_str();
        if let Some(rest) = a.strip_prefix('~') {
            if type_ == RemovePath {
                invalid!(
                    at,
                    invalid_config,
                    "Age modifier '~' is not supported for {} lines.",
                    type_.as_char()
                );
            }
            i.keep_first_level = true;
            a = rest;
        }
        if let Ok((age_by, seconds)) = split_pair(a, ":") {
            parse_age_by_from_arg(age_by, &mut i).inspect_err(|e| {
                *invalid_config = true;
                log_syntax_errno_field!(at.location(), LOG_ERR, e, "Invalid age-by '{age_by}'.");
            })?;
            a = seconds;
        }
        let age = parse_sec(a).inspect_err(|e| {
            *invalid_config = true;
            log_syntax_errno_field!(at.location(), LOG_ERR, e, "Invalid age '{a}'.");
        })?;
        i.age = Some(age);
    }

    let map = if type_.needs_glob() {
        &mut c.globs
    } else {
        &mut c.items
    };
    let existing = match map.get(&i.path) {
        Some(existing) => {
            if is_duplicated_item(&c.arrays[*existing], &i) {
                log_syntax!(
                    at.location(),
                    LOG_NOTICE,
                    "Duplicate line for path \"{}\", ignoring.",
                    i.path
                );
                return Ok(());
            }
            *existing
        }
        None => {
            map.insert(i.path.clone(), c.arrays.len());
            c.arrays.push(ItemArray::default());
            c.arrays.len() - 1
        }
    };
    // First create something, then adjust it.
    let items = &mut c.arrays[existing].items;
    items.push(i);
    items.sort_by_key(|i| (!i.type_.takes_ownership(), i.type_));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::FCapsPatch;

    fn parse(lines: &[&str]) -> (Context, bool) {
        let mut c = Context::new(Args::default());
        let mut invalid = false;
        for (line, n) in lines.iter().zip(1..) {
            let _ = parse_line(&mut c, "test", n, line, &mut invalid);
        }
        (c, invalid)
    }

    fn item(line: &str) -> Item {
        let (mut c, invalid) = parse(&[line]);
        assert!(!invalid, "{line}");
        c.arrays.remove(0).items.remove(0)
    }

    #[test]
    fn contents_can_be_any_bytes() {
        let i = item(r"w /tmp/foo - - - - a\xff%%\x01b");
        assert_eq!(i.data(), b"a\xff%\x01b");
        assert_eq!(item(r"f /tmp/foo - - - - \xc3\xbc").data(), "ü".as_bytes());
        // Those of a path have to be text.
        let (c, _) = parse(&[r"L /tmp/foo - - - - /a\xff"]);
        assert!(c.arrays.is_empty());
    }

    #[test]
    fn fields() {
        let i = item("d+ /tmp//foo/ ~:1750 0 :5 ~aB:10d");
        assert_eq!(
            (i.type_, i.path.as_str(), i.mode),
            (ItemType::CreateDirectory, "/tmp/foo", 0o1750)
        );
        assert!(
            i.mode_set
                && i.mask_perms
                && i.mode_only_create
                && i.append_or_force
                && i.keep_first_level
        );
        assert_eq!(
            i.uid,
            Some(Setting {
                value: 0,
                only_create: false
            })
        );
        assert_eq!(
            i.gid,
            Some(Setting {
                value: 5,
                only_create: true
            })
        );
        assert_eq!(i.age, Some(10 * 86400 * 1_000_000));
        assert_eq!((i.age_by_file, i.age_by_dir), (AgeBy::ATIME, AgeBy::BTIME));

        let i = item("f~ /a - - - - aGVsbG8K");
        assert_eq!(
            (i.data(), i.mode, i.mode_set),
            (&b"hello\n"[..], 0o644, false)
        );
        assert_eq!(
            item("f /a - - - - x%%y\\x41 z").argument.as_deref(),
            Some("x%yA z")
        );
        assert_eq!(
            item("L /a/b").argument.as_deref(),
            Some("/usr/share/factory/a/b")
        );
        assert_eq!(item("r /var/run/foo").path, "/run/foo");
    }

    #[test]
    fn invalid_lines() {
        for line in [
            "d",
            "\"\" /foo",
            "foo /foo",
            "d++ /foo",
            "Y /foo",
            "d foo",
            "d /foo - - - - argument",
            "w /foo",
            "c~ /foo - - - - 1:2",
            "c /foo - - - - 1",
            "d /foo 9999",
            "d /foo - - - bad",
            "d /foo - - - x:10d",
            "r /foo - - - ~10d",
            "r$ /foo",
            "f? /foo",
            "h /foo - - - - z",
            "h /foo - - - - +",
            "C /foo - - - - relative",
        ] {
            assert!(parse(&[line]).1, "{line}");
        }
    }

    #[test]
    fn duplicate_lines() {
        let count = |lines: &[&str]| {
            parse(lines)
                .0
                .arrays
                .iter()
                .map(|a| a.items.len())
                .sum::<usize>()
        };
        assert_eq!(count(&["d /foo", "d /foo"]), 2);
        assert_eq!(count(&["d /foo", "d /foo 0700"]), 1);
        assert_eq!(count(&["w /foo - - - - a", "w /foo - - - - b"]), 1);
        assert_eq!(count(&["w+ /foo - - - - a", "w+ /foo - - - - b"]), 2);
        // Owner, mode and the like are up to other types.
        assert_eq!(count(&["z /foo 0700", "z /foo 0755", "x /foo"]), 3);
    }

    #[test]
    fn what_creates_comes_first() {
        let (c, _) = parse(&["z /foo", "a /foo - - - - u::r", "r /foo"]);
        let types: Vec<_> = c.arrays[0]
            .items
            .iter()
            .map(|i| i.type_.as_char())
            .collect();
        assert_eq!(types, ['r', 'a', 'z']);
    }

    #[test]
    fn file_capabilities() {
        let patch = |mask, set| FCapsPatch { mask, set };
        let set = capability_vfs_from_string(
            "cap_chown,cap_dac_override=ep cap_dac_override-e rootuid=7",
        )
        .unwrap();
        assert_eq!(set.rootuid, Some(7));
        assert_eq!(set.permitted, patch(0b11, 0b11));
        assert_eq!(set.effective, patch(0b11, 0b01));
        assert_eq!(set.inheritable, patch(0b11, 0));
        assert_eq!(
            capability_vfs_from_string("=p").unwrap().permitted.set,
            all_capabilities()
        );
        for bad in ["cap_chown", "cap_chown=x", "nope=p", "rootuid=foo"] {
            assert!(capability_vfs_from_string(bad).is_err(), "{bad}");
        }
    }
}
