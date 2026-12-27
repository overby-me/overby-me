//! The part of `src/dissect/dissect.c` that attaches and mounts images and takes them away again.

use std::io::IsTerminal;
use std::os::fd::AsFd;
use std::rc::Rc;

use indexmap::IndexMap;
use nix::fcntl::{OFlag, open, openat};
use nix::mount::MntFlags;
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ansi_highlight_green, ansi_normal};
use sd_basic::chase::{ChaseFlags, chase_and_open_full};
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_privilege;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::log::{LOG_DEBUG, program_name};
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_util::umount_recursive;
use sd_basic::mountpoint_util::is_mount_point_at;
use sd_basic::os_util::ImageClass;
use sd_basic::process_util::{ForkFlags, ForkResult, exec_path, execvp_safe, pidref_safe_fork};
use sd_basic::tmpfile_util::tempfn_random_child;
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result, log_error_errno, log_info, log_warning_errno};
use sd_device::{
    DeviceEnumerator, log_device_error_errno, log_device_full_errno_field, log_device_warning_errno,
};
use sd_dissect::blockdev_util::{BlockDeviceLookupFlags, block_device_new_from_fd};
use sd_dissect::dissect_image::{
    dissect_image_file_and_warn, dissected_image_mount_and_warn, dissected_image_relinquish,
};
use sd_dissect::loop_util::{
    LoopDevice, loop_device_flock, loop_device_open, loop_device_open_from_fd,
    loop_device_set_autoclear, loop_device_unrelinquish,
};
use sd_machine_shared::discover_image::{
    Image, image_discover, image_is_hidden, image_is_read_only,
};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;

use crate::{Args, Opened};

const ANSI_GREY: &str = "\x1b[0;38:5:245m";
const ANSI_HIGHLIGHT_GREEN: &str = "\x1b[0;1;32m";

fn rmdir(path: &str) -> Result {
    unlinkat(AT_FDCWD, path, UnlinkatFlags::RemoveDir)
}

fn unlock(d: &LoopDevice) -> Result {
    loop_device_flock(d, libc::LOCK_UN)
        .map_err(|e| log_error_errno!(e, "Failed to unlock loopback block device"))
}

fn relinquish_error(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to relinquish DM and loopback block devices")
}

pub fn mount(args: &Args, mut o: Opened) -> Result<i32> {
    dissected_image_mount_and_warn(
        &mut o.m,
        args.path.as_deref(),
        UID_INVALID,
        UID_INVALID,
        None,
        args.flags,
    )?;
    if let Some(d) = &o.d {
        unlock(d)?;
    }
    dissected_image_relinquish(&mut o.m).map_err(relinquish_error)?;
    Ok(0)
}

pub fn umount(args: &Args) -> Result<i32> {
    let path = args.path.as_deref().unwrap_or_default();
    let (canonical, fd) = chase_and_open_full(path, None, ChaseFlags::empty(), OFlag::O_DIRECTORY)
        .map_err(|e| {
            if e == Errno::ENOTDIR {
                log_error_synthetic!(e, "'{path}' is not a directory")
            } else {
                log_error_errno!(e, "Failed to resolve path '{path}'")
            }
        })?;
    if !is_mount_point_at(fd.as_fd(), "", 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether '{canonical}' is a mount point"
        )
    })? {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "'{canonical}' is not a mount point"
        ));
    }

    let flags = BlockDeviceLookupFlags::WHOLE_DISK | BlockDeviceLookupFlags::BACKING;
    let dev = match block_device_new_from_fd(fd.as_fd(), flags) {
        Ok(dev) => dev,
        Err(_) => {
            // An image without a root partition is mounted on a tmpfs, but /usr is from the image.
            let usr_flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
            let usr_fd = openat(&fd, "usr", usr_flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open '{canonical}/usr'"))?;
            block_device_new_from_fd(usr_fd.as_fd(), flags).map_err(|e| {
                log_error_errno!(e, "Failed to find backing block device for '{canonical}'")
            })?
        }
    };
    let d = match loop_device_open(&dev, OFlag::O_RDONLY, libc::LOCK_EX) {
        Ok(d) => Some(d),
        Err(e) if errno_is_privilege(e) => {
            log_device_full_errno_field!(
                &dev,
                LOG_DEBUG,
                e,
                "Lacking privileges to open loopback block device, ignoring."
            );
            None
        }
        Err(e) => {
            return Err(log_device_error_errno!(
                &dev,
                e,
                "Failed to open loopback block device"
            ));
        }
    };

    // As long as it is open the file system is in use.
    drop(fd);
    umount_recursive(&canonical, MntFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to unmount '{canonical}'"))?;

    // Nobody else has it, so the device can go as well.
    if let Some(d) = &d {
        loop_device_unrelinquish(d);
    }
    if args.rmdir {
        rmdir(&canonical)
            .map_err(|e| log_error_errno!(e, "Failed to remove mount directory '{canonical}'"))?;
    }
    Ok(0)
}

/// `umount_and_rmdir_and_free()`
struct MountDirectory {
    path: String,
    mounted: bool,
    /// It was taken down already, by somebody who wants to know whether that worked.
    done: bool,
}

impl Drop for MountDirectory {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if self.mounted {
            let _ = umount_recursive(&self.path, MntFlags::empty());
        }
        let _ = rmdir(&self.path);
    }
}

