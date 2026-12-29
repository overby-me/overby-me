//! The part of `src/dissect/dissect.c` that works on the files in an image, or in a directory.

use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::mount::MntFlags;
use nix::sys::stat::Mode;
use nix::unistd::{getgid, getuid};
use sd_basic::ansi_color::*;
use sd_basic::chase::{ChaseFlags, chase, chase_and_open};
use sd_basic::copy::{
    COPY_ALL, CopyFlags, copy_access, copy_bytes, copy_directory_at, copy_owner, copy_times,
    copy_tree_at, copy_xattr,
};
use sd_basic::escape::xescape;
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fs_util::readlinkat_malloc;
use sd_basic::hexdecoct::hexmem;
use sd_basic::mount_util::umount_recursive;
use sd_basic::namespace_util::{detach_mount_namespace_harder, detach_mount_namespace_userns};
use sd_basic::path_util::{path_extract_directory, path_extract_filename_full};
use sd_basic::recurse_dir::{
    RecurseDirEvent, RecurseDirFlags, RecurseDirItem, RecurseDirResult, recurse_dir,
};
use sd_basic::sha256::sha256_fd;
use sd_basic::shift_uid::path_patch_uid;
use sd_basic::stat_util::fd_verify_regular;
use sd_basic::string_util::{COMMENTS, GLOB_CHARS, WHITESPACE};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile, open_tmpfile_linkable,
};
use sd_basic::uid_classification::{
    uid_is_container, uid_is_dynamic, uid_is_foreign, uid_is_greeter, uid_is_system,
};
use sd_basic::user_util::{UID_INVALID, UID_NOBODY};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_warning_errno};
use sd_dissect::dissect_image::{
    dissected_image_mount_and_warn, dissected_image_relinquish, get_common_dissect_directory,
};
use sd_dissect::loop_util::loop_device_flock;
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_shared::tar_util::{TarFlags, tar_c};

use crate::{Action, Args, Opened};

/// `umount_and_free()`
struct Mounted(String);

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = umount_recursive(&self.0, MntFlags::empty());
    }
}

