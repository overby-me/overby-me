//! Paths are strings, like in upstream: `str` functions here never touch the file system unless
//! their name says so.

use crate::config::{DEFAULT_PATH, SPLIT_BIN};
use crate::glob_util::{fnmatch, string_is_glob};
use crate::stat_util::inode_same;
use crate::string_util::{endswith_set, startswith_set};
use crate::strv::strv_split;
use crate::{Errno, Result};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::ffi::CStr;
use std::sync::OnceLock;

pub const NAME_MAX: usize = 255;
pub const PATH_MAX: usize = 4096;

pub const DEFAULT_PATH_WITHOUT_SBIN: &str = match DEFAULT_PATH {
    Some(p) => p,
    None => "/usr/local/bin:/usr/bin",
};
pub const DEFAULT_PATH_COMPAT: &str = match DEFAULT_PATH {
    Some(p) => p,
    None => "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
};

/// Only with [`SPLIT_BIN`] it matters whether /usr/sbin and /usr/local/sbin are directories of their own.
pub fn default_path() -> &'static str {
    static DEFAULT: OnceLock<&str> = OnceLock::new();
    if !SPLIT_BIN || DEFAULT_PATH.is_some() {
        return DEFAULT_PATH_WITHOUT_SBIN;
    }
    DEFAULT.get_or_init(|| {
        if dir_is_split("/usr/sbin", "/usr/bin") {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin"
        } else if dir_is_split("/usr/local/sbin", "/usr/local/bin") {
            "/usr/local/sbin:/usr/local/bin:/usr/bin"
        } else {
            DEFAULT_PATH_WITHOUT_SBIN
        }
    })
}

fn dir_is_split(a: &str, b: &str) -> bool {
    match inode_same(a, b, libc::AT_NO_AUTOMOUNT) {
        Ok(same) => !same,
        Err(Errno::ENOENT) => false,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to compare \"{a}\" and \"{b}\", assuming split directories"
            );
            true
        }
    }
}

pub fn default_user_path() -> &'static str {
    default_path()
}

pub fn is_path(p: &str) -> bool {
    p.contains('/')
}

pub fn path_is_absolute(p: &str) -> bool {
    p.starts_with('/')
}

pub fn path_split_and_make_absolute(p: &str) -> Result<Vec<String>> {
    let mut l = strv_split(p, Some(":"));
    path_strv_make_absolute_cwd(&mut l)?;
    Ok(l)
}

pub fn path_make_absolute(p: &str, prefix: &str) -> String {
    if path_is_absolute(p) || prefix.is_empty() {
        p.into()
    } else {
        path_join(&[prefix, p])
    }
}

unsafe extern "C" {
    fn get_current_dir_name() -> *mut libc::c_char;
}

/// The directory must be inside of our root, which the kernel does not guarantee: `ENOMEDIUM`. If
/// `$PWD` is right this is what it says, with the symlinks that the user went through.
pub fn safe_getcwd() -> Result<String> {
    // SAFETY: takes nothing, and returns null or a new string.
    let p = unsafe { get_current_dir_name() };
    if p.is_null() {
        return Err(Errno::last());
    }
    // SAFETY: the string is terminated, and freed only below.
    let cwd = unsafe { CStr::from_ptr(p) }.to_str().map(String::from);
    // SAFETY: allocated by the C library, and nobody uses it any more.
    unsafe { libc::free(p.cast()) };
    let cwd = cwd.map_err(|_e| Errno::EILSEQ)?;
    if path_is_absolute(&cwd) {
        Ok(cwd)
    } else {
        Err(Errno::ENOMEDIUM)
    }
}

pub fn path_make_absolute_cwd(p: &str) -> Result<String> {
    if path_is_absolute(p) {
        Ok(p.into())
    } else {
        Ok(path_join(&[&safe_getcwd()?, p]))
    }
}

