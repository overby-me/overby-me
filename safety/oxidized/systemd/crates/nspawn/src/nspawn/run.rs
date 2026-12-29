//! From the command line to the container, and what is left to clean up after it.

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::rc::Rc;

use nix::fcntl::{AT_FDCWD, OFlag};
use nix::mount::{MntFlags, umount2};
use nix::sys::stat::{Mode, umask};
use nix::unistd::unlink;
use sd_basic::ansi_color::{ansi_grey, ansi_highlight, ansi_normal};
use sd_basic::btrfs_util::{BtrfsSnapshotFlags, btrfs_subvol_snapshot_at};
use sd_basic::capability_util::CAP_NET_BIND_SERVICE;
use sd_basic::cgroup_util::cg_has_legacy;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::constants::DEFAULT_RLIMIT_MEMLOCK;
use sd_basic::copy::{CopyFlags, copy_bytes, copy_file};
use sd_basic::env_util::{getenv, getenv_bool};
use sd_basic::errno::errno_is_privilege;
use sd_basic::escape::{cescape, shell_escape};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fd_util::{fdname_is_valid, read_nr_open};
use sd_basic::fdset::FdSet;
use sd_basic::fork_notify::{ForkNotify, JournalRemoteLimits, fork_journal_remote};
use sd_basic::fs_util::access_nofollow;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::image_policy::IMAGE_POLICY_CONTAINER;
use sd_basic::log::{LOG_DEBUG, LOG_INFO, log_enabled};
use sd_basic::machine_credential::machine_credential_add;
use sd_basic::namespace_util::{NamespaceType, namespace_is_init, userns_get_base_uid};
use sd_basic::os_util::path_is_os_tree;
use sd_basic::path_lookup::{runtime_directory_make, runtime_directory_resolve};
use sd_basic::path_util::{path_equal, path_join};
use sd_basic::pidref::{PidRef, pidref_is_set, pidref_kill, pidref_wait_for_terminate};
use sd_basic::polkit_agent::polkit_agent_open;
use sd_basic::process_util::make_reaper_process;
use sd_basic::rlimit_util::{RLIMIT_MAX, pid_getrlimit, rlimit_format, rlimit_to_string};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::selinux_util::dlopen_libselinux;
use sd_basic::signal_util::{BlockSignals, ignore_signals, sigprocmask_many};
use sd_basic::socket_address::{sockaddr_un_set_path, sockaddr_un_unlink};
use sd_basic::strv::strv_split_full;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::tmpfile_util::{mkdtemp_malloc, tempfn_random};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_full,
    log_info, log_notice, log_warning, log_warning_errno,
};
use sd_device::udev_available;
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, dissect_loop_device_and_warn, dissected_image_architecture,
    dissected_image_decrypt_interactively, dissected_image_guess_verity_roothash,
    dissected_image_load_verity_sig_partition, mountfsd_connect, mountfsd_mount_directory,
    mountfsd_mount_image, verity_settings_load,
};
use sd_dissect::loop_util::{LO_FLAGS_PARTSCAN, LoopDevice, loop_device_make_by_path};
use sd_dissect::mstack::{MStackFlags, mstack_load, mstack_open_images};
use sd_dissect::nsresource::{
    NSRESOURCE_UIDS_64K, nsresource_allocate_userns_full, nsresource_connect,
};
use sd_machine_shared::discover_image::{ImagePathLock, image_path_lock};
use sd_machine_shared::snapshot_util::create_ephemeral_snapshot;
use sd_netlink::Netlink;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::log_setup;
use sd_shared::pager::pager_close;
use sd_shared::pretty_print::terminal_urlify_path;
use sd_varlink::Varlink;

use super::options::{
    Args, parse_argv, split_boot_parameters, verify_arguments,
    verify_network_interfaces_initialized,
};
use super::outer_child::determine_dissect_image_flags;
use super::run_container::{
    ContainerState, EXIT_FORCE_RESTART, fd_store_forwarding_enabled, run_container,
};
use super::settings_merge::{determine_names, load_oci_bundle, load_settings, pick_paths};
use crate::nspawn_mount::{
    CustomMount, CustomMountType, custom_mount_free_all, custom_mount_prepare_all,
};
use crate::nspawn_network::{remove_bridge, remove_veth_links, resolve_network_interface_names};
use crate::nspawn_settings::{ConsoleMode, SettingsMask, StartMode, UserNamespaceMode};

