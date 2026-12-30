//! A section of an image, while it is put together.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::python::{self, repr_os};
use crate::tempfile::TempFile;

/// They may be there more than once, for different hardware, of which the firmware takes the one that fits.
pub const MULTI_INSTANCE_SECTIONS: [&str; 2] = [".dtbauto", ".efifw"];

/// PE files know longer names, but our stub does not.
const NAME_MAX: usize = 8;

#[derive(Debug)]
pub struct Section {
    pub name: String,
    /// When something is inspected, the file that it goes to
    pub content: Option<PathBuf>,
    /// Which `content` is the path of, if it did not come from a file
    pub tmpfile: Option<TempFile>,
    pub measure: bool,
    /// How it is printed, when something is inspected
    pub output_mode: Option<String>,
}

/// What a section can be made from
pub enum Contents<'a> {
    Data(&'a [u8]),
    File(&'a Path),
}

impl Section {
    pub fn new(name: &str, contents: &Contents<'_>, measure: bool) -> Result<Self> {
        let tmpfile = match contents {
            Contents::Data(data) => Some(TempFile::new(&format!("tmp{name}"), data)?),
            Contents::File(_) => None,
        };
        let content = match (&tmpfile, contents) {
            (Some(file), _) => Some(file.path().into()),
            (None, Contents::File(path)) => Some(path.into()),
            (None, Contents::Data(_)) => None,
        };
        Ok(Self {
            name: name.into(),
            content,
            tmpfile,
            measure,
            output_mode: None,
        })
    }

    /// `NAME:TEXT` or `NAME:@PATH`
    pub fn parse_input(s: &OsStr) -> Result<Self> {
        let bad = |what| {
            Error::value(format!(
                "Cannot parse section spec ({what}): {}",
                repr_os(s)
            ))
        };
        let mut parts = s.as_bytes().split(|b| *b == b':');
        let (Some(name), Some(contents)) = (parts.next(), parts.next()) else {
            return Err(bad("name or contents missing"));
        };
        if parts.next().is_some() {
            return Err(bad("extraneous parameters"));
        }
        let name = OsStr::from_bytes(name);
        let section = match contents.strip_prefix(b"@") {
            Some(path) => Self::new(
                &name.to_string_lossy(),
                &Contents::File(&python::path(OsStr::from_bytes(path))),
                false,
            )?,
            None => Self::new(
                &name.to_string_lossy(),
                &Contents::Data(python::encode(OsStr::from_bytes(contents))?.as_bytes()),
                false,
            )?,
        };
        if !section.name.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(Error::value(format!("Bad section name: {}", repr_os(name))));
        }
        if name.len() > NAME_MAX {
            return Err(Error::value(format!(
                "Section name too long: {}",
                repr_os(name)
            )));
        }
        Ok(section)
    }

    /// `NAME:text` or `NAME:binary`, with `@PATH` behind it for a copy
    pub fn parse_output(s: &OsStr) -> Result<Self> {
        let parse = || {
            let s = s.to_str()?;
            let (name, rest) = s.split_once(':')?;
            let (mode, path) = match rest.split_once('@') {
                Some((mode, path)) if !path.is_empty() && !path.contains('\n') => {
                    (mode, Some(python::path(path)))
                }
                Some(_) => return None,
                None => (rest, None),
            };
            let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
            (!name.is_empty() && name.chars().all(valid) && matches!(mode, "text" | "binary")).then(
                || Self {
                    name: name.into(),
                    content: path,
                    tmpfile: None,
                    measure: false,
                    output_mode: Some(mode.into()),
                },
            )
        };
        parse().ok_or_else(|| Error::value(format!("Cannot parse section spec: {}", repr_os(s))))
    }

    pub fn path(&self) -> Result<&Path> {
        self.content
            .as_deref()
            .ok_or_else(|| Error::other("AssertionError", ""))
    }
}

/// An image that is being built: the stub or an image to begin with, and what comes after its sections
#[derive(Debug)]
pub struct Uki {
    pub executable: PathBuf,
    pub sections: Vec<Section>,
}

impl Uki {
    pub fn add_section(&mut self, section: Section) -> Result {
        // Each profile has its own.
        let start = self
            .sections
            .iter()
            .rposition(|s| s.name == ".profile")
            .map_or(0, |i| i + 1);
        if !MULTI_INSTANCE_SECTIONS.contains(&section.name.as_str())
            && self.sections[start..]
                .iter()
                .any(|s| s.name == section.name)
        {
            return Err(Error::value(format!("Duplicate section {}", section.name)));
        }
        self.sections.push(section);
        Ok(())
    }
}