pub fn path_make_relative(from: &str, to: &str) -> Result<String> {
    if !path_is_absolute(from) || !path_is_absolute(to) {
        return Err(Errno::EINVAL);
    }
    let (mut from, mut to) = (from, to);
    let t = loop {
        let f = path_find_first_component(&mut from, true)?;
        let t = path_find_first_component(&mut to, true)?;
        match (f, t) {
            (None, None) => return Ok(".".into()),
            (None, Some(t)) => {
                let result = path_simplify(t.rest);
                return if path_is_valid(&result) {
                    Ok(result)
                } else {
                    Err(Errno::EINVAL)
                };
            }
            (Some(f), Some(t)) if f.name == t.name => {}
            (_, t) => break t.map_or("", |t| t.rest),
        }
    };

    let mut n_parents = 1;
    while path_find_first_component(&mut from, false)?.is_some() {
        n_parents += 1;
    }
    if t.is_empty() {
        if n_parents * 3 > PATH_MAX {
            return Err(Errno::EINVAL);
        }
        let mut result = "../".repeat(n_parents);
        result.pop();
        return Ok(result);
    }
    let result = path_simplify(&format!("{}{t}", "../".repeat(n_parents)));
    if path_is_valid(&result) {
        Ok(result)
    } else {
        Err(Errno::EINVAL)
    }
}

/// Relative to the directory `from_child` is in, as needed for a symlink.
pub fn path_make_relative_parent(from_child: &str, to: &str) -> Result<String> {
    path_make_relative(&path_extract_directory(from_child)?, to)
}

pub fn path_strv_make_absolute_cwd(l: &mut [String]) -> Result {
    for s in l {
        *s = path_simplify(&path_make_absolute_cwd(s)?);
    }
    Ok(())
}

pub fn skip_leading_slash(p: &str) -> &str {
    p.trim_start_matches('/')
}

fn skip_slash_or_dot(mut p: &str) -> &str {
    loop {
        if let Some(q) = p.strip_prefix('/').or_else(|| p.strip_prefix("./")) {
            p = q;
        } else {
            return p;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Component<'a> {
    pub name: &'a str,
    /// The path from this component on.
    pub rest: &'a str,
}

/// Takes the first component off, skipping slashes and dots on both sides of it. `None` at the end.
pub fn path_find_first_component<'a>(
    p: &mut &'a str,
    accept_dot_dot: bool,
) -> Result<Option<Component<'a>>> {
    let first = skip_slash_or_dot(p);
    if first.is_empty() || first == "." {
        *p = &first[first.len()..];
        return Ok(None);
    }
    let len = first.find('/').unwrap_or(first.len());
    let name = &first[..len];
    if len > NAME_MAX || (!accept_dot_dot && name == "..") {
        return Err(Errno::EINVAL);
    }
    let next = skip_slash_or_dot(&first[len..]);
    *p = if next == "." { &next[1..] } else { next };
    Ok(Some(Component { name, rest: first }))
}

/// Index one past the last character that is not part of a trailing `/` or `/.`.
fn skip_slash_or_dot_backward(path: &[u8], mut end: usize) -> usize {
    while end > 0 {
        let q = end - 1;
        if path[q] == b'/' || (q > 0 && &path[q - 1..=q] == b"/.") || (q == 0 && path[q] == b'.') {
            end -= 1;
            continue;
        }
        break;
    }
    end
}

/// Walks from the end: `next` is `None` for the first call and then the offset where the previous
/// call stopped.
pub fn path_find_last_component<'a>(
    path: &'a str,
    accept_dot_dot: bool,
    next: &mut Option<usize>,
) -> Result<Option<Component<'a>>> {
    let b = path.as_bytes();
    let end = match *next {
        Some(0) => return Ok(None),
        Some(n) if n > b.len() || (n < b.len() && b[n] != b'/') => return Err(Errno::EINVAL),
        Some(n) => n,
        None => b.len(),
    };
    let last_end = skip_slash_or_dot_backward(b, end);
    if last_end == 0 {
        *next = Some(0);
        return Ok(None);
    }
    let last_begin = b[..last_end]
        .iter()
        .rposition(|c| *c == b'/')
        .map_or(0, |i| i + 1);
    let name = &path[last_begin..last_end];
    if name.len() > NAME_MAX || (!accept_dot_dot && name == "..") {
        return Err(Errno::EINVAL);
    }
    *next = Some(skip_slash_or_dot_backward(b, last_begin));
    Ok(Some(Component {
        name,
        rest: &path[last_begin..],
    }))
}