/// Mounts the image where only we see it.
fn mount_privately(args: &Args, o: Opened) -> Result<Mounted> {
    let Opened {
        mut m,
        d,
        userns_fd,
    } = o;
    match &userns_fd {
        None => detach_mount_namespace_harder(0, 0),
        Some(fd) => detach_mount_namespace_userns(fd.as_fd()),
    }
    .map_err(|e| log_error_errno!(e, "Failed to detach mount namespace"))?;

    // The same for everybody, as we have a namespace of our own.
    let t = get_common_dissect_directory()
        .map_err(|e| log_error_errno!(e, "Failed to generate private mount directory"))?;
    dissected_image_mount_and_warn(&mut m, Some(&t), UID_INVALID, UID_INVALID, None, args.flags)?;
    let mounted = Mounted(t);

    if let Some(d) = &d {
        loop_device_flock(d, libc::LOCK_UN)
            .map_err(|e| log_error_errno!(e, "Failed to unlock loopback block device"))?;
    }
    dissected_image_relinquish(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to relinquish DM and loopback block devices"))?;
    Ok(mounted)
}

pub fn list_or_mtree_or_copy_or_make_archive(args: &Args, o: Option<Opened>) -> Result<i32> {
    let mounted = o.map(|o| mount_privately(args, o)).transpose()?;
    let root = mounted
        .as_ref()
        .map(|m| m.0.as_str())
        .or(args.root.as_deref())
        .unwrap_or_default();
    match args.action {
        Action::CopyFrom => copy_from(args, root)?,
        Action::CopyTo => copy_to(args, root)?,
        Action::List | Action::Mtree => list(args, root)?,
        Action::MakeArchive => make_archive(args, root)?,
        Action::Shift => {
            path_patch_uid(root, args.uid_base, 0x10000)
                .map_err(|e| log_error_errno!(e, "Failed to shift UID base"))?;
        }
        // The others were dealt with before.
        _ => return Err(Errno::EINVAL),
    }
    Ok(0)
}

const COPY_TREE_FLAGS: CopyFlags = CopyFlags::MERGE
    .union(CopyFlags::REPLACE)
    .union(CopyFlags::SIGINT)
    .union(CopyFlags::HARDLINKS);

impl Args {
    /// Trees keep the owners of their files, unless we are told not to.
    fn override_ids(&self) -> (Option<libc::uid_t>, Option<libc::gid_t>) {
        if self.copy_ownership == Some(false) {
            (Some(getuid().as_raw()), Some(getgid().as_raw()))
        } else {
            (None, None)
        }
    }

    /// For messages
    fn image_name(&self) -> &str {
        self.image.as_deref().unwrap_or("(null)")
    }
}

/// Everything but the contents of a file. The users in an image are not those of the host, so by default the owner is
/// left out.
fn copy_file_attributes(args: &Args, source_fd: BorrowedFd, target_fd: BorrowedFd) {
    let flags = CopyFlags::empty();
    let _ = copy_xattr(source_fd, "", target_fd, "", flags);
    let _ = copy_access(source_fd, target_fd);
    if args.copy_ownership == Some(true) {
        let _ = copy_owner(source_fd, target_fd);
    }
    let _ = copy_times(source_fd, target_fd, flags);
}

fn copy_from(args: &Args, root: &str) -> Result {
    let (source, image) = (args.source.as_str(), args.image_name());
    let source_fd = chase_and_open(
        source,
        Some(root),
        ChaseFlags::PREFIX_ROOT | ChaseFlags::WARN,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to open source path '{source}' in image '{image}'"
        )
    })?;
    let source_fd = source_fd.as_fd();

    let Some(target) = &args.target else {
        copy_bytes(
            source_fd,
            sd_basic::stdio::stdout().as_fd(),
            COPY_ALL,
            CopyFlags::empty(),
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to copy bytes from {source} in mage '{image}' to stdout"
            )
        })?;
        return Ok(());
    };

    let (uid, gid) = args.override_ids();
    match copy_directory_at(source_fd, "", AT_FDCWD, target, uid, gid, COPY_TREE_FLAGS) {
        Ok(_) => return Ok(()),
        Err(Errno::ENOTDIR) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to copy {source} in image '{image}' to '{target}'"
            ));
        }
    }
    fd_verify_regular(source_fd).map_err(|e| {
        if e == Errno::EISDIR {
            log_error_errno_field!(e, "Target '{target}' exists already and is not a directory.")
        } else {
            log_error_errno!(
                e,
                "Source path {source} in image '{image}' is neither regular file nor directory, refusing"
            )
        }
    })?;

    let flags = OFlag::O_WRONLY
        | OFlag::O_CREAT
        | OFlag::O_EXCL
        | OFlag::O_CLOEXEC
        | OFlag::O_NOCTTY
        | OFlag::O_NOFOLLOW;
    let target_fd = open(target.as_str(), flags, Mode::from_bits_truncate(0o600)).map_err(|e| {
        log_error_errno!(e, "Failed to create regular file at target path '{target}'")
    })?;
    copy_bytes(source_fd, target_fd.as_fd(), COPY_ALL, CopyFlags::empty()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to copy bytes from {source} in mage '{image}' to '{target}'"
        )
    })?;
    copy_file_attributes(args, source_fd, target_fd.as_fd());
    Ok(())
}

/// Into the directory if it is there already, and otherwise as a new one. `dfd` is the one it is in.
fn copy_directory_to(args: &Args, source_fd: BorrowedFd, dfd: BorrowedFd, name: &str) -> Result {
    let (source, image) = (args.source.as_str(), args.image_name());
    let target = args.target.as_deref().unwrap_or_default();
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
    let existing = match openat(dfd, name, flags, Mode::empty()) {
        Ok(fd) => Some(fd),
        Err(Errno::ENOENT) => None,
        Err(Errno::ELOOP) => {
            return Err(log_error_synthetic!(
                Errno::ELOOP,
                "Refusing to copy directory to symlink destination '{target}'."
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(e, "Failed to open destination '{target}'"));
        }
    };
    let (to_fd, to) = match &existing {
        Some(fd) => (fd.as_fd(), "."),
        None => (dfd, name),
    };
    let (uid, gid) = args.override_ids();
    copy_tree_at(source_fd, ".", to_fd, to, uid, gid, COPY_TREE_FLAGS).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to copy '{source}' to '{target}' in image '{image}'"
        )
    })
}

