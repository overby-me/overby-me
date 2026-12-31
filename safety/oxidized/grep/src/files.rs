//! The files that are searched: those from the command line, and what is below a directory with `-r`.

use std::path::Path;

use walkdir::{DirEntry, WalkDir};

use crate::args::{Directories, NamePattern, Options};
use crate::glob::Rules;
use crate::grep::{Outcome, grep_file, is_device};
use crate::matcher::Matcher;
use crate::names;
use crate::print::describe;

/// The pattern that comes last decides. What none of them fits is searched, unless the first one is of `--include`.
fn is_excluded(patterns: &[NamePattern], name: &str, rules: Rules) -> bool {
    let decisive = patterns
        .iter()
        .rev()
        .find(|entry| rules.matches(&entry.pattern, name));
    match decisive {
        Some(entry) => !entry.is_include,
        None => patterns.first().is_some_and(|entry| entry.is_include),
    }
}

/// Of a file on the command line, each part of the path from a `/` on can fit a pattern.
const ON_COMMAND_LINE: Rules = Rules {
    anchored: false,
    ..Rules::WHOLE
};

fn is_excluded_directory(opts: &Options, name: &str, rules: Rules) -> bool {
    opts.excluded_directories
        .iter()
        .any(|pattern| rules.matches(pattern, name))
}

/// Calls `done` with what came out of each file, until that is false.
pub(crate) fn search_files(
    opts: &Options,
    matcher: &Matcher,
    mut done: impl FnMut(Outcome) -> bool,
) {
    let is_recursive = opts.directories == Directories::Recurse;
    if opts.files.is_empty() && is_recursive {
        search_below(Path::new("."), true, opts, matcher, &mut done);
        return;
    }
    if opts.files.is_empty() {
        done(grep_file(None, matcher, opts));
        return;
    }
    for path in &opts.files {
        if path.as_os_str() == "-" {
            if !done(grep_file(None, matcher, opts)) {
                return;
            }
            continue;
        }
        let name = names::from_os(path);
        let goes_on = if path.is_dir() {
            let is_skipped = opts.directories == Directories::Skip
                || is_excluded_directory(opts, &name, ON_COMMAND_LINE);
            if is_skipped {
                continue;
            }
            if is_recursive {
                search_below(path, false, opts, matcher, &mut done)
            } else {
                done(grep_file(Some(path), matcher, opts))
            }
        } else {
            if is_excluded(&opts.name_patterns, &name, ON_COMMAND_LINE) {
                continue;
            }
            done(grep_file(Some(path), matcher, opts))
        };
        if !goes_on {
            return;
        }
    }
}

/// False if `done` was false for one of them.
fn search_below(
    directory: &Path,
    is_default: bool,
    opts: &Options,
    matcher: &Matcher,
    done: &mut impl FnMut(Outcome) -> bool,
) -> bool {
    // Who has not written the `.` does not see it.
    let shown = |path: &Path| match path.strip_prefix("./") {
        Ok(shown) if is_default => shown.to_path_buf(),
        _ => path.to_path_buf(),
    };
    let is_wanted = |entry: &DirEntry| {
        let name = names::from_os(entry.file_name());
        entry.depth() == 0
            || !entry.file_type().is_dir()
            || !is_excluded_directory(opts, &name, Rules::WHOLE)
    };
    let walk = WalkDir::new(directory).follow_links(opts.dereference);
    for entry in walk.into_iter().filter_entry(is_wanted) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                let is_loop = e.loop_ancestor().is_some();
                if !opts.no_messages {
                    let path = e.path().map(shown).unwrap_or_default();
                    let name = names::printable(&names::from_os(path));
                    match e.io_error() {
                        Some(e) => eprintln!("grep: {name}: {}", describe(e)),
                        None => eprintln!("grep: {name}: warning: recursive directory loop"),
                    }
                }
                let outcome = Outcome {
                    has_match: false,
                    had_error: !is_loop,
                };
                if !done(outcome) {
                    return false;
                }
                continue;
            }
        };
        let kind = entry.file_type();
        if kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let name = names::from_os(entry.file_name());
        // Devices are read only if they are on the command line.
        let is_skipped = entry.metadata().is_ok_and(|metadata| is_device(&metadata))
            || is_excluded(&opts.name_patterns, &name, Rules::WHOLE);
        if !is_skipped && !done(grep_file(Some(&shown(entry.path())), matcher, opts)) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{NamePattern, Rules, is_excluded};

    #[test]
    fn last_pattern_decides() {
        let patterns = |list: &[(bool, &str)]| -> Vec<NamePattern> {
            let entry = |(is_include, pattern): &(bool, &str)| NamePattern {
                is_include: *is_include,
                pattern: pattern.to_string(),
            };
            list.iter().map(entry).collect()
        };
        let is_out = |list, name| is_excluded(&patterns(list), name, Rules::WHOLE);
        assert!(!is_out(&[], "a.c"));
        assert!(is_out(&[(true, "*.c")], "a.h"));
        assert!(!is_out(&[(true, "*.c")], "a.c"));
        assert!(!is_out(&[(false, "*.o")], "a.c"));
        assert!(is_out(&[(true, "*.c"), (false, "a*")], "a.c"));
        assert!(!is_out(&[(false, "a*"), (true, "*.c")], "a.c"));
    }
}
