//! Files of assignments in a subset of shell syntax, like /etc/os-release.

use crate::env_util::{ReplaceEnvFlags, env_name_is_valid, replace_env, strv_env_replace};
use crate::errno::{Errno, Result};
use crate::escape::{SHELL_NEED_ESCAPE, SHELL_NEED_QUOTES};
use crate::fd_util::fd_reopen;
use crate::fileio::{ReadFullFileFlags, read_full_fd, read_full_file};
use crate::fs_util::fchmod_umask;
use crate::label_util::{label_ops_post, label_ops_pre};
use crate::selinux_util::LabelContext;
use crate::string_util::{COMMENTS, NEWLINE, WHITESPACE, chars_intersect, in_set, string_has_cc};
use crate::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, flink_tmpfile_at, open_tmpfile_linkable_at,
};
use crate::utf8::{utf8_escape_invalid, utf8_is_valid};
use nix::fcntl::OFlag;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsFd, BorrowedFd};

/// One assignment, whose value is `None` if there is nothing after the equal sign.
struct Assignment<'a> {
    filename: &'a str,
    line: u32,
    key: String,
    value: Option<String>,
}

fn check_utf8ness_and_warn(
    filename: &str,
    line: u32,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
) -> Result<Assignment<'_>> {
    if !utf8_is_valid(&key) {
        crate::log_error!(
            "{filename}:{line}: invalid UTF-8 in key '{}', ignoring.",
            utf8_escape_invalid(&key)
        );
        return Err(Errno::EINVAL);
    }
    let key = String::from_utf8(key).map_err(|_e| Errno::EINVAL)?;
    if let Some(value) = value.as_ref().filter(|v| !utf8_is_valid(v)) {
        let p = utf8_escape_invalid(value);
        crate::log_error!("{filename}:{line}: invalid UTF-8 value for key {key}: '{p}', ignoring.");
        return Err(Errno::EINVAL);
    }
    let value = value
        .map(|v| String::from_utf8(v).map_err(|_e| Errno::EINVAL))
        .transpose()?;
    Ok(Assignment {
        filename,
        line,
        key,
        value,
    })
}

fn parse_env_file_internal(
    contents: &[u8],
    fname: &str,
    push: &mut dyn FnMut(Assignment<'_>) -> Result,
) -> Result {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        PreKey,
        Key,
        PreValue,
        Value,
        ValueEscape,
        SingleQuoteValue,
        DoubleQuoteValue,
        DoubleQuoteValueEscape,
        Comment,
        CommentEscape,
    }
    use State as S;

    let mut state = S::PreKey;
    let mut line = 1;
    let (mut key, mut value) = (Vec::new(), Vec::new());
    // Where trailing whitespace begins.
    let (mut key_end, mut value_end): (Option<usize>, Option<usize>) = (None, None);

    let mut flush = |line,
                     key: &mut Vec<u8>,
                     key_end: Option<usize>,
                     value: &mut Vec<u8>,
                     value_end: Option<usize>| {
        key.truncate(key_end.unwrap_or(usize::MAX));
        let v = (!value.is_empty()).then(|| {
            value.truncate(value_end.unwrap_or(usize::MAX));
            std::mem::take(value)
        });
        push(check_utf8ness_and_warn(
            fname,
            line,
            std::mem::take(key),
            v,
        )?)
    };

    for c in contents.iter().copied().take_while(|c| *c != 0) {
        let newline = in_set(NEWLINE, c);
        match state {
            S::PreKey => {
                if in_set(COMMENTS, c) {
                    state = S::Comment;
                } else if !in_set(WHITESPACE, c) {
                    state = S::Key;
                    key_end = None;
                    key.push(c);
                }
            }
            S::Key => {
                if newline {
                    state = S::PreKey;
                    line += 1;
                    key.clear();
                } else if c == b'=' {
                    state = S::PreValue;
                    value_end = None;
                } else {
                    if !in_set(WHITESPACE, c) {
                        key_end = None;
                    } else if key_end.is_none() {
                        key_end = Some(key.len());
                    }
                    key.push(c);
                }
            }
            S::PreValue => {
                if newline {
                    state = S::PreKey;
                    line += 1;
                    flush(line, &mut key, key_end, &mut value, None)?;
                } else if c == b'\'' {
                    state = S::SingleQuoteValue;
                } else if c == b'"' {
                    state = S::DoubleQuoteValue;
                } else if c == b'\\' {
                    state = S::ValueEscape;
                } else if !in_set(WHITESPACE, c) {
                    state = S::Value;
                    value.push(c);
                }
            }
            S::Value => {
                if newline {
                    state = S::PreKey;
                    line += 1;
                    flush(line, &mut key, key_end, &mut value, value_end)?;
                } else if c == b'\\' {
                    state = S::ValueEscape;
                    value_end = None;
                } else {
                    if !in_set(WHITESPACE, c) {
                        value_end = None;
                    } else if value_end.is_none() {
                        value_end = Some(value.len());
                    }
                    value.push(c);
                }
            }
            S::ValueEscape => {
                state = S::Value;
                if !newline {
                    value.push(c);
                }
            }
            S::SingleQuoteValue => {
                if c == b'\'' {
                    state = S::PreValue;
                } else {
                    value.push(c);
                }
            }
            S::DoubleQuoteValue => match c {
                b'"' => state = S::PreValue,
                b'\\' => state = S::DoubleQuoteValueEscape,
                _ => value.push(c),
            },
            S::DoubleQuoteValueEscape => {
                state = S::DoubleQuoteValue;
                // Like the shell, keep the backslash if the character needs none.
                if in_set(SHELL_NEED_ESCAPE, c) {
                    value.push(c);
                } else if c != b'\n' {
                    value.extend([b'\\', c]);
                }
            }
            S::Comment => {
                if c == b'\\' {
                    state = S::CommentEscape;
                } else if newline {
                    state = S::PreKey;
                    line += 1;
                }
            }
            S::CommentEscape => {
                crate::log_debug!(
                    "The line which doesn't begin with \";\" or \"#\", but follows a comment line trailing with escape is now treated as a non comment line since v254."
                );
                if newline {
                    state = S::PreKey;
                    line += 1;
                } else {
                    state = S::Comment;
                }
            }
        }
    }

    if !matches!(state, S::PreKey | S::Key | S::Comment | S::CommentEscape) {
        let value_end = value_end.filter(|_| state == S::Value);
        flush(line, &mut key, key_end, &mut value, value_end)?;
    }
    Ok(())
}

