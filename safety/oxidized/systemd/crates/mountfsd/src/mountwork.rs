//! systemd-mountwork: `src/mountfsd/mountwork.c`. Serves the clients of systemd-mountfsd, which starts it.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{OFlag, openat};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use nix::sys::stat::{FileStat, Mode, SFlag, fchmod, fstat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, pipe2, unlinkat};
use sd_basic::chase::{ChaseFlags, chase, chaseat};
use sd_basic::env_util::{secure_getenv, secure_getenv_bool};
use sd_basic::errno::errno_is_privilege;
use sd_basic::escape::shell_escape;
use sd_basic::fd_util::{XAT_FDROOT, fd_get_path, fd_verify_safe_flags, fd_verify_safe_flags_full};
use sd_basic::fs_util::{open_mkdir_at, rename_noreplace};
use sd_basic::gpt::{PartitionDesignator, partition_mountpoints};
use sd_basic::image_policy::{
    IMAGE_POLICY_ALLOW, IMAGE_POLICY_SYSEXT_STRICT, ImagePolicy, image_policy_from_string,
    image_policy_intersect, image_policy_to_string,
};
use sd_basic::log::LOG_DEBUG;
use sd_basic::missing_syscall::{MountAttr, mount_setattr};
use sd_basic::mount_options::MountOptions;
use sd_basic::mount_util::open_tree_try_drop_idmap;
use sd_basic::namespace_util::{
    NamespaceFds, NamespaceType, fd_is_namespace, is_our_namespace, pidref_namespace_open_by_type,
    userns_acquire,
};
use sd_basic::os_util::ImageClass;
use sd_basic::path_util::{filename_is_valid, path_join, path_startswith};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, namespace_fork, pidref_wait_for_terminate_and_check,
    read_errno, report_errno_and_exit,
};
use sd_basic::socket_util::{receive_one_fd, send_one_fd};
use sd_basic::stat_util::{
    StatxRequest, fd_verify_regular_or_block, stat_inode_same, stat_verify_directory,
    statx_inode_same, statx_mount_same, statx_verify_directory, xstatx_full,
};
use sd_basic::string_table;
use sd_basic::tmpfile_util::tempfn_random;
use sd_basic::uid_classification::{
    FOREIGN_UID_MIN, gid_is_foreign, uid_is_foreign, uid_is_transient,
};
use sd_basic::uid_range::{
    UidRange, UidRangeUsernsMode, uid_range_equal, uid_range_is_empty,
    uid_range_load_userns_by_fd_full,
};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field,
    log_warning_errno,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_daemon_shared::bus_polkit::{varlink_has_polkit_action, varlink_verify_polkit_async_full};
use sd_daemon_shared::worker::worker_run;
use sd_daemon_shared::{Daemon, LinkState, VarlinkLink, application};
use sd_dissect::dissect_image::{
    DissectImageFlags as D, VeritySettings, dissect_loop_device, dissected_image_decrypt,
    dissected_image_guess_verity_roothash, dissected_image_load_verity_sig_partition,
    dissected_image_mount, dissected_partition_fstype, get_common_dissect_directory,
};
use sd_dissect::loop_util::{LO_FLAGS_PARTSCAN, loop_device_make, loop_device_relinquish};
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_add_mount, nsresource_connect};
use sd_machine_shared::discover_image::image_search_path;
use sd_shared::main_func::{log_setup, main_function};
use sd_varlink::interfaces::varlink_io_systemd_mount_file_system::VL_INTERFACE_IO_SYSTEMD_MOUNT_FILE_SYSTEM;
use sd_varlink::json::{
    Builder, DispatchFlags, MANDATORY, STRICT, Value, VariantType, dispatch_access_mode,
    dispatch_bool, dispatch_enum, dispatch_filename, dispatch_string, dispatch_tristate,
    dispatch_uint32, dispatch_unbase64, dispatch_unhex, json_log,
};
use sd_varlink::varlink_util::{varlink_get_peer_pidref, varlink_server_new};
use sd_varlink::{MethodFlags, MethodFn, ServerFlags, dispatch_table};

struct Context {
    daemon: Daemon<Self>,
}

application!(Context, daemon);

type Link = VarlinkLink<Context>;

/// Upstream's default for this compile time option.
const DEFAULT_MOUNTFSD_TRUSTED_DIRECTORIES: bool = false;

/// No descriptor was passed for this parameter.
const NO_FD: u32 = u32::MAX;

/// For images that nobody vouches for: only what is signed.
const IMAGE_POLICY_UNTRUSTED: ImagePolicy = IMAGE_POLICY_SYSEXT_STRICT;

fn refuse(flags: DispatchFlags, e: Errno, message: &str) -> Result {
    json_log(flags, format_args!("{message}"));
    Err(e)
}

fn json_dispatch_image_options(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    options: &mut Option<MountOptions>,
) -> Result {
    let object = match v {
        Value::Null => {
            *options = None;
            return Ok(());
        }
        Value::Object(object) => object,
        _ => {
            return refuse(
                flags,
                Errno::EINVAL,
                &format!("JSON field '{name}' is not an object."),
            );
        }
    };
    let mut found: Option<MountOptions> = None;
    for (k, e) in object {
        let Some(pd) = PartitionDesignator::from_string(k) else {
            return refuse(
                flags,
                Errno::EINVAL,
                &format!("Invalid partition designator '{k}'."),
            );
        };
        let Some(s) = e.as_str() else {
            let message = format!("Mount option for partition '{k}' is not a string.");
            return refuse(flags, Errno::EINVAL, &message);
        };
        found.get_or_insert_default().set(pd, Some(s.to_owned()));
    }
    *options = found;
    Ok(())
}

