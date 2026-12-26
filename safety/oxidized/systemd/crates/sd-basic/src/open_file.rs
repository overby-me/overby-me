use crate::escape::xescape;
use crate::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use crate::fd_util::fdname_is_valid;
use crate::path_util::{path_extract_filename, path_is_absolute, path_is_valid};
use crate::{Errno, Result};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
    pub struct OpenFileFlags: u32 {
        const READ_ONLY = 1 << 0;
        const APPEND = 1 << 1;
        const TRUNCATE = 1 << 2;
        /// Failure to open the file is ignored.
        const GRACEFUL = 1 << 3;
    }
}

const FLAG_NAMES: [(OpenFileFlags, &str); 4] = [
    (OpenFileFlags::READ_ONLY, "read-only"),
    (OpenFileFlags::APPEND, "append"),
    (OpenFileFlags::TRUNCATE, "truncate"),
    (OpenFileFlags::GRACEFUL, "graceful"),
];

/// One item of `OpenFile=`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OpenFile {
    pub path: String,
    pub fdname: String,
    pub flags: OpenFileFlags,
}

/// `path[:fdname[:options]]`, where the name defaults to the last component of the path.
pub fn open_file_parse(v: &str) -> Result<OpenFile> {
    let mut p = Some(v);
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::CUNESCAPE;
    let [path, fdname, options] = extract_many_words(&mut p, Some(":"), flags)?;
    let path = path.ok_or(Errno::EINVAL)?;
    if p.is_some_and(|p| !p.is_empty()) {
        return Err(Errno::EINVAL);
    }

    let mut flags = OpenFileFlags::empty();
    let mut p = options.as_deref();
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())? {
        let flag = FLAG_NAMES
            .iter()
            .find(|n| n.1 == word)
            .ok_or(Errno::EINVAL)?
            .0;
        if flags.contains(flag) {
            return Err(Errno::EINVAL);
        }
        flags |= flag;
    }
    let fdname = match fdname {
        Some(name) if !name.is_empty() => name,
        _ => path_extract_filename(&path)?,
    };
    let of = OpenFile {
        path,
        fdname,
        flags,
    };
    open_file_validate(&of)?;
    Ok(of)
}

pub fn open_file_validate(of: &OpenFile) -> Result {
    let access =
        of.flags & (OpenFileFlags::READ_ONLY | OpenFileFlags::APPEND | OpenFileFlags::TRUNCATE);
    if !path_is_valid(&of.path)
        || !path_is_absolute(&of.path)
        || !fdname_is_valid(&of.fdname)
        || access.bits().count_ones() > 1
    {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

pub fn open_file_to_string(of: &OpenFile) -> Result<String> {
    let mut s = xescape(&of.path, ":");
    let has_fdname = path_extract_filename(&of.path)? != of.fdname;
    if has_fdname {
        s += ":";
        s += &of.fdname;
    }
    let options: Vec<&str> = FLAG_NAMES
        .iter()
        .filter(|n| of.flags.contains(n.0))
        .map(|n| n.1)
        .collect();
    if !options.is_empty() {
        s += if has_fdname { ":" } else { "::" };
        s += &options.join(",");
    }
    Ok(s)
}

#[cfg(test)]
#[path = "tests/open_file.rs"]
mod tests;
