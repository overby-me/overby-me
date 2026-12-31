//! `--remove-files`. Only what is in the archive goes, and only when the archive is complete.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{describe_open_error, names, output};

#[derive(Default)]
pub struct Packed {
    members: Vec<Member>,
}

struct Member {
    name: PathBuf,
    /// As the directory can be another one for each of them.
    path: PathBuf,
}

impl Packed {
    /// `is_inside` if the current directory is one of `-C`. Then `.` can be removed too, by its name.
    pub fn add(&mut self, name: &Path, is_inside: bool) {
        let mut path = std::env::current_dir().unwrap_or_default();
        let mut name = name.to_path_buf();
        if !(is_inside && name == Path::new(".")) {
            path.push(&name);
        } else {
            name.clone_from(&path);
        }
        self.members.push(Member { name, path });
    }

    /// The last one could not be packed after all.
    pub fn take_back(&mut self) {
        self.members.pop();
    }

    pub fn remove(mut self) {
        // A directory after what is in it.
        self.members.sort_by(|a, b| b.path.cmp(&a.path));
        for Member { name, path } in self.members {
            let is_directory = fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir());
            let (result, call) = match is_directory {
                true => (fs::remove_dir(&path), "rmdir"),
                false => (fs::remove_file(&path), "unlink"),
            };
            if let Err(e) = result
                && e.kind() != io::ErrorKind::NotFound
            {
                let (name, reason) = (names::from_os(&name), describe_open_error(&e));
                output::report(&format!("{name}: Cannot {call}: {reason}"));
            }
        }
    }
}
