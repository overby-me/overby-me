//! `src/basic/unit-name.c`

use crate::hexdecoct::{hexchar, hexmem, unhexchar};
use crate::path_util::{
    empty_or_root, is_device_path, path_is_absolute, path_is_normalized, path_simplify,
};
use crate::siphash24::siphash24_string;
use crate::special::SPECIAL_ROOT_SLICE;
use crate::unit_def::UnitType;
use crate::{Errno, Result};

/// Including a terminating NUL, i.e. names are shorter than this.
pub const UNIT_NAME_MAX: usize = 256;

const UNIT_NAME_HASH_LENGTH_CHARS: usize = 16;
const LONG_UNIT_NAME_HASH_KEY: [u8; 16] = [
    0xec, 0xf2, 0x37, 0xfb, 0x58, 0x32, 0x4a, 0x32, 0x84, 0x9f, 0x06, 0x9b, 0x0d, 0x21, 0xeb, 0x9a,
];

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct UnitNameFlags: u32 {
        /// `foo.service`
        const PLAIN = 1 << 0;
        /// `foo@.service`
        const TEMPLATE = 1 << 1;
        /// `foo@bar.service`
        const INSTANCE = 1 << 2;
        const ANY = Self::PLAIN.bits() | Self::TEMPLATE.bits() | Self::INSTANCE.bits();
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct UnitNameMangle: u32 {
        /// Leave glob patterns alone.
        const GLOB = 1 << 0;
        /// Log what is changed at notice instead of debug level.
        const WARN = 1 << 1;
        /// Refuse names whose unit type is not that of the requested suffix.
        const STRICT = 1 << 2;
    }
}

fn valid_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b":-_.\\".contains(&b)
}

fn valid_char_with_at(b: u8) -> bool {
    b == b'@' || valid_char(b)
}

fn valid_char_glob(b: u8) -> bool {
    b"[]!-*?".contains(&b) || valid_char_with_at(b)
}

fn all(s: &str, valid: fn(u8) -> bool) -> bool {
    s.bytes().all(valid)
}

pub fn unit_name_is_valid(n: &str, flags: UnitNameFlags) -> bool {
    if n.len() >= UNIT_NAME_MAX {
        return false;
    }
    let Some((name, suffix)) = n.rsplit_once('.') else {
        return false;
    };
    if name.is_empty() || UnitType::from_string(suffix).is_none() || !all(name, valid_char_with_at)
    {
        return false;
    }
    match name.split_once('@') {
        None => flags.contains(UnitNameFlags::PLAIN),
        Some(("", _)) => false,
        Some((_, "")) => flags.contains(UnitNameFlags::TEMPLATE),
        Some(_) => flags.contains(UnitNameFlags::INSTANCE),
    }
}

pub fn unit_prefix_is_valid(p: &str) -> bool {
    !p.is_empty() && all(p, valid_char)
}

/// Unlike a prefix, an instance may contain `@`. The length depends on the rest of the name.
pub fn unit_instance_is_valid(i: &str) -> bool {
    !i.is_empty() && all(i, valid_char_with_at)
}

pub fn unit_suffix_is_valid(s: &str) -> bool {
    s.strip_prefix('.')
        .and_then(UnitType::from_string)
        .is_some()
}

/// Name and suffix without the dot.
fn split(n: &str) -> Result<(&str, &str)> {
    if !unit_name_is_valid(n, UnitNameFlags::ANY) {
        return Err(Errno::EINVAL);
    }
    n.rsplit_once('.').ok_or(Errno::EINVAL)
}

/// `foo` of `foo@bar.service` and of `foo.service`.
pub fn unit_name_to_prefix(n: &str) -> Result<String> {
    let (name, _) = split(n)?;
    Ok(name
        .split_once('@')
        .map_or(name, |(prefix, _)| prefix)
        .to_owned())
}

/// The kind of the name, and the instance: `None` of a plain name, empty of a template.
pub fn unit_name_to_instance(n: &str) -> Result<(UnitNameFlags, Option<String>)> {
    let (name, _) = split(n)?;
    Ok(match name.split_once('@') {
        None => (UnitNameFlags::PLAIN, None),
        Some((_, "")) => (UnitNameFlags::TEMPLATE, Some(String::new())),
        Some((_, instance)) => (UnitNameFlags::INSTANCE, Some(instance.to_owned())),
    })
}

/// Exactly one flag.
pub fn unit_name_classify(n: &str) -> Result<UnitNameFlags> {
    Ok(unit_name_to_instance(n)?.0)
}