const NSPAWN_JOURNAL_SOCKET_PATH: &str = "/run/host/journal/socket";
const HIGH_RLIMIT_NOFILE: u64 = 512 * 1024;

/// The payload gets the limits that the kernel gives process 1 at boot, so that it is much the same as
/// outside of a container.
fn kernel_default(resource: libc::__rlimit_resource_t) -> Result<libc::rlimit> {
    const INFINITY: u64 = libc::RLIM_INFINITY;
    let (rlim_cur, rlim_max) = match resource {
        libc::RLIMIT_CORE => (0, INFINITY),
        libc::RLIMIT_MEMLOCK => (DEFAULT_RLIMIT_MEMLOCK, DEFAULT_RLIMIT_MEMLOCK),
        libc::RLIMIT_MSGQUEUE => (819_200, 819_200),
        libc::RLIMIT_NICE | libc::RLIMIT_RTPRIO => (0, 0),
        // Not the kernel's 4096: our PID 1 raises the hard limit for everybody, and nspawn may have been
        // started without it.
        libc::RLIMIT_NOFILE => (1024, HIGH_RLIMIT_NOFILE.min(read_nr_open().into())),
        libc::RLIMIT_STACK => (8_388_608, INFINITY),
        // These depend on the memory of the machine, and PID 1 does not change them.
        libc::RLIMIT_NPROC | libc::RLIMIT_SIGPENDING => {
            return pid_getrlimit(1, resource).map_err(|e| {
                let name = rlimit_to_string(resource).unwrap_or_default();
                log_error_errno!(e, "Failed to read resource limit RLIMIT_{name} of PID 1")
            });
        }
        _ => (INFINITY, INFINITY),
    };
    Ok(libc::rlimit { rlim_cur, rlim_max })
}

fn initialize_rlimits(args: &mut Args) -> Result {
    for rl in 0..RLIMIT_MAX {
        if !args.settings_mask.contains(SettingsMask::rlimit(rl)) {
            args.rlimit[rl] = Some(kernel_default(rl as libc::__rlimit_resource_t)?);
        }
        if log_enabled(LOG_DEBUG)
            && let Some(limit) = &args.rlimit[rl]
        {
            let name = rlimit_to_string(rl as u32).unwrap_or_default();
            log_debug!("Setting RLIMIT_{name} to {}.", rlimit_format(limit));
        }
    }
    Ok(())
}

/// In another network namespace than udev's we would not notice loopback devices, and wait forever.
fn cant_be_in_netns(args: &Args) -> Result {
    if args.image.is_none() || args.userns_mode == UserNamespaceMode::Managed {
        return Ok(());
    }
    if !udev_available() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Sorry, but --image= requires that systemd-udevd is available."
        ));
    }
    match namespace_is_init(NamespaceType::Net) {
        Ok(true) => Ok(()),
        Ok(false) => Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Sorry, but --image= is only supported in the main network namespace, since we need access to \
             udev/AF_NETLINK."
        )),
        Err(e) if errno_is_privilege(e) => {
            log_debug_errno!(
                e,
                "Failed to check if we are in the main network namespace, assuming so, ignoring"
            );
            Ok(())
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to check if we are in the main network namespace"
        )),
    }
}

fn cleanup_propagation_and_export_directories(args: &Args, runtime_dir: Option<&str>) {
    let (Some(runtime_dir), Some(machine)) = (runtime_dir, &args.machine) else {
        return;
    };
    if args.userns_mode == UserNamespaceMode::Managed {
        return;
    }
    let _ = rm_rf(
        &path_join(&["/run/systemd/nspawn/propagate", machine]),
        RemoveFlags::ROOT,
    );
    let p = path_join(&[runtime_dir, "unix-export"]);
    let _ = umount2(p.as_str(), MntFlags::MNT_DETACH | MntFlags::UMOUNT_NOFOLLOW);
    let _ = std::fs::remove_dir(&p);
}

fn do_cleanup(args: &mut Args) -> Result {
    if args.ephemeral {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot specify --ephemeral with --cleanup."
        ));
    }
    determine_names(args)?;
    let machine = args.machine.as_deref().unwrap_or_default();
    let runtime_dir = runtime_directory_resolve(args.runtime_scope, "systemd/nspawn", machine)?;
    cleanup_propagation_and_export_directories(args, Some(&runtime_dir));
    Ok(())
}

