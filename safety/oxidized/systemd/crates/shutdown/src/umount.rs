//! `src/shutdown/umount.c`

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::unistd::pipe2;

use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::config::path_is_os_mount;
use sd_basic::constants::DEFAULT_TIMEOUT_USEC;
use sd_basic::errno::errno_of;
use sd_basic::fs_util::{readlinkat_malloc, touch_file};
use sd_basic::fstab_util::fstab_test_yes_no_option;
use sd_basic::libmount_util::{MountFs, libmount_parse_mountinfo, libmount_parse_mountinfo_file};
use sd_basic::log::{LOG_ERR, LOG_INFO};
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_setup::{mount_point_ignore, mount_point_is_api};
use sd_basic::mount_util::mount_option_mangle;
use sd_basic::mountpoint_util::{
    fstype_is_api_vfs, fstype_is_network, fstype_is_ro, path_below_api_vfs,
};
use sd_basic::parse_util::parse_pid;
use sd_basic::path_util::{path_equal, path_extract_directory, path_startswith};
use sd_basic::pidref::{PidRef, pidref_is_set, pidref_kill, pidref_wait_for_terminate_full};
use sd_basic::process_util::{
    ForkFlags, ForkResult, pid_get_comm, pidref_safe_fork_full, read_errno, report_errno_and_exit,
};
use sd_basic::random_util::random_u64;
use sd_basic::stat_util::is_dir;
use sd_basic::time::USEC_INFINITY;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_info,
    log_warning, log_warning_errno,
};
use sd_shared::log_error_synthetic;

const MOUNTS_DIR: &str = "/run/shutdown/mounts";

#[derive(Debug)]
struct MountPoint {
    path: String,
    remount_options: Option<String>,
    remount_flags: MsFlags,
    try_remount_ro: bool,
    umount_lazily: bool,
    umount_move_if_busy: bool,
}

/// `mnt_fs_get_propagation()`
fn propagation(fs: &MountFs) -> MsFlags {
    let fields = &fs.optional_fields;
    if fields.is_empty() {
        return MsFlags::empty();
    }
    let mut flags = if fields.contains("shared:") {
        MsFlags::MS_SHARED
    } else {
        MsFlags::MS_PRIVATE
    };
    flags.set(MsFlags::MS_SLAVE, fields.contains("master:"));
    flags.set(MsFlags::MS_UNBINDABLE, fields.contains("unbindable"));
    flags
}

/// Whether nothing is mounted below. The root of the initrd may be its own parent.
fn is_leaf(table: &[MountFs], fs: &MountFs) -> bool {
    !table.iter().any(|c| c.parent == fs.id && c.id != fs.id)
}

/// The mounts we can do something about, the newest one first.
fn mount_points_list_get(f: Option<&File>) -> Result<Vec<MountPoint>> {
    let table = f
        .map_or_else(libmount_parse_mountinfo, libmount_parse_mountinfo_file)
        .map_err(|e| log_error_errno!(e, "Failed to parse /proc/self/mountinfo"))?;
    let in_container = detect_container().is_ok_and(|v| v != Virtualization::None);

    let mut list = Vec::new();
    for fs in &table {
        let path = &fs.target;

        // Duplicates are not a problem here, because the only options that should come up twice are
        // typically ro/rw, which are turned into MS_RDONLY or the inversion of it.
        let options = [fs.vfs_options.as_str(), fs.fs_options.as_str()]
            .into_iter()
            .filter(|o| !o.is_empty())
            .collect::<Vec<_>>()
            .join(",");

        // Ignore mount points we can't unmount because they are API or because we are keeping them
        // open (like /dev/console). Also, ignore all mounts below API file systems, since they are
        // likely virtual too, and hence not worth spending time on. Also, in unprivileged
        // containers we might lack the rights to unmount these things, hence don't bother.
        if mount_point_is_api(path) || mount_point_ignore(path) || path_below_api_vfs(path) {
            continue;
        }

        let is_network = fstype_is_network(&fs.fstype);
        let is_api_vfs = fstype_is_api_vfs(&fs.fstype);

        // If we are in a container, don't attempt to read-only mount anything as that brings no
        // real benefits, but might confuse the host, as we remount the superblock here, not the
        // bind mount.
        //
        // If the filesystem is a network fs, also skip the remount. It brings no value (we cannot
        // leave a "dirty fs") and could hang if the network is down. umount2() is more careful and
        // will not hang because of the network being down.
        let try_remount_ro = !in_container
            && !is_network
            && !is_api_vfs
            && !fstype_is_ro(&fs.fstype)
            && !fstab_test_yes_no_option(Some(&options), "ro", "rw");

        let mut remount_flags = MsFlags::empty();
        let mut remount_options = None;
        if try_remount_ro {
            // mount(2) states that mount flags and options need to be exactly the same as they were
            // when the filesystem was mounted, except for the desired changes. So we reconstruct
            // both here.
            match mount_option_mangle(Some(&options), propagation(fs)) {
                Ok((flags, rest)) => (remount_flags, remount_options) = (flags, rest),
                Err(e) => {
                    log_warning_errno!(e, "mount_option_mangle failed for {path}, ignoring");
                    continue;
                }
            }

            // MS_BIND is special. If it is provided it will only make the mount-point read-only. If
            // left out, the super block itself is remounted, which we want.
            remount_flags |= MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
            remount_flags -= MsFlags::MS_BIND;
        }

        list.push(MountPoint {
            path: path.clone(),
            remount_options,
            remount_flags,
            try_remount_ro,

            // Unmount sysfs/procfs/... lazily, since syncing doesn't matter there, and it's OK if
            // something keeps an fd open to it.
            umount_lazily: is_api_vfs,

            // If a mount point is not a leaf, moving it would invalidate our mount table. If a
            // mount point is on the network and the network is down, it can hang and block the
            // shutdown.
            umount_move_if_busy: is_leaf(&table, fs) && !is_network,
        });
    }

    list.reverse();
    Ok(list)
}

