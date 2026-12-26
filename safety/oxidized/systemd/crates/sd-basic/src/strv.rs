//! String lists are `Vec<String>`; NULL and the empty list are the same thing.

use crate::escape::shell_escape;
use crate::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use crate::string_util::{NEWLINE, WHITESPACE, in_set, strlevenshtein};
use crate::utf8::{unichar_console_width, utf8_encoded_to_unichar, utf8_encoded_valid_unichar};
use crate::{Errno, Result};
use std::cmp::Ordering;

pub fn strv_new<T: Into<String>>(items: impl IntoIterator<Item = T>) -> Vec<String> {
    items.into_iter().map(Into::into).collect()
}

pub fn strv_contains<T: AsRef<str>>(l: &[T], s: &str) -> bool {
    l.iter().any(|i| i.as_ref() == s)
}

pub fn strv_find_case<'a, T: AsRef<str>>(l: &'a [T], name: &str) -> Option<&'a str> {
    l.iter()
        .map(AsRef::as_ref)
        .find(|i| i.eq_ignore_ascii_case(name))
}

pub fn strv_find_prefix<'a, T: AsRef<str>>(l: &'a [T], name: &str) -> Option<&'a str> {
    l.iter().map(AsRef::as_ref).find(|i| i.starts_with(name))
}

/// Like [`strv_find_prefix`], but only what follows the prefix.
pub fn strv_find_startswith<'a, T: AsRef<str>>(l: &'a [T], name: &str) -> Option<&'a str> {
    l.iter().find_map(|i| i.as_ref().strip_prefix(name))
}

/// What the user might have meant: the shortest entry the name is a prefix of, else the nearest.
pub fn strv_find_closest<'a, T: AsRef<str>>(l: &'a [T], name: &str) -> Option<&'a str> {
    // min_by_key() returns the first of equals, like upstream.
    l.iter()
        .map(AsRef::as_ref)
        .filter(|s| s.starts_with(name))
        .min_by_key(|s| s.len())
        .or_else(|| {
            l.iter()
                .map(|s| (s.as_ref(), strlevenshtein(s.as_ref(), name)))
                .filter(|(_, distance)| *distance <= 5)
                .min_by_key(|(_, distance)| *distance)
                .map(|(s, _)| s)
        })
}

/// Looks up `name` in a list of alternating names and values. The last one wins.
pub fn strv_env_pairs_get<'a, T: AsRef<str>>(l: &'a [T], name: &str) -> Option<&'a str> {
    l.as_chunks::<2>()
        .0
        .iter()
        .rev()
        .find(|p| p[0].as_ref() == name)
        .map(|p| p[1].as_ref())
}

pub fn strv_find_first_field<'a, T: AsRef<str>>(
    needles: &[&str],
    haystack: &'a [T],
) -> Option<&'a str> {
    needles.iter().find_map(|k| strv_env_pairs_get(haystack, k))
}

/// Returns how many entries were added.
pub fn strv_extend_strv<T: AsRef<str>>(
    a: &mut Vec<String>,
    b: &[T],
    filter_duplicates: bool,
) -> usize {
    let before = a.len();
    for s in b {
        if !filter_duplicates || !strv_contains(a, s.as_ref()) {
            a.push(s.as_ref().into());
        }
    }
    a.len() - before
}

pub fn strv_extend_strv_biconcat<T: AsRef<str>>(
    a: &mut Vec<String>,
    prefix: &str,
    b: &[T],
    suffix: &str,
) {
    a.extend(b.iter().map(|s| format!("{prefix}{}{suffix}", s.as_ref())));
}

pub fn strv_split_full(
    s: &str,
    separators: Option<&str>,
    flags: ExtractFlags,
) -> Result<Vec<String>> {
    let mut l = Vec::new();
    let mut p = Some(s);
    while let Some(word) = extract_first_word(&mut p, separators, flags)? {
        l.push(word);
    }
    Ok(l)
}