/// The names of the descriptors that we pass on. Empty if there are none.
fn acquire_listen_fdnames(fds: &FdSet) -> Vec<String> {
    let Some(e) = getenv("LISTEN_FDNAMES").filter(|_| !fds.is_empty()) else {
        return Vec::new();
    };

    // The same way as sd_listen_fds_with_names() does it.
    let mut l = match strv_split_full(&e, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS) {
        Ok(l) => l,
        Err(e) => {
            log_warning_errno!(e, "Failed to parse $LISTEN_FDNAMES, ignoring");
            return Vec::new();
        }
    };
    if l.len() != fds.len() {
        log_warning!(
            "Number of entries in $LISTEN_FDNAMES ({}) doesn't match number of passed file descriptors ({}), \
             ignoring.",
            l.len(),
            fds.len()
        );
        return Vec::new();
    }

    // forward_fd_store() has added a prefix to the names that the payload gave, which it does not
    // expect back. If we do not forward anything they cannot be from the payload.
    let strip_prefix = fd_store_forwarding_enabled();
    for n in &mut l {
        if !fdname_is_valid(n) {
            log_warning!(
                "$LISTEN_FDNAMES contains invalid file descriptor name '{}', ignoring.",
                cescape(n.as_str())
            );
            return Vec::new();
        }
        let name = n
            .strip_prefix("payload-")
            .filter(|_| strip_prefix)
            .unwrap_or(n);
        *n = shell_escape(name, ":");
    }
    l
}

/// What has to be undone in any case, besides the state of the container.
#[derive(Default)]
struct RunState {
    remove_image: bool,
    runtime_dir: Option<String>,
    rootdir: Option<String>,
    snapshot_dir: Option<String>,
    loop_device: Option<Rc<LoopDevice>>,
    tree_lock: Option<ImagePathLock>,
    journal_remote: Option<ForkNotify>,
}

fn chase_and_update(p: &mut Option<String>, flags: ChaseFlags) -> Result {
    if let Some(p) = p {
        let chased =
            chase(p, None, flags).map_err(|e| log_error_errno!(e, "Failed to resolve path {p}"))?;
        *p = chased.path;
    }
    Ok(())
}

/// A lock on the image, shared if we do not write to it.
fn lock_image(args: &Args, path: &str) -> Result<ImagePathLock> {
    let operation = if args.read_only {
        libc::LOCK_SH
    } else {
        libc::LOCK_EX
    } | libc::LOCK_NB;
    image_path_lock(
        args.runtime_scope,
        path,
        operation,
        args.runtime_scope == RuntimeScope::System,
    )
}

fn populate_from_template(args: &mut Args) -> Result {
    chase_and_update(&mut args.template, ChaseFlags::empty())?;
    let (Some(directory), Some(template)) = (&args.directory, &args.template) else {
        return Ok(());
    };

    let mut flags = BtrfsSnapshotFlags::FALLBACK_COPY
        | BtrfsSnapshotFlags::FALLBACK_DIRECTORY
        | BtrfsSnapshotFlags::FALLBACK_IMMUTABLE
        | BtrfsSnapshotFlags::RECURSIVE
        | BtrfsSnapshotFlags::QUOTA
        | BtrfsSnapshotFlags::SIGINT;
    if args.read_only {
        flags |= BtrfsSnapshotFlags::READ_ONLY;
    }
    let r = {
        let _block = BlockSignals::new(&[libc::SIGINT])?;
        btrfs_subvol_snapshot_at(AT_FDCWD, template, AT_FDCWD, directory, flags)
    };
    let level = if args.quiet { LOG_DEBUG } else { LOG_INFO };
    match r {
        Ok(_) => log_full!(level, "Populated {directory} from template {template}."),
        Err(Errno::EEXIST) => {
            log_full!(
                level,
                "Directory {directory} already exists, not populating from template {template}."
            )
        }
        Err(e @ Errno::EINTR) => {
            return Err(log_error_errno_field!(
                e,
                "Interrupted while copying file system tree to {directory}, removed again."
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Couldn't create snapshot {directory} from {template}"
            ));
        }
    }
    Ok(())
}

