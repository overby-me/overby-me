//! Environment blocks are lists of `NAME=value` strings.

use crate::extract_word::ExtractFlags;
use crate::parse_util::{parse_boolean, safe_atou64};
use crate::string_util::WHITESPACE;
use crate::strv::{strv_extend_strv, strv_sort_uniq, strv_split_full};
use crate::utf8::utf8_is_valid;
use crate::{Errno, Result};
use std::ffi::{CStr, CString};

pub const ENVIRONMENT_ASSIGNMENTS_MAX: usize = 16384;

pub fn sc_arg_max() -> usize {
    // SAFETY: plain query.
    unsafe { libc::sysconf(libc::_SC_ARG_MAX) as usize }
}

fn is_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Follows bash; other shells have different rules.
pub fn env_name_is_valid(e: &str) -> bool {
    !e.is_empty()
        && !e.as_bytes()[0].is_ascii_digit()
        && e.len() <= sc_arg_max() - 2
        && e.bytes().all(is_name_char)
}

/// Control characters are fine, so be careful when printing.
pub fn env_value_is_valid(e: &str) -> bool {
    utf8_is_valid(e) && e.len() <= sc_arg_max() - 3
}

pub fn env_assignment_is_valid(e: &str) -> bool {
    e.split_once('=')
        .is_some_and(|(name, value)| env_name_is_valid(name) && env_value_is_valid(value))
        && e.len() < sc_arg_max()
}

/// The part before the equal sign, or everything.
fn name_of(e: &str) -> &str {
    e.split_once('=').map_or(e, |(name, _)| name)
}

fn env_entry_has_name(entry: &str, name: &str) -> bool {
    entry.strip_prefix(name).is_some_and(|t| t.starts_with('='))
}

/// Refuses duplicate names.
pub fn strv_env_is_valid<T: AsRef<str>>(e: &[T]) -> bool {
    let mut seen = std::collections::HashSet::new();
    e.iter()
        .all(|p| env_assignment_is_valid(p.as_ref()) && seen.insert(name_of(p.as_ref())))
}

pub fn strv_env_name_is_valid<T: AsRef<str>>(l: &[T]) -> bool {
    l.iter().all(|p| env_name_is_valid(p.as_ref())) && crate::strv::strv_is_uniq(l)
}

pub fn strv_env_name_or_assignment_is_valid<T: AsRef<str>>(l: &[T]) -> bool {
    l.iter()
        .all(|p| env_assignment_is_valid(p.as_ref()) || env_name_is_valid(p.as_ref()))
        && crate::strv::strv_is_uniq(l)
}

/// Later lists override earlier ones, in the place of the entry they replace.
pub fn strv_env_merge(lists: &[&[String]]) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    for a in lists.iter().flat_map(|l| l.iter()) {
        // Without an equal sign any entry the string is a prefix of is overridden, as upstream does.
        let n = a.find('=').map_or(a.len(), |i| i + 1);
        match merged.iter_mut().find(|j| j.starts_with(&a[..n])) {
            Some(j) => a.clone_into(j),
            None => merged.push(a.clone()),
        }
    }
    merged
}

/// `a` matches `a`, `a=` and `a=b`; `a=b` only itself.
fn env_match(t: &str, pattern: &str) -> bool {
    t == pattern || (!pattern.contains('=') && env_entry_has_name(t, pattern))
}

/// A copy of `x` without what any of the patterns match.
pub fn strv_env_delete(x: &[String], lists: &[&[String]]) -> Vec<String> {
    x.iter()
        .filter(|k| !lists.iter().any(|l| l.iter().any(|j| env_match(k, j))))
        .cloned()
        .collect()
}

pub fn strv_env_unset(l: &mut Vec<String>, p: &str) {
    l.retain(|f| !env_match(f, p));
}

pub fn strv_env_unset_many(l: &mut Vec<String>, names: &[&str]) {
    l.retain(|f| !names.iter().any(|p| env_match(f, p)));
}

/// Sets the assignment in place of the first entry of that name, dropping others. Returns whether
/// it is new.
pub fn strv_env_replace(l: &mut Vec<String>, p: &str) -> Result<bool> {
    let (name, _) = p.split_once('=').ok_or(Errno::EINVAL)?;
    let Some(i) = l.iter().position(|f| env_entry_has_name(f, name)) else {
        l.push(p.into());
        return Ok(true);
    };
    l[i] = p.into();
    let mut at = 0;
    l.retain(|f| {
        at += 1;
        // Only exact repetitions are dropped after the replaced entry, as upstream does.
        at <= i + 1 || f != p
    });
    Ok(false)
}