fn json_dispatch_image_policy(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    policy: &mut Option<ImagePolicy>,
) -> Result {
    *policy = match v {
        Value::Null => None,
        Value::String(s) => match image_policy_from_string(s, false) {
            Ok(q) => Some(q),
            Err(e) => {
                return refuse(
                    flags,
                    e,
                    &format!("JSON field '{name}' is not a valid image policy."),
                );
            }
        },
        _ => {
            return refuse(
                flags,
                Errno::EINVAL,
                &format!("JSON field '{name}' is not a string."),
            );
        }
    };
    Ok(())
}

struct MountImageParameters {
    image_fd_idx: u32,
    userns_fd_idx: u32,
    read_only: Option<bool>,
    growfs: Option<bool>,
    password: Option<String>,
    image_policy: Option<ImagePolicy>,
    options: Option<MountOptions>,
    relax_extension_release_check: bool,
    verity_sharing: bool,
    verity_root_hash: Vec<u8>,
    verity_root_hash_sig: Vec<u8>,
    verity_data_fd_idx: u32,
}

impl Drop for MountImageParameters {
    fn drop(&mut self) {
        if let Some(p) = self.password.take() {
            sd_basic::memory_util::explicit_bzero_safe(&mut p.into_bytes());
        }
    }
}

/// Only regular files and block devices. A descriptor that cannot write makes it a read-only mount.
fn validate_image_fd(fd: BorrowedFd<'_>, p: &mut MountImageParameters) -> Result {
    fd_verify_regular_or_block(fd)?;
    let fl = fd_verify_safe_flags_full(fd, OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Image file descriptor has unsafe flags set"))?;
    match fl & OFlag::O_ACCMODE {
        OFlag::O_RDONLY => p.read_only = Some(true),
        OFlag::O_RDWR => (),
        _ => return Err(Errno::EBADF),
    }
    Ok(())
}

/// Whether the file is right in one of the directories for images, which only root can write to.
fn verify_trusted_image_fd_by_path(fd: BorrowedFd<'_>) -> Result<bool> {
    match secure_getenv_bool("SYSTEMD_MOUNTFSD_TRUSTED_DIRECTORIES") {
        Ok(true) => (),
        Ok(false) => {
            log_debug!(
                "Trusted directory mechanism disabled via $SYSTEMD_MOUNTFSD_TRUSTED_DIRECTORIES environment variable."
            );
            return Ok(false);
        }
        Err(Errno::ENXIO) => {
            if !DEFAULT_MOUNTFSD_TRUSTED_DIRECTORIES {
                log_debug!("Trusted directory mechanism disabled at compile time.");
                return Ok(false);
            }
        }
        Err(e) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Failed to parse $SYSTEMD_MOUNTFSD_TRUSTED_DIRECTORIES environment variable, not trusting any image."
            );
            return Ok(false);
        }
    }

    let p = fd_get_path(fd)
        .map_err(|e| log_debug_errno!(e, "Failed to get path of passed image file descriptor"))?;
    let sta = fstat(fd)
        .map_err(|e| log_debug_errno!(e, "Failed to stat() passed image file descriptor"))?;
    if SFlag::from_bits_truncate(sta.st_mode & libc::S_IFMT) != SFlag::S_IFREG {
        log_debug!("Image '{p}' is not a regular file, hence skipping trusted directory check.");
        return Ok(false);
    }
    log_debug!("Checking if image '{p}' is in trusted directories.");

    let flags = ChaseFlags::SAFE | ChaseFlags::TRIGGER_AUTOFS;
    for class in [
        ImageClass::Machine,
        ImageClass::Portable,
        ImageClass::Sysext,
        ImageClass::Confext,
    ] {
        for s in image_search_path(class) {
            let dir = match chase(s, None, flags) {
                Ok(dir) => dir,
                Err(Errno::ENOENT) => continue,
                Err(e) => {
                    log_warning_errno!(e, "Failed to resolve search path '{s}', ignoring");
                    continue;
                }
            };
            // Neither the directory itself, nor anything further down.
            let Some(e) = path_startswith(&p, &dir.path).map(|e| e.trim_start_matches('/')) else {
                continue;
            };
            if !filename_is_valid(e) {
                continue;
            }
            let dir_fd = dir.fd.ok_or(Errno::ENOENT)?;
            let inode_fd = chaseat(XAT_FDROOT, dir_fd.as_fd(), e, flags)
                .and_then(|c| c.fd.ok_or(Errno::ENOENT))
                .map_err(|r| {
                    log_error_errno!(
                        r,
                        "Couldn't verify that specified image '{p}' is in search path '{s}'"
                    )
                })?;
            let stb = fstat(&inode_fd)
                .map_err(|r| log_error_errno!(r, "Failed to stat image file '{}/{e}'", dir.path))?;
            if stat_inode_same(&sta, &stb) {
                log_debug!("Image '{p}' is *in* trusted directories.");
                return Ok(true);
            }
        }
    }
    log_debug!("Image '{p}' is *not* in trusted directories.");
    Ok(false)
}

/// The policy of the client can only take away from what is allowed.
fn determine_image_policy(
    trusted: bool,
    client_policy: Option<&ImagePolicy>,
) -> Result<ImagePolicy> {
    let (envvar, default_policy) = if trusted {
        ("SYSTEMD_MOUNTFSD_IMAGE_POLICY_TRUSTED", IMAGE_POLICY_ALLOW)
    } else {
        (
            "SYSTEMD_MOUNTFSD_IMAGE_POLICY_UNTRUSTED",
            IMAGE_POLICY_UNTRUSTED,
        )
    };
    let default_policy = match secure_getenv(envvar) {
        Some(e) => image_policy_from_string(&e, false).map_err(|e| {
            log_error_errno!(e, "Failed to parse image policy supplied via ${envvar}")
        })?,
        None => default_policy,
    };
    let policy = image_policy_intersect(Some(&default_policy), client_policy)?;
    log_debug!(
        "Using image policy: {}",
        image_policy_to_string(Some(&policy), true)
    );
    Ok(policy)
}