/// Refuses directories in which there is nothing to run.
fn check_directory(args: &Args, directory: &str) -> Result {
    let root = path_join(&[
        directory,
        args.pivot_root_new.as_deref().unwrap_or_default(),
    ]);
    if args.start_mode == StartMode::Boot {
        let p = if args.pivot_root_new.is_some() {
            root.as_str()
        } else {
            directory
        };
        let check_os_release = match getenv_bool("SYSTEMD_NSPAWN_CHECK_OS_RELEASE") {
            Ok(b) => b,
            Err(Errno::ENXIO) => true,
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to parse $SYSTEMD_NSPAWN_CHECK_OS_RELEASE"
                ));
            }
        };
        match path_is_os_tree(p) {
            Ok(true) => Ok(()),
            Ok(false) if !check_os_release => {
                log_debug!("Directory {p} is missing an os-release file, continuing anyway.");
                Ok(())
            }
            _ => Err(log_error_synthetic!(
                Errno::EINVAL,
                "Directory {p} doesn't look like an OS root directory (os-release file is missing). Refusing."
            )),
        }
    } else {
        access_nofollow(&path_join(&[&root, "/usr/"]), libc::F_OK).map_err(|e| {
            if e == Errno::ENOENT {
                log_error_errno_field!(
                    e,
                    "Directory {directory} doesn't look like it has an OS tree (/usr/ directory is missing). \
                     Refusing."
                )
            } else {
                log_error_errno!(
                    e,
                    "Unable to determine if {directory} looks like it has an OS tree (i.e. whether /usr/ exists)"
                )
            }
        })
    }
}

fn prepare_directory(
    args: &mut Args,
    run: &mut RunState,
    s: &mut ContainerState,
    mountfsd_link: Option<&mut Varlink>,
) -> Result {
    let directory = args.directory.clone().unwrap_or_default();

    // Two systems must not write to the same /var, so it has to be a copy or replaced.
    if path_equal(&directory, "/")
        && !args.ephemeral
        && !matches!(args.volatile_mode, VolatileMode::Yes | VolatileMode::State)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Spawning container on root directory is not supported. Consider using --ephemeral, --volatile=yes or \
             --volatile=state."
        ));
    }

    if args.ephemeral {
        chase_and_update(&mut args.directory, ChaseFlags::empty())?;
        let directory = args.directory.as_deref().unwrap_or_default();
        let (snapshot_dir, lock) =
            create_ephemeral_snapshot(directory, args.runtime_scope, args.read_only)
                .map_err(|e| log_error_errno!(e, "Failed to create ephemeral snapshot"))?;
        run.tree_lock = Some(lock);
        run.snapshot_dir = Some(snapshot_dir.clone());
        args.directory = Some(snapshot_dir);
    } else {
        let flags = if args.template.is_some() {
            ChaseFlags::NONEXISTENT
        } else {
            ChaseFlags::empty()
        };
        chase_and_update(&mut args.directory, flags)?;
        let directory = args.directory.as_deref().unwrap_or_default();
        run.tree_lock = Some(lock_image(args, directory).map_err(|e| {
            if e == Errno::EBUSY {
                log_error_errno_field!(e, "Directory tree {directory} is currently busy.")
            } else {
                log_error_errno!(e, "Failed to lock {directory}")
            }
        })?);
        populate_from_template(args)?;
    }

    let directory = args.directory.as_deref().unwrap_or_default();
    check_directory(args, directory)?;

    if let Some(userns_fd) = &s.userns_fd {
        let flags = determine_dissect_image_flags(args);
        s.root.mount_fd = Some(
            mountfsd_mount_directory(mountfsd_link, directory, Some(userns_fd.as_fd()), flags)
                .map_err(|e| log_error_errno!(e, "Failed to mount directory via mountfsd"))?,
        );
    }
    Ok(())
}