/// A name without value is taken from our own environment, or set empty if missing there.
pub fn strv_env_replace_passthrough(l: &mut Vec<String>, assignment: &str) -> Result<bool> {
    if assignment.contains('=') {
        if !env_assignment_is_valid(assignment) {
            return Err(Errno::EINVAL);
        }
        return strv_env_replace(l, assignment);
    }
    if !env_name_is_valid(assignment) {
        return Err(Errno::EINVAL);
    }
    strv_env_replace(
        l,
        &format!(
            "{assignment}={}",
            secure_getenv(assignment).unwrap_or_default()
        ),
    )
}

/// `None` removes the variable.
pub fn strv_env_assign(l: &mut Vec<String>, key: &str, value: Option<&str>) -> Result<bool> {
    if !env_name_is_valid(key) {
        return Err(Errno::EINVAL);
    }
    match value {
        Some(value) => strv_env_replace(l, &format!("{key}={value}")),
        None => {
            strv_env_unset(l, key);
            Ok(false)
        }
    }
}

/// The last assignment wins.
pub fn strv_env_get<'a, T: AsRef<str>>(l: &'a [T], name: &str) -> Option<&'a str> {
    if name.is_empty() {
        return None;
    }
    l.iter()
        .rev()
        .find_map(|i| i.as_ref().strip_prefix(name)?.strip_prefix('='))
}

/// Turns a list of alternating names and values into assignments.
pub fn strv_env_get_merged<T: AsRef<str>>(l: &[T]) -> Vec<String> {
    l.as_chunks::<2>()
        .0
        .iter()
        .map(|p| format!("{}={}", p[0].as_ref(), p[1].as_ref()))
        .collect()
}

/// Drops invalid assignments, which are reported, and all but the last of duplicates.
pub fn strv_env_clean_with_callback(l: &mut Vec<String>, mut invalid: impl FnMut(&str)) {
    l.retain(|p| {
        let valid = env_assignment_is_valid(p);
        if !valid {
            invalid(p);
        }
        valid
    });
    let mut seen = std::collections::HashSet::new();
    let mut keep: Vec<bool> = l
        .iter()
        .rev()
        .map(|p| seen.insert(name_of(p).to_owned()))
        .collect();
    l.retain(|_| keep.pop().unwrap_or(true));
}