fn copy_to(args: &Args, root: &str) -> Result {
    let (source, image) = (args.source.as_str(), args.image_name());
    let target = args.target.as_deref().unwrap_or_default();
    let dn = path_extract_directory(target).map_err(|e| {
        log_error_errno!(e, "Failed to extract directory from target path '{target}'")
    })?;
    let (bn, is_dir) = path_extract_filename_full(target).map_err(|e| {
        log_error_errno!(e, "Failed to extract filename from target path '{target}'")
    })?;
    let dfd = chase(&dn, Some(root), ChaseFlags::PREFIX_ROOT | ChaseFlags::WARN)
        .and_then(|c| c.into_fd())
        .map_err(|e| log_error_errno!(e, "Failed to open '{dn}'"))?;
    let create = |mode| {
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_EXCL;
        openat(&dfd, bn.as_str(), flags, Mode::from_bits_truncate(mode))
            .map_err(|e| log_error_errno!(e, "Failed to open target file '{target}'"))
    };

    if source == "-" {
        if is_dir {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "Cannot copy STDIN to a directory, refusing."
            ));
        }
        let target_fd = create(0o644)?;
        copy_bytes(
            std::io::stdin().as_fd(),
            target_fd.as_fd(),
            COPY_ALL,
            CopyFlags::empty(),
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to copy bytes from stdin to '{target}' in image '{image}'"
            )
        })?;
        return Ok(());
    }

    let source_fd = open(
        source,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open source path '{source}'"))?;
    match fd_verify_regular(source_fd.as_fd()) {
        Ok(()) => {}
        Err(Errno::EISDIR) => {
            return copy_directory_to(args, source_fd.as_fd(), dfd.as_fd(), &bn);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Source '{source}' is neither regular file nor directory"
            ));
        }
    }

    if is_dir {
        return Err(log_error_synthetic!(
            Errno::EISDIR,
            "Source is a regular file, but target is not, refusing."
        ));
    }
    let target_fd = create(0o600)?;
    copy_bytes(
        source_fd.as_fd(),
        target_fd.as_fd(),
        COPY_ALL,
        CopyFlags::empty(),
    )
    .map_err(|e| {
        log_error_errno!(
            e,
            "Failed to copy bytes from '{source}' to '{target}' in image '{image}'"
        )
    })?;
    copy_file_attributes(args, source_fd.as_fd(), target_fd.as_fd());
    Ok(())
}

fn open_root(root: &str) -> Result<std::os::fd::OwnedFd> {
    open(
        root,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_RDONLY,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open mount directory"))
}

fn list(args: &Args, root: &str) -> Result {
    let dfd = open_root(root)?;
    pager_open(args.pager_flags);

    let r = if args.action == Action::List {
        let flags = RecurseDirFlags::SORT;
        recurse_dir(dfd.as_fd(), None, 0, None, flags, &mut |event, item| {
            list_print_item(event, item);
            Ok(RecurseDirResult::Continue)
        })
    } else {
        let mask = libc::STATX_TYPE
            | libc::STATX_MODE
            | libc::STATX_UID
            | libc::STATX_GID
            | libc::STATX_SIZE;
        let flags = RecurseDirFlags::SORT | RecurseDirFlags::INODE_FD | RecurseDirFlags::TOPLEVEL;
        recurse_dir(
            dfd.as_fd(),
            Some("."),
            mask,
            None,
            flags,
            &mut |event, item| {
                mtree_print_item(event, item, args.mtree_hash);
                Ok(RecurseDirResult::Continue)
            },
        )
    };
    r.map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to list image"))
}

fn list_print_item(event: RecurseDirEvent, item: &RecurseDirItem) {
    let path = item.path.unwrap_or_default();
    match event {
        RecurseDirEvent::Enter => println!("{path}{}/{}", ansi_grey(), ansi_normal()),
        RecurseDirEvent::Entry => println!("{path}"),
        _ => {}
    }
}

fn get_file_sha256(inode_fd: BorrowedFd) -> Result<String> {
    let fd = fd_reopen(inode_fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC)?;
    // This can take long, so show where we are.
    let _ = sd_basic::stdio::stdout().flush();
    sha256_fd(fd.as_fd(), u64::MAX).map(hexmem)
}

/// Works for groups as well, as they are divided up in the same way.
fn pick_color_for_uid_gid(uid: libc::uid_t) -> &'static str {
    if uid == UID_NOBODY {
        // Nobody should own a file, but it can look that way in a user namespace.
        ansi_highlight_yellow4()
    } else if uid_is_system(uid) {
        ansi_normal()
    } else if uid_is_dynamic(uid) || uid_is_greeter(uid) {
        // These come and go, and must not be found on any disk.
        ansi_highlight_red()
    } else if uid_is_container(uid) || uid_is_foreign(uid) {
        ansi_highlight_cyan()
    } else {
        ansi_highlight()
    }
}

