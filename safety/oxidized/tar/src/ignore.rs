//! `--exclude-ignore` and `--exclude-vcs-ignores`: files that say, for the directory they are in and below it, what to leave out.
//!
//! The patterns mean what they mean to GNU tar, which is less than what they mean to the programs that these files are for: there
//! is nothing special about `/` at the start or the end in a `.gitignore`.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::glob::Rules;
use crate::posix::{Options, Pattern, Syntax, translate};
use crate::{describe_open_error, names, output};

const VCS_FILES: &[&str] = &[".cvsignore", ".gitignore", ".bzrignore", ".hgignore"];

#[derive(Debug, Clone, Default)]
pub struct IgnoreFiles {
    /// And whether it is only for the directory it is in.
    names: Vec<(String, bool)>,
}

/// With the files that have been read so far.
pub struct Ignored<'a> {
    names: &'a [(String, bool)],
    lists: HashMap<PathBuf, Vec<List>>,
}

struct List {
    entries: Vec<Entry>,
    /// Not for what is in directories below.
    is_only_here: bool,
}

struct Entry {
    matcher: Matcher,
    is_excluded: bool,
}

enum Matcher {
    Glob(String, Rules),
    Regex(Pattern),
}

impl IgnoreFiles {
    pub fn add(&mut self, name: String) {
        let is_only_here = name == ".cvsignore";
        self.names.push((name, is_only_here));
    }

    pub fn add_vcs(&mut self) {
        let files = VCS_FILES.iter().map(|name| (name.to_string(), false));
        self.names.extend(files);
    }

    pub fn start(&self) -> Ignored<'_> {
        Ignored {
            names: &self.names,
            lists: HashMap::new(),
        }
    }
}

impl Ignored<'_> {
    /// Whether a file in `root` says so.
    pub fn contains(&mut self, path: &Path, root: &Path) -> bool {
        if self.names.is_empty() || path == root {
            return false;
        }
        let whole = names::from_os(path);
        let trimmed = whole.trim_start_matches("./");
        let base = path.file_name().map(names::from_os).unwrap_or_default();
        let parents = path.ancestors().skip(1);
        for (distance, directory) in parents.take_while(|d| d.starts_with(root)).enumerate() {
            let lists = self
                .lists
                .entry(directory.to_path_buf())
                .or_insert_with(|| read_lists(directory, self.names));
            let mut lists = lists
                .iter()
                .filter(|list| distance == 0 || !list.is_only_here);
            if lists.any(|list| {
                [&whole, trimmed, &base]
                    .iter()
                    .any(|name| list.excludes(name))
            }) {
                return true;
            }
        }
        false
    }
}

impl List {
    /// The last entry that fits is right. If none does, the opposite of the first one is.
    fn excludes(&self, name: &str) -> bool {
        let fitting = self
            .entries
            .iter()
            .rev()
            .find(|entry| match &entry.matcher {
                Matcher::Glob(pattern, rules) => rules.matches(pattern, name),
                Matcher::Regex(pattern) => pattern.is_match(name),
            });
        match fitting {
            Some(entry) => entry.is_excluded,
            None => self.entries.first().is_some_and(|entry| !entry.is_excluded),
        }
    }
}

fn read_lists(directory: &Path, files: &[(String, bool)]) -> Vec<List> {
    let mut lists = Vec::new();
    for (file, is_only_here) in files {
        match fs::read(directory.join(names::to_path(file))) {
            Ok(content) => lists.push(List {
                entries: parse(&names::decode(&content), file),
                is_only_here: *is_only_here,
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => output::report(&format!("{file}: Cannot open: {}", describe_open_error(&e))),
        }
    }
    lists
}

fn parse(content: &str, file: &str) -> Vec<Entry> {
    let glob = |pattern: &str, is_excluded| {
        let rules = Rules {
            wildcards: true,
            anchored: true,
            match_slash: false,
            recursive: false,
            ..Rules::WHOLE
        };
        Entry {
            matcher: Matcher::Glob(pattern.to_string(), rules),
            is_excluded,
        }
    };
    if file == ".cvsignore" {
        return content.split_whitespace().map(|p| glob(p, true)).collect();
    }
    let lines = content.lines().map(str::trim_start);
    let lines = lines.filter(|line| !line.is_empty() && !line.starts_with('#'));
    let mut is_regex = file == ".hgignore";
    let mut entries = Vec::new();
    for line in lines {
        match file {
            ".bzrignore" => {
                let (line, is_excluded) = match line.strip_prefix('!') {
                    Some(line) => (
                        line.strip_prefix('!').unwrap_or(line),
                        line.starts_with('!'),
                    ),
                    None => (line, true),
                };
                entries.extend(match line.strip_prefix("RE:") {
                    Some(pattern) => regex(pattern, is_excluded),
                    None => Some(glob(line, is_excluded)),
                });
            }
            ".hgignore" => {
                if let Some(syntax) = line.strip_prefix("syntax:") {
                    is_regex = match syntax.trim() {
                        "regexp" => true,
                        "glob" => false,
                        _ => is_regex,
                    };
                } else if is_regex {
                    entries.extend(regex(line, true));
                } else {
                    entries.push(glob(line, true));
                }
            }
            _ => entries.push(glob(
                line.strip_prefix('\\')
                    .filter(|l| l.starts_with('#'))
                    .unwrap_or(line),
                true,
            )),
        }
    }
    entries
}

fn regex(pattern: &str, is_excluded: bool) -> Option<Entry> {
    let syntax = Syntax {
        is_extended: true,
        ..Syntax::default()
    };
    let translated = translate(pattern, syntax).ok()?;
    Some(Entry {
        matcher: Matcher::Regex(Pattern::new(&translated.pattern, Options::default()).ok()?),
        is_excluded,
    })
}

#[cfg(test)]
mod tests {
    use super::{List, parse};

    /// Each of these was given to GNU tar 1.35.
    #[test]
    fn excludes_like_gnu_tar() {
        for (file, content, name, is_excluded) in [
            (".gitignore", "# x\n\\#x\n*.o\n", "a.o", true),
            (".gitignore", "# x\n\\#x\n*.o\n", "#x", true),
            (".gitignore", "t/\n/a\n", "t", false),
            (".cvsignore", "*.o b", "b", true),
            (".bzrignore", "RE:[.]o$\n!a.o\n", "e/b.o", true),
            (".bzrignore", "RE:[.]o$\n!a.o\n", "a.o", false),
            (".hgignore", "\\.o$\nsyntax: glob\nb*\n", "e/a.o", true),
            (".hgignore", "\\.o$\nsyntax: glob\nb*\n", "bc", true),
            (".hgignore", "\\.o$\nsyntax: glob\nb*\n", "cb", false),
        ] {
            let list = List {
                entries: parse(content, file),
                is_only_here: false,
            };
            assert_eq!(list.excludes(name), is_excluded, "{file}: {name}");
        }
    }
}