fn nonunmountable_path(path: &str) -> bool {
    path == "/"
        || path == "/usr"
        || path_is_os_mount(path)
        || path_startswith(path, "/run/initramfs").is_some()
}

/// Whether the process has a file open below the mount point.
fn has_open_files(pid: &str, mnt: &str) -> bool {
    let fdp = format!("{pid}/fd");
    let fd_dir = match File::open(format!("/proc/{fdp}")) {
        Ok(d) => d,
        Err(e) => {
            if errno_of(&e) != Errno::ENOENT {
                log_debug_errno!(errno_of(&e), "Failed to open /proc/{fdp}/, ignoring");
            }
            return false;
        }
    };
    let Ok(entries) = std::fs::read_dir(format!("/proc/{fdp}")) else {
        return false;
    };
    for entry in entries.map_while(std::io::Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        match readlinkat_malloc(fd_dir.as_fd(), &name) {
            Ok(open_file) if path_startswith(&open_file, mnt).is_some() => return true,
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to read link /proc/{fdp}/{name}, ignoring");
            }
        }
    }
    false
}

fn log_umount_blockers(mnt: &str) {
    let dir = match std::fs::read_dir("/proc") {
        Ok(dir) => dir,
        Err(e) => {
            log_warning_errno!(errno_of(&e), "Failed to open /proc/");
            return;
        }
    };

    let mut blockers = Vec::new();
    for entry in dir.map_while(std::io::Result::ok) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(pid) = parse_pid(&name) else {
            continue;
        };
        if !has_open_files(&name, mnt) {
            continue;
        }
        match pid_get_comm(pid) {
            Ok(comm) => blockers.push(format!("{comm}({name})")),
            Err(Errno::ESRCH) => {} // Process gone by now.
            Err(e) => {
                log_debug_errno!(e, "Failed to read process name of PID {pid}");
            }
        }
    }

    if !blockers.is_empty() {
        log_warning!("Unmounting '{mnt}' blocked by: {}", blockers.join(", "));
    }
}

/// Kills the process when dropped, but does not wait for it, since it may hang in the kernel.
struct KillNoWait(PidRef);

impl Drop for KillNoWait {
    fn drop(&mut self) {
        if pidref_is_set(&self.0) {
            let _ = pidref_kill(&self.0, libc::SIGKILL);
        }
    }
}

/// Does something to the mount point that may hang in a child process. If that takes too long, it
/// is assumed to have failed. `what` is the word for the messages.
fn call_with_timeout(
    name: &str,
    what: &str,
    m: &MountPoint,
    child: impl FnOnce() -> Result,
) -> Result {
    let (read_end, write_end): (OwnedFd, OwnedFd) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;

    let mut except_fds = [read_end.as_raw_fd(), write_end.as_raw_fd()];
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::LOG
        | ForkFlags::REOPEN_LOG;
    let mut pidref = match pidref_safe_fork_full(name, None, &mut except_fds, flags)? {
        ForkResult::Parent(pidref) => KillNoWait(pidref),
        ForkResult::Child(_) => {
            drop(read_end);
            report_errno_and_exit(write_end.as_fd(), child())
        }
    };
    drop(write_end);

    let pid = pidref.0.pid;
    let si = match pidref_wait_for_terminate_full(&pidref.0, DEFAULT_TIMEOUT_USEC) {
        Ok(si) => si,
        Err(Errno::ETIMEDOUT) => {
            return Err(log_error_synthetic!(
                Errno::ETIMEDOUT,
                "{what} '{}' timed out, issuing SIGKILL to PID {pid}.",
                m.path
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "{what} '{}' failed unexpectedly, couldn't wait for child process {pid}",
                m.path
            ));
        }
    };
    if si.code == libc::CLD_EXITED && si.status == 0 {
        return Ok(());
    }

    let e = match read_errno(read_end.as_fd()) {
        Err(e) if e != Errno::EIO => log_debug_errno!(
            e,
            "{what} '{}' failed abnormally, child process {pid} failed",
            m.path
        ),
        _ => {
            log_debug!(
                "{what} '{}' failed abnormally, child process {pid} aborted or exited non-zero.",
                m.path
            );
            Errno::EPROTO
        }
    };
    pidref.0 = PidRef::NULL; // It is gone, just not as we expected. No purpose in killing.
    Err(e)
}

