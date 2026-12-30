//! `tempfile.NamedTemporaryFile()`: files for other programs, which go away together with these objects.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use sd_basic::fs_util::tmp_dir;
use sd_basic::random_util::random_u64;

use crate::error::{Error, Result};

const LETTERS: &[u8; 37] = b"abcdefghijklmnopqrstuvwxyz0123456789_";

#[derive(Debug)]
pub struct TempFile(PathBuf);

impl TempFile {
    pub fn new(prefix: &str, contents: &[u8]) -> Result<Self> {
        let dir = PathBuf::from(tmp_dir().map_err(|e| Error::os(e, None))?);
        loop {
            let mut random = random_u64();
            let name: String = (0..8)
                .map(|_| {
                    let letter = LETTERS[(random % LETTERS.len() as u64) as usize];
                    random /= LETTERS.len() as u64;
                    char::from(letter)
                })
                .collect();
            let path = dir.join(format!("{prefix}{name}"));
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match file {
                Ok(mut file) => {
                    let this = Self(path);
                    file.write_all(contents)
                        .map_err(|e| Error::io(&e, &this.0))?;
                    return Ok(this);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Error::io(&e, &path)),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