/// Our own user namespace is the same as none.
fn validate_userns(link: &Link, userns_fd: Option<OwnedFd>) -> Result<Option<OwnedFd>> {
    let Some(userns_fd) = userns_fd else {
        return Ok(None);
    };
    fd_verify_safe_flags(userns_fd.as_fd())
        .map_err(|e| log_debug_errno!(e, "User namespace file descriptor has unsafe flags set"))?;
    if !fd_is_namespace(userns_fd.as_fd(), Some(NamespaceType::User))? {
        link.error_invalid_parameter_name("userNamespaceFileDescriptor")?;
    }
    let is_ours = is_our_namespace(userns_fd.as_fd(), NamespaceType::User).map_err(|e| {
        log_full_errno_field!(
            LOG_DEBUG,
            e,
            "Failed to determine if user namespace provided by client is our own."
        )
    })?;
    if is_ours {
        log_debug!("User namespace provided by client is our own.");
        return Ok(None);
    }
    Ok(Some(userns_fd))
}

fn mount_options_to_polkit_details(options: Option<&MountOptions>) -> String {
    let options = options
        .into_iter()
        .flat_map(MountOptions::iter)
        .filter(|(_, o)| !o.is_empty());
    let options: Vec<_> = options
        .map(|(d, o)| format!("{}:{}", d.as_str(), shell_escape(o, ":")))
        .collect();
    options.join(",")
}

/// A descriptor that the client passed along, `None` if it did not.
fn peek_fd(link: &Link, idx: u32, what: &str) -> Result<Option<OwnedFd>> {
    if idx == NO_FD {
        return Ok(None);
    }
    link.peek_dup_fd(idx as usize)
        .map(Some)
        .map_err(|e| log_debug_errno!(e, "Failed to peek {what} fd from client"))
}

fn error(link: &Link, id: &str) -> Result {
    link.error(&format!("io.systemd.MountFileSystem.{id}"), Value::Null)
}

fn error_bad_flags(link: &Link, parameter: &str) -> Errno {
    let id = "io.systemd.MountFileSystem.BadFileDescriptorFlags";
    link.error(id, Builder::new().string("parameter", parameter))
        .err()
        .unwrap_or(Errno::EREMOTEIO)
}

/// Asks polkit. False if the method will be called again.
fn verify_polkit(
    c: &mut Context,
    link: &Link,
    action: &str,
    details: &[(&str, &str)],
    flags: PolkitFlags,
) -> Result<bool> {
    let action = format!("io.systemd.mount-file-system.{action}");
    Ok(varlink_verify_polkit_async_full(c, link, None, &action, details, None, flags)?.is_some())
}

/// Whether the client may use an image that nobody vouches for. Without polkit it may not.
enum Untrusted {
    Allowed,
    /// The client was told so already.
    Denied,
    /// The method will be called again.
    Asked,
}