fn level(last_try: bool) -> i32 {
    if last_try { LOG_ERR } else { LOG_INFO }
}

fn remount_with_timeout(m: &MountPoint, last_try: bool) -> Result {
    call_with_timeout("(sd-remount)", "Remounting", m, || {
        log_info!(
            "Remounting '{}' read-only with options '{}'.",
            m.path,
            m.remount_options.as_deref().unwrap_or_default()
        );

        mount(
            None::<&str>,
            m.path.as_str(),
            None::<&str>,
            m.remount_flags,
            m.remount_options.as_deref(),
        )
        .map_err(|e| {
            log_full_errno!(
                level(last_try),
                e,
                "Failed to remount '{}' read-only",
                m.path
            )
        })
    })
}

fn umount_with_timeout(m: &MountPoint, last_try: bool) -> Result {
    call_with_timeout("(sd-umount)", "Unmounting", m, || {
        log_info!("Unmounting '{}'.", m.path);

        // MNT_FORCE causes some filesystems (e.g. FUSE and NFS and other network filesystems) to
        // abort any pending requests and return EIO rather than blocking indefinitely. If the
        // filesystem is "busy", this may allow processes to die, thus making the filesystem less
        // busy so the unmount might succeed (rather than return EBUSY).
        let how = if m.umount_lazily {
            MntFlags::MNT_DETACH
        } else {
            MntFlags::MNT_FORCE
        };
        // There are no symlinks to follow unless our mount list was wrong.
        umount2(m.path.as_str(), MntFlags::UMOUNT_NOFOLLOW | how).inspect_err(|&e| {
            log_full_errno!(level(last_try), e, "Failed to unmount {}", m.path);
            if e == Errno::EBUSY && last_try {
                log_umount_blockers(&m.path);
            }
        })
    })
}

/// Moves a busy mount out of the way, so that it does not keep its parent busy. Returns whether
/// that is a failure to count.
fn move_mount(
    m: &MountPoint,
    resolved_mounts_path: &mut Option<String>,
    changed: &mut bool,
    last_try: bool,
) -> bool {
    let dirname = match path_extract_directory(&m.path) {
        Ok(d) => d,
        Err(e) => {
            log_full_errno!(level(last_try), e, "Cannot find directory for {}", m.path);
            return true;
        }
    };

    // We need to canonicalize /run/shutdown/mounts. We cannot compare inodes, since /run might be
    // bind mounted somewhere we want to unmount. And we need to move all mounts in
    // /run/shutdown/mounts from there.
    if resolved_mounts_path.is_none() {
        *resolved_mounts_path = chase(MOUNTS_DIR, None, ChaseFlags::empty())
            .ok()
            .map(|c| c.path);
    }
    if resolved_mounts_path
        .as_deref()
        .is_some_and(|p| path_equal(&dirname, p))
    {
        return false;
    }

    let newpath = format!("{MOUNTS_DIR}/{:016x}", random_u64());

    // If in doubt, assume a directory.
    let (kind, made) = if is_dir(&m.path, true) == Ok(false) {
        let r = touch_file(
            &newpath,
            true,
            USEC_INFINITY,
            libc::uid_t::MAX,
            libc::gid_t::MAX,
            0o700,
        );
        ("file", r)
    } else {
        ("directory", mkdir_p(&newpath, 0))
    };
    if let Err(e) = made {
        log_full_errno!(level(last_try), e, "Could not create {kind} {newpath}");
        return false;
    }

    log_info!("Moving mount {} to {newpath}.", m.path);

    if let Err(e) = mount(
        Some(m.path.as_str()),
        newpath.as_str(),
        None::<&str>,
        MsFlags::MS_MOVE,
        None::<&str>,
    ) {
        log_full_errno!(level(last_try), e, "Could not move {} to {newpath}", m.path);
        return true;
    }
    *changed = true;
    false
}

