//! The process that puts the root directory of the container together, in a mount namespace of its own.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::AT_FDCWD;
use nix::mount::MsFlags;
use nix::sched::{CloneFlags, setns};
use nix::sys::socket::{MsgFlags, recv, send};
use nix::sys::stat::{Mode, lstat, stat};
use nix::unistd::mkdir;
use sd_basic::barrier::Barrier;
use sd_basic::base_filesystem::base_filesystem_create;
use sd_basic::daemon_util::fdstore_detected;
use sd_basic::dev_setup::{dev_setup, make_inaccessible_nodes};
use sd_basic::dlfcn_util::block_dlopen;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO};
use sd_basic::missing_syscall::{MOVE_MOUNT_F_EMPTY_PATH, move_mount};
use sd_basic::mkdir::{mkdir_p, mkdir_parents};
use sd_basic::mount_util::{
    RemountIdmapping, bind_remount_recursive, mount_follow_verbose, mount_nofollow_verbose,
    mount_switch_root, remount_idmap,
};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::namespace_util::{NamespaceType, namespace_open_by_type, userns_shift_range_valid};
use sd_basic::os_util::load_os_release_pairs_with_prefix;
use sd_basic::path_util::path_join;
use sd_basic::process_util::{prctl_safe, raw_clone};
use sd_basic::socket_address::{bind, setsockopt_int, sockaddr_un_set_path, sockaddr_un_unlink};
use sd_basic::socket_util::{send_one_fd, socket};
use sd_basic::stat_util::stat_verify_directory;
use sd_basic::uid_classification::uid_is_foreign;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full};
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, dissected_image_mount_and_warn,
};
use sd_dissect::mstack::{MStack, MStackFlags, mstack_bind_mounts, mstack_make_mounts};
use sd_machine_shared::machine_bind_user::machine_bind_user_prepare;
use sd_shared::log_error_synthetic;

use super::inner_child::{NSPAWN_NOTIFY_SOCKET_PATH, inner_child};
use super::options::Args;
use super::setup::*;
use crate::nspawn_bind_user::bind_user_setup;
use crate::nspawn_cgroup::mount_cgroups;
use crate::nspawn_mount::{
    CustomMount, CustomMountType, MountSettingsMask, has_custom_root_mount, mount_all,
    mount_custom, mount_sysfs, pin_fully_visible_api_fs, setup_pivot_root, setup_volatile_mode,
    setup_volatile_mode_after_remount_idmap,
};
use crate::nspawn_settings::{
    ConsoleMode, DEFAULT_UID_RANGE, StartMode, UserNamespaceMode, UserNamespaceOwnership,
};

const MS_NOSYMFOLLOW: MsFlags = MsFlags::from_bits_retain(256);

/// The range of the container, from the owner of the root directory if it was not configured.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream has this assertion as well"
)]
fn determine_uid_shift(args: &mut Args, directory: &str) -> Result {
    if args.userns_mode == UserNamespaceMode::Managed {
        assert!(uid_is_valid(args.uid_shift), "nsresourced has told us");
        return Ok(());
    }
    if args.userns_mode == UserNamespaceMode::No {
        args.uid_shift = 0;
        return Ok(());
    }

    if args.uid_shift == UID_INVALID {
        let st = stat(directory)
            .map_err(|e| log_error_errno!(e, "Failed to determine UID base of {directory}"))?;
        args.uid_shift = st.st_uid & 0xffff_0000;
        if args.uid_shift != st.st_gid & 0xffff_0000 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "UID and GID base of {directory} don't match."
            ));
        }
        args.uid_range = DEFAULT_UID_RANGE;

        // An image that is shifted already is chowned the classic way.
        if args.uid_shift != 0 {
            match args.userns_ownership {
                Some(UserNamespaceOwnership::Auto) => {
                    log_debug!("UID base of {directory} is non-zero, not using UID mapping.");
                    args.userns_ownership = Some(UserNamespaceOwnership::Chown);
                }
                Some(UserNamespaceOwnership::Map) => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "UID base of {directory} is not zero, UID mapping not supported."
                    ));
                }
                _ => {}
            }
        }
    }

    if !userns_shift_range_valid(args.uid_shift, args.uid_range) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "UID base too high for UID range."
        ));
    }
    Ok(())
}