/// Splits at runs of separators, whitespace by default; quotes and backslashes are not special.
pub fn strv_split(s: &str, separators: Option<&str>) -> Vec<String> {
    let set = separators.unwrap_or(WHITESPACE);
    s.split(|c: char| c.is_ascii() && in_set(set, c as u8))
        .filter(|w| !w.is_empty())
        .map(Into::into)
        .collect()
}

/// Drops the empty string a trailing newline would leave.
pub fn strv_split_newlines_full(s: &str, flags: ExtractFlags) -> Result<Vec<String>> {
    let mut l = strv_split_full(s, Some(NEWLINE), flags)?;
    l.pop_if(|last| last.is_empty());
    Ok(l)
}

/// Upstream's backslash handling applies: the backslash is dropped, a trailing one is an error,
/// for which upstream returns NULL.
pub fn strv_split_newlines(s: &str) -> Option<Vec<String>> {
    strv_split_newlines_full(s, ExtractFlags::empty()).ok()
}

pub fn strv_split_and_extend_full(
    t: &mut Vec<String>,
    s: &str,
    separators: Option<&str>,
    filter_duplicates: bool,
    flags: ExtractFlags,
) -> Result<usize> {
    let l = strv_split_full(s, separators, flags)?;
    if t.is_empty() {
        *t = l;
        if filter_duplicates {
            strv_uniq(t);
        }
    } else {
        strv_extend_strv(t, &l, filter_duplicates);
    }
    Ok(t.len())
}

pub fn strv_split_and_extend(
    t: &mut Vec<String>,
    s: &str,
    separators: Option<&str>,
    filter_duplicates: bool,
) -> Result<usize> {
    strv_split_and_extend_full(t, s, separators, filter_duplicates, ExtractFlags::empty())
}

/// Splits whitespace separated `first:second` tuples into an even number of strings; a missing
/// second one is empty.
pub fn strv_split_colon_pairs(s: &str) -> Result<Vec<String>> {
    let mut l = Vec::new();
    let mut p = Some(s);
    while let Some(tuple) = extract_first_word(
        &mut p,
        None,
        ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE,
    )? {
        let mut q = Some(tuple.as_str());
        let [first, second] = extract_many_words(
            &mut q,
            Some(":"),
            ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS,
        )?;
        let Some(first) = first else { continue };
        if q.is_some_and(|q| !q.is_empty()) {
            return Err(Errno::EINVAL);
        }
        l.push(first);
        l.push(second.unwrap_or_default());
    }
    Ok(l)
}

pub fn strv_join<T: AsRef<str>>(l: &[T], separator: &str) -> String {
    strv_join_full(l, separator, "")
}

pub fn strv_join_full<T: AsRef<str>>(l: &[T], separator: &str, prefix: &str) -> String {
    let mut out = String::new();
    for (i, s) in l.iter().enumerate() {
        if i > 0 {
            out.push_str(separator);
        }
        out.push_str(prefix);
        out.push_str(s.as_ref());
    }
    out
}

/// Keeps the first of identical strings.
pub fn strv_uniq(l: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    l.retain(|s| seen.insert(s.clone()));
}

pub fn strv_is_uniq<T: AsRef<str>>(l: &[T]) -> bool {
    let mut seen = std::collections::HashSet::new();
    l.iter().all(|s| seen.insert(s.as_ref()))
}

pub fn strv_remove(l: &mut Vec<String>, s: &str) {
    l.retain(|i| i != s);
}

pub fn strv_overlap<T: AsRef<str>, U: AsRef<str>>(a: &[T], b: &[U]) -> bool {
    a.iter().any(|i| strv_contains(b, i.as_ref()))
}

pub fn strv_sort_uniq(l: &mut Vec<String>) {
    l.sort();
    l.dedup();
}

pub fn strv_compare<T: AsRef<str>, U: AsRef<str>>(a: &[T], b: &[U]) -> Ordering {
    a.iter().map(AsRef::as_ref).cmp(b.iter().map(AsRef::as_ref))
}