/// Attaches the image to a loopback device and finds out what is in it.
fn dissect_image(
    args: &mut Args,
    run: &mut RunState,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let image = args.image.clone().unwrap_or_default();
    let loop_flags = if flags.contains(DissectImageFlags::NO_PARTITION_TABLE) {
        0
    } else {
        LO_FLAGS_PARTSCAN
    };
    let open_flags = args.read_only.then_some(OFlag::O_RDONLY);
    let loop_device =
        loop_device_make_by_path(&image, open_flags, u32::MAX, loop_flags, libc::LOCK_SH)
            .map_err(|e| log_error_errno!(e, "Failed to set up loopback block device"))?;
    let loop_device = run.loop_device.insert(loop_device);

    let default_policy = IMAGE_POLICY_CONTAINER;
    let policy = args.image_policy.as_ref().unwrap_or(&default_policy);
    let verity = &mut args.verity_settings;
    let mut dissected_image =
        dissect_loop_device_and_warn(loop_device, Some(&*verity), None, Some(policy), None, flags).inspect_err(
            |e| {
                if *e == Errno::ENOPKG {
                    log_notice!(
                        "Note that the disk image needs to\n    a) either contain only a single MBR partition of \
                         type 0x83 that is marked bootable\n    b) or contain a single GPT partition of type \
                         0FC63DAF-8483-4772-8E79-3D69D8477DE4\n    c) or follow \
                         https://uapi-group.org/specifications/specs/discoverable_partitions_specification\n    d) \
                         or contain a file system without a partition table\nin order to be bootable with \
                         systemd-nspawn."
                    );
                }
            },
        )?;

    dissected_image_load_verity_sig_partition(&mut dissected_image, loop_device.fd(), verity)
        .map_err(|e| log_error_errno!(e, "Failed to load Verity signature partition"))?;
    dissected_image_guess_verity_roothash(&mut dissected_image, verity)
        .map_err(|e| log_error_errno!(e, "Failed to guess Verity root hash"))?;
    if dissected_image.has_verity && verity.root_hash.is_empty() {
        log_notice!(
            "Note: image {image} contains verity information, but no root hash specified and no embedded root hash \
             signature found! Proceeding without integrity checking."
        );
    }

    dissected_image_decrypt_interactively(
        &mut dissected_image,
        None,
        Some(&*verity),
        Some(policy),
        flags,
    )?;
    Ok(dissected_image)
}

fn prepare_image(
    args: &mut Args,
    run: &mut RunState,
    s: &mut ContainerState,
    mountfsd_link: Option<&mut Varlink>,
) -> Result {
    let mut flags = determine_dissect_image_flags(args);

    chase_and_update(&mut args.image, ChaseFlags::empty())?;
    let image = args.image.clone().unwrap_or_default();

    if args.ephemeral {
        let np = tempfn_random(&image, Some("machine."))
            .map_err(|e| log_error_errno!(e, "Failed to generate name for image snapshot"))?;
        // The copy is ours alone.
        let operation = libc::LOCK_EX | libc::LOCK_NB;
        let global = args.runtime_scope == RuntimeScope::System;
        run.tree_lock = Some(
            image_path_lock(args.runtime_scope, &np, operation, global)
                .map_err(|e| log_error_errno!(e, "Failed to create image lock"))?,
        );

        let _block = BlockSignals::new(&[libc::SIGINT])?;
        let mode = if args.read_only { 0o400 } else { 0o600 };
        let copy_flags = CopyFlags::CRTIME | CopyFlags::SIGINT | CopyFlags::NOCOW_AFTER;
        copy_file(&image, &np, OFlag::O_EXCL, mode, copy_flags).map_err(|e| {
            if e == Errno::EINTR {
                log_error_errno_field!(
                    e,
                    "Interrupted while copying image file to {np}, removed again."
                )
            } else {
                log_error_errno!(e, "Failed to copy image file")
            }
        })?;
        args.image = Some(np);
        run.remove_image = true;
    } else {
        run.tree_lock = Some(lock_image(args, &image).map_err(|e| {
            if e == Errno::EBUSY {
                log_error_errno_field!(e, "Disk image {image} is currently busy.")
            } else {
                log_error_errno!(e, "Failed to create image lock")
            }
        })?);
        verity_settings_load(&mut args.verity_settings, &image, None, None)
            .map_err(|e| log_error_errno!(e, "Failed to read verity artefacts for {image}"))?;
        if args.verity_settings.data_path.is_some() {
            flags |= DissectImageFlags::NO_PARTITION_TABLE;
        }
    }

    let dissected_image = if args.userns_mode != UserNamespaceMode::Managed {
        dissect_image(args, run, flags)?
    } else {
        mountfsd_mount_image(
            mountfsd_link,
            args.image.as_deref().unwrap_or_default(),
            s.userns_fd.as_ref().map(|f| f.as_fd()),
            None,
            args.image_policy.as_ref(),
            Some(&args.verity_settings),
            flags,
        )
        .map_err(|e| log_error_errno!(e, "Failed to mount image via mountfsd"))?
    };

    // It is open now, so the copy need not have a name anymore.
    if run.remove_image && unlink(args.image.as_deref().unwrap_or_default()).is_ok() {
        run.remove_image = false;
    }

    if args.architecture.is_none() {
        args.architecture = dissected_image_architecture(&dissected_image);
    }
    s.root.dissected_image = Some(dissected_image);
    Ok(())
}

