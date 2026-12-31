//! What has to wait until the archive is complete: the file of `--listed-incremental`, and `--remove-files`, by which only that
//! goes which is in the archive.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::snapshot::{Directory, Snapshot};
use crate::{Args, describe_open_error, names, output};

pub struct Packed {
    members: Vec<Member>,
    snapshot: Snapshot,
}

struct Member {
    name: PathBuf,
    /// As the directory can be another one for each of them.
    path: PathBuf,
}

impl Packed {
    /// Before the first file is looked at. What changes from now on belongs to the next backup.
    pub fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            members: Vec::new(),
            snapshot: Snapshot {
                time: Some((now.as_secs() as i64, i64::from(now.subsec_nanos()))),
                directories: HashMap::new(),
            },
        }
    }

    pub fn set_directories(&mut self, directories: HashMap<(u64, u64), Directory>) {
        self.snapshot.directories = directories;
    }

    pub fn finish(self, args: &Args) {
        if let Some(path) = &args.listed_incremental
            && let Err(e) = self.snapshot.save(path)
        {
            output::report(&format!(
                "{path}: Cannot write: {}",
                describe_open_error(&e)
            ));
        }
        if args.remove_files {
            self.remove();
        }
    }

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

    fn remove(mut self) {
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