pub fn strv_env_clean(l: &mut Vec<String>) {
    strv_env_clean_with_callback(l, |_| {});
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ReplaceEnvFlags: u32 {
        /// Fall back to our own environment.
        const USE_ENVIRONMENT = 1 << 0;
        /// Also replace `$FOO`, not only `${FOO}`.
        const ALLOW_BRACELESS = 1 << 1;
        /// `${FOO:-default}` and `${FOO:+alternate}`.
        const ALLOW_EXTENDED = 1 << 2;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplacedEnv<T> {
    pub value: T,
    /// Names that were replaced by nothing.
    pub unset: Vec<String>,
    /// What stood in place of a name but is not one.
    pub bad: Vec<String>,
}

fn get_validated(
    env: &[String],
    name: &str,
    flags: ReplaceEnvFlags,
    unset: &mut Vec<String>,
    bad: &mut Vec<String>,
) -> Option<String> {
    if !env_name_is_valid(name) {
        bad.push(name.into());
        return None;
    }
    let mut e = strv_env_get(env, name).map(String::from);
    if e.is_none() && flags.contains(ReplaceEnvFlags::USE_ENVIRONMENT) {
        e = secure_getenv(name);
    }
    if e.is_none() {
        unset.push(name.into());
    }
    e
}

pub fn replace_env_full(
    format: &str,
    env: &[String],
    flags: ReplaceEnvFlags,
) -> Result<ReplacedEnv<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Word,
        Curly,
        Variable,
        VariableRaw,
        Test,
        DefaultValue,
        AlternateValue,
    }
    let b = format.as_bytes();
    let mut state = State::Word;
    let (mut unset, mut bad) = (Vec::new(), Vec::new());
    let mut s = String::new();
    let mut word = 0;
    let mut test_value = 0;
    let mut name_end = 0;
    let mut nest = 0;

    let mut e = 0;
    while e < b.len() {
        let c = b[e];
        match state {
            State::Word => {
                if c == b'$' {
                    state = State::Curly;
                }
            }
            State::Curly => {
                if c == b'{' {
                    s.push_str(&format[word..e - 1]);
                    word = e - 1;
                    state = State::Variable;
                    nest += 1;
                } else if c == b'$' {
                    s.push_str(&format[word..e]);
                    word = e + 1;
                    state = State::Word;
                } else if flags.contains(ReplaceEnvFlags::ALLOW_BRACELESS) && is_name_char(c) {
                    s.push_str(&format[word..e - 1]);
                    word = e - 1;
                    state = State::VariableRaw;
                } else {
                    state = State::Word;
                }
            }
            State::Variable => {
                if c == b'}' {
                    if let Some(t) =
                        get_validated(env, &format[word + 2..e], flags, &mut unset, &mut bad)
                    {
                        s.push_str(&t);
                    }
                    word = e + 1;
                    state = State::Word;
                    nest -= 1;
                } else if c == b':' {
                    if flags.contains(ReplaceEnvFlags::ALLOW_EXTENDED) {
                        name_end = e;
                        state = State::Test;
                    } else {
                        // Unsupported syntax is not replaced.
                        state = State::Word;
                    }
                }
            }
            State::Test => {
                state = match c {
                    b'-' => State::DefaultValue,
                    b'+' => State::AlternateValue,
                    _ => State::Word,
                };
                if state != State::Word {
                    test_value = e + 1;
                }
            }
            State::DefaultValue | State::AlternateValue => {
                if c == b'{' {
                    nest += 1;
                } else if c == b'}' {
                    nest -= 1;
                    if nest == 0 {
                        let mut t = get_validated(
                            env,
                            &format[word + 2..name_end],
                            flags,
                            &mut unset,
                            &mut bad,
                        );
                        if t.is_some() == (state == State::AlternateValue) {
                            let r = replace_env_full(&format[test_value..e], env, flags)?;
                            strv_extend_strv(&mut unset, &r.unset, true);
                            strv_extend_strv(&mut bad, &r.bad, true);
                            t = Some(r.value);
                        }
                        if let Some(t) = t {
                            s.push_str(&t);
                        }
                        word = e + 1;
                        state = State::Word;
                    }
                }
            }
            State::VariableRaw => {
                if !is_name_char(c) {
                    if let Some(t) =
                        get_validated(env, &format[word + 1..e], flags, &mut unset, &mut bad)
                    {
                        s.push_str(&t);
                    }
                    word = e;
                    state = State::Word;
                    // Look at this character again, it may start the next variable.
                    continue;
                }
            }
        }
        e += 1;
    }

    if state == State::VariableRaw {
        if let Some(t) = get_validated(env, &format[word + 1..], flags, &mut unset, &mut bad) {
            s.push_str(&t);
        }
    } else {
        s.push_str(&format[word..]);
    }
    Ok(ReplacedEnv {
        value: s,
        unset,
        bad,
    })
}

pub fn replace_env(format: &str, env: &[String], flags: ReplaceEnvFlags) -> Result<String> {
    Ok(replace_env_full(format, env, flags)?.value)
}

/// `$FOO` as a word of its own becomes as many words as the value has, `${FOO}` is replaced in place.
pub fn replace_env_argv(argv: &[String], env: &[String]) -> Result<ReplacedEnv<Vec<String>>> {
    let mut out = ReplacedEnv::<Vec<String>>::default();
    for word in argv {
        if let Some(name) = word
            .strip_prefix('$')
            .filter(|n| !n.starts_with(['{', '$']))
        {
            if !env_name_is_valid(name) {
                out.bad.push(name.into());
            } else if let Some(e) = strv_env_get(env, name) {
                out.value.extend(strv_split_full(
                    e,
                    Some(WHITESPACE),
                    ExtractFlags::RELAX | ExtractFlags::UNQUOTE,
                )?);
            } else {
                out.unset.push(name.into());
            }
            continue;
        }
        let r = replace_env_full(word, env, ReplaceEnvFlags::empty())?;
        out.value.push(r.value);
        strv_extend_strv(&mut out.unset, &r.unset, true);
        strv_extend_strv(&mut out.bad, &r.bad, true);
    }
    strv_sort_uniq(&mut out.unset);
    strv_sort_uniq(&mut out.bad);
    Ok(out)
}

// These go to the C library directly. The standard library has a lock around the environment that is
// also held while it spawns a process, and a child forked at that moment would wait for it forever.

fn from_environment(
    name: &str,
    get: impl FnOnce(*const libc::c_char) -> *mut libc::c_char,
) -> Option<CString> {
    let name = CString::new(name).ok()?;
    let value = get(name.as_ptr());
    if value.is_null() {
        return None;
    }
    // SAFETY: a string in the environment block, copied before anybody changes it.
    Some(unsafe { CStr::from_ptr(value) }.to_owned())
}

/// `None` for a variable that is not set; one that is not UTF-8 counts as unset.
pub fn getenv(name: &str) -> Option<String> {
    // SAFETY: the name is NUL-terminated.
    from_environment(name, |n| unsafe { libc::getenv(n) })?
        .into_string()
        .ok()
}