pub fn unit_name_to_prefix_and_instance(n: &str) -> Result<String> {
    Ok(split(n)?.0.to_owned())
}

/// `None` if the name is not valid.
pub fn unit_name_to_type(n: &str) -> Option<UnitType> {
    UnitType::from_string(split(n).ok()?.1)
}

pub fn unit_name_change_suffix(n: &str, suffix: &str) -> Result<String> {
    let (name, _) = split(n)?;
    if !unit_suffix_is_valid(suffix) {
        return Err(Errno::EINVAL);
    }
    checked(format!("{name}{suffix}"), UnitNameFlags::ANY)
}

/// The name may have grown too large on the way.
fn checked(name: String, flags: UnitNameFlags) -> Result<String> {
    if unit_name_is_valid(&name, flags) {
        Ok(name)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn unit_name_build(prefix: &str, instance: Option<&str>, suffix: &str) -> Result<String> {
    let t = suffix
        .strip_prefix('.')
        .and_then(UnitType::from_string)
        .ok_or(Errno::EINVAL)?;
    unit_name_build_from_type(prefix, instance, t)
}

pub fn unit_name_build_from_type(
    prefix: &str,
    instance: Option<&str>,
    t: UnitType,
) -> Result<String> {
    if !unit_prefix_is_valid(prefix) {
        return Err(Errno::EINVAL);
    }
    match instance {
        Some(i) if !unit_instance_is_valid(i) => Err(Errno::EINVAL),
        Some(i) => checked(format!("{prefix}@{i}.{t}"), UnitNameFlags::INSTANCE),
        None => checked(format!("{prefix}.{t}"), UnitNameFlags::PLAIN),
    }
}

fn do_escape_char(b: u8, t: &mut String) {
    t.push_str("\\x");
    t.push(hexchar(b >> 4).into());
    t.push(hexchar(b).into());
}

pub fn unit_name_escape(f: &str) -> String {
    let mut t = String::with_capacity(f.len());
    for (i, b) in f.bytes().enumerate() {
        match b {
            // Mount points like "/.dotdir" shall not make hidden files.
            b'.' if i == 0 => do_escape_char(b, &mut t),
            b'/' => t.push('-'),
            b'-' | b'\\' => do_escape_char(b, &mut t),
            _ if !valid_char(b) => do_escape_char(b, &mut t),
            _ => t.push(b.into()),
        }
    }
    t
}

/// `EILSEQ` if the result is not text. As in C, a NUL byte ends it.
pub fn unit_name_unescape(f: &str) -> Result<String> {
    let mut t = Vec::with_capacity(f.len());
    let mut bytes = f.bytes();
    while let Some(b) = bytes.next() {
        t.push(match b {
            b'-' => b'/',
            b'\\' => {
                if bytes.next() != Some(b'x') {
                    return Err(Errno::EINVAL);
                }
                let mut digit = || bytes.next().and_then(unhexchar).ok_or(Errno::EINVAL);
                digit()? << 4 | digit()?
            }
            _ => b,
        });
    }
    if let Some(nul) = t.iter().position(|b| *b == 0) {
        t.truncate(nul);
    }
    String::from_utf8(t).map_err(|_e| Errno::EILSEQ)
}

pub fn unit_name_path_escape(f: &str) -> Result<String> {
    let p = path_simplify(f);
    if empty_or_root(Some(&p)) {
        return Ok("-".to_owned());
    }
    if !path_is_normalized(&p) {
        return Err(Errno::EINVAL);
    }
    Ok(unit_name_escape(p.trim_matches('/')))
}

pub fn unit_name_path_unescape(f: &str) -> Result<String> {
    if f.is_empty() {
        return Err(Errno::EINVAL);
    }
    if f == "-" {
        return Ok("/".to_owned());
    }
    let w = unit_name_unescape(f)?;
    if w.starts_with('/') || w.ends_with('/') {
        return Err(Errno::EINVAL);
    }
    let s = format!("/{w}");
    if path_is_normalized(&s) {
        Ok(s)
    } else {
        Err(Errno::EINVAL)
    }
}

/// With `accept_glob` the instance may be a pattern, and the result is not checked.
pub fn unit_name_replace_instance_full(
    original: &str,
    instance: &str,
    accept_glob: bool,
) -> Result<String> {
    if !unit_name_is_valid(original, UnitNameFlags::INSTANCE | UnitNameFlags::TEMPLATE)
        || !(unit_instance_is_valid(instance) || (accept_glob && all(instance, valid_char_glob)))
    {
        return Err(Errno::EINVAL);
    }
    let (name, suffix) = split(original)?;
    let (prefix, _) = name.split_once('@').ok_or(Errno::EINVAL)?;
    let s = format!("{prefix}@{instance}.{suffix}");
    if accept_glob {
        Ok(s)
    } else {
        checked(s, UnitNameFlags::INSTANCE)
    }
}

pub fn unit_name_replace_instance(original: &str, instance: &str) -> Result<String> {
    unit_name_replace_instance_full(original, instance, false)
}

/// `foo@.service` of `foo@bar.service`.
pub fn unit_name_template(f: &str) -> Result<String> {
    if !unit_name_is_valid(f, UnitNameFlags::INSTANCE | UnitNameFlags::TEMPLATE) {
        return Err(Errno::EINVAL);
    }
    let (name, suffix) = split(f)?;
    let (prefix, _) = name.split_once('@').ok_or(Errno::EINVAL)?;
    Ok(format!("{prefix}@.{suffix}"))
}

pub fn unit_name_is_hashed(name: &str) -> bool {
    if !unit_name_is_valid(name, UnitNameFlags::PLAIN) {
        return false;
    }
    let Some((name, _)) = name.rsplit_once('.') else {
        return false;
    };
    let b = name.as_bytes();
    let Some(at) = b.len().checked_sub(UNIT_NAME_HASH_LENGTH_CHARS + 1) else {
        return false;
    };
    b[at] == b'_'
        && b[at + 1..]
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Shortens a name that is too long, `EMSGSIZE` if it is not.
pub fn unit_name_hash_long(name: &str) -> Result<String> {
    if name.len() < UNIT_NAME_MAX {
        return Err(Errno::EMSGSIZE);
    }
    let (_, suffix) = name.rsplit_once('.').ok_or(Errno::EINVAL)?;
    if UnitType::from_string(suffix).is_none() {
        return Err(Errno::EINVAL);
    }
    let hash = hexmem(siphash24_string(name, &LONG_UNIT_NAME_HASH_KEY).to_le_bytes());
    let len = UNIT_NAME_MAX - 1 - suffix.len() - UNIT_NAME_HASH_LENGTH_CHARS - 2;
    let start = name.get(..len).ok_or(Errno::EINVAL)?;
    Ok(format!("{start}_{hash}.{suffix}"))
}

pub fn unit_name_from_path(path: &str, suffix: &str) -> Result<String> {
    if !unit_suffix_is_valid(suffix) {
        return Err(Errno::EINVAL);
    }
    let mut s = unit_name_path_escape(path)? + suffix;
    if s.len() >= UNIT_NAME_MAX {
        crate::log_debug!("Unit name \"{s}\" too long, falling back to hashed unit name.");
        s = unit_name_hash_long(&s)?;
    }
    checked(s, UnitNameFlags::PLAIN)
}

pub fn unit_name_from_path_instance(prefix: &str, path: &str, suffix: &str) -> Result<String> {
    if !unit_prefix_is_valid(prefix) || !unit_suffix_is_valid(suffix) {
        return Err(Errno::EINVAL);
    }
    let s = format!("{prefix}@{}{suffix}", unit_name_path_escape(path)?);
    if s.len() >= UNIT_NAME_MAX {
        return Err(Errno::ENAMETOOLONG);
    }
    checked(s, UnitNameFlags::INSTANCE)
}

/// `ENAMETOOLONG` for a hashed name, which cannot be turned back.
pub fn unit_name_to_path(name: &str) -> Result<String> {
    let prefix = unit_name_to_prefix(name)?;
    if unit_name_is_hashed(name) {
        return Err(Errno::ENAMETOOLONG);
    }
    unit_name_path_unescape(&prefix)
}

/// Escapes only the obvious characters, to play safe.
fn do_escape_mangle(f: &str, allow_globs: bool) -> String {
    let valid = if allow_globs {
        valid_char_glob
    } else {
        valid_char_with_at
    };
    let mut t = String::with_capacity(f.len());
    for b in f.bytes() {
        match b {
            b'/' => t.push('-'),
            _ if !valid(b) => do_escape_char(b, &mut t),
            _ => t.push(b.into()),
        }
    }
    t
}

/// Turns what a user typed into a unit name: `/dev/blah` becomes `dev-blah.device`, `/blah/blah`
/// becomes `blah-blah.mount`, and anything without a unit suffix gets the given one. The name
/// was mangled exactly if the result differs from it.
pub fn unit_name_mangle_with_suffix(
    name: &str,
    operation: Option<&str>,
    flags: UnitNameMangle,
    suffix: &str,
) -> Result<String> {
    use crate::glob_util::string_is_glob;

    let level = if flags.contains(UnitNameMangle::WARN) {
        crate::log::LOG_NOTICE
    } else {
        crate::log::LOG_DEBUG
    };
    let strict = flags.contains(UnitNameMangle::STRICT);
    let glob = flags.contains(UnitNameMangle::GLOB);
    let operation = operation.map(|o| format!(" {o}")).unwrap_or_default();
    let mut suggest_escape = true;

    if name.is_empty() || !unit_suffix_is_valid(suffix) {
        return Err(Errno::EINVAL);
    }

    if let Ok((_, t)) = split(name) {
        if strict && !name.ends_with(suffix) {
            crate::log_full!(
                level,
                "Unit name \"{name}\" has unit type \"{t}\", but \"{}\" is expected{operation}.",
                &suffix[1..]
            );
            return Err(Errno::EINVAL);
        }
        return Ok(name.to_owned());
    }

    if string_is_glob(name) && all(name, valid_char_glob) {
        if glob {
            return Ok(name.to_owned());
        }
        crate::log_full!(
            level,
            "Glob pattern passed{operation}, but globs are not supported for this."
        );
        suggest_escape = false;
    }

    if path_is_absolute(name) {
        let n = path_simplify(name);
        let resolve = |to: &str| match unit_name_from_path(&n, to) {
            Ok(_) if strict && suffix != to => {
                crate::log_full!(
                    level,
                    "Path \"{name}\" resolves to unit type \"{}\", but \"{}\" is expected{operation}.",
                    &to[1..],
                    &suffix[1..]
                );
                Err(Errno::EINVAL)
            }
            Ok(u) => Ok(Some(u)),
            Err(Errno::EINVAL) => Ok(None),
            Err(e) => Err(e),
        };
        if is_device_path(&n)
            && let Some(u) = resolve(".device")?
        {
            return Ok(u);
        }
        if let Some(u) = resolve(".mount")? {
            return Ok(u);
        }
    }

    let mut s = do_escape_mangle(name, glob);
    if s != name {
        crate::log_full!(
            level,
            "Invalid unit name \"{name}\" escaped as \"{s}\"{}.",
            if suggest_escape {
                " (maybe you should use systemd-escape?)"
            } else {
                ""
            }
        );
    }

    // Not to a glob, so that "foo.*" is a valid one.
    if (!glob || !string_is_glob(&s)) && unit_name_to_type(&s).is_none() {
        s.push_str(suffix);
    }
    if glob {
        Ok(s)
    } else {
        checked(s, UnitNameFlags::ANY)
    }
}

pub fn unit_name_mangle(name: &str, flags: UnitNameMangle) -> Result<String> {
    unit_name_mangle_with_suffix(name, None, flags, ".service")
}

/// `None` for the root slice.
pub fn slice_build_parent_slice(slice: &str) -> Result<Option<String>> {
    if !slice_name_is_valid(slice) {
        return Err(Errno::EINVAL);
    }
    if slice == SPECIAL_ROOT_SLICE {
        return Ok(None);
    }
    Ok(Some(match slice.rsplit_once('-') {
        None => SPECIAL_ROOT_SLICE.to_owned(),
        Some((parent, _)) => format!("{parent}.slice"),
    }))
}

pub fn slice_build_subslice(slice: &str, name: &str) -> Result<String> {
    if !slice_name_is_valid(slice) || !unit_prefix_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    if slice == SPECIAL_ROOT_SLICE {
        return Ok(format!("{name}.slice"));
    }
    let parent = slice.strip_suffix(".slice").ok_or(Errno::EINVAL)?;
    Ok(format!("{parent}-{name}.slice"))
}

pub fn slice_name_is_valid(name: &str) -> bool {
    if !unit_name_is_valid(name, UnitNameFlags::PLAIN) {
        return false;
    }
    if name == SPECIAL_ROOT_SLICE {
        return true;
    }
    // Neither initial, nor trailing, nor repeated dashes.
    name.strip_suffix(".slice")
        .is_some_and(|n| n.split('-').all(|part| !part.is_empty()))
}

pub fn unit_name_prefix_equal(a: &str, b: &str) -> bool {
    match (unit_name_to_prefix(a), unit_name_to_prefix(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
#[path = "tests/unit_name.rs"]
mod tests;
