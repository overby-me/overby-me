//! `mount_image_in_namespace()` of `src/shared/mount-util.c`, the variant of
//! [`sd_basic::mount_util::bind_mount_in_namespace`] for disk images. Only services use it.

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::chase::{ChaseFlags, chase, chase_and_open_parent};
use sd_basic::image_policy::ImagePolicy;
use sd_basic::mount_options::MountOptions;
use sd_basic::mount_util::{MountInNamespaceFlags, make_mount_point_inode_from_mode};
use sd_basic::mountpoint_util::mount_new_api_supported;
use sd_basic::namespace_util::{
    NamespaceSelection, NamespaceType, is_our_namespace, pidref_namespace_open,
};
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_wait_for_terminate_and_check,
    read_errno, report_errno_and_exit,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, dissected_image_mount, verity_dissect_and_mount,
};

/// `EINVAL` if the process is in our own mount namespace. Needs the mount API of Linux 5.12, as only that
/// can attach a mount in another namespace. May take long, so not for the manager itself.
pub(super) fn mount_image_in_namespace(
    target: &PidRef,
    src: &str,
    dest: &str,
    flags: MountInNamespaceFlags,
    options: Option<&MountOptions>,
    image_policy: &ImagePolicy,
) -> Result {
    if !pidref_is_set(target) {
        return Err(Errno::ESRCH);
    }
    let which = NamespaceSelection::PIDNS | NamespaceSelection::MNTNS | NamespaceSelection::ROOT;
    let ns = pidref_namespace_open(target, which).map_err(|e| {
        log_debug_errno!(e, "Failed to retrieve FDs of the target process' namespace")
    })?;
    let mntns = ns.mntns.as_ref().ok_or(Errno::EBADF)?;
    if is_our_namespace(mntns.as_fd(), NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to determine if mount namespaces are equal"))?
    {
        log_debug!("Failed to activate bind mount in target, not running in a mount namespace.");
        return Err(Errno::EINVAL);
    }

    let chased = chase(src, None, ChaseFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to resolve source path '{src}'"))?;
    let path = chased.path.clone();
    let fd = chased.into_fd()?;
    log_debug!("Chased source path '{src}': {path}");
    if !mount_new_api_supported() {
        return Err(Errno::EOPNOTSUPP);
    }

    let mut image = verity_dissect_and_mount(
        Some(fd.as_fd()),
        &path,
        None,
        options,
        Some(image_policy),
        None,
        None,
        None,
        None,
        RuntimeScope::System,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to dissect and mount image '{path}'"))?;

    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;
    let fork_flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGTERM;
    let child = match namespace_fork(
        "(sd-bindmnt)",
        "(sd-bindmnt-inner)",
        fork_flags,
        ns.borrow(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to fork off mount helper into namespace"))?
    {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            drop(errno_read);
            let r = attach_image(&mut image, dest, flags);
            report_errno_and_exit(errno_write.as_fd(), r)
        }
    };
    drop(errno_write);

    let r = pidref_wait_for_terminate_and_check(Some("(sd-bindmnt)"), &child, WaitFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to wait for child"))?;
    if r != libc::EXIT_SUCCESS {
        return Err(match read_errno(errno_read.as_fd()) {
            Err(e) if e != Errno::EIO => log_debug_errno!(e, "Failed to mount into namespace"),
            _ => {
                log_debug!("Child failed.");
                Errno::EPROTO
            }
        });
    }
    Ok(())
}

/// Runs inside of the namespace.
fn attach_image(image: &mut DissectedImage, dest: &str, flags: MountInNamespaceFlags) -> Result {
    let make = flags.contains(MountInNamespaceFlags::MAKE_FILE_OR_DIRECTORY);
    let chase_flags = if make {
        ChaseFlags::MKDIR_0755
    } else {
        ChaseFlags::empty()
    };
    let (dest_name, dest_fd) = chase_and_open_parent(dest, None, chase_flags)?;
    if make {
        let _ = make_mount_point_inode_from_mode(dest_fd.as_fd(), &dest_name, libc::S_IFDIR, 0o700);
    }

    let mut f =
        DissectImageFlags::TRY_ATOMIC_MOUNT_EXCHANGE | DissectImageFlags::ALLOW_USERSPACE_VERITY;
    f.set(DissectImageFlags::MKDIR, make);
    if flags.contains(MountInNamespaceFlags::READ_ONLY) {
        f |= DissectImageFlags::READ_ONLY;
    }
    dissected_image_mount(image, Some(dest), UID_INVALID, UID_INVALID, None, f)
}