/// Removes redundant slashes and dots, and `..` at the beginning of an absolute path.
pub fn path_simplify_full(path: &str, keep_trailing_slash: bool) -> String {
    if path.is_empty() {
        return String::new();
    }
    let absolute = path_is_absolute(path);
    let mut out = String::with_capacity(path.len());
    let mut p = path;
    if absolute {
        out.push('/');
        p = &p[1..];
    }
    let mut beginning = true;
    let mut add_slash = false;
    loop {
        let component = path_find_first_component(&mut p, true);
        if component == Ok(None) {
            break;
        }
        if beginning
            && absolute
            && component.is_ok_and(|c| c.is_some_and(|c| path_startswith(c.rest, "..").is_some()))
        {
            continue;
        }
        beginning = false;
        if add_slash {
            out.push('/');
        }
        match component {
            Ok(Some(c)) => out.push_str(c.name),
            _ => {
                out.push_str(p);
                return out;
            }
        }
        add_slash = true;
    }
    if out.is_empty() {
        out.push('.');
    }
    if keep_trailing_slash && path.ends_with('/') && !out.ends_with('/') {
        out.push('/');
    }
    out
}

pub fn path_simplify(path: &str) -> String {
    path_simplify_full(path, false)
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct PathStartsWithFlags: u32 {
        const REFUSE_DOT_DOT = 1 << 0;
        const RETURN_LEADING_SLASH = 1 << 1;
    }
}

/// What follows the prefix, component-wise; empty if the paths are equivalent.
pub fn path_startswith_full<'a>(
    original_path: &'a str,
    mut prefix: &str,
    flags: PathStartsWithFlags,
) -> Option<&'a str> {
    let mut path = original_path;
    if path_is_absolute(path) != path_is_absolute(prefix) {
        return None;
    }
    let accept = !flags.contains(PathStartsWithFlags::REFUSE_DOT_DOT);
    loop {
        let p = path_find_first_component(&mut path, accept).ok()?;
        let q = path_find_first_component(&mut prefix, accept).ok()?;
        let Some(q) = q else {
            let rest = p.map_or(path, |p| p.rest);
            if !flags.contains(PathStartsWithFlags::RETURN_LEADING_SLASH) {
                return Some(rest);
            }
            let at = (original_path.len() - rest.len()).checked_sub(1)?;
            return (original_path.as_bytes()[at] == b'/').then(|| &original_path[at..]);
        };
        if p?.name != q.name {
            return None;
        }
    }
}

pub fn path_startswith<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path_startswith_full(path, prefix, PathStartsWithFlags::empty())
}

pub fn path_startswith_set<'a, T: AsRef<str>>(path: &'a str, prefixes: &[T]) -> Option<&'a str> {
    prefixes
        .iter()
        .find_map(|s| path_startswith(path, s.as_ref()))
}

pub fn path_compare(mut a: &str, mut b: &str) -> Ordering {
    let r = path_is_absolute(a).cmp(&path_is_absolute(b));
    if r.is_ne() {
        return r;
    }
    loop {
        match (
            path_find_first_component(&mut a, true),
            path_find_first_component(&mut b, true),
        ) {
            (Ok(None), Ok(None)) => return Ordering::Equal,
            (Ok(None), Ok(_)) => return Ordering::Less,
            (Ok(_), Ok(None)) => return Ordering::Greater,
            (Ok(Some(x)), Ok(Some(y))) => {
                let r = x.name.cmp(y.name);
                if r.is_ne() {
                    return r;
                }
            }
            (Err(_), Err(_)) => return a.cmp(b),
            (x, y) => return x.is_err().cmp(&y.is_err()),
        }
    }
}

