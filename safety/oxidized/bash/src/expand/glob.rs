//! The names of files that fit a pattern. A name that is not UTF-8 keeps its bytes.

use super::{has_glob_chars, remove_quotes};
use crate::builtins::{raw_bytes_to_string, to_os_string};
use crate::interpreter::commands::case_pattern_match;
use std::os::unix::ffi::OsStrExt;

#[derive(Clone, Copy)]
pub struct Options {
    /// `dotglob`: `*` fits hidden files as well.
    pub hidden: bool,
    /// Not `globskipdots`: `.*` fits `.` and `..`.
    pub dots: bool,
}

/// `pattern` is what the user wrote, with a NUL before each character that is quoted.
pub fn names(pattern: &str, options: Options) -> Vec<String> {
    let mut found = Vec::new();
    walk(String::new(), &components(pattern), options, &mut found);
    found
}

/// Split at each `/` that is not in parentheses.
fn components(pattern: &str) -> Vec<&str> {
    let mut depth = 0u32;
    pattern
        .split(|c| {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            c == '/' && depth == 0
        })
        .collect()
}

fn walk(path: String, rest: &[&str], options: Options, found: &mut Vec<String>) {
    let exists = |path: &str| std::fs::symlink_metadata(to_os_string(path)).is_ok();
    let Some((component, rest)) = rest.split_first() else {
        if exists(&path) {
            found.push(path);
        }
        return;
    };
    let end = if rest.is_empty() { "" } else { "/" };
    if !has_glob_chars(component) {
        return walk(path + &remove_quotes(component) + end, rest, options, found);
    }
    for name in entries(&path, options) {
        if !allows(component, &name, options) || !case_pattern_match(&name, component) {
            continue;
        }
        let path = format!("{path}{name}");
        if rest.is_empty() {
            found.push(path);
        } else if std::fs::metadata(to_os_string(&path)).is_ok_and(|m| m.is_dir()) {
            walk(path + end, rest, options, found);
        }
    }
}

fn entries(directory: &str, options: Options) -> Vec<String> {
    let directory = if directory.is_empty() { "." } else { directory };
    let Ok(entries) = std::fs::read_dir(to_os_string(directory)) else {
        return Vec::new();
    };
    let dots = [".", ".."].iter().filter(|_| options.dots);
    dots.map(ToString::to_string)
        .chain(
            entries
                .flatten()
                .map(|entry| raw_bytes_to_string(entry.file_name().as_bytes())),
        )
        .collect()
}

/// Whether the pattern may fit this name at all: a dot at its start has to be written.
fn allows(pattern: &str, name: &str, options: Options) -> bool {
    if !name.starts_with('.') {
        return true;
    }
    let is_special = matches!(name, "." | "..");
    if options.hidden && !is_special {
        return true;
    }
    let pattern = pattern.strip_prefix('\0').unwrap_or(pattern);
    if pattern.starts_with('.') {
        return true;
    }
    if pattern.starts_with("!(") {
        return false;
    }
    let (Some(start), Some(end)) = (pattern.find('('), pattern.rfind(')')) else {
        return false;
    };
    if start != 1 || end < start {
        return false;
    }
    let optional = pattern.starts_with(['*', '?']);
    let after = pattern[end + 1..].trim_start_matches('\0');
    (optional && after.starts_with('.'))
        || alternatives(&pattern[start + 1..end]).iter().any(|one| {
            one.trim_start_matches('\0').starts_with('.')
                && case_pattern_match(name, &format!("{one}{}", &pattern[end + 1..]))
        })
}

fn alternatives(inner: &str) -> Vec<&str> {
    let mut depth = 0u32;
    inner
        .split(|c| {
            match c {
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ => {}
            }
            c == '|' && depth == 0
        })
        .collect()
}
