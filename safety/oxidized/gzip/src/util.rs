use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::names;

/// Read adapter that tallies bytes as they flow through. Used by the
/// stdin branch of `-l`, which can't stat the input to get the compressed
/// size and must not buffer 4 GiB of data in memory just to count it.
pub struct CountingReader<R: Read> {
    inner: R,
    counter: std::rc::Rc<std::cell::Cell<u64>>,
}

impl<R: Read> CountingReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            counter: std::rc::Rc::new(std::cell::Cell::new(0)),
        }
    }
    pub fn counter(&self) -> std::rc::Rc<std::cell::Cell<u64>> {
        self.counter.clone()
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.counter.set(self.counter.get() + n as u64);
        Ok(n)
    }
}

/// Those that gzip knows besides the one of `-S`.
const SUFFIXES: [&str; 7] = [".gz", ".tgz", ".taz", ".z", "-gz", "-z", "_z"];

pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    names::to_path(&(names::from_os(path) + suffix))
}

/// The name without its suffix, and the suffix. A name is more than that.
fn split_suffix(path: &Path, user_suffix: &str) -> Option<(String, String)> {
    let name = names::from_os(path);
    [user_suffix].iter().chain(&SUFFIXES).find_map(|suffix| {
        let at = name.len().checked_sub(suffix.len())?;
        let (stem, end) = name.split_at_checked(at)?;
        let is_suffix = !suffix.is_empty() && end.eq_ignore_ascii_case(suffix);
        let has_name = !stem.is_empty() && !stem.ends_with('/');
        (is_suffix && has_name).then(|| (stem.to_string(), end.to_lowercase()))
    })
}

pub fn has_suffix(path: &Path, user_suffix: &str) -> bool {
    split_suffix(path, user_suffix).is_some()
}

/// The name of what is in a compressed file.
pub fn strip_gz_suffix(path: &Path, user_suffix: &str) -> Option<String> {
    let (stem, suffix) = split_suffix(path, user_suffix)?;
    let is_tar = matches!(suffix.as_str(), ".tgz" | ".taz");
    Some(if is_tar { stem + ".tar" } else { stem })
}