/// `EBADMSG` for something that is not text, as reading a file into a C string has it.
fn refuse_nul(contents: Vec<u8>) -> Result<Vec<u8>> {
    if contents.contains(&0) {
        return Err(Errno::EBADMSG);
    }
    Ok(contents)
}

fn read_text_file(fname: &str) -> Result<Vec<u8>> {
    read_full_file(fname).and_then(refuse_nul)
}

fn read_independent_fd(fd: BorrowedFd) -> Result<Vec<u8>> {
    let copy = fd_reopen(fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC)?;
    read_full_fd(copy.as_fd(), None, None, ReadFullFileFlags::empty()).and_then(refuse_nul)
}

/// The values of the variables asked for, in the same order. The last assignment wins; no
/// assignment and an empty one are both `None`. `fname` is for messages.
///
/// ```
/// # use sd_basic::env_file::parse_env_data;
/// let [id, version] = parse_env_data(b"ID=foo\nVERSION=\"1 2\"", "", ["ID", "VERSION"])?;
/// assert_eq!((id.as_deref(), version.as_deref()), (Some("foo"), Some("1 2")));
/// # Ok::<(), sd_basic::Errno>(())
/// ```
pub fn parse_env_data<const N: usize>(
    data: &[u8],
    fname: &str,
    keys: [&str; N],
) -> Result<[Option<String>; N]> {
    let mut values = [const { None }; N];
    parse_env_file_internal(data, fname, &mut |a| {
        if let Some(i) = keys.iter().position(|k| *k == a.key) {
            values[i] = a.value;
        }
        Ok(())
    })?;
    Ok(values)
}

/// See [`parse_env_data`].
pub fn parse_env_file<const N: usize>(fname: &str, keys: [&str; N]) -> Result<[Option<String>; N]> {
    parse_env_data(&read_text_file(fname)?, fname, keys)
}

/// See [`parse_env_data`]. The file is opened again, hence the position in it does not matter.
pub fn parse_env_file_fd<const N: usize>(
    fd: BorrowedFd,
    fname: &str,
    keys: [&str; N],
) -> Result<[Option<String>; N]> {
    parse_env_data(&read_independent_fd(fd)?, fname, keys)
}

fn load_env_file_push(m: &mut Vec<String>, a: &Assignment<'_>) -> Result {
    strv_env_replace(
        m,
        &format!("{}={}", a.key, a.value.as_deref().unwrap_or_default()),
    )
    .map(drop)
}

/// All assignments, as an environment block.
pub fn load_env_data(data: &[u8], fname: &str) -> Result<Vec<String>> {
    let mut m = Vec::new();
    parse_env_file_internal(data, fname, &mut |a| load_env_file_push(&mut m, &a))?;
    Ok(m)
}

pub fn load_env_file(fname: &str) -> Result<Vec<String>> {
    load_env_data(&read_text_file(fname)?, fname)
}

pub fn load_env_file_fd(fd: BorrowedFd, fname: &str) -> Result<Vec<String>> {
    load_env_data(&read_independent_fd(fd)?, fname)
}

/// All assignments, as alternating names and values.
pub fn load_env_data_pairs(data: &[u8], fname: &str) -> Result<Vec<String>> {
    let mut m: Vec<String> = Vec::new();
    parse_env_file_internal(data, fname, &mut |a| {
        let value = a.value.unwrap_or_default();
        match m.as_chunks_mut::<2>().0.iter_mut().find(|t| t[0] == a.key) {
            Some(t) => t[1] = value,
            None => m.extend([a.key, value]),
        }
        Ok(())
    })?;
    Ok(m)
}