pub fn path_equal(a: &str, b: &str) -> bool {
    path_compare(a, b).is_eq()
}

/// `path_equal_ptr()`.
pub fn path_equal_opt(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => path_equal(a, b),
        (None, None) => true,
        _ => false,
    }
}

pub fn path_compare_filename(a: &str, b: &str) -> Ordering {
    let (fa, fb) = (path_extract_filename(a), path_extract_filename(b));
    let named = |r: &Result<String>| *r != Err(Errno::EADDRNOTAVAIL);
    named(&fa)
        .cmp(&named(&fb))
        .then(fa.is_err().cmp(&fb.is_err()))
        .then_with(|| match (&fa, &fb) {
            (Ok(fa), Ok(fb)) => fa.cmp(fb),
            _ => a.cmp(b),
        })
}

pub fn path_equal_filename(a: &str, b: &str) -> bool {
    path_compare_filename(a, b).is_eq()
}

/// Appends with a slash in between where there is none. Empty items are skipped.
pub fn path_extend(x: &mut String, items: &[&str]) {
    for p in items.iter().filter(|p| !p.is_empty()) {
        if !x.is_empty() && !x.ends_with('/') && !p.starts_with('/') {
            x.push('/');
        }
        x.push_str(p);
    }
}

pub fn path_join(items: &[&str]) -> String {
    let mut x = String::new();
    path_extend(&mut x, items);
    x
}

/// Stands for the byte 0. Characters from a private use area, that of nobody as far as we know.
const RAW_BYTE_0: u32 = 0x10_f000;

fn raw_byte(c: char) -> Option<u8> {
    let b = u32::from(c).checked_sub(RAW_BYTE_0)?;
    u8::try_from(b).ok().filter(|b| !b.is_ascii())
}

/// A path as text, though the kernel allows any bytes in it. Those that are not UTF-8 become characters which
/// [`path_to_bytes()`] turns into them again. No two paths have the same text.
pub fn path_from_bytes(path: &[u8]) -> Cow<'_, str> {
    if let Ok(s) = str::from_utf8(path)
        && !s.contains(|c| raw_byte(c).is_some())
    {
        return Cow::Borrowed(s);
    }
    let raw =
        |b: &u8| char::from_u32(RAW_BYTE_0 + u32::from(*b)).unwrap_or(char::REPLACEMENT_CHARACTER);
    let mut s = String::new();
    for chunk in path.utf8_chunks() {
        for c in chunk.valid().chars() {
            if raw_byte(c).is_some() {
                s.extend(c.encode_utf8(&mut [0; 4]).as_bytes().iter().map(raw));
            } else {
                s.push(c);
            }
        }
        s.extend(chunk.invalid().iter().map(raw));
    }
    Cow::Owned(s)
}