fn verify_untrusted(
    c: &mut Context,
    link: &Link,
    action: &str,
    details: &[(&str, &str)],
) -> Result<Untrusted> {
    match verify_polkit(c, link, action, details, PolkitFlags::empty()) {
        Ok(true) => Ok(Untrusted::Allowed),
        Ok(false) => Ok(Untrusted::Asked),
        Err(e) if errno_is_privilege(e) => Ok(Untrusted::Denied),
        Err(e) => Err(e),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one method of upstream's, whose order of checks matters: polkit is asked in the middle, and then all of it runs again"
)]
fn vl_method_mount_image(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    // There may be a password in it.
    link.set_input_sensitive();
    let mut p = MountImageParameters {
        image_fd_idx: NO_FD,
        userns_fd_idx: NO_FD,
        read_only: None,
        growfs: None,
        password: None,
        image_policy: None,
        options: None,
        relax_extension_release_check: false,
        verity_sharing: false,
        verity_root_hash: Vec::new(),
        verity_root_hash_sig: Vec::new(),
        verity_data_fd_idx: NO_FD,
    };
    link.dispatch(
        parameters,
        dispatch_table! { MountImageParameters;
            "imageFileDescriptor",            VariantType::Unsigned, dispatch_uint32,             image_fd_idx,                  MANDATORY;
            "userNamespaceFileDescriptor",    VariantType::Unsigned, dispatch_uint32,             userns_fd_idx,                 0;
            "readOnly",                       VariantType::Boolean,  dispatch_tristate,           read_only,                     0;
            "growFileSystems",                VariantType::Boolean,  dispatch_tristate,           growfs,                        0;
            "password",                       VariantType::String,   dispatch_string,             password,                      0;
            "imagePolicy",                    VariantType::String,   json_dispatch_image_policy,  image_policy,                  0;
            "mountOptions",                   VariantType::Object,   json_dispatch_image_options, options,                       0;
            "relaxExtensionReleaseChecks",    VariantType::Boolean,  dispatch_bool,               relax_extension_release_check, 0;
            "veritySharing",                  VariantType::Boolean,  dispatch_bool,               verity_sharing,                0;
            "verityDataFileDescriptor",       VariantType::Unsigned, dispatch_uint32,             verity_data_fd_idx,            0;
            "verityRootHash",                 VariantType::String,   dispatch_unhex,              verity_root_hash,              0;
            "verityRootHashSignature",        VariantType::String,   dispatch_unbase64,           verity_root_hash_sig,          0;
            "allowInteractiveAuthentication", VariantType::Boolean;
        },
        &mut p,
    )?;

    // Hashes and their root come together, and a signature needs the latter.
    if (p.verity_data_fd_idx != NO_FD) == p.verity_root_hash.is_empty() {
        return link.error_invalid_parameter_name("verityDataFileDescriptor");
    }
    if !p.verity_root_hash_sig.is_empty() && p.verity_root_hash.is_empty() {
        return link.error_invalid_parameter_name("verityRootHashSignature");
    }

    let image_fd = peek_fd(link, p.image_fd_idx, "image")?.ok_or(Errno::EBADF)?;
    let userns_fd = peek_fd(link, p.userns_fd_idx, "user namespace")?;
    validate_image_fd(image_fd.as_fd(), &mut p).map_err(|e| {
        if e == Errno::EREMOTEIO {
            error_bad_flags(link, "imageFileDescriptor")
        } else {
            e
        }
    })?;
    let userns_fd = validate_userns(link, userns_fd)?;

    // Mount options can switch off ACLs or SELinux, so with them no image is trusted.
    let image_is_trusted =
        p.options.is_none() && verify_trusted_image_fd_by_path(image_fd.as_fd())?;

    let mut verity = VeritySettings::default();
    let verity_data_fd = peek_fd(link, p.verity_data_fd_idx, "verity data")?;
    if let Some(fd) = &verity_data_fd {
        fd_verify_safe_flags(fd.as_fd())
            .map_err(|e| log_debug_errno!(e, "Verity data file descriptor has unsafe flags set"))?;
        verity.data_path = Some(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        verity.designator = Some(PartitionDesignator::Root);
        verity.root_hash = std::mem::take(&mut p.verity_root_hash);
        verity.root_hash_sig = std::mem::take(&mut p.verity_root_hash_sig);
    }

    let read_only = p.read_only == Some(true);
    // So that the rules can decide by the options.
    let mount_options_concat = mount_options_to_polkit_details(p.options.as_ref());
    let mut details = vec![("read_only", if read_only { "1" } else { "0" })];
    if !mount_options_concat.is_empty() {
        details.push(("mount_options", &mount_options_concat));
    }
    // Without polkit images that are authenticated may be mounted in a private user namespace, but not in ours.
    let (polkit_action, polkit_untrusted_action, polkit_flags) = if userns_fd.is_none() {
        ("mount-image", "mount-untrusted-image", PolkitFlags::empty())
    } else {
        (
            "mount-image-privately",
            "mount-untrusted-image-privately",
            PolkitFlags::DEFAULT_ALLOW,
        )
    };
    let action = if p.options.is_some() {
        polkit_untrusted_action
    } else {
        polkit_action
    };
    if !verify_polkit(c, link, action, &details, polkit_flags)? {
        return Ok(());
    }

    // It is not for us but for the client, which may not be able to make it.
    get_common_dissect_directory()?;

    let loop_device = loop_device_make(
        image_fd.as_fd(),
        read_only.then_some(OFlag::O_RDONLY),
        0,
        u64::MAX,
        u32::MAX,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_EX,
    )?;

    // The image can be a bare file system. That needs more privileges, as it is "unprotected" to the policy.
    let mut dissect_flags = D::DISCARD_ANY
        | D::FSCK
        | D::ADD_PARTITION_DEVICES
        | D::PIN_PARTITION_DEVICES
        | D::NO_PARTITION_TABLE
        | D::ALLOW_USERSPACE_VERITY;
    dissect_flags.set(D::READ_ONLY, read_only);
    dissect_flags.set(D::GROWFS, p.growfs != Some(false));
    dissect_flags.set(D::VERITY_SHARE, p.verity_sharing);
    dissect_flags.set(D::RELAX_EXTENSION_CHECK, p.relax_extension_release_check);

    let untrusted_action = format!("io.systemd.mount-file-system.{polkit_untrusted_action}");
    let mut have_untrusted_action =
        varlink_has_polkit_action(c, link, &untrusted_action, &details).is_some();

    let mut di = loop {
        let use_policy = determine_image_policy(
            image_is_trusted || have_untrusted_action,
            p.image_policy.as_ref(),
        )?;
        let r = dissect_loop_device(
            &loop_device,
            Some(&verity),
            p.options.as_ref(),
            Some(&use_policy),
            None,
            dissect_flags,
        );
        match r {
            Ok(di) => break di,
            Err(Errno::ENOPKG) => return error(link, "IncompatibleImage"),
            Err(Errno::ENOTUNIQ) => return error(link, "MultipleRootPartitionsFound"),
            Err(Errno::ENXIO) => return error(link, "RootPartitionNotFound"),
            Err(Errno::ERFKILL) => {
                if !have_untrusted_action {
                    log_debug!(
                        "Denied by image policy. Trying a stronger polkit authentication before continuing."
                    );
                    match verify_untrusted(c, link, polkit_untrusted_action, &details)? {
                        Untrusted::Asked => return Ok(()),
                        Untrusted::Allowed => {
                            log_debug!(
                                "Denied by image policy, retrying after polkit authentication."
                            );
                            have_untrusted_action = true;
                            continue;
                        }
                        Untrusted::Denied => (),
                    }
                }
                return error(link, "DeniedByImagePolicy");
            }
            Err(e) => return Err(e),
        }
    };

    dissected_image_load_verity_sig_partition(&mut di, loop_device.fd(), &mut verity)?;
    dissected_image_guess_verity_roothash(&mut di, &mut verity)?;

    let use_policy = loop {
        let use_policy = determine_image_policy(
            image_is_trusted || have_untrusted_action,
            p.image_policy.as_ref(),
        )?;
        let r = dissected_image_decrypt(
            &mut di,
            None,
            p.password.as_deref(),
            Some(&verity),
            Some(&use_policy),
            dissect_flags,
        );
        match r {
            Ok(_) => break use_policy,
            // Nobody that we know of has signed it.
            Err(Errno::EDESTADDRREQ) => {
                if !have_untrusted_action {
                    log_debug!(
                        "Missing verity key in kernel and userspace. Trying a stronger polkit authentication before continuing."
                    );
                    match verify_untrusted(c, link, polkit_untrusted_action, &details)? {
                        Untrusted::Asked => return Ok(()),
                        Untrusted::Allowed => {
                            log_debug!(
                                "Missing verity key in kernel and userspace, retrying after polkit authentication."
                            );
                            have_untrusted_action = true;
                            continue;
                        }
                        Untrusted::Denied => (),
                    }
                }
                return error(link, "KeyNotFound");
            }
            // The device mapper does not say what is wrong. At least the client learns that it is about verity.
            Err(Errno::EBUSY) => return error(link, "VerityFailure"),
            Err(e) => return Err(e),
        }
    };

    let userns_fd = userns_fd.as_ref().map(OwnedFd::as_fd);
    dissected_image_mount(
        &mut di,
        None,
        UID_INVALID,
        UID_INVALID,
        userns_fd,
        dissect_flags,
    )?;

    let mut partitions = Vec::new();
    let mut nsresource_link = None;
    for d in PartitionDesignator::ALL.iter().copied() {
        let pp = di.partition_mut(d);
        if !pp.found {
            continue;
        }
        let Some(fsmount_fd) = pp.fsmount_fd.take() else {
            continue;
        };
        if userns_fd.is_some() {
            if nsresource_link.is_none() {
                nsresource_link = Some(nsresource_connect()?);
            }
            nsresource_add_mount(nsresource_link.as_mut(), userns_fd, fsmount_fd.as_fd())?;
        }
        let fd_idx = link.push_fd(fsmount_fd)?;

        let partno = pp.partno.unwrap_or(0);
        partitions.push(
            Builder::new()
                .enumeration("designator", d.as_str())
                .boolean("writable", pp.rw)
                .boolean("growFileSystem", pp.growfs)
                .unsigned_non_zero("partitionNumber", partno)
                .string_non_empty("architecture", pp.architecture.map(|a| a.as_str()))
                .pair_condition(
                    !pp.uuid.is_null(),
                    "partitionUuid",
                    sd_varlink::json::uuid(&pp.uuid.bytes),
                )
                .string("fileSystemType", dissected_partition_fstype(pp))
                .pair_condition(
                    pp.label.is_some(),
                    "partitionLabel",
                    pp.label.clone().unwrap_or_default(),
                )
                .unsigned("size", pp.size)
                .unsigned("offset", pp.offset)
                .unsigned("mountFileDescriptor", fd_idx as u64)
                .strv_non_empty("mountPoint", partition_mountpoints(d))
                .build(),
        );
    }

    loop_device_relinquish(&loop_device);

    let partitions = if partitions.is_empty() {
        Value::Null
    } else {
        Value::from(partitions)
    };
    link.reply(
        Builder::new()
            .pair("partitions", partitions)
            .boolean("singleFileSystem", di.single_file_system)
            .string(
                "imagePolicy",
                image_policy_to_string(Some(&use_policy), true).as_str(),
            )
            .unsigned("imageSize", di.image_size)
            .unsigned("sectorSize", di.sector_size)
            .string_non_empty("imageName", di.image_name.as_deref())
            .pair_condition(
                !di.image_uuid.is_null(),
                "imageUuid",
                sd_varlink::json::uuid(&di.image_uuid.bytes),
            ),
    )
}

string_table! {
    pub enum MountMapMode {
        /// Depends on the owner of the directory.
        Auto = "auto",
        /// The user of the client becomes root in the namespace, there are no others.
        Root = "root",
        /// The foreign UID range becomes that of the namespace.
        Foreign = "foreign",
        Identity = "identity",
    }
}

/// Who a directory belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectoryOwnership {
    /// To root, who is the client.
    RootPeer,
    /// To root, who is not the client.
    Root,
    Peer,
    ForeignRange,
    Other,
}

