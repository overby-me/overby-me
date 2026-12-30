//! Configuration files, by the rules of Python's configparser with the options that upstream gives it: `=` between key and value, comments
//! from a `#` at the start or after whitespace, and lines that are indented further than their key belong to its value.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::items::{ITEMS, PCR_SIGNATURE};
use crate::options::Namespace;
use crate::python::{self, is_space, repr, repr_os, rstrip, strip};

/// If the user names no file, the first of these is used that exists.
const DEFAULT_CONFIG_FILES: [&str; 4] = [
    "/etc/systemd/ukify.conf",
    "/run/systemd/ukify.conf",
    "/usr/local/lib/systemd/ukify.conf",
    "/usr/lib/systemd/ukify.conf",
];

/// What stands in this section holds for all others too.
const DEFAULT_SECTION: &str = "DEFAULT";

#[derive(Debug, Default)]
pub(crate) struct Section {
    pub name: String,
    /// In the order of the file. A key that is there again keeps its place.
    pub settings: Vec<(String, String)>,
}

fn without_comment(line: &str) -> &str {
    let mut before = None;
    for (at, c) in line.char_indices() {
        if c == '#' && before.is_none_or(is_space) {
            return strip(&line[..at]);
        }
        before = Some(c);
    }
    strip(line)
}

/// The default section comes first.
pub(crate) fn parse(text: &str, path: &Path) -> Result<Vec<Section>> {
    let mut sections = vec![Section {
        name: DEFAULT_SECTION.into(),
        ..Section::default()
    }];
    let mut current: Option<usize> = None;
    // What the key is that further lines belong to, and how far its line is indented
    let mut key: Option<usize> = None;
    let mut indent = usize::MAX;
    let mut errors = String::new();

    let name = repr_os(path.as_os_str());
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let number = i + 1;
        let value = without_comment(line);
        if value.is_empty() {
            indent = usize::MAX;
            continue;
        }
        let this_indent = line.chars().take_while(|c| is_space(*c)).count();
        if let (Some(section), Some(key)) = (current, key)
            && this_indent > indent
        {
            let value_so_far = &mut sections[section].settings[key].1;
            value_so_far.push('\n');
            value_so_far.push_str(value);
            continue;
        }
        indent = this_indent;
        if let Some(header) = value
            .strip_prefix('[')
            .and_then(|v| v.rsplit_once(']'))
            .map(|(header, _)| header)
            .filter(|header| !header.is_empty())
        {
            let found = sections.iter().position(|s| s.name == header);
            current = Some(found.unwrap_or_else(|| {
                sections.push(Section {
                    name: header.into(),
                    ..Section::default()
                });
                sections.len() - 1
            }));
            key = None;
            continue;
        }
        let Some(section) = current else {
            return Err(Error::other(
                "configparser.MissingSectionHeaderError",
                format!(
                    "File contains no section headers.\nfile: {name}, line: {number}\n{}",
                    repr(line)
                ),
            ));
        };
        let setting = value
            .split_once('=')
            .map(|(k, v)| (rstrip(k), strip(v)))
            .filter(|(k, _)| !k.is_empty());
        let Some((k, v)) = setting else {
            errors.push_str(&format!("\n\t[line {number:2}]: {}", repr(line)));
            continue;
        };
        let settings = &mut sections[section].settings;
        key = Some(match settings.iter().position(|(there, _)| there == k) {
            Some(there) => {
                settings[there].1 = v.into();
                there
            }
            None => {
                settings.push((k.into(), v.into()));
                settings.len() - 1
            }
        });
    }
    if !errors.is_empty() {
        return Err(Error::other(
            "configparser.ParsingError",
            format!("Source contains parsing errors: {name}{errors}"),
        ));
    }

    let defaults = sections[0].settings.clone();
    for section in &mut sections[1..] {
        for (k, v) in &defaults {
            if !section.settings.iter().any(|(there, _)| there == k) {
                section.settings.push((k.clone(), v.clone()));
            }
        }
    }
    Ok(sections)
}

fn find_config() -> Option<PathBuf> {
    DEFAULT_CONFIG_FILES
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// Whether this configuration file, or without one that which is found, says what the command line of the kernel is. Mistakes in it are
/// for ukify to report.
pub fn sets_cmdline(file: Option<&Path>) -> bool {
    let file = file.map(ToOwned::to_owned).or_else(find_config);
    let sections = file.and_then(|f| parse(&python::read_text(&f).ok()?, &f).ok());
    sections
        .into_iter()
        .flatten()
        .any(|s| s.name == "UKI" && s.settings.iter().any(|(key, _)| key == "Cmdline"))
}

impl Namespace {
    /// Adds what the configuration file says and the command line has left open, if there is a file.
    pub fn apply_config(&mut self) -> Result {
        let file = if let Some(file) = &self.config {
            eprintln!("Using config file: {}", file.display());
            file.clone()
        } else if let Some(file) = find_config() {
            eprintln!("Using found config file: {}", file.display());
            file
        } else {
            return Ok(());
        };
        self.apply_config_file(&file)
    }

    pub fn apply_config_file(&mut self, file: &Path) -> Result {
        self.start_groups();
        // Only that it cannot be opened is reported like this.
        if std::fs::File::open(file).is_err() || file.is_dir() {
            let message = format!("Failed to read {}", file.display());
            return Err(Error::other("OSError", message));
        }
        for section in parse(&python::read_text(file)?, file)? {
            let (name, group) = match section.name.split_once(':') {
                Some((_, "")) => {
                    return Err(Error::value("Section name components cannot be empty"));
                }
                Some((_, group)) if group.contains(':') => {
                    return Err(Error::value(
                        "Section name cannot contain more than one \":\"",
                    ));
                }
                Some((name, group)) => (&section.name[..=name.len()], group),
                None => (&section.name[..], ""),
            };
            for (key, value) in &section.settings {
                let set = ITEMS
                    .iter()
                    .filter_map(|i| i.config)
                    .find(|(s, k, _)| *s == name && k == key)
                    .map(|(_, _, set)| set);
                match set {
                    Some(set) => set(self, group, value)?,
                    None => eprintln!("Unknown config setting [{name}] {key}="),
                }
            }
        }
        Ok(())
    }
}

/// What can be in a configuration file, for the help
pub(crate) fn example() -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut previous = "";
    for item in ITEMS {
        let Some((section, key, _)) = item.config else {
            continue;
        };
        if section != previous {
            if !previous.is_empty() {
                lines.push(String::new());
            }
            let name = if section == PCR_SIGNATURE { "NAME" } else { "" };
            lines.push(format!("[{section}{name}]"));
            previous = section;
        }
        let value = if item.choices.is_empty() {
            item.metavar.to_owned()
        } else {
            item.choices.join("|")
        };
        lines.push(format!("{key} = {value}"));
    }
    lines
}

#[cfg(test)]
#[path = "tests/config.rs"]
mod tests;