pub fn path_to_bytes(path: &str) -> Cow<'_, [u8]> {
    if !path.contains(|c| raw_byte(c).is_some()) {
        return Cow::Borrowed(path.as_bytes());
    }
    let mut v = Vec::with_capacity(path.len());
    for c in path.chars() {
        match raw_byte(c) {
            Some(b) => v.push(b),
            None => v.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    Cow::Owned(v)
}

/// The prefixes of a path from longest to shortest, the last one being the empty string for the
/// root of an absolute path. The path itself is not included.
pub fn path_prefixes(path: &str) -> Vec<String> {
    let mut l = path_prefixes_more(path);
    if !l.is_empty() {
        l.remove(0);
    }
    l
}

/// Like [`path_prefixes`], but starts with the path itself.
pub fn path_prefixes_more(path: &str) -> Vec<String> {
    let mut prefix = path_simplify(path);
    if prefix == "/" {
        prefix.clear();
        // The root has only itself.
        return vec![prefix];
    }
    let mut l = vec![prefix.clone()];
    while let Some(slash) = prefix.rfind('/') {
        prefix.truncate(slash);
        l.push(prefix.clone());
    }
    l
}

/// Like basename(), but keeps a trailing slash, which signifies a directory.
pub fn last_path_component(path: &str) -> &str {
    let end = path.trim_end_matches('/').len();
    if end == 0 {
        return if path.is_empty() { path } else { "/" };
    }
    &path[path[..end].rfind('/').map_or(0, |i| i + 1)..]
}

/// Directory (if there is one), filename, and whether a trailing slash demands a directory.
/// `EADDRNOTAVAIL` for the root directory and `.`, `EINVAL` for an invalid path.
pub fn path_split_prefix_filename(path: &str) -> Result<(Option<String>, String, bool)> {
    let (dir, c) = split_prefix_filename(path)?;
    Ok((dir, c.name.into(), c.rest.len() > c.name.len()))
}

fn split_prefix_filename(path: &str) -> Result<(Option<String>, Component<'_>)> {
    if path.is_empty() {
        return Err(Errno::EINVAL);
    }
    let mut next = None;
    let c = path_find_last_component(path, false, &mut next)?.ok_or(Errno::EADDRNOTAVAIL)?;
    let dir = match next {
        Some(0) => path_is_absolute(path).then(|| "/".into()),
        n => {
            let d = path_simplify(&path[..n.unwrap_or(0)]);
            if !path_is_valid(&d) {
                return Err(Errno::EINVAL);
            }
            Some(d)
        }
    };
    Ok((dir, c))
}

pub fn path_extract_filename(path: &str) -> Result<String> {
    Ok(path_extract_filename_full(path)?.0)
}

/// Also tells whether a trailing slash demands a directory.
pub fn path_extract_filename_full(path: &str) -> Result<(String, bool)> {
    if path.is_empty() {
        return Err(Errno::EINVAL);
    }
    let c = path_find_last_component(path, false, &mut None)?.ok_or(Errno::EADDRNOTAVAIL)?;
    if !path_is_valid(path) {
        return Err(Errno::EINVAL);
    }
    Ok((c.name.into(), c.rest.len() > c.name.len()))
}

/// `EDESTADDRREQ` if there is only a filename.
pub fn path_extract_directory(path: &str) -> Result<String> {
    split_prefix_filename(path)?.0.ok_or(Errno::EDESTADDRREQ)
}

/// Unlike [`filename_is_valid`] this accepts `.`, `..` and the empty string.
pub fn filename_part_is_valid(p: &str) -> bool {
    !p.contains('/') && p.len() <= NAME_MAX
}

pub fn filename_is_valid(p: &str) -> bool {
    !p.is_empty() && !dot_or_dot_dot(p) && filename_part_is_valid(p)
}

pub fn path_is_valid_full(p: &str, accept_dot_dot: bool) -> bool {
    if p.is_empty() {
        return false;
    }
    let mut e = p;
    loop {
        if path_find_first_component(&mut e, accept_dot_dot).is_err()
            || p.len() - e.len() >= PATH_MAX
        {
            return false;
        }
        if e.is_empty() {
            return true;
        }
    }
}

pub fn path_is_valid(p: &str) -> bool {
    path_is_valid_full(p, true)
}

pub fn path_is_safe(p: &str) -> bool {
    path_is_valid_full(p, false)
}

pub fn path_is_normalized(p: &str) -> bool {
    path_is_safe(p)
        && !(p == "."
            || p.starts_with("./")
            || p.ends_with("/.")
            || p.contains("/./")
            || p.contains("//"))
}

pub fn filename_or_absolute_path_is_valid(p: &str) -> bool {
    if path_is_absolute(p) {
        path_is_valid(p)
    } else {
        filename_is_valid(p)
    }
}

/// Replaces the last component, unless `filename` is absolute.
pub fn file_in_same_dir(path: &str, filename: &str) -> Result<String> {
    if path_is_absolute(filename) {
        return Ok(filename.into());
    }
    match path_extract_directory(path) {
        Ok(dn) => Ok(path_join(&[&dn, filename])),
        Err(Errno::EDESTADDRREQ) => Ok(filename.into()),
        Err(e) => Err(e),
    }
}

pub fn hidden_or_backup_file(filename: &str) -> bool {
    if filename.starts_with('.')
        || matches!(filename, "lost+found" | "aquota.user" | "aquota.group")
        || filename.ends_with('~')
    {
        return true;
    }
    let Some((_, suffix)) = filename.rsplit_once('.') else {
        return false;
    };
    matches!(
        suffix,
        "ignore"
            | "rpmnew"
            | "rpmsave"
            | "rpmorig"
            | "dpkg-old"
            | "dpkg-new"
            | "dpkg-tmp"
            | "dpkg-dist"
            | "dpkg-bak"
            | "dpkg-backup"
            | "dpkg-remove"
            | "ucf-new"
            | "ucf-old"
            | "ucf-dist"
            | "swp"
            | "bak"
            | "old"
            | "new"
    )
}

/// Whether the path is below /dev/ or /sys/.
pub fn is_device_path(path: &str) -> bool {
    path_startswith_set(path, &["/dev/", "/sys/"]).is_some_and(|p| !p.is_empty())
}

pub fn valid_device_node_path(path: &str) -> bool {
    path_startswith_set(path, &["/dev/", "/run/systemd/inaccessible/"]).is_some()
        && !path.ends_with('/')
        && path_is_normalized(path)
}

pub fn valid_device_allow_pattern(path: &str) -> bool {
    startswith_set(path, &["block-", "char-"]).is_some() || valid_device_node_path(path)
}

pub fn dot_or_dot_dot(path: &str) -> bool {
    matches!(path, "." | "..")
}

pub fn path_implies_directory(path: &str) -> bool {
    dot_or_dot_dot(path) || endswith_set(path, &["/", "/.", "/.."]).is_some()
}

pub fn skip_dev_prefix(p: &str) -> &str {
    path_startswith(p, "/dev/").unwrap_or(p)
}

pub fn empty_or_root(path: Option<&str>) -> bool {
    path.is_none_or(|p| p.is_empty() || path_equal(p, "/"))
}

pub fn empty_to_root(path: Option<&str>) -> &str {
    path.filter(|p| !p.is_empty()).unwrap_or("/")
}

pub fn path_in_set<T: AsRef<str>>(path: &str, l: &[T]) -> bool {
    l.iter().any(|i| path_equal(i.as_ref(), path))
}

/// Like [`path_in_set`], for entries that may carry the prefixes `-` and `+`.
pub fn prefixed_path_strv_contains<T: AsRef<str>>(l: &[T], path: &str) -> bool {
    l.iter().any(|i| {
        let j = i.as_ref();
        let j = j.strip_prefix('-').unwrap_or(j);
        path_equal(j.strip_prefix('+').unwrap_or(j), path)
    })
}

/// Whether the beginning of the glob pattern matches the prefix, and if so the prefix joined with
/// the rest of the pattern.
pub fn path_glob_can_match(pattern: &str, prefix: &str) -> Result<Option<String>> {
    let (mut a, mut b) = (pattern, prefix);
    loop {
        let p = path_find_first_component(&mut a, false)?;
        let Some(q) = path_find_first_component(&mut b, false)? else {
            return Ok(Some(path_join(&[prefix, p.map_or("", |p| p.rest)])));
        };
        let Some(p) = p else { return Ok(None) };
        if p.name != q.name && (!string_is_glob(p.name) || !fnmatch(p.name, q.name, 0)) {
            return Ok(None);
        }
    }
}

#[path = "path_util_fs.rs"]
mod fs;
pub use fs::*;

#[cfg(test)]
#[path = "tests/path_util.rs"]
mod tests;
