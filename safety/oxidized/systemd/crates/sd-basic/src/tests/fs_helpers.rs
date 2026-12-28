//! A directory to play in, and a mount namespace for tests that mount something.
#![allow(dead_code)]

use crate::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::tmpfile_util::mkdtemp_open;
use nix::fcntl::OFlag;
use nix::mount::{MsFlags, mount};
use nix::sched::{CloneFlags, unshare};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;

/// Removed with everything in it when dropped.
pub struct TempDir {
    fd: OwnedFd,
    pub path: String,
}

impl TempDir {
    pub fn new() -> Self {
        Self::at(None)
    }

    pub fn at(template: Option<&str>) -> Self {
        // Some functions set the umask, which must not affect other tests.
        unshare(CloneFlags::CLONE_FS).unwrap();
        let (fd, path) = mkdtemp_open(template, OFlag::empty()).unwrap();
        Self { fd, path }
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// The path of something in the directory, with a leading slash.
    pub fn p(&self, rest: &str) -> String {
        format!("{}{rest}", self.path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rm_rf(&self.path, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}

/// Runs the test that contains the closure again, in a process with a mount namespace of its own,
/// and there the closure. Whoever is not root becomes that of a user namespace. Where neither is
/// possible the test is skipped, like upstream's are for everybody but root.
pub fn in_mount_namespace<F: FnOnce()>(f: F) {
    in_namespaces(CloneFlags::CLONE_NEWNS, f);
}

/// The same with more namespaces than that. A test cannot unshare them itself: it is a thread, which gets no user namespace.
pub fn in_namespaces<F: FnOnce()>(namespaces: CloneFlags, f: F) {
    const MARKER: &str = "SD_BASIC_TEST_NAMESPACE";
    if std::env::var_os(MARKER).is_some() {
        return f();
    }
    let (path, _) = std::any::type_name::<F>()
        .split_once("::{{closure}}")
        .unwrap();
    let (_, test) = path.split_once("::").unwrap();

    let root = nix::unistd::geteuid().is_root();
    // The child must not allocate, so these are made here.
    let uid_map = format!("0 {} 1", nix::unistd::geteuid());
    let gid_map = format!("0 {} 1", nix::unistd::getegid());
    let enter = move || {
        unshare(
            namespaces
                | CloneFlags::CLONE_NEWNS
                | if root {
                    CloneFlags::empty()
                } else {
                    CloneFlags::CLONE_NEWUSER
                },
        )?;
        if !root {
            std::fs::write("/proc/self/setgroups", "deny")?;
            std::fs::write("/proc/self/uid_map", &uid_map)?;
            std::fs::write("/proc/self/gid_map", &gid_map)?;
        }
        mount(
            None::<&str>,
            "/",
            None::<&str>,
            MsFlags::MS_SLAVE | MsFlags::MS_REC,
            None::<&str>,
        )?;
        Ok(())
    };
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(MARKER, "1");
    // SAFETY: the closure makes system calls and nothing else.
    unsafe { command.pre_exec(enter) };
    let output = match command.output() {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EPERM | libc::EACCES | libc::ENOSPC | libc::ENOSYS)
            ) =>
        {
            eprintln!("{test} skipped, no mount namespace to be had: {e}");
            return;
        }
        r => r.unwrap(),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    // Also when it succeeds, so that nothing is skipped unnoticed.
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "{text}");
    assert!(text.contains("1 passed"), "there is no test {test}");
}

/// Runs the closure in a child with yet another mount namespace, and checks that it succeeds. Only
/// within [`in_mount_namespace`], where no other thread can hold a lock while forking.
pub fn forked(f: impl FnOnce()) {
    let flags = ForkFlags::DEATHSIG_SIGKILL
        | ForkFlags::WAIT
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    if let ForkResult::Child(_) = pidref_safe_fork("(test)", flags).unwrap() {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe { libc::_exit(r.is_err().into()) }
    }
}
