//! `src/tmpfiles/offline-passwd.c`: users and groups of another root directory, without NSS.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};

use nix::fcntl::OFlag;
use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::user_util::{GROUP_FILES, PASSWD_FILES, fgetgrent_sane, fgetpwent_sane};
use sd_basic::{Errno, Result, log_debug};

pub type Cache = OnceCell<HashMap<String, u32>>;

/// Reads the next entry: its name and ID.
type NextEntry = fn(&mut dyn BufRead) -> Result<Option<(String, u32)>>;

/// The first entry for a name counts.
fn populate(root: Option<&str>, files: &[&str], next: NextEntry) -> Result<HashMap<String, u32>> {
    let mut cache = HashMap::new();
    for fname in files {
        let fd = match chase_and_open(
            fname,
            root,
            ChaseFlags::PREFIX_ROOT,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => continue,
            Err(e) => return Err(e),
        };
        log_debug!("Reading entries from {}{fname}...", root.unwrap_or(""));
        let mut f = BufReader::new(File::from(fd));
        // A line that is not valid ends the file.
        while let Ok(Some((name, id))) = next(&mut f) {
            cache.entry(name).or_insert(id);
        }
    }
    Ok(cache)
}

fn lookup(
    cache: &Cache,
    name: &str,
    fill: impl FnOnce() -> Result<HashMap<String, u32>>,
) -> Result<u32> {
    let cache = match cache.get() {
        Some(cache) => cache,
        None => {
            let filled = fill()?;
            cache.get_or_init(|| filled)
        }
    };
    cache.get(name).copied().ok_or(Errno::ESRCH)
}

pub fn name_to_uid_offline(root: Option<&str>, user: &str, cache: &Cache) -> Result<libc::uid_t> {
    lookup(cache, user, || {
        populate(root, &PASSWD_FILES, |f| {
            Ok(fgetpwent_sane(f)?.map(|p| (p.name, p.uid)))
        })
    })
}

pub fn name_to_gid_offline(root: Option<&str>, group: &str, cache: &Cache) -> Result<libc::gid_t> {
    lookup(cache, group, || {
        populate(root, &GROUP_FILES, |f| {
            Ok(fgetgrent_sane(f)?.map(|g| (g.name, g.gid)))
        })
    })
}