fn mtree_print_item(event: RecurseDirEvent, item: &RecurseDirItem, with_hash: bool) {
    if !matches!(event, RecurseDirEvent::Enter | RecurseDirEvent::Entry) {
        return;
    }
    let Some(sx) = item.sx else { return };
    // mtree(8) escapes these, in the style of C or with octal numbers.
    let escape = |s: &str| xescape(s, &format!("{WHITESPACE}{COMMENTS}{GLOB_CHARS}"));
    let path = match item.path {
        None | Some("") => ".".to_owned(),
        Some(p) => escape(p),
    };
    print!("{path}");

    let (grey, normal) = (ansi_grey(), ansi_normal());
    let has = |mask: u32| sx.stx_mask & mask == mask;
    let mode = libc::mode_t::from(sx.stx_mode);
    let kind = if has(libc::STATX_TYPE) {
        mode & libc::S_IFMT
    } else {
        0
    };
    if has(libc::STATX_TYPE) {
        if kind == libc::S_IFDIR {
            print!("{grey}/{normal}");
        }
        let (color, name) = match kind {
            libc::S_IFDIR => (ansi_highlight_blue(), "dir"),
            libc::S_IFREG => ("", "file"),
            libc::S_IFLNK => (ansi_highlight_cyan(), "link"),
            libc::S_IFIFO => (ansi_highlight_yellow4(), "fifo"),
            libc::S_IFBLK => (ansi_highlight_yellow4(), "block"),
            libc::S_IFCHR => (ansi_highlight_yellow4(), "char"),
            _ => (ansi_highlight_magenta(), "socket"),
        };
        print!(" {grey}type={normal}{color}{name}{normal}");
    }
    if has(libc::STATX_MODE) && kind != libc::S_IFLNK {
        print!(" {grey}mode={normal}{:04o}", mode & 0o777);
    }
    if has(libc::STATX_UID) {
        let color = pick_color_for_uid_gid(sx.stx_uid);
        print!(" {grey}uid={color}{}{normal}", sx.stx_uid);
    }
    if has(libc::STATX_GID) {
        let color = pick_color_for_uid_gid(sx.stx_gid);
        print!(" {grey}gid={color}{}{normal}", sx.stx_gid);
    }
    if kind == libc::S_IFREG && has(libc::STATX_SIZE) {
        print!(" {grey}size={normal}{}", sx.stx_size);
        if let Some(fd) = item.inode_fd.filter(|_| with_hash && sx.stx_size > 0) {
            match get_file_sha256(fd) {
                Ok(h) => print!(" {grey}sha256sum={normal}{h}"),
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to calculate file SHA256 sum for '{path}', ignoring"
                    );
                }
            }
        }
    }
    if let Some(fd) = item.inode_fd.filter(|_| kind == libc::S_IFLNK) {
        match readlinkat_malloc(fd, "") {
            Ok(target) => print!(" {grey}link={normal}{}", escape(&target)),
            Err(e) => {
                log_warning_errno!(e, "Failed to read symlink '{path}', ignoring");
            }
        }
    }
    if matches!(kind, libc::S_IFBLK | libc::S_IFCHR) {
        print!(
            " {grey}device={normal}linux,{},{}",
            sx.stx_rdev_major, sx.stx_rdev_minor
        );
    }
    println!();
}

fn make_archive(args: &Args, root: &str) -> Result {
    let dfd = open_root(root)?;
    let Some(target) = args.target.as_deref() else {
        let stdout = sd_basic::stdio::stdout();
        if isatty_safe(stdout.as_fd()) {
            return Err(log_error_synthetic!(
                Errno::EBADF,
                "Refusing to write archive to TTY."
            ));
        }
        return tar_c(dfd.as_fd(), stdout.as_fd(), None, None, TarFlags::empty());
    };

    let (fd, tmp) = open_tmpfile_linkable(target, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create target file '{target}'"))?;
    let mut tmp = TmpfileCleanup::new(AT_FDCWD, tmp);
    tar_c(
        dfd.as_fd(),
        fd.as_fd(),
        Some(target),
        None,
        TarFlags::empty(),
    )?;
    link_tmpfile(fd.as_fd(), tmp.path(), target, LinkTmpfileFlags::REPLACE)
        .map_err(|e| log_error_errno!(e, "Failed to move archive file into place"))?;
    tmp.disarm();
    Ok(())
}