fn setup_notify_child(args: &Args, directory: Option<&str>) -> Result<OwnedFd> {
    const SO_PASSPIDFD: i32 = 76;
    const SO_PASSRIGHTS: i32 = 83;

    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .map_err(|e| log_error_errno!(e, "Failed to allocate notification socket"))?;

    let path = path_join(&[directory.unwrap_or_default(), NSPAWN_NOTIFY_SOCKET_PATH]);
    let sa = sockaddr_un_set_path(&path)
        .map_err(|e| log_error_errno!(e, "Failed to set AF_UNIX path to {path}"))?;

    let _ = mkdir_parents(&path, 0o755);
    let _ = sockaddr_un_unlink(&sa);

    {
        // Connecting from the container only takes "w".
        let _umask = UmaskGuard::new(0o577);
        bind(fd.as_fd(), &sa)
            .map_err(|e| log_error_errno!(e, "bind({NSPAWN_NOTIFY_SOCKET_PATH}) failed"))?;
    }
    args.userns_lchown(&path, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to chown {NSPAWN_NOTIFY_SOCKET_PATH}"))?;

    setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
        .map_err(|e| log_error_errno!(e, "Failed to enable SO_PASSCRED"))?;
    if let Err(e) = setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, SO_PASSPIDFD, 1) {
        log_debug_errno!(e, "Failed to enable SO_PASSPIDFD, ignoring");
    }

    // Descriptors are of no use unless our service manager stores them for us.
    if !fdstore_detected()
        && let Err(e) = setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, SO_PASSRIGHTS, 0)
    {
        log_debug_errno!(e, "Failed to turn off SO_PASSRIGHTS, ignoring");
    }

    Ok(fd)
}

/// Mounts a small tmpfs, writable for the container, which binds its sockets there, but not through this
/// mount of the host. Returns the directory, `None` in managed mode.
pub fn setup_unix_export_dir_outside(args: &Args, runtime_dir: &str) -> Result<Option<String>> {
    if args.userns_mode == UserNamespaceMode::Managed {
        log_debug!("Not digging socket tunnel, because running in managed user namespace mode.");
        return Ok(None);
    }

    let p = path_join(&[runtime_dir, "unix-export"]);
    match path_is_mount_point(&p) {
        Ok(false) | Err(Errno::ENOENT) => {}
        Ok(true) => {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Mount point '{p}' exists already, refusing."
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to detect if '{p}' is a mount point"
            ));
        }
    }

    mkdir_p(&p, 0o755).map_err(|e| log_error_errno!(e, "Failed to create '{p}'"))?;

    let flags = MsFlags::MS_NODEV | MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID | MS_NOSYMFOLLOW;
    let options = Some("size=4M,nr_inodes=64,mode=0755");
    if let Err(e) =
        mount_nofollow_verbose(LOG_ERR, Some("tmpfs"), &p, Some("tmpfs"), flags, options)
    {
        let _ = std::fs::remove_dir(&p);
        return Err(e);
    }

    let flags = flags | MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
    if let Err(e) = mount_nofollow_verbose(LOG_ERR, None, &p, None, flags, None) {
        let _ = nix::mount::umount(p.as_str());
        let _ = std::fs::remove_dir(&p);
        return Err(e);
    }
    Ok(Some(p))
}

fn setup_unix_export_host_inside(
    args: &Args,
    directory: &str,
    unix_export_path: Option<&str>,
) -> Result {
    let Some(unix_export_path) = unix_export_path else {
        return Ok(());
    };
    args.make_run_host(directory)?;

    let p = path_join(&[directory, "run/host/unix-export"]);
    mkdir(p.as_str(), Mode::from_bits_retain(0o755))
        .map_err(|e| log_error_errno!(e, "Failed to create '{p}'"))?;
    mount_nofollow_verbose(
        LOG_ERR,
        Some(unix_export_path),
        &p,
        None,
        MsFlags::MS_BIND,
        None,
    )?;
    let flags = MsFlags::MS_BIND
        | MsFlags::MS_REMOUNT
        | MsFlags::MS_NODEV
        | MsFlags::MS_NOEXEC
        | MsFlags::MS_NOSUID
        | MS_NOSYMFOLLOW;
    mount_nofollow_verbose(LOG_ERR, None, &p, None, flags, None)?;
    args.userns_lchown(&p, 0, 0)
        .map_err(|e| log_error_errno!(e, "Failed to chown '{p}'"))
}