fn default_mount_map_mode(ownership: DirectoryOwnership) -> MountMapMode {
    match ownership {
        DirectoryOwnership::Peer => MountMapMode::Root,
        DirectoryOwnership::ForeignRange => MountMapMode::Foreign,
        DirectoryOwnership::RootPeer | DirectoryOwnership::Root | DirectoryOwnership::Other => {
            MountMapMode::Identity
        }
    }
}

fn dispatch_mount_directory_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut Option<MountMapMode>,
) -> Result {
    dispatch_enum(name, v, flags, mode, MountMapMode::from_string)
}

fn statx_directory(fd: BorrowedFd<'_>, mandatory_mask: u32) -> Result<libc::statx> {
    let request = StatxRequest {
        mandatory_mask,
        mandatory_attributes: libc::STATX_ATTR_MOUNT_ROOT as u64,
        mnt_id_best: true,
        ..Default::default()
    };
    Ok(xstatx_full(fd, "", libc::AT_EMPTY_PATH, request)?.0)
}

/// Finds out who the directory belongs to, and its UID.
///
/// A descriptor of a file says what its owner may do with it. One of a directory does not, as these are always opened for
/// reading. So the directory has to belong to the client, or to the foreign UID range below a directory of the client.
fn validate_directory_fd(
    fd: BorrowedFd<'_>,
    path: &str,
    peer_uid: libc::uid_t,
) -> Result<(DirectoryOwnership, libc::uid_t)> {
    let mut stx = statx_directory(fd, libc::STATX_TYPE | libc::STATX_UID | libc::STATX_INO)
        .map_err(|e| log_debug_errno!(e, "Failed to statx() directory fd"))?;
    statx_verify_directory(&stx)?;
    fd_verify_safe_flags_full(fd, OFlag::O_DIRECTORY | OFlag::O_PATH)
        .map_err(|e| log_debug_errno!(e, "Directory file descriptor has unsafe flags set"))?;

    if stx.stx_uid == 0 {
        if peer_uid == 0 {
            log_debug!(
                "Directory file descriptor points to root owned directory ({path}), who is also the peer."
            );
            return Ok((DirectoryOwnership::RootPeer, stx.stx_uid));
        }
        log_debug!("Directory file descriptor points to root owned directory ({path}).");
        return Ok((DirectoryOwnership::Root, stx.stx_uid));
    }
    if stx.stx_uid == peer_uid {
        log_debug!("Directory file descriptor points to peer owned directory ({path}).");
        return Ok((DirectoryOwnership::Peer, stx.stx_uid));
    }

    let mut parent_fd: Option<OwnedFd> = None;
    for _ in 0..16 {
        let other = Ok((DirectoryOwnership::Other, stx.stx_uid));
        if stx.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0 {
            log_debug!("Directory is a mount point, not checking for parent's ownership.");
            return other;
        }
        if !uid_is_foreign(stx.stx_uid) || !gid_is_foreign(stx.stx_gid) {
            log_debug!(
                "Directory file descriptor points to directory which itself or its parents is neither owned by foreign UID range nor by the user."
            );
            return other;
        }
        // For root it does not matter who owns the parents.
        if peer_uid == 0 {
            log_debug!(
                "Directory referenced by file descriptor is owned by foreign UID range, and peer is root."
            );
            return Ok((DirectoryOwnership::ForeignRange, stx.stx_uid));
        }

        let from = parent_fd.as_ref().map_or(fd, OwnedFd::as_fd);
        let new_parent_fd = openat(
            from,
            "..",
            OFlag::O_DIRECTORY | OFlag::O_PATH | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to open parent directory of directory file descriptor"
            )
        })?;
        let new_stx = statx_directory(new_parent_fd.as_fd(), libc::STATX_UID | libc::STATX_INO)
            .map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to statx() parent directory of directory file descriptor"
                )
            })?;
        if statx_inode_same(&stx, &new_stx) {
            log_debug!(
                "Directory file descriptor is owned by foreign UID range, but didn't find parent directory that is owned by peer among ancestors."
            );
            return other;
        }
        // Mounts may be moved around while we look, so the attribute is not enough.
        if !statx_mount_same(&stx, &new_stx)
            .map_err(|e| log_debug_errno!(e, "Failed to compare mount IDs"))?
        {
            log_debug!("Won't cross mount boundaries, not checking for parent's ownership.");
            return other;
        }
        if new_stx.stx_uid == peer_uid {
            log_debug!(
                "Directory file descriptor is owned by foreign UID range, and ancestor is owned by peer."
            );
            return Ok((DirectoryOwnership::ForeignRange, stx.stx_uid));
        }
        parent_fd = Some(new_parent_fd);
        stx = new_stx;
    }
    log_debug!("Failed to find peer owned parent directory after 16 levels, refusing.");
    Ok((DirectoryOwnership::Other, stx.stx_uid))
}