fn prepare_mstack(
    args: &mut Args,
    s: &mut ContainerState,
    mountfsd_link: Option<&mut Varlink>,
) -> Result {
    chase_and_update(&mut args.mstack, ChaseFlags::MUST_BE_DIRECTORY)?;
    if !matches!(
        args.userns_mode,
        UserNamespaceMode::No | UserNamespaceMode::Managed
    ) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "--mstack= requires managed user namespacing, or user namespace turned off."
        ));
    }

    let path = args.mstack.as_deref().unwrap_or_default();
    let flags = if args.read_only {
        MStackFlags::RDONLY
    } else {
        MStackFlags::empty()
    };
    let mut mstack = mstack_load(Some(path), AT_FDCWD)
        .map_err(|e| log_error_errno!(e, "Failed to load .mstack/ directory '{path}'"))?;
    let userns_fd = s.userns_fd.as_ref().map(|f| f.as_fd());
    mstack_open_images(
        &mut mstack,
        mountfsd_link,
        userns_fd,
        args.image_policy.as_ref(),
        None,
        flags,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open .mstack/ layer images '{path}'"))?;
    s.root.mstack = Some(mstack);
    Ok(())
}

/// Receives the journal of the container in a file or directory of the host.
fn setup_forward_journal(args: &mut Args, run: &mut RunState) -> Result {
    let Some(forward_journal) = &args.forward_journal else {
        return Ok(());
    };
    let socket_path = path_join(&[
        run.runtime_dir.as_deref().unwrap_or_default(),
        "journal-remote-socket",
    ]);
    let sa = sockaddr_un_set_path(&socket_path)
        .map_err(|e| log_error_errno!(e, "Failed to set AF_UNIX path to '{socket_path}'"))?;
    let _ = sockaddr_un_unlink(&sa);

    let limits = JournalRemoteLimits {
        max_use: args.forward_journal_max_use,
        keep_free: args.forward_journal_keep_free,
        max_file_size: args.forward_journal_max_file_size,
        max_files: args.forward_journal_max_files,
    };
    run.journal_remote = Some(fork_journal_remote(&socket_path, forward_journal, &limits)?);

    args.custom_mounts.push(CustomMount {
        source: Some(socket_path),
        read_only: true,
        ..CustomMount::new(
            CustomMountType::Bind,
            NSPAWN_JOURNAL_SOCKET_PATH.to_string(),
        )
    });
    let name = "journal.forward_to_socket";
    machine_credential_add(&mut args.credentials, name, NSPAWN_JOURNAL_SOCKET_PATH.into()).map_err(|e| {
        if e == Errno::EEXIST {
            log_error_synthetic!(
                e,
                "Credential '{name}' already set via --set-credential=, refusing --forward-journal=."
            )
        } else {
            log_error_errno!(e, "Failed to add '{name}' credential")
        }
    })
}

fn announce(args: &Args) {
    let t = args
        .mstack
        .as_ref()
        .or(args.image.as_ref())
        .or(args.directory.as_ref());
    let t = t.map(String::as_str).unwrap_or_default();
    let u = terminal_urlify_path(t, Some(t)).unwrap_or_else(|_| t.to_string());
    let (shade, grey, normal) = (glyph(Glyph::LightShade), ansi_grey(), ansi_normal());
    let highlight = ansi_highlight();
    let machine = args.machine.as_deref().unwrap_or_default();

    log_info!("{shade} {grey}Spawning container {machine} on {u}.{normal}");
    if args.console_mode == Some(ConsoleMode::Interactive) {
        log_info!(
            "{shade} {grey}Press {highlight}Ctrl-]{grey} three times within 1s to kill container; two times \
             followed by {highlight}r{normal}\n\
             {shade} {grey}to reboot container; two times followed by {highlight}p{grey} to poweroff \
             container.{normal}"
        );
    }
}