pub fn determine_dissect_image_flags(args: &Args) -> DissectImageFlags {
    use DissectImageFlags as D;
    let mut flags = D::GENERIC_ROOT
        | D::REQUIRE_ROOT
        | D::RELAX_VAR_CHECK
        | D::USR_NO_ROOT
        | D::DISCARD_ON_LOOP
        | D::ADD_PARTITION_DEVICES
        | D::PIN_PARTITION_DEVICES
        | D::ALLOW_USERSPACE_VERITY
        | D::VERITY_SHARE;
    flags |= if args.read_only {
        D::READ_ONLY
    } else {
        D::FSCK | D::GROWFS
    };
    if args.console_mode == Some(ConsoleMode::Interactive) && args.ask_password {
        flags |= D::ALLOW_INTERACTIVE_AUTH;
    }
    flags
        | match args.userns_ownership {
            Some(UserNamespaceOwnership::Foreign) => D::FOREIGN_UID,
            Some(UserNamespaceOwnership::Auto) => D::empty(),
            _ => D::IDENTITY_UID,
        }
}

/// Plain messages on the socket between the parent and the outer child.
pub fn send_bytes(fd: BorrowedFd, data: &[u8], what: &str) -> Result {
    let l = send(fd.as_raw_fd(), data, MsgFlags::MSG_NOSIGNAL)
        .map_err(|e| log_error_errno!(e, "Failed to send {what}"))?;
    if l != data.len() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Short write while sending {what}."
        ));
    }
    Ok(())
}

pub fn recv_bytes<const N: usize>(fd: BorrowedFd, verb: &str, what: &str) -> Result<[u8; N]> {
    let mut data = [0; N];
    let l = recv(fd.as_raw_fd(), &mut data, MsgFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to {verb} {what}"))?;
    if l != N {
        let doing = if verb == "read" {
            "reading"
        } else {
            "receiving"
        };
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Short read while {doing} {what}."
        ));
    }
    Ok(data)
}

/// Where the root directory of the container comes from, if it is not a plain directory.
#[derive(Default)]
pub struct RootSource {
    /// An unattached mount, typically of a directory that somebody unprivileged runs.
    pub mount_fd: Option<OwnedFd>,
    pub dissected_image: Option<DissectedImage>,
    pub mstack: Option<MStack>,
}

fn mount_root(args: &Args, root: &mut RootSource, directory: &str) -> Result {
    if let Some(mount_fd) = root.mount_fd.take() {
        move_mount(
            mount_fd.as_fd(),
            "",
            AT_FDCWD,
            directory,
            MOVE_MOUNT_F_EMPTY_PATH,
        )
        .map_err(|e| log_error_errno!(e, "Failed to attach root directory"))?;
        log_debug!("Successfully attached root directory to '{directory}'.");
        return Ok(());
    }

    if let Some(dissected_image) = &mut root.dissected_image {
        // Only the root directory, since the UID shift may be read from it. When that is known the rest
        // is mounted, so that file systems without owners, like the ESP, are shifted right away.
        let mut flags = determine_dissect_image_flags(args) | DissectImageFlags::MOUNT_ROOT_ONLY;
        if args.start_mode == StartMode::Boot {
            flags |= DissectImageFlags::VALIDATE_OS;
        }
        let (shift, range) = (args.uid_shift, args.uid_range);
        return dissected_image_mount_and_warn(
            dissected_image,
            Some(directory),
            shift,
            range,
            None,
            flags,
        );
    }

    if let Some(mstack) = &mut root.mstack {
        let flags = if args.read_only {
            MStackFlags::RDONLY
        } else {
            MStackFlags::empty()
        };
        // It only needs some directory that exists, what is mounted there is not visible outside.
        mstack_make_mounts(mstack, directory, flags)
            .map_err(|e| log_error_errno!(e, "Failed to make .mstack/ mounts"))?;
        mstack_bind_mounts(mstack, Some(directory), None, flags)
            .map_err(|e| log_error_errno!(e, "Failed bind mount .mstack/ mounts"))?;
        return Ok(());
    }

    let flags = MsFlags::MS_BIND | MsFlags::MS_REC;
    mount_nofollow_verbose(
        LOG_ERR,
        args.directory.as_deref(),
        directory,
        None,
        flags,
        None,
    )
}

