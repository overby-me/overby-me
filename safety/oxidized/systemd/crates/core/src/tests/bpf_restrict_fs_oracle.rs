//! Upstream's program and ours, both in the kernel at the same time, and each has the list of one cgroup. The process
//! opens the same files in both. Upstream's `bpf_restrict_fs_update()` fills the map for its program.

use bpf_oracle::{Loaded, Object, Random, rounds};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::filesystems::{FilesystemGroup, filesystem_set, fs_type_to_string};
use sd_basic::log::{LOG_CRIT, LOG_EMERG, log_set_max_level};
use std::collections::BTreeMap;
use std::ffi::{CString, c_char, c_int, c_void};
use std::fmt::Write as _;
use std::ptr::{null, null_mut};

use super::*;
use crate::bpf_test_util::TestCgroup;

fn library(name: &str) -> &'static str {
    let pristine = std::env::var("PRISTINE").expect("$PRISTINE is not set");
    format!("{pristine}/usr/lib/systemd/libsystemd-{name}-262.so").leak()
}

sd_basic::dlsym_table! {
    struct Core({library("core")}, without note) {
        bpf_restrict_fs_update: fn(*mut c_void, u64, c_int, bool) -> c_int,
    }
}

sd_basic::dlsym_table! {
    struct Shared({library("shared")}, without note) {
        dlopen_bpf: fn(c_int) -> c_int,
        log_set_max_level: fn(c_int) -> c_int,
        set_put_strdupv_full: fn(*mut *mut c_void, *const c_void, *const *const c_char) -> c_int,
        string_hash_ops_free: fn() -> (),
        _hashmap_free: fn(*mut c_void) -> *mut c_void,
    }
}

/// What the manager does with upstream's program
fn upstream() -> (Loaded, OwnedFd) {
    let object = Object::open(
        "libsystemd-core-262.so",
        &["restrict_filesystems", "cgroup_hash"],
    );
    object.set_max_entries("cgroup_hash", CGROUP_HASH_SIZE_MAX);
    let inner = new_inner_map().unwrap();
    object.set_inner_map("cgroup_hash", inner.as_fd());
    let object = object.load();
    let link = object.attach("restrict_filesystems");
    (object, link)
}

fn update_upstream(
    names: &IndexSet<String>,
    cgroup_id: u64,
    map: BorrowedFd<'_>,
    allow_list: bool,
) -> Result {
    let shared = Shared::get(LOG_CRIT).unwrap();
    let names: Vec<_> = names
        .iter()
        .map(|n| CString::new(n.as_str()).unwrap())
        .collect();
    let names: Vec<_> = names.iter().map(|n| n.as_ptr()).chain([null()]).collect();
    // It leaves the descriptor of the inner map open, which is the lowest one that is free now.
    let inner = std::fs::File::open("/dev/null").unwrap().as_raw_fd();
    // SAFETY: as upstream does it. The set gets copies, and is freed with them.
    let r = unsafe {
        (shared.log_set_max_level)(LOG_EMERG);
        assert!(
            (shared.dlopen_bpf)(LOG_CRIT) >= 0,
            "upstream does not find libbpf"
        );
        let mut set = null_mut();
        let r = (shared.set_put_strdupv_full)(
            &raw mut set,
            shared.string_hash_ops_free as *const c_void,
            names.as_ptr(),
        );
        assert!(r >= 0);
        let r = (Core::get(LOG_CRIT).unwrap().bpf_restrict_fs_update)(
            set,
            cgroup_id,
            map.as_raw_fd(),
            allow_list,
        );
        (shared._hashmap_free)(set);
        r
    };
    // SAFETY: as said above, and nobody else knows it.
    assert_eq!(unsafe { libc::close(inner) }, 0);
    if r < 0 {
        Err(Errno::from_raw(-r))
    } else {
        Ok(())
    }
}

