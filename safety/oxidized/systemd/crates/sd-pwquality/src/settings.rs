//! `src/settings.c` of libpwquality

use std::io::ErrorKind;
use std::path::Path;

use crate::error::{Error, Result};

const DEFAULT_CFGFILE: &str = "/etc/security/pwquality.conf";

/// Where cracklib has its dictionary if nothing else is configured, without the ending of the files.
pub const DEFAULT_DICT_PATH: &[u8] = b"/usr/share/cracklib/pw_dict";

const BASE_MIN_LENGTH: i32 = 6;
pub const NUM_CLASSES: i32 = 4;

/// The longest line of a file, with the end of the line.
const MAX_LINE: usize = 1023;

/// What of `struct pwquality_settings` matters for passwords. The settings of the PAM module are read as well, but
/// have no effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub(crate) diff_ok: i32,
    pub(crate) min_length: i32,
    /// Up to this many digits, if it is not negative, each lower the length that is needed by one. Else there have to
    /// be as many. The next three likewise.
    pub(crate) dig_credit: i32,
    pub(crate) up_credit: i32,
    pub(crate) low_credit: i32,
    pub(crate) oth_credit: i32,
    pub(crate) min_class: i32,
    pub(crate) max_repeat: i32,
    pub(crate) max_class_repeat: i32,
    pub(crate) max_sequence: i32,
    pub(crate) gecos_check: bool,
    pub(crate) dict_check: bool,
    pub(crate) user_check: bool,
    pub(crate) user_substr: i32,
    pub(crate) bad_words: Vec<u8>,
    /// Empty for the default one.
    dict_path: Vec<u8>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            diff_ok: 1,
            min_length: 8,
            dig_credit: 0,
            up_credit: 0,
            low_credit: 0,
            oth_credit: 0,
            min_class: 0,
            max_repeat: 0,
            max_class_repeat: 0,
            max_sequence: 0,
            gecos_check: false,
            dict_check: true,
            user_check: true,
            user_substr: 0,
            bad_words: Vec::new(),
            dict_path: Vec::new(),
        }
    }
}

/// `isspace()` without a locale.
fn is_space(b: u8) -> bool {
    b.is_ascii_whitespace() || b == 0x0b
}

fn until_nul(s: &[u8]) -> &[u8] {
    &s[..s.iter().position(|b| *b == 0).unwrap_or(s.len())]
}

/// Name and value, or nothing if the line is empty. A single `=` between them may be missing.
fn split_line(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let line = line.split(|b| *b == b'#').next().unwrap_or(line);
    let trim = |s: &'_ [u8]| s.iter().position(|b| !is_space(*b)).unwrap_or(s.len());
    let line = &line[trim(line)..];
    let end = line.iter().rposition(|b| !is_space(*b))? + 1;
    let line = &line[..end];

    let end = line
        .iter()
        .position(|b| is_space(*b) || *b == b'=')
        .unwrap_or(line.len());
    let (name, mut value) = line.split_at(end);
    value = &value[trim(value)..];
    if let Some(rest) = value.strip_prefix(b"=") {
        value = &rest[trim(rest)..];
    }
    Some((name, value))
}

/// C can open a directory, and then there is nothing in it.
fn read_file(path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Err(e) if e.kind() == ErrorKind::IsADirectory => Ok(Vec::new()),
        r => r,
    }
}

impl Settings {
    /// `pwquality_read_config()`: the files `*.conf` in the directory next to `cfgfile`, and then `cfgfile` itself, by
    /// default the one of the system. What was read before an error stays.
    pub fn read_config(&mut self, cfgfile: Option<&str>) -> Result {
        let path = cfgfile.unwrap_or(DEFAULT_CFGFILE);
        let dir = format!("{path}.d");
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| {
                // "a.conf.conf" is none of them.
                let name = name.as_encoded_bytes();
                name.windows(5).position(|w| w == b".conf") == name.len().checked_sub(5)
                    && name.len() >= 5
            })
            .collect();
        names.sort();
        for name in names {
            if let Ok(text) = read_file(Path::new(&dir).join(name)) {
                self.parse(&text)?;
            }
        }

        match read_file(path) {
            Ok(text) => self.parse(&text),
            Err(e) if e.kind() == ErrorKind::NotFound && path == DEFAULT_CFGFILE => Ok(()),
            Err(_) => Err(Error::CfgfileOpen),
        }
    }

    fn parse(&mut self, mut text: &[u8]) -> Result {
        while !text.is_empty() {
            let len = text
                .iter()
                .take(MAX_LINE)
                .position(|b| *b == b'\n')
                .map_or(text.len().min(MAX_LINE), |i| i + 1);
            let (line, rest) = text.split_at(len);
            text = rest;
            let at_end = len < MAX_LINE && line.last() != Some(&b'\n');
            let line = until_nul(line);
            if line.last().is_some_and(|b| *b != b'\n') && !at_end {
                return Err(Error::CfgfileMalformed);
            }
            if let Some((name, value)) = split_line(line) {
                self.set(name, value)?;
            }
        }
        Ok(())
    }

    /// `set_name_value()`
    fn set(&mut self, name: &[u8], value: &[u8]) -> Result {
        let text = || String::from_utf8_lossy(name).into_owned();
        let number = || {
            str::from_utf8(value)
                .ok()
                .and_then(|v| v.parse::<i32>().ok())
                .filter(|v| *v != i32::MIN && *v != i32::MAX)
                .ok_or_else(|| Error::Integer(text()))
        };
        match name.to_ascii_lowercase().as_slice() {
            b"difok" => self.diff_ok = number()?,
            b"minlen" => self.min_length = number()?.max(BASE_MIN_LENGTH),
            b"dcredit" => self.dig_credit = number()?,
            b"ucredit" => self.up_credit = number()?,
            b"lcredit" => self.low_credit = number()?,
            b"ocredit" => self.oth_credit = number()?,
            b"minclass" => self.min_class = number()?.min(NUM_CLASSES),
            b"maxrepeat" => self.max_repeat = number()?,
            b"maxclassrepeat" => self.max_class_repeat = number()?,
            b"maxsequence" => self.max_sequence = number()?,
            b"gecoscheck" => self.gecos_check = number()? != 0,
            b"dictcheck" => self.dict_check = number()? != 0,
            b"usercheck" => self.user_check = number()? != 0,
            b"usersubstr" => self.user_substr = number()?,
            b"badwords" => self.bad_words = value.to_vec(),
            b"dictpath" => self.dict_path = value.to_vec(),
            b"enforcing" | b"retry" => {
                number()?;
            }
            b"enforce_for_root" | b"local_users_only" => {}
            _ => return Err(Error::UnknownSetting(text())),
        }
        Ok(())
    }

    pub fn dict_path(&self) -> &[u8] {
        if self.dict_path.is_empty() {
            DEFAULT_DICT_PATH
        } else {
            &self.dict_path
        }
    }

    pub(crate) fn disable_dict_check(&mut self) {
        self.dict_check = false;
    }
}

#[cfg(test)]
#[path = "tests/settings.rs"]
mod tests;