/// Whether ID-mapped mounts are in use. If they are not available the directory will be chowned.
fn map_ownership(
    args: &mut Args,
    root: &RootSource,
    directory: &str,
    chown_uid: libc::uid_t,
    chown_range: libc::uid_t,
) -> Result<bool> {
    use UserNamespaceOwnership as O;

    if !args.in_child_chown() || chown_uid == 0 {
        return Ok(false);
    }
    let mapping = match args.userns_ownership {
        Some(O::Map) => RemountIdmapping::HostRoot,
        Some(O::Foreign) => RemountIdmapping::ForeignWithHostRoot,
        Some(O::Auto) => {
            let st = lstat(directory).map_err(|e| {
                log_error_errno!(e, "Failed to stat() container root directory '{directory}'")
            })?;
            stat_verify_directory(&st).map_err(|e| {
                log_error_errno!(
                    e,
                    "Container root directory '{directory}' is not a directory"
                )
            })?;
            if uid_is_foreign(st.st_uid) {
                RemountIdmapping::ForeignWithHostRoot
            } else {
                RemountIdmapping::HostRoot
            }
        }
        _ => return Ok(false),
    };

    let mut dirs = Vec::new();
    if args.volatile_mode != VolatileMode::Yes {
        dirs.push(directory.to_string());
    }
    let has_usr = root
        .dissected_image
        .as_ref()
        .is_some_and(|d| d.partitions[PartitionDesignator::Usr as usize].found);
    if has_usr || args.volatile_mode == VolatileMode::Yes {
        dirs.push(path_join(&[directory, "/usr"]));
    }

    match remount_idmap(
        &dirs,
        chown_uid,
        chown_range,
        UID_INVALID,
        UID_INVALID,
        mapping,
    ) {
        Ok(()) => {
            log_debug!("ID mapped mounts available, making use of them.");
            Ok(true)
        }
        // The errors of kernels and file systems that do not support it are not that specific.
        Err(e) if e == Errno::EINVAL || errno_is_not_supported(e) => {
            if args.userns_ownership != Some(O::Auto) {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "ID mapped mounts are apparently not available, sorry."
                ));
            }
            log_debug!(
                "ID mapped mounts are apparently not available on this kernel or for the selected file system, \
                 reverting to recursive chown()ing."
            );
            args.userns_ownership = Some(O::Chown);
            Ok(false)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to set up ID mapped mounts")),
    }
}