unsafe extern "C" {
    #[link_name = "secure_getenv"]
    fn secure_getenv_c(name: *const libc::c_char) -> *mut libc::c_char;
}

/// Ignores the environment if we run with elevated privileges.
pub fn secure_getenv(name: &str) -> Option<String> {
    secure_getenv_bytes(name)?.into_string().ok()
}

pub fn secure_getenv_bytes(name: &str) -> Option<CString> {
    // SAFETY: the name is NUL-terminated.
    from_environment(name, |n| unsafe { secure_getenv_c(n) })
}

/// `ENXIO` if the variable is not set.
pub fn getenv_bool(name: &str) -> Result<bool> {
    parse_boolean(&getenv(name).ok_or(Errno::ENXIO)?)
}

pub fn secure_getenv_bool(name: &str) -> Result<bool> {
    parse_boolean(&secure_getenv(name).ok_or(Errno::ENXIO)?)
}

pub fn secure_getenv_uint64(name: &str) -> Result<u64> {
    safe_atou64(&secure_getenv(name).ok_or(Errno::ENXIO)?)
}

/// Unsets the variable if there is no value. Must not race with other threads.
pub fn set_unset_env(name: &str, value: Option<&str>, overwrite: bool) -> Result {
    let name = CString::new(name).map_err(|_e| Errno::EINVAL)?;
    let value = value
        .map(CString::new)
        .transpose()
        .map_err(|_e| Errno::EINVAL)?;
    let r = match &value {
        // SAFETY: the C library copies both strings. PID 1 and its helpers change the environment
        // from one thread only.
        Some(value) => unsafe { libc::setenv(name.as_ptr(), value.as_ptr(), overwrite.into()) },
        // SAFETY: the name is terminated, and there is one thread only as above.
        None => unsafe { libc::unsetenv(name.as_ptr()) },
    };
    Errno::result(r).map(drop)
}

pub fn putenv_dup(assignment: &str, overwrite: bool) -> Result {
    let (name, value) = assignment.split_once('=').ok_or(Errno::EINVAL)?;
    set_unset_env(name, Some(value), overwrite)
}

/// Updates `$SYSTEMD_EXEC_PID`, except when it is `*`. Returns whether it was set.
pub fn setenv_systemd_exec_pid(update_only: bool) -> Result<bool> {
    let e = secure_getenv("SYSTEMD_EXEC_PID");
    if (e.is_none() && update_only) || e.as_deref() == Some("*") {
        return Ok(false);
    }
    set_unset_env(
        "SYSTEMD_EXEC_PID",
        Some(&std::process::id().to_string()),
        true,
    )?;
    Ok(true)
}

/// Colon separated absolute, normalized paths. `ENXIO` if unset, `EINVAL` if anything is wrong.
pub fn getenv_path_list(name: &str) -> Result<Vec<String>> {
    use crate::path_util::{path_equal, path_is_absolute, path_is_normalized};
    let e = secure_getenv(name).ok_or(Errno::ENXIO)?;
    let l = strv_split_full(&e, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
        .map_err(|e| log_debug_errno!(e, "Failed to parse ${name}"))?;
    for p in &l {
        let problem = if !path_is_absolute(p) {
            "not absolute"
        } else if !path_is_normalized(p) {
            "not normalized"
        } else if path_equal(p, "/") {
            "the root fs"
        } else {
            continue;
        };
        log_debug!("Path '{p}' is {problem}, refusing.");
        return Err(Errno::EINVAL);
    }
    if l.is_empty() {
        log_debug!("No paths specified, refusing.");
        return Err(Errno::EINVAL);
    }
    Ok(l)
}

/// Takes a secret out of the environment, overwriting its memory there.
pub fn getenv_steal_erase(name: &str) -> Result<Option<String>> {
    let Some(e) = secure_getenv(name) else {
        return Ok(None);
    };
    if let Ok(c) = CString::new(name) {
        // SAFETY: the name is NUL-terminated.
        let p = unsafe { libc::getenv(c.as_ptr()) };
        if !p.is_null() {
            // SAFETY: a string in the environment block, which nobody else changes meanwhile.
            let length = unsafe { CStr::from_ptr(p) }.count_bytes();
            // SAFETY: the value in the environment block is ours to overwrite up to its terminator.
            unsafe { libc::explicit_bzero(p.cast(), length) };
        }
    }
    set_unset_env(name, None, true)?;
    Ok(Some(e))
}

#[cfg(test)]
#[path = "tests/env_util.rs"]
mod tests;
