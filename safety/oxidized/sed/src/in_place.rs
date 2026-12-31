//! Replaces a file by another one, for `-i`. The old one is whole until the new one is.

use std::fs::{File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub enum Error {
    Temporary(PathBuf, io::Error),
    Rename(PathBuf, PathBuf, io::Error),
}

/// A symlink at `path` is replaced as well, not the file that it leads to.
pub fn replace(path: &Path, content: &[u8], backup: Option<&Path>) -> Result<(), Error> {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let temporary = directory.join(format!("sed{}", std::process::id()));
    let written = write(&temporary, path, content);
    written.map_err(|e| {
        if e.kind() != io::ErrorKind::AlreadyExists {
            let _ = std::fs::remove_file(&temporary);
        }
        Error::Temporary(temporary.clone(), e)
    })?;
    let rename = |from: &Path, to: &Path| {
        std::fs::rename(from, to).map_err(|e| {
            let _ = std::fs::remove_file(&temporary);
            Error::Rename(from.to_path_buf(), to.to_path_buf(), e)
        })
    };
    if let Some(backup) = backup {
        rename(path, backup)?;
    }
    rename(&temporary, path)
}

fn write(temporary: &Path, original: &Path, content: &[u8]) -> io::Result<()> {
    let old = std::fs::metadata(original)?;
    let mut file = File::create_new(temporary)?;
    file.set_permissions(Permissions::from_mode(0o600))?;
    file.write_all(content)?;
    file.set_permissions(Permissions::from_mode(old.mode() & 0o7777))?;
    // Only root may give files away. This also takes the setuid bit off, which is not for a file with new content.
    let _ = std::os::unix::fs::fchown(&file, Some(old.uid()), Some(old.gid()));
    Ok(())
}
