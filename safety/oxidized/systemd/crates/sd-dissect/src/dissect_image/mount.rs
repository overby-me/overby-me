//! The part of dissect-image.c that mounts what was found.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::mount::{MntFlags, MsFlags};
use nix::sys::stat::{Mode, major, minor, stat};
use nix::unistd::{AccessFlags, access};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::errno::{errno_is_device_absent, errno_of};
use sd_basic::fd_util::{fd_reopen_condition, format_proc_fd_path};
use sd_basic::format_util::format_bytes;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::libmount_util::MS_NOSYMFOLLOW;
use sd_basic::log::{LOG_DEBUG, log_open};
use sd_basic::mkdir::{mkdir_p, mkdir_p_label, mkdir_p_root, mkdir_parents};
use sd_basic::mount_options::{MountOptions, mount_options_relax_extension_release_checks};
use sd_basic::mount_util::{
    RemountIdmapping, make_fsmount, make_userns, mount_exchange_graceful, mount_nofollow_verbose,
    remount_idmap_fd, umount_recursive,
};
use sd_basic::mountpoint_util::{
    fstype_can_discard, fstype_can_fmask_dmask, fstype_can_uid_gid, fstype_norecovery_option,
};
use sd_basic::namespace_util::{NamespaceType, detach_mount_namespace, namespace_open_by_type};
use sd_basic::os_util::{
    Extension, ImageClass, load_extension_release_pairs, path_is_extension_tree, path_is_os_tree,
};
use sd_basic::path_util::find_executable;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork_full, pidref_wait_for_terminate_and_check,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::{dir_is_empty, stat_verify_block};
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result};

use super::{
    DissectImageFlags, DissectedImage, DissectedPartition, ExtensionReleaseData, ImageFilter,
    VeritySettings, dissect_fstype_ok, dissect_loop_device, dissect_loop_device_and_warn,
    dissected_image_decrypt, dissected_image_decrypt_interactively,
    dissected_image_guess_verity_roothash, dissected_image_load_verity_sig_partition,
    dissected_image_new_from_existing_verity, dissected_image_relinquish,
    dissected_partition_fstype, mountfsd_mount_image, verity_settings_load,
};
use crate::blockdev_util::blockdev_get_device_size;
use crate::extension_util::{extension_has_forbidden_content, extension_release_validate};
use crate::loop_util::{
    LO_FLAGS_PARTSCAN, LoopDevice, loop_device_flock, loop_device_make_by_path,
};
use crate::resize_fs::resize_fs;

use PartitionDesignator as P;

/// Never true for the device nodes that images have: like upstream this looks at the device that the node is on,
/// not at the one that it stands for.
fn is_loop_device(path: &str) -> Result<bool> {
    let st = stat(path)?;
    stat_verify_block(&st)?;
    let sysfs = format!("/sys/dev/block/{}:{}", major(st.st_dev), minor(st.st_dev));
    for p in [format!("{sysfs}/loop/"), format!("{sysfs}/../loop/")] {
        match access(p.as_str(), AccessFlags::F_OK) {
            Err(Errno::ENOENT) => {}
            r => return r.map(|()| true),
        }
    }
    Ok(false)
}