/// A file on every file system there is, and descriptors that open what has no path. By the magic number.
fn files() -> BTreeMap<u32, Vec<String>> {
    let mut files: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    let mut paths: Vec<_> = mounts
        .lines()
        .map(|l| l.split(' ').nth(4).unwrap().to_owned())
        .collect();
    for directory in &paths.clone() {
        // Something in there as well
        let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
        let regular = entries.filter(|e| e.file_type().is_ok_and(|t| t.is_file()));
        paths.extend(
            regular
                .take(2)
                .map(|e| e.path().to_str().unwrap().to_owned()),
        );
    }
    paths.extend(["user", "net", "mnt", "pid", "uts"].map(|n| format!("/proc/self/ns/{n}")));
    let (r, w) = nix::unistd::pipe().unwrap();
    let memfd = nix::sys::memfd::memfd_create(c"test", nix::sys::memfd::MFdFlags::empty()).unwrap();
    let huge =
        nix::sys::memfd::memfd_create(c"test", nix::sys::memfd::MFdFlags::MFD_HUGETLB).unwrap();
    let fds = [&r, &w, &memfd, &huge].map(|fd| format!("/proc/self/fd/{}", fd.as_raw_fd()));
    // They stay open.
    let _ = [r, w, memfd, huge].map(std::mem::forget);
    paths.extend(fds);
    for p in paths {
        if let Ok(s) = nix::sys::statfs::statfs(p.as_str())
            && open_file(&p).is_ok()
        {
            files
                .entry(s.filesystem_type().0 as u32)
                .or_default()
                .push(p);
        }
    }
    files
}

fn open_file(path: &str) -> Result {
    open(
        path,
        OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(drop)
}

#[test]
#[ignore = "needs root, a kernel of its own, $PRISTINE and $LIBBPF"]
fn decides_as_upstream() {
    log_set_max_level(LOG_EMERG);
    let files = files();
    let of_files: Vec<String> = files
        .keys()
        .filter_map(|m| fs_type_to_string((*m).into()))
        .map(str::to_owned)
        .collect();
    println!("restrict-fs: {files:?}, known: {of_files:?}");
    assert!(of_files.len() >= 15);
    // All of them
    let known = filesystem_set(FilesystemGroup::Known).value;

    let (their_map, _their_link) = upstream();
    let (our_map, _our_link) = load_and_attach().unwrap();
    let cgroups = TestCgroup::pair("restrict-fs");
    let ids = cgroups.each_ref().map(TestCgroup::id);

    let mut r = Random::default();
    let (mut n, mut denied) = (0, 0);
    let mut differences = String::new();
    for round in 0..rounds(2000) {
        let mut names: IndexSet<String> = IndexSet::new();
        match r.below(20) {
            0 => {}
            1 => names.extend(known.iter().map(|n| (*n).to_owned())),
            k => {
                for _ in 0..1 + r.below(k) {
                    names.insert(if r.below(3) == 0 {
                        r.one_of(known).to_owned()
                    } else {
                        of_files[r.below(of_files.len())].clone()
                    });
                }
            }
        }
        // Upstream's wants to have something in there.
        if names.is_empty() || r.below(4) == 0 {
            names.insert("not-a-file-system".to_owned());
        }
        let allow_list = r.below(2) == 0;
        // Some have no list, as units that are gone.
        let removed = r.below(10) == 0;
        let updated = if removed {
            [
                (our_map.as_fd(), ids[0]),
                (their_map.map_fd("cgroup_hash"), ids[1]),
            ]
            .map(|(map, id)| bpf_map_delete_element(map, &id).map_or(Err(Errno::ENOENT), Ok))
        } else {
            [
                bpf_restrict_fs_update(&names, ids[0], our_map.as_fd(), allow_list),
                update_upstream(&names, ids[1], their_map.map_fd("cgroup_hash"), allow_list),
            ]
        };
        let decisions = cgroups.each_ref().map(|c| {
            c.join();
            let d: Vec<_> = files.values().flatten().map(|f| open_file(f)).collect();
            c.leave();
            d
        });
        if updated[0] != updated[1] {
            writeln!(
                differences,
                "round {round}: ours {:?}, upstream {:?}, {names:?}",
                updated[0], updated[1]
            )
            .unwrap();
        }
        let [ours, theirs] = decisions;
        for ((f, ours), theirs) in files.values().flatten().zip(ours).zip(theirs) {
            n += 1;
            denied += usize::from(theirs == Err(Errno::EPERM));
            if ours != theirs {
                writeln!(differences, "round {round}: {f}: upstream {theirs:?}, ours {ours:?}, allow {allow_list}, {names:?}").unwrap();
            }
        }
    }
    println!(
        "restrict-fs: {n} files opened, {denied} denied, {} differ",
        differences.lines().count()
    );
    assert_eq!(differences, "");
    assert!(denied > n / 10 && denied < n * 9 / 10);
}