pub fn load_env_file_pairs(fname: &str) -> Result<Vec<String>> {
    load_env_data_pairs(&read_text_file(fname)?, fname)
}

pub fn load_env_file_pairs_fd(fd: BorrowedFd, fname: &str) -> Result<Vec<String>> {
    load_env_data_pairs(&read_independent_fd(fd)?, fname)
}

/// Adds the assignments to an environment block. Unlike in the other functions variables are
/// expanded in the values, from the block and our own environment.
pub fn merge_env_file(env: &mut Vec<String>, fname: &str) -> Result {
    let contents = read_text_file(fname)?;
    parse_env_file_internal(&contents, fname, &mut |a| {
        let Assignment {
            filename,
            line,
            key,
            value,
        } = a;
        let Some(value) = value else {
            crate::log_error!("{filename}:{line}: invalid syntax (around \"{key}\"), ignoring.");
            return Ok(());
        };
        if !env_name_is_valid(&key) {
            crate::log_error!("{filename}:{line}: invalid variable name \"{key}\", ignoring.");
            return Ok(());
        }
        let flags = ReplaceEnvFlags::USE_ENVIRONMENT
            | ReplaceEnvFlags::ALLOW_BRACELESS
            | ReplaceEnvFlags::ALLOW_EXTENDED;
        let expanded = replace_env(&value, env, flags).map_err(|e| {
            crate::log_error_errno!(e, "{filename}:{line}: Failed to expand variable '{value}'")
        })?;
        crate::log_debug!("{filename}:{line}: setting {key}={expanded}");
        load_env_file_push(
            env,
            &Assignment {
                filename,
                line,
                key,
                value: Some(expanded),
            },
        )
    })
}

fn env_file_escape(p: &str) -> String {
    if !string_has_cc(p, "")
        && !chars_intersect(p, WHITESPACE)
        && !chars_intersect(p, SHELL_NEED_QUOTES)
    {
        return p.into();
    }
    let mut out = String::from('"');
    for c in p.chars() {
        if SHELL_NEED_ESCAPE.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The line for an assignment, empty without a value. `k` includes the equal sign.
pub fn env_file_format_assignment(k: &str, v: Option<&str>) -> String {
    v.map(|v| format!("{k}{}\n", env_file_escape(v)))
        .unwrap_or_default()
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct WriteEnvFileFlags: u32 {
        /// Give the file the label the security policy has for this path.
        const LABEL = 1 << 0;
    }
}

/// Replaces the file atomically. `headers` are lines to begin with, usually comments.
pub fn write_env_file<T: AsRef<str>, U: AsRef<str>>(
    dir_fd: BorrowedFd,
    fname: &str,
    headers: &[T],
    l: &[U],
    flags: WriteEnvFileFlags,
) -> Result {
    write_env_file_label(dir_fd, fname, headers, l, flags, None)
}

/// The context is for files below another root directory, see [`crate::label_util::mac_label_context_new`].
pub fn write_env_file_label<T: AsRef<str>, U: AsRef<str>>(
    dir_fd: BorrowedFd,
    fname: &str,
    headers: &[T],
    l: &[U],
    flags: WriteEnvFileFlags,
    label_context: Option<&LabelContext>,
) -> Result {
    let label = flags.contains(WriteEnvFileFlags::LABEL);
    if label {
        label_ops_pre(dir_fd, fname, libc::S_IFREG, label_context)?;
    }
    let (fd, p) = open_tmpfile_linkable_at(dir_fd, fname, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .inspect_err(|_| {
            if label {
                let _ = label_ops_post(dir_fd, fname, false, label_context);
            }
        })?;
    let mut f = File::from(fd);
    let mut cleanup = TmpfileCleanup::new(dir_fd, p);
    if label {
        label_ops_post(f.as_fd(), "", true, label_context)?;
    }
    fchmod_umask(f.as_fd(), 0o644)?;

    let mut out = String::new();
    for h in headers {
        out.push_str(h.as_ref());
        out.push('\n');
    }
    for v in l {
        match v.as_ref().split_once('=') {
            Some((name, value)) => out.push_str(&env_file_format_assignment(
                &format!("{name}="),
                Some(value),
            )),
            None => {
                out.push_str(v.as_ref());
                out.push('\n');
            }
        }
    }
    f.write_all(out.as_bytes())
        .map_err(|e| crate::errno::errno_of(&e))?;

    flink_tmpfile_at(
        &mut f,
        dir_fd,
        cleanup.path(),
        fname,
        LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC,
    )?;
    cleanup.disarm();
    Ok(())
}

pub fn write_vconsole_conf<T: AsRef<str>>(dir_fd: BorrowedFd, fname: &str, l: &[T]) -> Result {
    let headers = [
        "# Written by systemd-localed(8) or systemd-firstboot(1), read by systemd-localed",
        "# and systemd-vconsole-setup(8). Use localectl(1) to update this file.",
    ];
    write_env_file(dir_fd, fname, &headers, l, WriteEnvFileFlags::LABEL)
}

#[cfg(test)]
#[path = "tests/env_file.rs"]
mod tests;