fn fsck_exists_for_fstype(fstype: &str) -> Result<bool> {
    for name in ["fsck", &format!("fsck.{fstype}")] {
        match find_executable(name) {
            Ok(_) => {}
            Err(Errno::ENOENT) => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// `EUCLEAN` if the file system is damaged and could not be repaired.
fn run_fsck(node_fd: BorrowedFd, fstype: &str) -> Result {
    const FSCK_ERROR_CORRECTED: i32 = 1 << 0;
    const FSCK_SYSTEM_SHOULD_REBOOT: i32 = 1 << 1;
    const FSCK_ERRORS_LEFT_UNCORRECTED: i32 = 1 << 2;
    const FSCK_OPERATIONAL_ERROR: i32 = 1 << 3;

    let node = format_proc_fd_path(node_fd);
    match fsck_exists_for_fstype(fstype) {
        Err(e) => {
            log_debug_errno_field!(
                e,
                "Couldn't determine whether fsck for {fstype} exists, proceeding anyway."
            );
            return Ok(());
        }
        Ok(false) => {
            log_debug!("Not checking partition {node}, as fsck for {fstype} does not exist.");
            return Ok(());
        }
        Ok(true) => {}
    }

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::CLOEXEC_OFF;
    let pidref = match pidref_safe_fork_full("(fsck)", None, &mut [node_fd.as_raw_fd()], flags)
        .map_err(|e| log_debug_errno!(e, "Failed to fork off fsck"))?
    {
        ForkResult::Child(_) => {
            let e = errno_of(
                &std::process::Command::new("fsck")
                    .args(["-aT", &node])
                    .exec(),
            );
            let _ = log_open();
            log_debug_errno!(e, "Failed to execl() fsck");
            // SAFETY: ends the child without running what the parent has registered for its own exit.
            unsafe { libc::_exit(FSCK_OPERATIONAL_ERROR) }
        }
        ForkResult::Parent(p) => p,
    };
    let exit_status =
        pidref_wait_for_terminate_and_check(Some("fsck"), &pidref, WaitFlags::empty())
            .map_err(|e| log_debug_errno!(e, "Failed to fork off fsck"))?;
    if exit_status & !FSCK_ERROR_CORRECTED != 0 {
        log_debug!("fsck failed with exit status {exit_status}.");
        if exit_status & (FSCK_SYSTEM_SHOULD_REBOOT | FSCK_ERRORS_LEFT_UNCORRECTED) != 0 {
            log_debug!("File system is corrupted, refusing.");
            return Err(Errno::EUCLEAN);
        }
        log_debug!("Ignoring fsck error.");
    }
    Ok(())
}

/// Grows a mounted file system to the size of its device. The mount is given by one of the last two arguments.
fn fs_grow(node_path: &str, mount_fd: Option<BorrowedFd>, mount_path: Option<&str>) -> Result {
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    let node_fd = open(node_path, flags, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open node device {node_path}"))?;
    let size = blockdev_get_device_size(node_fd.as_fd())
        .map_err(|e| log_debug_errno!(e, "Failed to get block device size of {node_path}"))?;

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let own = match (mount_fd, mount_path) {
        (Some(fd), _) => fd_reopen_condition(fd, flags, flags)
            .map_err(|e| log_debug_errno!(e, "Failed to reopen mount node"))?,
        (None, Some(path)) => Some(
            open(path, flags, Mode::empty())
                .map_err(|e| log_debug_errno!(e, "Failed to open mounted file system {path}"))?,
        ),
        (None, None) => return Err(Errno::EINVAL),
    };
    let fd = own
        .as_ref()
        .map(|f| f.as_fd())
        .or(mount_fd)
        .ok_or(Errno::EINVAL)?;

    let id = mount_path.unwrap_or(node_path);
    log_debug!("Resizing \"{id}\" to {size} bytes...");
    let newsize = resize_fs(fd, size)
        .map_err(|e| log_debug_errno!(e, "Failed to resize \"{id}\" to {size} bytes"))?;
    if newsize == size {
        log_debug!(
            "Successfully resized \"{id}\" to {} bytes.",
            format_bytes(newsize)
        );
    } else {
        log_debug!(
            "Successfully resized \"{id}\" to {} bytes ({} bytes lost due to blocksize).",
            format_bytes(newsize),
            size - newsize
        );
    }
    Ok(())
}

fn join_options<S: Into<String>>(options: impl IntoIterator<Item = S>) -> Option<String> {
    let l: Vec<String> = options.into_iter().map(Into::into).collect();
    (!l.is_empty()).then(|| l.join(","))
}

/// The options for mounting the partition, and the mount flags. See
/// [`partition_pick_mount_options_as_string`] for both in one.
pub fn partition_pick_mount_options(
    d: P,
    fstype: Option<&str>,
    rw: bool,
    discard: bool,
) -> (Option<String>, MsFlags) {
    let mut options = Vec::new();
    // Device nodes have no business anywhere but in /dev/.
    let mut flags = MsFlags::MS_NODEV;
    if !rw {
        flags |= MsFlags::MS_RDONLY;
    }
    match d {
        // Neither encrypted nor authenticated, and with a file system that knows nothing of all this anyway.
        P::Esp | P::Xbootldr => {
            flags |= MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MS_NOSYMFOLLOW;
            // The random seed for the next boot is in there, not for everybody to see.
            if fstype.is_none_or(fstype_can_fmask_dmask) {
                options.push("fmask=0177,dmask=0077");
            }
        }
        P::Tmp => flags |= MsFlags::MS_NOSUID,
        _ => {}
    }
    // Some file systems replay their journal even if they are mounted read-only and the device is marked as such,
    // which breaks the use of one image in several places.
    if !rw && let Some(o) = fstype.and_then(fstype_norecovery_option) {
        options.push(o);
    }
    if discard && fstype.is_some_and(fstype_can_discard) {
        options.push("discard");
    }
    (join_options(options), flags)
}

/// For /etc/fstab and the like, where there is nothing but options.
pub fn partition_pick_mount_options_as_string(
    d: P,
    fstype: Option<&str>,
    rw: bool,
    discard: bool,
) -> String {
    let (options, flags) = partition_pick_mount_options(d, fstype, rw, discard);
    let pick = |flag, yes, no| if flags.contains(flag) { yes } else { no };
    let mut l: Vec<&str> = options.as_deref().into_iter().collect();
    l.extend([
        pick(MsFlags::MS_RDONLY, "ro", "rw"),
        pick(MsFlags::MS_NODEV, "nodev", "dev"),
        pick(MsFlags::MS_NOSUID, "nosuid", "suid"),
        pick(MsFlags::MS_NOEXEC, "noexec", "exec"),
    ]);
    // Its opposite is the default, and an old mount(8) does not know it.
    if flags.contains(MS_NOSYMFOLLOW) {
        l.push("nosymfollow");
    }
    l.join(",")
}

fn need_user_mapping(uid_shift: u32, uid_range: u32) -> bool {
    uid_is_valid(uid_shift) && (uid_shift != 0 || uid_range != u32::MAX)
}

/// What is the same for all partitions of an image.
#[derive(Clone, Copy)]
struct Target<'a> {
    root: Option<&'a str>,
    uid_shift: u32,
    uid_range: u32,
    userns_fd: Option<BorrowedFd<'a>>,
    flags: DissectImageFlags,
}

/// Whether there was anything to mount.
fn mount_partition(
    d: P,
    m: &mut DissectedPartition,
    t: &Target,
    directory: Option<&str>,
) -> Result<bool> {
    let flags = t.flags;
    if !m.found
        || m.fsmount_fd.is_none() && m.mount_node_fd.is_none()
        || m.fsmount_fd.is_some() && t.root.is_none()
    {
        return Ok(false);
    }

    let mut fstype = "";
    if m.fsmount_fd.is_none() {
        fstype = dissected_partition_fstype(m).ok_or(Errno::EAFNOSUPPORT)?;
        // Either it was not decrypted, or it is encrypted twice.
        if fstype == "crypto_LUKS" {
            return Err(Errno::EUNATCH);
        }
        if !dissect_fstype_ok(fstype) {
            return Err(Errno::EIDRM);
        }
    }

    let node = m
        .mount_node_fd
        .as_ref()
        .map(|f| format_proc_fd_path(f.as_fd()));
    let rw = m.rw && !flags.contains(DissectImageFlags::MOUNT_READ_ONLY);
    let discard = flags.contains(DissectImageFlags::DISCARD)
        || flags.contains(DissectImageFlags::DISCARD_ON_LOOP)
            && m.node
                .as_deref()
                .is_some_and(|n| is_loop_device(n) == Ok(true));
    let grow = rw && m.growfs && flags.contains(DissectImageFlags::GROWFS);

    if flags.contains(DissectImageFlags::FSCK)
        && rw
        && m.fsmount_fd.is_none()
        && let Some(fd) = &m.mount_node_fd
    {
        run_fsck(fd.as_fd(), fstype)?;
    }

    let p = match (t.root, directory) {
        (Some(root), Some(directory)) => {
            match mkdir_p_root(Some(root), directory, t.uid_shift, t.uid_shift, 0o755) {
                Ok(_) | Err(Errno::EROFS) => {}
                Err(e) => return Err(e),
            }
            Some(chase(directory, Some(root), ChaseFlags::PREFIX_ROOT)?.path)
        }
        (Some(root), None) => {
            // This is outside of the image and may survive the mount, so it is only done if asked for.
            if flags.contains(DissectImageFlags::MKDIR) {
                mkdir_p(root, 0o755)?;
            }
            Some(root.to_owned())
        }
        (None, _) => None,
    };

    if let (Some(fsmount_fd), Some(p)) = (&m.fsmount_fd, &p) {
        mount_exchange_graceful(
            fsmount_fd.as_fd(),
            p,
            flags.contains(DissectImageFlags::TRY_ATOMIC_MOUNT_EXCHANGE),
        )
        .map_err(|e| log_debug_errno!(e, "Failed to mount image on '{p}'"))?;
        return Ok(true);
    }

    let (options, ms_flags) = partition_pick_mount_options(d, Some(fstype), rw, discard);
    let mut userns_fd = t.userns_fd;
    let mut uid_option = None;
    if need_user_mapping(t.uid_shift, t.uid_range) && fstype_can_uid_gid(fstype) {
        uid_option = Some(format!("uid={0},gid={0}", t.uid_shift));
        userns_fd = None;
    }
    let own_options = m.mount_options.clone().filter(|o| !o.is_empty());
    let options = join_options([options, uid_option, own_options].into_iter().flatten());

    let node = node.ok_or(Errno::EINVAL)?;
    match &p {
        Some(p) => {
            mount_nofollow_verbose(
                LOG_DEBUG,
                Some(&node),
                p,
                Some(fstype),
                ms_flags,
                options.as_deref(),
            )?;
            if grow {
                let _ = fs_grow(&node, None, Some(p));
            }
            if let Some(fd) = userns_fd {
                remount_idmap_fd(&[p], fd, 0)?;
            }
        }
        None => {
            let fsmount_fd = make_fsmount(
                LOG_DEBUG,
                &node,
                fstype,
                ms_flags,
                options.as_deref(),
                userns_fd,
            )?;
            if grow {
                let _ = fs_grow(&node, Some(fsmount_fd.as_fd()), None);
            }
            m.fsmount_fd = Some(fsmount_fd);
        }
    }
    Ok(true)
}

/// For images that have /usr/, but no root file system.
fn mount_root_tmpfs(root: &str, t: &Target) -> Result {
    if t.flags.contains(DissectImageFlags::MKDIR) {
        mkdir_p(root, 0o755)?;
    }
    let options = need_user_mapping(t.uid_shift, t.uid_range)
        .then(|| format!("uid={0},gid={0}", t.uid_shift));
    mount_nofollow_verbose(
        LOG_DEBUG,
        Some("rootfs"),
        root,
        Some("tmpfs"),
        MsFlags::MS_NODEV,
        options.as_deref(),
    )
}

/// Whether `path` is an empty directory, or could become one.
fn mount_point_is_available(root: &str, path: &str, missing_ok: bool) -> Result<bool> {
    let p = match chase(path, Some(root), ChaseFlags::PREFIX_ROOT) {
        Err(Errno::ENOENT) => return Ok(missing_ok),
        r => {
            r.map_err(|e| log_debug_errno!(e, "Failed to chase \"{path}\""))?
                .path
        }
    };
    match dir_is_empty(&p, false) {
        Err(Errno::ENOTDIR) => Ok(false),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to check directory \"{p}\"")),
    }
}

/// Whether the tree is an OS or an extension, whichever of the two is asked for.
fn validate(m: &DissectedImage, root: &str, flags: DissectImageFlags) -> Result<bool> {
    if flags.contains(DissectImageFlags::VALIDATE_OS) {
        log_debug!("Checking if '{root}' is an OS tree");
        if path_is_os_tree(root)
            .map_err(|e| log_debug_errno!(e, "Failed to check is '{root}' is an OS tree"))?
        {
            log_debug!("Successfully identified '{root}' as an OS tree");
            return Ok(true);
        }
    }
    if let Some(name) = &m.image_name
        && flags.contains(DissectImageFlags::VALIDATE_OS_EXT)
    {
        log_debug!("Checking if '{root}' is an extension tree");
        if extension_has_forbidden_content(root).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to check if '{root}' contains content forbidden for an extension image"
            )
        })? {
            return Ok(false);
        }
        let relax_extension_release_check =
            flags.contains(DissectImageFlags::RELAX_EXTENSION_CHECK);
        for image_class in ImageClass::EXTENSIONS {
            let extension = Extension {
                image_class,
                name,
                relax_extension_release_check,
            };
            if path_is_extension_tree(root, Some(extension)).map_err(|e| {
                log_debug_errno!(e, "Failed to check if '{root}' is an extension tree")
            })? {
                log_debug!("Successfully identified '{root}' as a {image_class} extension tree");
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Mounts all partitions at their place below `where_`. Without it they are mounted detached, and `fsmount_fd` of
/// each partition refers to the mount: calling this again with a path then attaches these. So the two steps can be
/// done by different processes with different privileges.
///
/// `UID_INVALID` for `uid_shift` and `uid_range` if UIDs are to be left alone.
///
/// The errors with a meaning of their own:
/// - `ENXIO`: no root partition
/// - `ENOMEDIUM`: this is not what the `VALIDATE_*` flags ask for
/// - `EUNATCH`: a partition is encrypted, and was not decrypted
/// - `EUCLEAN`: fsck failed
/// - `EBUSY`: the file system is mounted elsewhere
/// - `EAFNOSUPPORT`: the file system type is not known
/// - `EIDRM`: it is not one of those that are considered safe
pub fn dissected_image_mount(
    m: &mut DissectedImage,
    where_: Option<&str>,
    uid_shift: u32,
    uid_range: u32,
    userns_fd: Option<BorrowedFd>,
    flags: DissectImageFlags,
) -> Result {
    let wants_validation =
        flags.intersects(DissectImageFlags::VALIDATE_OS | DissectImageFlags::VALIDATE_OS_EXT);
    if flags.contains(DissectImageFlags::FOREIGN_UID) || where_.is_none() && wants_validation {
        return Err(Errno::EOPNOTSUPP);
    }
    if !(m.partition(P::Root).found
        || m.partition(P::Usr).found && flags.contains(DissectImageFlags::USR_NO_ROOT))
    {
        return Err(Errno::ENXIO);
    }

    let my_userns_fd: OwnedFd;
    let mut t = Target {
        root: where_,
        uid_shift,
        uid_range,
        userns_fd,
        flags,
    };
    if userns_fd.is_none()
        && need_user_mapping(uid_shift, uid_range)
        && flags.contains(DissectImageFlags::MOUNT_IDMAPPED)
    {
        my_userns_fd = make_userns(
            uid_shift,
            uid_range,
            UID_INVALID,
            UID_INVALID,
            RemountIdmapping::HostRoot,
        )?;
        t.userns_fd = Some(my_userns_fd.as_fd());
    }
    let mount = |m: &mut DissectedImage, d: P, directory| {
        mount_partition(d, &mut m.partitions[d as usize], &t, directory)
    };

    if !flags.contains(DissectImageFlags::MOUNT_NON_ROOT_ONLY) {
        if m.partition(P::Root).found {
            mount(m, P::Root, None)?;
        } else if let Some(root) = where_ {
            mount_root_tmpfs(root, &t)?;
        }
        mount(m, P::Usr, Some("/usr"))?;

        if let Some(root) = where_.filter(|_| wants_validation)
            && !validate(m, root, flags)?
        {
            return Err(Errno::ENOMEDIUM);
        }
    }
    if flags.contains(DissectImageFlags::MOUNT_ROOT_ONLY) {
        return Ok(());
    }

    mount(m, P::Home, Some("/home"))?;
    mount(m, P::Srv, Some("/srv"))?;
    mount(m, P::Var, Some("/var"))?;
    mount(m, P::Tmp, Some("/var/tmp"))?;

    let mut slash_boot_is_available = match where_ {
        Some(root) => mount_point_is_available(root, "/boot", true)?,
        None => false,
    };
    if where_.is_none() || slash_boot_is_available {
        slash_boot_is_available = !mount(m, P::Xbootldr, Some("/boot"))?;
    }

    if m.partition(P::Esp).found {
        // On /boot, if that is there, empty, and not taken by the other boot partition. Otherwise on /efi.
        let mut esp_path = None;
        if let Some(root) = where_ {
            if slash_boot_is_available && mount_point_is_available(root, "/boot", false)? {
                esp_path = Some("/boot");
            } else if mount_point_is_available(root, "/efi", true)? {
                esp_path = Some("/efi");
            }
        }
        mount(m, P::Esp, esp_path)?;
    }
    Ok(())
}

pub fn dissected_image_mount_and_warn(
    m: &mut DissectedImage,
    where_: Option<&str>,
    uid_shift: u32,
    uid_range: u32,
    userns_fd: Option<BorrowedFd>,
    flags: DissectImageFlags,
) -> Result {
    dissected_image_mount(m, where_, uid_shift, uid_range, userns_fd, flags).map_err(|e| {
        let reason = match e {
            Errno::ENXIO => "No root file system found in image.",
            Errno::EMEDIUMTYPE => "No suitable os-release/extension-release file in image found.",
            Errno::EUNATCH => "Encrypted file system discovered, but decryption not requested.",
            Errno::EUCLEAN => "File system check on image failed.",
            Errno::EBUSY => "File system already mounted elsewhere.",
            Errno::EAFNOSUPPORT => "File system type not supported or not known.",
            Errno::EIDRM => "File system is too uncommon, refused.",
            _ => return log_error_errno!(e, "Failed to mount image"),
        };
        log_error_errno_field!(e, "Failed to mount image: {reason}");
        e
    })
}

/// Mounts the image in a mount namespace that this process enters for it, for tools that work on an image like on
/// any other tree. The directory is always the same, therefore. The device goes away when it is dropped.
pub fn mount_image_privately_interactively(
    image: &str,
    image_policy: Option<&ImagePolicy>,
    flags: DissectImageFlags,
) -> Result<(String, OwnedFd, Rc<LoopDevice>)> {
    const DIRECTORY: &str = "/run/systemd/mount-rootfs";

    let flags =
        flags | DissectImageFlags::ADD_PARTITION_DEVICES | DissectImageFlags::PIN_PARTITION_DEVICES;
    let mut verity = VeritySettings::default();
    verity_settings_load(&mut verity, image, None, None)
        .map_err(|e| log_error_errno!(e, "Failed to load root hash data"))?;

    let open_flags = flags
        .contains(DissectImageFlags::DEVICE_READ_ONLY)
        .then_some(OFlag::O_RDONLY);
    let loop_flags = if flags.contains(DissectImageFlags::NO_PARTITION_TABLE) {
        0
    } else {
        LO_FLAGS_PARTSCAN
    };
    let d = loop_device_make_by_path(image, open_flags, u32::MAX, loop_flags, libc::LOCK_SH)
        .map_err(|e| log_error_errno!(e, "Failed to set up loopback device for {image}"))?;

    let mut m = dissect_loop_device_and_warn(&d, Some(&verity), None, image_policy, None, flags)?;
    dissected_image_load_verity_sig_partition(&mut m, d.fd(), &mut verity)?;
    dissected_image_guess_verity_roothash(&mut m, &mut verity)?;
    dissected_image_decrypt_interactively(&mut m, None, Some(&verity), image_policy, flags)?;

    detach_mount_namespace()
        .map_err(|e| log_error_errno!(e, "Failed to detach mount namespace"))?;
    mkdir_p(DIRECTORY, 0o555).map_err(|e| log_error_errno!(e, "Failed to create mount point"))?;
    dissected_image_mount_and_warn(
        &mut m,
        Some(DIRECTORY),
        UID_INVALID,
        UID_INVALID,
        None,
        flags,
    )?;
    loop_device_flock(&d, libc::LOCK_UN)?;
    dissected_image_relinquish(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to relinquish DM and loopback block devices"))?;

    let dir_fd = open(
        DIRECTORY,
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open mount point directory"))?;
    Ok((DIRECTORY.to_owned(), dir_fd, d))
}

/// All of it at once: attach, dissect, verify and mount. Without `dest` the image is mounted detached, see
/// [`dissected_image_mount`]. If there is an `src_fd` it is the image, and `src` is only used to look for verity data
/// next to it. If there are `verity` settings nothing is looked for, and they are filled in from the image.
///
/// With `extension_release_data` or a `required_class` the image has to be an extension that fits, otherwise the
/// result is `ESTALE`, or `ENOCSI` for the wrong class. That needs a `dest`.
#[allow(clippy::too_many_arguments)]
pub fn verity_dissect_and_mount(
    src_fd: Option<BorrowedFd>,
    src: &str,
    dest: Option<&str>,
    options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    extension_release_data: Option<&ExtensionReleaseData>,
    required_class: Option<ImageClass>,
    verity: Option<&mut VeritySettings>,
    runtime_scope: RuntimeScope,
) -> Result<DissectedImage> {
    let relax_extension_release_check = mount_options_relax_extension_release_checks(options);

    let mut local_verity = VeritySettings::default();
    let verity = match verity {
        Some(v) => v,
        None => {
            verity_settings_load(&mut local_verity, src, None, None)
                .map_err(|e| log_debug_errno!(e, "Failed to load root hash"))?;
            &mut local_verity
        }
    };

    let mut flags = DissectImageFlags::ADD_PARTITION_DEVICES
        | DissectImageFlags::PIN_PARTITION_DEVICES
        | DissectImageFlags::ALLOW_USERSPACE_VERITY
        | DissectImageFlags::VERITY_SHARE;
    flags.set(
        DissectImageFlags::NO_PARTITION_TABLE,
        verity.data_path.is_some(),
    );
    flags.set(
        DissectImageFlags::RELAX_EXTENSION_CHECK,
        relax_extension_release_check,
    );

    let image_path = src_fd.map_or_else(|| src.to_owned(), format_proc_fd_path);
    let mut loop_device = None;
    let mut userns_fd = None;
    let mut m = match dissected_image_new_from_existing_verity(
        &image_path,
        Some(verity),
        options,
        image_policy,
        image_filter,
        runtime_scope,
        flags,
    ) {
        Ok(m) => {
            log_debug!("Reusing pre-existing verity-protected image {image_path}");
            m
        }
        Err(e) if e != Errno::ENOPKG && !errno_is_device_absent(e) => return Err(e),
        Err(_) if runtime_scope == RuntimeScope::System => {
            // Not by descriptor: that is most likely an O_PATH one, which cannot be attached. This opens it again.
            let loop_flags = if verity.data_path.is_some() {
                0
            } else {
                LO_FLAGS_PARTSCAN
            };
            let l =
                loop_device_make_by_path(&image_path, None, u32::MAX, loop_flags, libc::LOCK_SH)
                    .map_err(|e| log_debug_errno!(e, "Failed to create loop device for image"))?;
            let l = loop_device.insert(l);

            let dissect = |flags| {
                dissect_loop_device(l, Some(verity), options, image_policy, image_filter, flags)
            };
            let mut m = match dissect(flags) {
                // It may be a file system without partitions.
                Err(Errno::ENOPKG) if verity.data_path.is_none() => {
                    dissect(flags | DissectImageFlags::NO_PARTITION_TABLE)
                }
                r => r,
            }
            .map_err(|e| log_debug_errno!(e, "Failed to dissect image"))?;
            dissected_image_load_verity_sig_partition(&mut m, l.fd(), verity)?;
            dissected_image_guess_verity_roothash(&mut m, verity)?;
            dissected_image_decrypt(&mut m, None, None, Some(verity), image_policy, flags)
                .map_err(|e| log_debug_errno!(e, "Failed to decrypt dissected image"))?;
            m
        }
        Err(_) => {
            let fd = namespace_open_by_type(NamespaceType::User)
                .map_err(|e| log_debug_errno!(e, "Failed to open our own user namespace"))?;
            let fd: &OwnedFd = userns_fd.insert(fd);
            mountfsd_mount_image(
                None,
                &image_path,
                Some(fd.as_fd()),
                options,
                image_policy,
                Some(verity),
                flags,
            )?
        }
    };

    if let Some(dest) = dest {
        mkdir_p_label(dest, 0o755)
            .map_err(|e| log_debug_errno!(e, "Failed to create destination directory {dest}"))?;
        umount_recursive(dest, MntFlags::empty()).map_err(|e| {
            log_debug_errno!(e, "Failed to umount under destination directory {dest}")
        })?;
    }
    let userns_fd = userns_fd.as_ref().map(|f| f.as_fd());
    dissected_image_mount(&mut m, dest, UID_INVALID, UID_INVALID, userns_fd, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to mount image"))?;
    if let Some(l) = &loop_device {
        loop_device_flock(l, libc::LOCK_UN)
            .map_err(|e| log_debug_errno!(e, "Failed to unlock loopback device"))?;
    }

    let host = extension_release_data.filter(|d| d.os_release_id.is_some());
    if host.is_some() || required_class.is_some() {
        verify_extension(
            &m,
            dest,
            host,
            required_class,
            relax_extension_release_check,
        )?;
    }

    dissected_image_relinquish(&mut m)
        .map_err(|e| log_debug_errno!(e, "Failed to relinquish dissected image"))?;
    Ok(m)
}

fn verify_extension(
    m: &DissectedImage,
    dest: Option<&str>,
    host: Option<&ExtensionReleaseData>,
    required_class: Option<ImageClass>,
    relax_extension_release_check: bool,
) -> Result {
    let name = m.image_name.as_deref().unwrap_or_default();
    let load = |image_class| {
        let extension = Extension {
            image_class,
            name,
            relax_extension_release_check,
        };
        load_extension_release_pairs(dest, m.image_name.is_some().then_some(extension))
    };
    let mut class = ImageClass::Sysext;
    let extension_release = match load(required_class.unwrap_or(class)) {
        Err(Errno::ENOENT) if required_class.is_some() => {
            log_debug!("Image {name} extension-release metadata does not match the expected class");
            return Err(Errno::ENOCSI);
        }
        Err(Errno::ENOENT) => {
            class = ImageClass::Confext;
            load(class)
        }
        r => r,
    }
    .map_err(|e| log_debug_errno!(e, "Failed to parse image {name} extension-release metadata"))?;

    let Some((host, id)) =
        host.and_then(|h| Some((h, h.os_release_id.as_deref().filter(|i| !i.is_empty())?)))
    else {
        return Ok(());
    };
    let level = if class == ImageClass::Sysext {
        &host.os_release_sysext_level
    } else {
        &host.os_release_confext_level
    };
    let fits = extension_release_validate(
        name,
        id,
        host.os_release_id_like.as_deref(),
        host.os_release_version_id.as_deref(),
        level.as_deref(),
        host.os_release_extension_scope.as_deref(),
        &extension_release,
        class,
    )
    .map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to compare image {name} extension-release metadata with the root's os-release"
        )
    })?;
    if !fits {
        log_debug!("Image {name} extension-release metadata does not match the root's");
        return Err(Errno::ESTALE);
    }
    Ok(())
}

/// `/run/systemd/dissect-root`, which is created if necessary. All who mount there have a mount namespace of their
/// own, without propagation, so that they do not get into each other's way.
pub fn get_common_dissect_directory() -> Result<String> {
    const DIRECTORY: &str = "/run/systemd/dissect-root";
    mkdir_parents(DIRECTORY, 0o755).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to create parent dirs of mount point '{DIRECTORY}'"
        )
    })?;
    // Something is going to be mounted on it, before that it is of no use to anybody.
    match nix::unistd::mkdir(DIRECTORY, Mode::empty()) {
        Ok(()) | Err(Errno::EEXIST) => Ok(DIRECTORY.to_owned()),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to create mount point '{DIRECTORY}'"
        )),
    }
}
