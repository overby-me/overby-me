//! utab only. What the kernel reports is tested in `mount.rs`, in a namespace.

use std::ffi::{CString, c_char, c_int, c_void};
use std::ptr::null_mut;

use sd_basic::dlfcn_util::Library;
use sd_basic::dlsym_table;
use sd_basic::log::LOG_ERR;

use super::*;

dlsym_table! {
    struct LibMount("libmount.so.1", without note) {
        mnt_monitor_enable_userspace: fn(*mut c_void, c_int, *const c_char) -> c_int,
        mnt_monitor_get_fd: fn(*mut c_void) -> c_int,
        mnt_monitor_next_change: fn(*mut c_void, *mut *const c_char, *mut c_int) -> c_int,
        mnt_new_monitor: fn() -> *mut c_void,
        mnt_unref_monitor: fn(*mut c_void),
    }
}

struct Directory(std::path::PathBuf);

impl Directory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{name}.{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().into()
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn changed(monitor: &mut MountMonitor) -> bool {
    let mut is_changed = false;
    while monitor.next_change().unwrap() {
        is_changed = true;
    }
    is_changed
}

#[test]
fn utab_is_found_wherever_it_appears() {
    let dir = Directory::new("mount-monitor");
    let event = dir.path("run/mount/utab.event");
    let mut monitor = MountMonitor::open(&dir.path("run/mount/utab")).unwrap();
    let mut write = || std::fs::write(&event, "").unwrap();
    assert!(!changed(&mut monitor));

    std::fs::create_dir(dir.path("run")).unwrap();
    assert!(!changed(&mut monitor));
    // Two steps at once, of which only the first one is watched.
    std::fs::create_dir(dir.path("run/mount")).unwrap();
    write();
    assert!(changed(&mut monitor));
    assert!(!changed(&mut monitor));
    for _ in 0..3 {
        write();
        assert!(changed(&mut monitor));
    }
    // Others in the same directory do not matter.
    std::fs::write(dir.path("run/mount/utab"), "").unwrap();
    assert!(!changed(&mut monitor));

    std::fs::remove_dir_all(dir.path("run")).unwrap();
    assert!(!changed(&mut monitor));
    std::fs::create_dir_all(dir.path("run/mount")).unwrap();
    assert!(!changed(&mut monitor));
    write();
    assert!(changed(&mut monitor));
}

/// `$LIBMOUNT` is the path of libmount.so.1.
#[test]
#[ignore = "needs $LIBMOUNT"]
fn same_changes_as_libmount() {
    const N: usize = 100_000;
    let library = std::env::var("LIBMOUNT").expect("LIBMOUNT is not set");
    // The table finds what is loaded already by its soname.
    Library::open(&library).unwrap();
    let lib = LibMount::get(LOG_ERR).unwrap();

    let dir = Directory::new("mount-monitor-oracle");
    let utab = dir.path("a/b/utab");
    let utab_c = CString::new(utab.as_str()).unwrap();
    // SAFETY: it takes nothing.
    let theirs = unsafe { (lib.mnt_new_monitor)() };
    // SAFETY: a new monitor and a string.
    let r = unsafe { (lib.mnt_monitor_enable_userspace)(theirs, 1, utab_c.as_ptr()) };
    assert_eq!(r, 0);
    // SAFETY: the monitor is valid.
    assert!(unsafe { (lib.mnt_monitor_get_fd)(theirs) } >= 0);
    let mut ours = MountMonitor::open(&utab).unwrap();

    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % n
    };
    let mut n_changes = 0;
    let mut history = Vec::new();
    for i in 0..N {
        // They may also fail, for example because there is nothing to remove.
        let action = random(16);
        history.push(action);
        let _ = match action {
            0 => std::fs::remove_dir_all(dir.path("a")),
            1 => std::fs::remove_dir_all(dir.path("a/b")),
            2 | 3 => std::fs::create_dir(dir.path("a")),
            4 | 5 => std::fs::create_dir(dir.path("a/b")),
            6 => std::fs::remove_file(dir.path("a/b/utab.event")),
            7 => std::fs::write(&utab, ""),
            8 => std::fs::write(dir.path("a/other"), ""),
            9 => std::fs::create_dir(dir.path("other")),
            10 => std::fs::remove_dir(dir.path("other")),
            _ => std::fs::write(dir.path("a/b/utab.event"), ""),
        };
        if random(3) == 0 {
            continue;
        }
        let mut is_changed = false;
        // SAFETY: the monitor is valid, and NULL is allowed where we do not want to know.
        while unsafe { (lib.mnt_monitor_next_change)(theirs, null_mut(), null_mut()) } == 0 {
            is_changed = true;
        }
        n_changes += usize::from(is_changed);
        assert_eq!(changed(&mut ours), is_changed, "step {i}: {history:?}");
        history.clear();
    }
    // SAFETY: nobody uses it after this.
    unsafe { (lib.mnt_unref_monitor)(theirs) };
    println!("{N} steps, {n_changes} changes");
}