/// Everything up to the end of the container. Returns our exit status.
fn prepare_and_run(args: &mut Args, run: &mut RunState, s: &mut ContainerState) -> Result<i32> {
    // Now, since there is another root directory later, and none of the libraries.
    let _ = dlopen_libselinux(LOG_DEBUG);

    if cg_has_legacy()? {
        return Err(log_error_synthetic!(
            Errno::EPROTO,
            "Detected host uses legacy cgroup v1 hierarchy, refusing."
        ));
    }
    cant_be_in_netns(args)?;
    initialize_rlimits(args)?;

    load_oci_bundle(args)?;
    pick_paths(args)?;
    determine_names(args)?;
    load_settings(args)?;

    if !args
        .settings_mask
        .contains(SettingsMask::RESTRICT_ADDRESS_FAMILIES)
        && args.restrict_address_families.is_none()
    {
        log_notice!(
            "Note: in a future version of systemd-nspawn the default set of permitted socket address families will \
             be restricted to AF_INET, AF_INET6 and AF_UNIX. Use --restrict-address-families= to configure the set \
             of permitted socket address families, or set RestrictAddressFamilies= in a .nspawn file."
        );
    }

    // In a user namespace, but the network namespace of the host, it could not bind ports anyway.
    if !args.private_network && args.userns_mode != UserNamespaceMode::No {
        args.caps_retain &= !(1 << CAP_NET_BIND_SERVICE);
    }

    verify_arguments(args)?;
    split_boot_parameters(args)?;
    resolve_network_interface_names(&mut args.network_interfaces)?;
    verify_network_interfaces_initialized(args)?;

    // Writing to a terminal that is closed must not kill us. The payload resets its signals.
    let _ = ignore_signals(&[libc::SIGPIPE]);

    s.fds = FdSet::new_listen_fds(false)
        .map_err(|e| log_error_errno!(e, "Failed to collect file descriptors"))?;
    s.fdnames = acquire_listen_fdnames(&s.fds);

    // For the files we create, and for the payload.
    umask(Mode::from_bits_retain(0o022));

    let interactive =
        isatty_safe(std::io::stdin().as_fd()) && isatty_safe(sd_basic::stdio::stdout().as_fd());
    args.console_mode = Some(match args.console_mode {
        None if interactive => ConsoleMode::Interactive,
        None => ConsoleMode::ReadOnly,
        Some(ConsoleMode::Autopipe) if interactive => ConsoleMode::Interactive,
        Some(ConsoleMode::Autopipe) => ConsoleMode::Pipe,
        Some(mode) => mode,
    });
    // Standard error is for the container then.
    if args.console_mode == Some(ConsoleMode::Pipe) {
        args.quiet = true;
    }

    let _ = polkit_agent_open();

    let mut mountfsd_link = None;
    if args.userns_mode == UserNamespaceMode::Managed {
        let mut nsresource_link = nsresource_connect()
            .map_err(|e| log_error_errno!(e, "Failed to connect to nsresourced"))?;
        mountfsd_link = Some(
            mountfsd_connect().map_err(|e| log_error_errno!(e, "Failed to connect to mountfsd"))?,
        );

        let name = format!(
            "nspawn-{}-{}",
            std::process::id(),
            args.machine.as_deref().unwrap_or_default()
        );
        let userns_fd = nsresource_allocate_userns_full(
            Some(&mut nsresource_link),
            Some(&name),
            NSRESOURCE_UIDS_64K,
            args.delegate_container_ranges.into(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate user namespace with 64K users"))?;
        args.uid_shift = userns_get_base_uid(userns_fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to determine UID shift from userns"))?;
        args.uid_range = NSRESOURCE_UIDS_64K as u32;
        s.userns_fd = Some(userns_fd);
    }

    if args.directory.is_some() {
        prepare_directory(args, run, s, mountfsd_link.as_mut())?;
    } else if args.image.is_some() {
        prepare_image(args, run, s, mountfsd_link.as_mut())?;
    } else {
        prepare_mstack(args, s, mountfsd_link.as_mut())?;
    }

    let machine = args.machine.clone().unwrap_or_default();
    let runtime_dir = runtime_directory_make(args.runtime_scope, "systemd/nspawn", &machine)
        .map_err(|e| log_error_errno!(e, "Failed to create runtime directory"))?;
    run.runtime_dir = Some(runtime_dir.clone());

    let rootdir = mkdtemp_malloc(Some("/tmp/nspawn-root-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary directory"))?;
    run.rootdir = Some(rootdir.clone());

    custom_mount_prepare_all(Some(&rootdir), &mut args.custom_mounts)?;
    drop(mountfsd_link);

    if !args.quiet {
        announce(args);
    }

    let signals = [
        libc::SIGCHLD,
        libc::SIGWINCH,
        libc::SIGTERM,
        libc::SIGINT,
        libc::SIGRTMIN() + 18,
    ];
    sigprocmask_many(libc::SIG_BLOCK, &signals)?;

    make_reaper_process(true).map_err(|e| log_error_errno!(e, "Failed to become subreaper"))?;

    if !args.expose_ports.is_empty() {
        s.expose_args.borrow_mut().nfnl = Some(Netlink::open_nfnl().map_err(|e| {
            log_error_errno!(
                e,
                "Cannot expose configured ports, failed to initialize nftables"
            )
        })?);
    }

    setup_forward_journal(args, run)?;

    loop {
        if let Some(status) = run_container(args, s, &runtime_dir, &rootdir)? {
            return Ok(status);
        }
    }
}

fn finish(mut args: Args, run: RunState, mut s: ContainerState) {
    let has_pid = pidref_is_set(&s.pid);
    if has_pid {
        let _ = pidref_kill(&s.pid, libc::SIGKILL);
    }
    // What is still in the terminal of the container.
    if let Some(master) = s.master.take() {
        let _ = copy_bytes(
            master.as_fd(),
            sd_basic::stdio::stdout().as_fd(),
            u64::MAX,
            CopyFlags::empty(),
        );
    }
    if has_pid {
        let _ = pidref_wait_for_terminate(&s.pid);
        s.pid = PidRef::default();
    }

    pager_close();

    if run.remove_image
        && let Some(image) = &args.image
        && let Err(e) = unlink(image.as_str())
    {
        log_warning_errno!(e, "Can't remove image file '{image}', ignoring");
    }

    cleanup_propagation_and_export_directories(&args, run.runtime_dir.as_deref());

    s.expose_args.borrow_mut().flush(&args.expose_ports);

    if args.userns_mode != UserNamespaceMode::Managed {
        if s.veth_created {
            let _ = remove_veth_links(s.veth_name.as_deref(), &args.network_veth_extra);
        }
        let _ = remove_bridge(args.network_zone.as_deref());
    }

    custom_mount_free_all(std::mem::take(&mut args.custom_mounts));

    // The order matters: the image is let go before its device, and both before the lock.
    drop(run.journal_remote);
    let physical = RemoveFlags::ROOT | RemoveFlags::PHYSICAL;
    if let Some(d) = &run.runtime_dir {
        let _ = rm_rf(d, physical);
    }
    drop(s);
    drop(run.loop_device);
    if let Some(d) = &run.snapshot_dir {
        let _ = rm_rf(d, physical | RemoveFlags::SUBVOLUME);
    }
    if let Some(d) = &run.rootdir {
        let _ = std::fs::remove_dir(d);
    }
    drop(run.tree_lock);
}

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let terminating = "STOPPING=1\nSTATUS=Terminating...";
    let mut args = match parse_argv(argv) {
        Ok(Some(args)) => args,
        r => {
            let _ = sd_notify(false, terminating);
            return r.map(|_| 0);
        }
    };
    if args.cleanup {
        return do_cleanup(&mut args).map(|()| 0);
    }

    let mut run = RunState::default();
    let mut s = ContainerState::default();
    let r = prepare_and_run(&mut args, &mut run, &mut s);

    let restarting = r == Ok(EXIT_FORCE_RESTART);
    let _ = sd_notify(
        false,
        if restarting {
            "STOPPING=1\nSTATUS=Restarting..."
        } else {
            terminating
        },
    );
    finish(args, run, s);
    r
}