/// `open_tree()` refuses directories of other mount namespaces. If that is where the client is a child has to do it there.
fn open_tree_try_drop_idmap_harder(
    link: &Link,
    directory_fd: BorrowedFd<'_>,
    directory_path: &str,
) -> Result<OwnedFd> {
    let open_tree = || {
        let flags = libc::OPEN_TREE_CLONE
            | libc::OPEN_TREE_CLOEXEC
            | (libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH) as u32;
        open_tree_try_drop_idmap(directory_fd, "", flags)
    };
    let failed = |e: Errno| {
        log_debug_errno!(
            e,
            "Failed to issue open_tree() of provided directory '{directory_path}'"
        )
    };
    match open_tree() {
        Err(Errno::EINVAL) => (),
        r => return r.map_err(failed),
    }

    let (pidref, _) = varlink_get_peer_pidref(link)?;
    let mntns_fd = pidref_namespace_open_by_type(&pidref, NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to open mount namespace of peer"))?;
    let is_ours = is_our_namespace(mntns_fd.as_fd(), NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to check if peer is in same mount namespace"))?;
    if is_ours {
        return Err(failed(Errno::EINVAL));
    }

    let (errno_read, errno_write) =
        pipe2(OFlag::O_CLOEXEC).map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to create socket pair"))?;
    let namespaces = NamespaceFds {
        mntns: Some(mntns_fd.as_fd()),
        ..Default::default()
    };
    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let child = match namespace_fork("(sd-opentreens)", "(sd-opentree)", flags, namespaces)
        .map_err(|e| log_debug_errno!(e, "Failed to fork into peer's mount namespace"))?
    {
        ForkResult::Parent(child) => child,
        ForkResult::Child(_) => {
            let r = open_tree().map_err(failed).and_then(|mount_fd| {
                send_one_fd(theirs.as_fd(), mount_fd.as_fd(), 0)
                    .map_err(|e| log_debug_errno!(e, "Failed to send mount fd"))
            });
            report_errno_and_exit(errno_write.as_fd(), r)
        }
    };
    drop((errno_write, theirs));
    pidref_wait_for_terminate_and_check(Some("(sd-opentreens)"), &child, WaitFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to wait for child"))?;
    read_errno(errno_read.as_fd())?;
    receive_one_fd(ours.as_fd(), libc::MSG_DONTWAIT)
        .map_err(|e| log_debug_errno!(e, "Failed to receive mount fd from child"))
}

/// Where root of the user namespace is. All of its ranges have to be such as nsresourced hands out: first a transient one
/// that belongs to it, then the delegated ones, and at the end maybe the foreign one, which are mapped 1:1.
fn validate_userns_ranges(link: &Link, userns_fd: BorrowedFd<'_>) -> Result<libc::uid_t> {
    const SIZE: u32 = NSRESOURCE_UIDS_64K as u32;
    // Without merging the entries, or those inside and outside would not correspond.
    let load = |mode, what: &str| -> Result<UidRange> {
        uid_range_load_userns_by_fd_full(userns_fd, mode, false)
            .map_err(|e| log_debug_errno!(e, "Failed to load {what} range of provided userns"))
    };
    let uid_outside = load(UidRangeUsernsMode::UidOutside, "outside UID")?;
    let uid_inside = load(UidRangeUsernsMode::UidInside, "inside UID")?;
    let gid_outside = load(UidRangeUsernsMode::GidOutside, "outside GID")?;
    let gid_inside = load(UidRangeUsernsMode::GidInside, "inside GID")?;

    let is_valid = || {
        if !uid_range_equal(&uid_outside, &gid_outside)
            || !uid_range_equal(&uid_inside, &gid_inside)
            || uid_range_is_empty(&uid_outside)
            || uid_outside.entries.len() != uid_inside.entries.len()
        {
            return false;
        }
        let last = uid_outside.entries.len() - 1;
        uid_outside
            .entries
            .iter()
            .zip(&uid_inside.entries)
            .enumerate()
            .all(|(i, (outside, inside))| {
                let known = uid_is_transient(outside.start)
                    || i > 0 && i == last && uid_is_foreign(outside.start);
                known
                    && outside.start & 0xffff == 0
                    && (outside.nr, inside.nr) == (SIZE, SIZE)
                    && inside.start == if i == 0 { 0 } else { outside.start }
            })
    };
    if !is_valid() {
        link.error_invalid_parameter_name("userNamespaceFileDescriptor")?;
    }
    Ok(uid_outside.entries[0].start)
}

struct MountDirectoryParameters {
    mode: Option<MountMapMode>,
    directory_fd_idx: u32,
    userns_fd_idx: u32,
    read_only: Option<bool>,
}

fn vl_method_mount_directory(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let mut p = MountDirectoryParameters {
        mode: None,
        directory_fd_idx: NO_FD,
        userns_fd_idx: NO_FD,
        read_only: None,
    };
    link.dispatch(
        parameters,
        dispatch_table! { MountDirectoryParameters;
            "mode",                           VariantType::String,   dispatch_mount_directory_mode, mode,             0;
            "directoryFileDescriptor",        VariantType::Unsigned, dispatch_uint32,               directory_fd_idx, MANDATORY;
            "userNamespaceFileDescriptor",    VariantType::Unsigned, dispatch_uint32,               userns_fd_idx,    0;
            "readOnly",                       VariantType::Boolean,  dispatch_tristate,             read_only,        0;
            "allowInteractiveAuthentication", VariantType::Boolean;
        },
        &mut p,
    )?;
    let Some(directory_fd) = peek_fd(link, p.directory_fd_idx, "directory")? else {
        return link.error_invalid_parameter_name("directoryFileDescriptor");
    };
    let directory_fd = directory_fd.as_fd();
    let userns_fd = peek_fd(link, p.userns_fd_idx, "user namespace")?;
    let peer_uid = link
        .peer_uid()
        .map_err(|e| log_debug_errno!(e, "Failed to get client UID"))?;
    let directory_path = fd_get_path(directory_fd).unwrap_or_else(|_| "n/a".to_owned());

    let (owned_by, current_owner_uid) =
        validate_directory_fd(directory_fd, &directory_path, peer_uid).map_err(|e| {
            if e == Errno::EREMOTEIO {
                error_bad_flags(link, "directoryFileDescriptor")
            } else {
                e
            }
        })?;
    let userns_fd = validate_userns(link, userns_fd)?;
    let userns_fd = userns_fd.as_ref().map(OwnedFd::as_fd);

    let mode = match p.mode {
        None | Some(MountMapMode::Auto) => default_mount_map_mode(owned_by),
        Some(mode) => mode,
    };
    log_debug!(
        "Mounting '{directory_path}' with mapping mode: {}",
        mode.as_str()
    );

    let read_only = p.read_only == Some(true);
    let details = [
        ("read_only", if read_only { "1" } else { "0" }),
        ("directory", &*directory_path),
    ];
    let (polkit_action, polkit_untrusted_action, polkit_flags) = if userns_fd.is_none() {
        (
            "mount-directory",
            "mount-untrusted-directory",
            PolkitFlags::empty(),
        )
    } else {
        (
            "mount-directory-privately",
            "mount-untrusted-directory-privately",
            PolkitFlags::DEFAULT_ALLOW,
        )
    };
    let trusted_directory = matches!(
        owned_by,
        DirectoryOwnership::RootPeer | DirectoryOwnership::Peer | DirectoryOwnership::ForeignRange
    );
    let (action, flags) = if trusted_directory {
        (polkit_action, polkit_flags)
    } else {
        (polkit_untrusted_action, PolkitFlags::empty())
    };
    if !verify_polkit(c, link, action, &details, flags)? {
        return Ok(());
    }

    get_common_dissect_directory()?;
    let mount_fd = open_tree_try_drop_idmap_harder(link, directory_fd, &directory_path)?;

    // An idmapping of the mount we were given may be gone now, and then we were looking at other owners before. To refuse
    // that is good enough, as homed maps the foreign range 1:1.
    let unmapped_st: FileStat =
        fstat(&mount_fd).map_err(|e| log_debug_errno!(e, "Failed to stat unmapped inode"))?;
    stat_verify_directory(&unmapped_st)?;
    if unmapped_st.st_uid != current_owner_uid {
        log_debug!("Owner UID of mount after clearing ID mapping not the same anymore, refusing.");
        return Err(Errno::EPERM);
    }

    let set_attributes =
        |attr: &MountAttr| mount_setattr(mount_fd.as_fd(), "", libc::AT_EMPTY_PATH as u32, attr);
    if read_only {
        let attr = MountAttr {
            attr_set: libc::MOUNT_ATTR_RDONLY,
            ..Default::default()
        };
        set_attributes(&attr)
            .map_err(|e| log_debug_errno!(e, "Failed to enable read-only mode"))?;
    }
    if mode != MountMapMode::Identity {
        let start = userns_fd.map_or(Ok(0), |fd| validate_userns_ranges(link, fd))?;
        let new_uid_map = if mode == MountMapMode::Root {
            format!("{peer_uid} {start} 1")
        } else {
            format!("{FOREIGN_UID_MIN} {start} {}", 0x10000)
        };
        let idmap_userns_fd = userns_acquire(&new_uid_map, &new_uid_map, true)
            .map_err(|e| log_debug_errno!(e, "Failed to acquire user namespace for id mapping"))?;
        let attr = MountAttr {
            attr_set: libc::MOUNT_ATTR_IDMAP,
            userns_fd: idmap_userns_fd.as_raw_fd() as u64,
            propagation: libc::MS_PRIVATE,
            ..Default::default()
        };
        set_attributes(&attr).map_err(|e| log_debug_errno!(e, "Failed to enable id mapping"))?;
    }
    if userns_fd.is_some() {
        nsresource_add_mount(None, userns_fd, mount_fd.as_fd())?;
    }
    let fd_idx = link.push_fd(mount_fd)?;
    link.reply(Builder::new().unsigned("mountFileDescriptor", fd_idx as u64))
}

struct MakeDirectoryParameters {
    parent_fd_idx: u32,
    name: Option<String>,
    mode: u32,
}

/// Makes a directory that belongs to the foreign UID range.
fn vl_method_make_directory(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const MODE_INVALID: u32 = u32::MAX;
    let mut p = MakeDirectoryParameters {
        parent_fd_idx: NO_FD,
        name: None,
        mode: MODE_INVALID,
    };
    link.dispatch(
        parameters,
        dispatch_table! { MakeDirectoryParameters;
            "parentFileDescriptor",           _,                   dispatch_uint32,      parent_fd_idx, MANDATORY;
            "name",                           VariantType::String, dispatch_filename,    name,          MANDATORY;
            "mode",                           _,                   dispatch_access_mode, mode,          STRICT;
            "allowInteractiveAuthentication", VariantType::Boolean;
        },
        &mut p,
    )?;
    // Never writable for everybody.
    let mode = if p.mode == MODE_INVALID {
        0o700
    } else {
        p.mode & 0o775
    };
    let name = p.name.as_deref().unwrap_or_default();

    let Some(parent_fd) = peek_fd(link, p.parent_fd_idx, "parent directory")? else {
        return link.error_invalid_parameter_name("parentFileDescriptor");
    };
    let peer_uid = link
        .peer_uid()
        .map_err(|e| log_debug_errno!(e, "Failed to get client UID"))?;
    let parent_stat = fstat(&parent_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to fstat parent directory fd"))?;
    stat_verify_directory(&parent_stat)?;
    fd_verify_safe_flags_full(parent_fd.as_fd(), OFlag::O_DIRECTORY)
        .map_err(|e| log_debug_errno!(e, "Directory file descriptor has unsafe flags set"))?;

    let new_path = fd_get_path(parent_fd.as_fd()).map_or_else(
        |_| "n/a".to_owned(),
        |parent_path| path_join(&[&parent_path, name]),
    );
    log_debug!("Asked to make directory: {new_path}");
    let (action, flags) = if parent_stat.st_uid == peer_uid {
        ("make-directory", PolkitFlags::DEFAULT_ALLOW)
    } else {
        ("make-directory-untrusted", PolkitFlags::empty())
    };
    if !verify_polkit(c, link, action, &[("directory", &new_path)], flags)? {
        return Ok(());
    }

    let t = tempfn_random(name, Some("mountfsd"))?;
    let parent = parent_fd.as_fd();
    let fd = open_mkdir_at(parent, &t, OFlag::O_CLOEXEC, mode)?;
    let set_up = || {
        // The umask may have taken something away.
        fchmod(&fd, Mode::from_bits_truncate(mode))?;
        fchown(
            &fd,
            Some(Uid::from_raw(FOREIGN_UID_MIN)),
            Some(Gid::from_raw(FOREIGN_UID_MIN)),
        )?;
        rename_noreplace(parent, &t, parent, name)
    };
    if let Err(e) = set_up() {
        let _ = unlinkat(parent, t.as_str(), UnlinkatFlags::RemoveDir);
        return Err(e);
    }
    let fd_idx = link.push_fd(fd).inspect_err(|_| {
        let _ = unlinkat(parent, name, UnlinkatFlags::RemoveDir);
    })?;
    link.reply(Builder::new().unsigned("directoryFileDescriptor", fd_idx as u64))
}

const METHODS: &[(&str, MethodFn<Context, LinkState<()>>)] = &[
    (
        "io.systemd.MountFileSystem.MountImage",
        vl_method_mount_image,
    ),
    (
        "io.systemd.MountFileSystem.MountDirectory",
        vl_method_mount_directory,
    ),
    (
        "io.systemd.MountFileSystem.MakeDirectory",
        vl_method_make_directory,
    ),
];

fn run(_: Vec<OsString>) -> Result<i32> {
    log_setup();
    worker_run("systemd-mountwork", "MOUNTFS_FIXED_WORKER", |daemon| {
        let server = varlink_server_new(
            ServerFlags::ALLOW_FD_PASSING_INPUT | ServerFlags::ALLOW_FD_PASSING_OUTPUT,
        );
        server
            .add_interface(&VL_INTERFACE_IO_SYSTEMD_MOUNT_FILE_SYSTEM)
            .map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to add MountFileSystem interface to varlink server"
                )
            })?;
        server
            .bind_method_many(METHODS)
            .map_err(|e| log_error_errno!(e, "Failed to bind methods"))?;
        Ok((Context { daemon }, server))
    })
}

fn main() -> ExitCode {
    main_function(run)
}