/// In the child
fn exec_command(args: &Args, directory: &str, d: Option<&LoopDevice>) {
    if let Err(e) = nix::unistd::chdir(directory) {
        log_error_errno!(e, "Failed to change to '{directory}' directory");
        return;
    }
    // SAFETY: after the fork there is only this thread.
    unsafe { std::env::set_var("SYSTEMD_DISSECT_ROOT", directory) };
    if let Some(d) = d {
        // SAFETY: as above, nobody else can look at the environment.
        unsafe { std::env::set_var("SYSTEMD_DISSECT_DEVICE", &d.node) };
    }
    if let Some(command) = args.argv.first() {
        let e = execvp_safe(command, &args.argv);
        log_error_errno!(e, "Failed to execute '{command}'");
        return;
    }
    if let Some(sh) = secure_getenv("SHELL") {
        let e = execvp_safe(&sh, std::slice::from_ref(&sh));
        log_warning_errno!(e, "Failed to execute $SHELL, falling back to /bin/sh");
    }
    let env: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    let e = exec_path("/bin/sh", &["sh".to_owned()], &env);
    log_error_errno!(e, "Failed to invoke /bin/sh");
}

pub fn with(args: &Args, mut o: Opened) -> Result<i32> {
    let temp = tempfn_random_child(None, Some(&program_name()))
        .map_err(|e| log_error_errno!(e, "Failed to generate temporary mount directory"))?;
    mkdir_p(&temp, 0o700).map_err(|e| log_error_errno!(e, "Failed to create mount point"))?;
    let mut dir = MountDirectory {
        path: temp,
        mounted: false,
        done: false,
    };
    dissected_image_mount_and_warn(
        &mut o.m,
        Some(&dir.path),
        UID_INVALID,
        UID_INVALID,
        None,
        args.flags,
    )?;
    dir.mounted = true;
    dissected_image_relinquish(&mut o.m).map_err(relinquish_error)?;
    let d = o.d.as_deref();
    if let Some(d) = d {
        unlock(d)?;
    }

    let flags = ForkFlags::CLOSE_ALL_FDS | ForkFlags::LOG | ForkFlags::REOPEN_LOG | ForkFlags::WAIT;
    let r = pidref_safe_fork("(with)", flags);
    if let Ok(ForkResult::Child(_)) = r {
        exec_command(args, &dir.path, d);
        // SAFETY: always sound. The descriptors we still have objects for are closed already.
        unsafe { libc::_exit(libc::EXIT_FAILURE) }
    }

    // By hand, so that everything is gone once we return.
    if let Some(d) = d
        && let Err(e) = loop_device_flock(d, libc::LOCK_SH)
    {
        log_warning_errno!(e, "Failed to lock loopback block device, ignoring");
    }
    match umount_recursive(&dir.path, MntFlags::empty()) {
        Ok(_) => {
            if let Some(d) = d {
                loop_device_unrelinquish(d);
            }
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to unmount '{}', ignoring", dir.path);
        }
    }
    if let Err(e) = rmdir(&dir.path) {
        log_warning_errno!(e, "Failed to remove directory '{}', ignoring", dir.path);
    }
    dir.done = true;
    r.map(|_| 0)
}

