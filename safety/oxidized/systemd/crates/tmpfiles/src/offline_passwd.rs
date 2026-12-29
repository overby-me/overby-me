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

/// `src/tmpfiles/test-offline-passwd.c`, which prints what is there, with files of our own
#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::tmpfile_util::mkdtemp_malloc;

    #[test]
    fn names_in_a_directory() {
        let root = mkdtemp_malloc(None).unwrap();
        std::fs::create_dir_all(format!("{root}/etc")).unwrap();
        std::fs::create_dir_all(format!("{root}/usr/lib")).unwrap();
        let write = |name: &str, text| std::fs::write(format!("{root}/{name}"), text).unwrap();
        write(
            "etc/passwd",
            "root:x:0:0::/root:/bin/sh\nfoo:x:7:8::/:/bin/sh\nfoo:x:9:8::/:/bin/sh\n",
        );
        write(
            "usr/lib/passwd",
            "bar:x:11:12::/:/bin/sh\nfoo:x:13:8::/:/bin/sh\nbroken\nbaz:x:1:1::/:\n",
        );
        write("etc/group", "root:x:0:\nfoo:x:8:\n");

        let (uids, gids) = (Cache::new(), Cache::new());
        // The second time from the cache
        for _ in 0..2 {
            let uid = |name| name_to_uid_offline(Some(&root), name, &uids);
            let gid = |name| name_to_gid_offline(Some(&root), name, &gids);
            assert_eq!((uid("root"), gid("root")), (Ok(0), Ok(0)));
            assert_eq!((uid("foo"), gid("foo")), (Ok(7), Ok(8)));
            assert_eq!((uid("bar"), gid("bar")), (Ok(11), Err(Errno::ESRCH)));
            // The line before it is not valid, and skipped.
            assert_eq!((uid("baz"), uid("broken")), (Ok(1), Err(Errno::ESRCH)));
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