/// This includes remounting read-only, which changes the kernel mount options. Therefore the list
/// is not valid afterwards.
fn mount_points_list_umount(list: &[MountPoint], changed: &mut bool, last_try: bool) -> usize {
    let mut n_failed = 0;
    let mut resolved_mounts_path = None;

    for m in list {
        if m.try_remount_ro {
            // We always try to remount directories read-only first, before we go on and umount them.
            //
            // Mount points can be stacked. If a mount point is stacked below / or /usr, we cannot
            // umount or remount it directly, since there is no way to refer to the underlying
            // mount. There's nothing we can do about it for the general case, but we can do
            // something about it if it is aliased somewhere else via a bind mount. If we explicitly
            // remount the super block of that alias read-only we hence should be relatively safe
            // regarding keeping a dirty fs we cannot otherwise see.
            //
            // If it fails, try unmounting anyway, unless this is a mount point we want to skip.
            if remount_with_timeout(m, last_try).is_err() && nonunmountable_path(&m.path) {
                n_failed += 1;
                continue;
            }
        }

        // Skip / and /usr since we cannot unmount that anyway, since we are running from it. They
        // have already been remounted ro.
        if nonunmountable_path(&m.path) {
            continue;
        }

        let r = umount_with_timeout(m, last_try);
        match r {
            Ok(()) => *changed = true,
            Err(_) => n_failed += 1,
        }

        // More moving will occur in next iteration with a fresh mount table.
        if r == Err(Errno::EBUSY)
            && m.umount_move_if_busy
            && move_mount(m, &mut resolved_mounts_path, changed, last_try)
        {
            n_failed += 1;
        }
    }

    n_failed
}

/// Returns how many are left. Mounts are processed in order, newest first, until nothing can be
/// unmounted anymore. The retries are needed when an old mount has been moved, to a path inside a
/// newer mount.
pub fn umount_all(changed: &mut bool, last_try: bool) -> Result<usize> {
    loop {
        let mut umount_changed = false;
        let r = mount_points_list_get(None)
            .map(|list| mount_points_list_umount(&list, &mut umount_changed, last_try));
        if !umount_changed {
            return r;
        }
        *changed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn list(data: &str) -> Vec<MountPoint> {
        let mut f = tempfile();
        f.write_all(data.as_bytes()).unwrap();
        mount_points_list_get(Some(&f)).unwrap()
    }

    fn tempfile() -> File {
        sd_basic::memfd_util::memfd_new(Some("test-umount"))
            .unwrap()
            .into()
    }

    /// The files of upstream's test-umount.c, in test/test-umount.
    #[test]
    fn mount_points_list() {
        mount_points_list_get(None).unwrap();
        // empty.mountinfo
        assert!(list("").is_empty());

        let l = list(include_str!("testdata/garbled.mountinfo"));
        let [m] = &l[..] else {
            panic!("one good entry, not {l:?}");
        };
        assert_eq!(m.path, "/one-good-entry");
        assert!(m.umount_move_if_busy);
        assert!(!m.umount_lazily);
        if m.try_remount_ro {
            assert_eq!(m.remount_options.as_deref(), Some("data=ordered"));
            assert!(m.remount_flags.contains(
                MsFlags::MS_REMOUNT
                    | MsFlags::MS_RDONLY
                    | MsFlags::MS_RELATIME
                    | MsFlags::MS_SHARED
            ));
        }

        let l = list(include_str!("testdata/rhbug-1554943.mountinfo"));
        assert!(!l.is_empty());
        assert!(l.iter().all(|m| !mount_point_is_api(&m.path)));
    }

    #[test]
    fn newest_first_and_leaves() {
        let l = list(
            "20 20 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n\
             21 20 8:2 / /a rw - ext4 /dev/sda2 rw\n\
             22 21 0:50 / /a/b rw - nfs4 server:/x rw\n\
             23 21 8:3 / /a/c ro - ext4 /dev/sda3 ro\n",
        );
        let l: Vec<_> = l
            .iter()
            .map(|m| (m.path.as_str(), m.umount_move_if_busy))
            .collect();
        assert_eq!(
            l,
            [("/a/c", true), ("/a/b", false), ("/a", false), ("/", false)]
        );
    }

    #[test]
    fn nonunmountable() {
        assert!(nonunmountable_path("/"));
        assert!(nonunmountable_path("/usr"));
        assert!(nonunmountable_path("/run/initramfs"));
        assert!(nonunmountable_path("/run/initramfs/x"));
        assert!(!nonunmountable_path("/usr/local"));
        assert!(!nonunmountable_path("/run/initramfsx"));
    }
}