pub fn discover(args: &Args) -> Result<i32> {
    // An image hides one of the same name in a class that comes later.
    let mut images: IndexMap<String, Image> = IndexMap::new();
    for class in ImageClass::ALL.iter().copied() {
        for (name, img) in image_discover(args.runtime_scope, class, None)
            .map_err(|e| log_error_errno!(e, "Failed to discover images"))?
        {
            images.entry(name).or_insert(img);
        }
    }
    if images.is_empty() && !args.json_format_flags.enabled() {
        log_info!("No images found.");
        return Ok(0);
    }

    let mut t = Table::new(&["name", "type", "class", "ro", "path", "time", "usage"]);
    t.set_align_percent(6, 100);
    t.set_ersatz_string(TableErsatz::Dash);
    for img in images.values() {
        let hidden = image_is_hidden(img);
        if hidden && !args.all {
            continue;
        }
        let read_only = image_is_read_only(img);
        let time = if img.mtime != 0 {
            img.mtime
        } else {
            img.crtime
        };
        t.add_many([
            Cell::string(img.name.as_str()).color(if hidden { ANSI_GREY } else { "" }),
            Cell::string(img.image_type.as_str()),
            Cell::opt_string(img.class.map(|c| c.as_str())),
            Cell::boolean(read_only).color(if read_only {
                ANSI_HIGHLIGHT_RED
            } else {
                ANSI_HIGHLIGHT_GREEN
            }),
            Cell::path(img.path.as_str()),
            Cell::new(CellData::Timestamp(time)),
            Cell::new(CellData::Size(img.usage)).color(if img.usage == 0 {
                ANSI_HIGHLIGHT_RED
            } else {
                ""
            }),
        ]);
    }
    t.set_sort(&[0]);
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}

pub fn attach(args: &Args, mut o: Opened) -> Result<i32> {
    let Some(d) = &o.d else {
        return Err(Errno::ENODEV);
    };
    loop_device_set_autoclear(d, false).map_err(|e| {
        log_error_errno!(e, "Failed to disable auto-clear logic on loopback device")
    })?;
    dissected_image_relinquish(&mut o.m).map_err(relinquish_error)?;
    if !args.quiet {
        println!("{}", d.node);
    }
    Ok(0)
}

/// The last one of the loop devices for this file, so that several are detached in the reverse order.
fn find_loop_device(path: &str, st: &nix::sys::stat::FileStat) -> Result<Rc<LoopDevice>> {
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("block", true);
    e.add_match_sysname("loop*");
    e.allow_uninitialized();
    let mut found = None;
    for dev in e.devices() {
        match dev.is_devtype(Some("disk")) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                log_device_warning_errno!(
                    &dev,
                    e,
                    "Failed to check if device is a whole disk, skipping"
                );
                continue;
            }
        }
        match loop_device_open(&dev, OFlag::O_RDONLY, libc::LOCK_SH) {
            Ok(l) if l.backing_devno == st.st_dev && l.backing_inode == st.st_ino => {
                found = Some(l);
            }
            Ok(_) => {}
            Err(e) => {
                log_device_warning_errno!(
                    &dev,
                    e,
                    "Failed to open loopback block device, skipping"
                );
            }
        }
    }
    let found = found.ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENXIO,
            "No loopback block device backed by '{path}' found."
        )
    })?;
    loop_device_flock(&found, libc::LOCK_EX)
        .map_err(|e| log_error_errno!(e, "Failed to upgrade device lock"))?;
    Ok(found)
}

pub fn detach(path: &str) -> Result<i32> {
    let fd = open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{path}'"))?;
    let d = if st.st_mode & libc::S_IFMT == libc::S_IFBLK {
        loop_device_open_from_fd(fd.as_fd(), OFlag::O_RDONLY, libc::LOCK_EX)
            .map_err(|e| log_error_errno!(e, "Failed to open '{path}' as loopback block device"))?
    } else {
        find_loop_device(path, &st)?
    };
    if let Err(e) = loop_device_set_autoclear(&d, true) {
        log_warning_errno!(
            e,
            "Failed to enable autoclear logic on '{}', ignoring",
            d.node
        );
    }
    loop_device_unrelinquish(&d);
    Ok(0)
}

pub fn validate(args: &Args) -> Result<i32> {
    dissect_image_file_and_warn(
        args.image.as_deref().unwrap_or_default(),
        Some(&args.verity_settings),
        None,
        args.image_policy.as_ref(),
        args.image_filter.as_ref(),
        args.flags,
    )?;
    let sparkles = std::io::stdout().is_terminal() && emoji_enabled();
    if sparkles {
        print!("{} ", glyph(Glyph::Sparkles));
    }
    print!("{}OK{}", ansi_highlight_green(), ansi_normal());
    if sparkles {
        print!(" {}", glyph(Glyph::Sparkles));
    }
    println!();
    Ok(0)
}