/// Still in the namespaces of the host, except for a mount namespace, and for the user namespace in
/// managed mode. It forks off the inner child, and exits when it has told the parent about that.
#[expect(
    clippy::too_many_arguments,
    reason = "each of them outlives the function in another way"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one function in nspawn.c as well, and the order of the steps matters"
)]
pub fn outer_child(
    args: &mut Args,
    barrier: &mut Barrier,
    directory: &str,
    root: &mut RootSource,
    fd_outer_socket: OwnedFd,
    fd_inner_socket: BorrowedFd,
    fds: &FdSet,
    fdnames: &[String],
    netns_fd: Option<&OwnedFd>,
    unix_export_path: Option<&str>,
) -> Result {
    log_debug!("Outer child is initializing.");

    let os_release_pairs = load_os_release_pairs_with_prefix(Some("/"), "container_host_")
        .unwrap_or_else(|e| {
            log_debug_errno!(
                e,
                "Failed to read os-release from host for container, ignoring"
            );
            Vec::new()
        });

    prctl_safe(libc::PR_SET_PDEATHSIG, libc::SIGKILL as u64, 0, 0, 0)
        .map_err(|e| log_error_errno!(e, "PR_SET_PDEATHSIG failed"))?;
    reset_audit_loginuid(args)?;

    // Mounts of the host are still wanted here, but ours not there.
    mount_follow_verbose(
        LOG_ERR,
        None,
        "/",
        None,
        MsFlags::MS_SLAVE | MsFlags::MS_REC,
        None,
    )?;

    mount_root(args, root, directory)?;
    determine_uid_shift(args, directory)?;

    // Files only have to be given away if we do the user namespace ourselves.
    let (mut chown_uid, chown_range) = if args.in_child_chown() {
        (args.uid_shift, args.uid_range)
    } else {
        (0, DEFAULT_UID_RANGE)
    };

    if args.userns_mode != UserNamespaceMode::No {
        let outer = fd_outer_socket.as_fd();
        let mntns_fd = namespace_open_by_type(NamespaceType::Mount)
            .map_err(|e| log_error_errno!(e, "Failed to pin outer mount namespace"))?;
        send_one_fd(outer, mntns_fd.as_fd(), 0)
            .map_err(|e| log_error_errno!(e, "Failed to send outer mount namespace fd"))?;
        drop(mntns_fd);

        send_bytes(outer, &args.uid_shift.to_ne_bytes(), "UID shift")?;

        if args.userns_mode == UserNamespaceMode::Pick {
            // If the one we found is not available the parent picks another one.
            args.uid_shift = u32::from_ne_bytes(recv_bytes(outer, "recv", "UID shift")?);
            chown_uid = args.uid_shift;
        }

        log_full!(
            if args.quiet { LOG_DEBUG } else { LOG_INFO },
            "Selected user namespace base {} and range {}.",
            args.uid_shift,
            args.uid_range
        );
    }

    // From now on nothing that is mounted on the host gets into the container, except through the
    // tunnel.
    mount_follow_verbose(
        LOG_ERR,
        None,
        directory,
        None,
        MsFlags::MS_PRIVATE | MsFlags::MS_REC,
        None,
    )?;

    setup_pivot_root(
        directory,
        args.pivot_root_new.as_deref(),
        args.pivot_root_old.as_deref(),
    )?;
    setup_volatile_mode(
        directory,
        args.volatile_mode,
        chown_uid,
        args.selinux_apifs_context.as_deref(),
    )?;

    let bind_user_context = machine_bind_user_prepare(
        Some(directory),
        &args.bind_user,
        args.bind_user_shell.as_deref(),
        args.bind_user_shell_copy,
        "/run/host/home",
        &args.bind_user_groups,
    )?;
    for bind_user in bind_user_context.iter().flat_map(|c| &c.data) {
        args.custom_mounts.push(CustomMount {
            source: Some(bind_user.host_user.home_directory().to_string()),
            options: Some("owneridmap".to_string()),
            destination_uid: bind_user.payload_user.uid,
            ..CustomMount::new(
                CustomMountType::Bind,
                bind_user.payload_user.home_directory().to_string(),
            )
        });
    }

    mount_custom(
        directory,
        &args.custom_mounts,
        chown_uid,
        chown_range,
        args.selinux_apifs_context.as_deref(),
        MountSettingsMask::ROOT_ONLY,
    )?;

    let idmap = map_ownership(args, root, directory, chown_uid, chown_range)?;
    setup_volatile_mode_after_remount_idmap(
        directory,
        args.volatile_mode,
        chown_uid,
        args.selinux_apifs_context.as_deref(),
    )?;

    if let Some(dissected_image) = &mut root.dissected_image {
        let mut flags =
            determine_dissect_image_flags(args) | DissectImageFlags::MOUNT_NON_ROOT_ONLY;
        if idmap {
            flags |= DissectImageFlags::MOUNT_IDMAPPED;
        }
        dissected_image_mount_and_warn(
            dissected_image,
            Some(directory),
            chown_uid,
            chown_range,
            None,
            flags,
        )?;
    }

    recursive_chown(args, directory)?;
    base_filesystem_create(directory, chown_uid, chown_uid)?;

    if args.read_only
        && args.volatile_mode == VolatileMode::No
        && !has_custom_root_mount(&args.custom_mounts)
    {
        bind_remount_recursive::<&str>(directory, MsFlags::MS_RDONLY, MsFlags::MS_RDONLY, &[])
            .map_err(|e| log_error_errno!(e, "Failed to make tree read-only"))?;
    }

    mount_all(
        Some(directory),
        args.mount_settings,
        chown_uid,
        args.selinux_apifs_context.as_deref(),
    )?;
    copy_devnodes(args, directory)?;
    make_extra_nodes(args, directory)?;
    dev_setup(Some(directory), chown_uid, chown_uid);
    let _ = make_inaccessible_nodes(
        Some(&path_join(&[directory, "/run/host"])),
        chown_uid,
        chown_uid,
    );

    setup_boot_id_file(args, directory)?;
    setup_kmsg_fifo(args, directory)?;
    setup_unix_export_host_inside(args, directory, unix_export_path)?;
    setup_pts(args, directory, chown_uid)?;
    mount_tunnel_dig(args, directory)?;
    setup_keyring()?;
    setup_credentials(args, directory)?;
    bind_user_setup(args, bind_user_context.as_ref(), directory)?;

    mount_custom(
        directory,
        &args.custom_mounts,
        chown_uid,
        chown_range,
        args.selinux_apifs_context.as_deref(),
        MountSettingsMask::NON_ROOT_ONLY,
    )?;

    setup_timezone(args, directory)?;
    setup_resolv_conf(args, directory)?;
    setup_machine_id(args, directory)?;
    setup_journal(args, directory, chown_uid, chown_range)?;
    setup_varlink_socket(args, directory, "io.systemd.NamespaceResource")?;
    setup_varlink_socket(args, directory, "io.systemd.MountFileSystem")?;

    // The same as the environment variables, but everybody can read it.
    let flags = WriteStringFileFlags::CREATE | WriteStringFileFlags::MODE_0444;
    let p = path_join(&[directory, "/run/host/container-manager"]);
    let _ = write_string_file(&p, &args.container_service_name, flags);
    let p = path_join(&[directory, "/run/host/container-uuid"]);
    let _ = write_string_file(&p, &args.uuid.to_uuid_string(), flags);

    if !args.use_cgns {
        mount_cgroups(Some(directory), true)?;
    }

    // With privileges we switch to the new root directory now, so that nothing else is in reach of the
    // container when it gets its user namespace. In managed mode /proc and /sys could not be mounted
    // then, which requires instances that are not obscured. So there the inner child gets all its
    // namespaces first, mounts them, and switches after that.
    let managed = args.userns_mode == UserNamespaceMode::Managed;
    let notify_fd = if !managed {
        // Shared, so that mounts get to services in the container with a mount namespace of their own,
        // see https://github.com/systemd/systemd/issues/3860. What is mounted later inherits that.
        //
        // Nothing may be mounted on the root directory from now on, or it could not be moved, see
        // https://github.com/systemd/systemd/issues/3847#issuecomment-562735251
        mount_switch_root(directory, MsFlags::MS_SHARED)
            .map_err(|e| log_error_errno!(e, "Failed to move root directory"))?;

        // Mounts that come through the tunnel can only be moved if it is not shared.
        mount_tunnel_open(args)?;

        if args.userns_mode != UserNamespaceMode::No {
            // The inner child can mount /proc and /sys only if there are visible ones. The parent
            // unmounts these in our namespace, which it alone can, and that propagates.
            pin_fully_visible_api_fs()?;
        }
        setup_notify_child(args, None)?
    } else {
        setup_notify_child(args, Some(directory))?
    };

    // As long as we are in the user namespace of the host, the one who comes next lacks the privileges.
    if args.network_namespace_path.is_some()
        && let Some(netns_fd) = netns_fd
    {
        setns(netns_fd, CloneFlags::CLONE_NEWNET)
            .map_err(|e| log_error_errno!(e, "Failed to join network namespace"))?;
    }

    let mut flags = libc::SIGCHLD | libc::CLONE_NEWNS | args.clone_ns_flags;
    if args.in_child_chown() {
        flags |= libc::CLONE_NEWUSER;
    }
    if args.private_network && managed {
        flags |= libc::CLONE_NEWNET;
    }
    let pid = raw_clone(flags).map_err(|e| log_error_errno!(e, "Failed to fork inner child"))?;
    if pid == 0 {
        drop(fd_outer_socket);

        // Libraries of the payload are not to be mixed with ours.
        block_dlopen();

        let r = switch_root_managed(args, directory).and_then(|()| {
            inner_child(
                args,
                barrier,
                fd_inner_socket,
                fds,
                fdnames,
                &os_release_pairs,
            )
        });
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe {
            libc::_exit(if r.is_err() {
                libc::EXIT_FAILURE
            } else {
                libc::EXIT_SUCCESS
            })
        }
    }

    let outer = fd_outer_socket.as_fd();
    send_bytes(outer, &pid.to_ne_bytes(), "PID")?;
    send_bytes(outer, &args.uuid.bytes, "machine ID")?;
    send_one_fd(outer, notify_fd.as_fd(), 0)
        .map_err(|e| log_error_errno!(e, "Failed to send notify fd"))
}

/// What the outer child has done already if this is not managed mode.
fn switch_root_managed(args: &Args, directory: &str) -> Result {
    if args.userns_mode != UserNamespaceMode::Managed {
        return Ok(());
    }
    let j = path_join(&[directory, "/proc"]);
    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
    mount_follow_verbose(LOG_ERR, Some("proc"), &j, Some("proc"), flags, None)?;
    mount_sysfs(directory, args.mount_settings)?;
    mount_switch_root(directory, MsFlags::MS_SHARED)
        .map_err(|e| log_error_errno!(e, "Failed to move root directory"))
}