/// Ignores repetitions too.
pub fn strv_equal_ignore_order<T: AsRef<str>, U: AsRef<str>>(a: &[T], b: &[U]) -> bool {
    a.iter().all(|i| strv_contains(b, i.as_ref())) && b.iter().all(|i| strv_contains(a, i.as_ref()))
}

pub fn strv_shell_escape(l: &mut [String], bad: &str) {
    for s in l {
        *s = shell_escape(&*s, bad);
    }
}

/// The index of the first pattern that matches.
pub fn strv_fnmatch_full<T: AsRef<str>>(
    patterns: &[T],
    s: &str,
    flags: libc::c_int,
) -> Option<usize> {
    patterns
        .iter()
        .position(|p| crate::glob_util::fnmatch(p.as_ref(), s, flags))
}

pub fn strv_fnmatch<T: AsRef<str>>(patterns: &[T], s: &str) -> bool {
    strv_fnmatch_full(patterns, s, 0).is_some()
}

pub fn strv_fnmatch_or_empty<T: AsRef<str>>(patterns: &[T], s: &str, flags: libc::c_int) -> bool {
    patterns.is_empty() || strv_fnmatch_full(patterns, s, flags).is_some()
}

/// Breaks lines at whitespace to fit `width` columns. Text that is not valid UTF-8 is `EINVAL`.
pub fn strv_rebreak_lines<T: AsRef<str>>(l: &[T], width: usize) -> Result<Vec<String>> {
    let mut broken = Vec::new();
    if width == usize::MAX {
        return Ok(strv_new(l.iter().map(AsRef::as_ref)));
    }

    for line in l {
        let line = line.as_ref();
        let b = line.as_bytes();
        let mut start = 0;
        let (mut ws_begin, mut ws_end) = (None, None);
        let mut in_prefix = true;
        let mut after_newline = false;
        let mut w = 0;
        let flush = |start: usize,
                     end: usize,
                     in_prefix: bool,
                     ws_begin: Option<usize>,
                     ws_end: Option<usize>| {
            match (in_prefix, ws_begin, ws_end) {
                (true, _, _) => String::new(),
                (false, Some(begin), None) => line[start..begin].into(),
                _ => line[start..end].into(),
            }
        };

        let mut p = 0;
        while p < b.len() {
            if in_set(NEWLINE, b[p]) {
                broken.push(flush(start, p, in_prefix, ws_begin, ws_end));
                p += if b[p..].starts_with(b"\r\n") { 2 } else { 1 };
                start = p;
                in_prefix = true;
                after_newline = true;
                (ws_begin, ws_end) = (None, None);
                w = 0;
                continue;
            } else if in_set(WHITESPACE, b[p]) {
                if !in_prefix && (ws_begin.is_none() || ws_end.is_some()) {
                    ws_begin = Some(p);
                    ws_end = None;
                }
            } else {
                if ws_begin.is_some() && ws_end.is_none() {
                    ws_end = Some(p);
                }
                in_prefix = false;
            }

            let len = utf8_encoded_valid_unichar(&b[p..]).map_err(|e| {
                log_debug_errno!(e, "Line to break contains invalid UTF-8, refusing")
            })?;
            w += unichar_console_width(utf8_encoded_to_unichar(&b[p..])?.0);
            if w > width
                && let (Some(begin), Some(end)) = (ws_begin, ws_end)
            {
                broken.push(line[start..begin].into());
                // The character at `end` was not measured for the new line yet.
                p = end;
                start = end;
                after_newline = false;
                (ws_begin, ws_end) = (None, None);
                w = 0;
                continue;
            }
            p += len;
        }

        if !(after_newline && in_prefix) {
            broken.push(flush(start, b.len(), in_prefix, ws_begin, ws_end));
        }
    }
    Ok(broken)
}

pub fn strv_filter_prefix<T: AsRef<str>>(l: &[T], prefix: &str) -> Vec<String> {
    strv_new(
        l.iter()
            .map(AsRef::as_ref)
            .filter(|s| s.starts_with(prefix)),
    )
}

#[cfg(test)]
#[path = "tests/strv.rs"]
mod tests;
