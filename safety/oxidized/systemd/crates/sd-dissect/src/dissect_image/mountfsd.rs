//! The part of dissect-image.c that has systemd-mountfsd do the work, for processes without privileges.
//!
//! The credentials of the present user stay with a connection. All functions that take one open a connection of
//! their own if there is none.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::architecture::Architecture;
use sd_basic::copy::{CopyFlags, copy_tree_at};
use sd_basic::fd_util::{fd_reopen, fd_reopen_condition};
use sd_basic::fstab_util::fstab_filter_options;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::id128::Id128;
use sd_basic::image_policy::{ImagePolicy, image_policy_to_string};
use sd_basic::mount_options::{MountOptions, mount_options_relax_extension_release_checks};
use sd_basic::namespace_util::{NamespaceFds, namespace_enter};
use sd_basic::path_util::{path_extract_directory, path_extract_filename};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_children};
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, Builder, DispatchFlags, Value, VariantType};
use sd_varlink::{Reply, Varlink, error_to_errno};

use super::{
    DissectImageFlags, DissectedImage, DissectedPartition, VeritySettings,
    dissected_image_name_from_path,
};
use crate::nsresource::link;

pub fn mountfsd_connect() -> Result<Varlink> {
    let mut vl = Varlink::connect_address("/run/systemd/io.systemd.MountFileSystem")
        .map_err(|e| log_debug_errno!(e, "Failed to connect to mountfsd"))?;
    vl.set_allow_fd_passing_input(true)
        .map_err(|e| log_debug_errno!(e, "Failed to enable varlink fd passing for read"))?;
    vl.set_allow_fd_passing_output(true)
        .map_err(|e| log_debug_errno!(e, "Failed to enable varlink fd passing for write"))?;
    Ok(vl)
}

fn push(vl: &mut Varlink, fd: BorrowedFd, what: &str) -> Result<u64> {
    let i = vl
        .push_dup_fd(fd)
        .map_err(|e| log_debug_errno!(e, "Failed to push {what} fd into varlink connection"))?;
    Ok(i as u64)
}

/// Like `varlink_call_and_log()`, but the descriptors of the reply are of interest too.
fn call(vl: &mut Varlink, method: &str, parameters: Builder) -> Result<Reply> {
    let method = format!("io.systemd.MountFileSystem.{method}");
    let reply = vl
        .call_full(&method, parameters)
        .map_err(|e| log_error_errno!(e, "Failed to issue {method}() varlink call"))?;
    let Some(id) = &reply.error_id else {
        return Ok(reply);
    };
    let e = error_to_errno(id, &reply.parameters);
    if e == Errno::EBADR {
        log_error_errno_field!(e, "Failed to issue {method}() varlink call: {id}");
    } else {
        log_error_errno!(e, "Failed to issue {method}() varlink call");
    }
    Err(e)
}

struct PartitionFields {
    designator: Option<PartitionDesignator>,
    rw: bool,
    growfs: bool,
    partno: Option<u32>,
    architecture: Option<Architecture>,
    uuid: Id128,
    fstype: Option<String>,
    label: Option<String>,
    size: u64,
    offset: u64,
    fsmount_fd_idx: u32,
}

#[derive(Default)]
struct MountImageReplyParameters {
    partitions: Value,
    single_file_system: bool,
    image_policy: Option<String>,
    image_size: u64,
    sector_size: u32,
    image_uuid: Id128,
}

fn dispatch_partno(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<u32>,
) -> Result {
    let mut n = 0;
    json::dispatch_uint32(name, v, flags, &mut n)?;
    *target = Some(n);
    Ok(())
}

fn dispatch_designator(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<PartitionDesignator>,
) -> Result {
    json::dispatch_enum(name, v, flags, target, PartitionDesignator::from_string)
}

fn dispatch_architecture(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<Architecture>,
) -> Result {
    json::dispatch_enum(name, v, flags, target, Architecture::from_string)
}

/// What mountfsd made of the image. The partitions are mounted already, only not attached anywhere.
fn image_from_reply(mut reply: Reply) -> Result<DissectedImage> {
    static TABLE: &[json::DispatchField<MountImageReplyParameters>] = sd_varlink::dispatch_table! {
        MountImageReplyParameters;
        "partitions", VariantType::Array, json::dispatch_variant, partitions, json::MANDATORY;
        "singleFileSystem", VariantType::Boolean, json::dispatch_bool, single_file_system, 0;
        "imagePolicy", VariantType::String, json::dispatch_string, image_policy, 0;
        "imageSize", _, json::dispatch_uint64, image_size, json::MANDATORY;
        "sectorSize", _, json::dispatch_uint32, sector_size, json::MANDATORY;
        "imageUuid", VariantType::String, json::dispatch_id128, image_uuid, 0;
    };
    static PARTITION_TABLE: &[json::DispatchField<PartitionFields>] = sd_varlink::dispatch_table! { PartitionFields;
        "designator", VariantType::String, dispatch_designator, designator, json::MANDATORY;
        "writable", VariantType::Boolean, json::dispatch_bool, rw, json::MANDATORY;
        "growFileSystem", VariantType::Boolean, json::dispatch_bool, growfs, json::MANDATORY;
        "partitionNumber", _, dispatch_partno, partno, 0;
        "architecture", VariantType::String, dispatch_architecture, architecture, 0;
        "partitionUuid", VariantType::String, json::dispatch_id128, uuid, 0;
        "fileSystemType", VariantType::String, json::dispatch_string, fstype, json::MANDATORY;
        "partitionLabel", VariantType::String, json::dispatch_string, label, 0;
        "size", _, json::dispatch_uint64, size, json::MANDATORY;
        "offset", _, json::dispatch_uint64, offset, json::MANDATORY;
        "mountFileDescriptor", _, json::dispatch_uint32, fsmount_fd_idx, json::MANDATORY;
    };

    let mut p = MountImageReplyParameters::default();
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .map_err(|e| log_debug_errno!(Errno::from(e), "Failed to parse MountImage() reply"))?;
    log_debug!(
        "Effective image policy: {}",
        p.image_policy.as_deref().unwrap_or("(null)")
    );

    let mut m = DissectedImage {
        single_file_system: p.single_file_system,
        image_size: p.image_size,
        sector_size: p.sector_size,
        image_uuid: p.image_uuid,
        ..Default::default()
    };
    let partitions = p
        .partitions
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or_else(|| {
            log_debug!("Partition list is empty.");
            Errno::EBADMSG
        })?;
    for i in partitions {
        let mut pp = PartitionFields {
            designator: None,
            rw: false,
            growfs: false,
            partno: None,
            architecture: None,
            uuid: Id128::NULL,
            fstype: None,
            label: None,
            size: u64::MAX,
            offset: u64::MAX,
            fsmount_fd_idx: u32::MAX,
        };
        json::dispatch(i, PARTITION_TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut pp)
            .map_err(|e| log_debug_errno!(Errno::from(e), "Failed to parse partition data"))?;
        let fsmount_fd = match pp.fsmount_fd_idx {
            u32::MAX => None,
            i => Some(reply.take_fd(i as usize)?),
        };
        let d = pp.designator.ok_or(Errno::EBADMSG)?;
        let slot = m.partition_mut(d);
        if slot.found {
            log_debug!("Duplicate partition data for '{d}'.");
            return Err(Errno::EBADMSG);
        }
        *slot = DissectedPartition {
            found: true,
            rw: pp.rw,
            growfs: pp.growfs,
            partno: pp.partno,
            architecture: pp.architecture,
            uuid: pp.uuid,
            fstype: pp.fstype,
            label: pp.label,
            size: pp.size,
            offset: pp.offset,
            fsmount_fd,
            ..Default::default()
        };
    }
    Ok(m)
}

/// The options per partition, without the one that has a parameter of its own.
fn mount_options_to_json(options: Option<&MountOptions>) -> Result<Option<Value>> {
    const RELAX: &str = "x-systemd.relax-extension-release-check";
    let mut b = Builder::new();
    let mut any = false;
    for (d, o) in options.iter().flat_map(|o| o.iter()) {
        let mut o = o.to_owned();
        if matches!(d, PartitionDesignator::Root | PartitionDesignator::Usr) {
            o = fstab_filter_options(Some(&o), &[RELAX])
                .map_err(|e| log_debug_errno!(e, "Failed to filter mount options"))?
                .filtered;
            if o.is_empty() {
                continue;
            }
        }
        b = b.string(d.as_str(), o.as_str());
        any = true;
    }
    Ok(any.then(|| b.build()))
}

pub fn mountfsd_mount_image_fd(
    vl: Option<&mut Varlink>,
    image_fd: BorrowedFd,
    userns_fd: Option<BorrowedFd>,
    options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    verity: Option<&VeritySettings>,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let mut own = None;
    let vl = link(vl, &mut own, mountfsd_connect)?;

    let read_only = flags.contains(DissectImageFlags::MOUNT_READ_ONLY);
    let mode = if read_only {
        OFlag::O_RDONLY
    } else {
        OFlag::O_RDWR
    };
    let reopen_flags = OFlag::O_CLOEXEC | OFlag::O_NOCTTY | OFlag::O_NONBLOCK | mode;
    let reopened = fd_reopen_condition(image_fd, reopen_flags, OFlag::O_PATH)
        .map_err(|e| log_debug_errno!(e, "Failed to reopen fd"))?;
    let image_fd = reopened.as_ref().map_or(image_fd, |f| f.as_fd());

    let image_idx = push(vl, image_fd, "image")?;
    let userns_idx = userns_fd.map(|fd| push(vl, fd, "image")).transpose()?;
    let verity_data_idx = match verity.and_then(|v| v.data_path.as_deref()) {
        Some(path) => {
            let fd = open(path, OFlag::O_RDONLY | OFlag::O_CLOEXEC, Mode::empty())
                .map_err(|e| log_debug_errno!(e, "Failed to open verity data file '{path}'"))?;
            Some(push(vl, fd.as_fd(), "verity data")?)
        }
        None => None,
    };

    let (root_hash, root_hash_sig) = verity.map_or((&[][..], &[][..]), |v| {
        (v.root_hash.as_slice(), v.root_hash_sig.as_slice())
    });
    let parameters = Builder::new()
        .unsigned("imageFileDescriptor", image_idx)
        .pair_condition(
            userns_idx.is_some(),
            "userNamespaceFileDescriptor",
            userns_idx,
        )
        .boolean("readOnly", read_only)
        .boolean("growFileSystems", flags.contains(DissectImageFlags::GROWFS))
        .pair_condition(
            image_policy.is_some(),
            "imagePolicy",
            image_policy_to_string(image_policy, false),
        )
        .non_null("mountOptions", mount_options_to_json(options)?)
        .boolean(
            "relaxExtensionReleaseChecks",
            mount_options_relax_extension_release_checks(options),
        )
        .boolean(
            "veritySharing",
            flags.contains(DissectImageFlags::VERITY_SHARE),
        )
        .pair_condition(
            verity_data_idx.is_some(),
            "verityDataFileDescriptor",
            verity_data_idx,
        )
        .hex_non_empty("verityRootHash", root_hash)
        .base64_non_empty("verityRootHashSignature", root_hash_sig)
        .boolean(
            "allowInteractiveAuthentication",
            flags.contains(DissectImageFlags::ALLOW_INTERACTIVE_AUTH),
        );
    image_from_reply(call(vl, "MountImage", parameters)?)
}

pub fn mountfsd_mount_image(
    vl: Option<&mut Varlink>,
    path: &str,
    userns_fd: Option<BorrowedFd>,
    options: Option<&MountOptions>,
    image_policy: Option<&ImagePolicy>,
    verity: Option<&VeritySettings>,
    flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let image_fd = open(path, OFlag::O_RDONLY | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open '{path}'"))?;
    let mut m = mountfsd_mount_image_fd(
        vl,
        image_fd.as_fd(),
        userns_fd,
        options,
        image_policy,
        verity,
        flags,
    )?;
    if m.image_name.is_none() {
        m.image_name = dissected_image_name_from_path(path)?;
    }
    Ok(m)
}

#[derive(Default)]
struct FdReply {
    idx: u32,
}

/// Returns a mount that is not attached anywhere.
pub fn mountfsd_mount_directory_fd(
    vl: Option<&mut Varlink>,
    directory_fd: BorrowedFd,
    userns_fd: Option<BorrowedFd>,
    flags: DissectImageFlags,
) -> Result<OwnedFd> {
    static TABLE: &[json::DispatchField<FdReply>] = sd_varlink::dispatch_table! { FdReply;
        "mountFileDescriptor", _, json::dispatch_uint32, idx, json::MANDATORY;
    };

    let mut own = None;
    let vl = link(vl, &mut own, mountfsd_connect)?;
    let directory_idx = push(vl, directory_fd, "directory")?;
    let userns_idx = userns_fd
        .map(|fd| push(vl, fd, "user namespace"))
        .transpose()?;
    let mode = if flags.contains(DissectImageFlags::FOREIGN_UID) {
        "foreign"
    } else if flags.contains(DissectImageFlags::IDENTITY_UID) {
        "identity"
    } else {
        "auto"
    };
    let parameters = Builder::new()
        .unsigned("directoryFileDescriptor", directory_idx)
        .pair_condition(
            userns_idx.is_some(),
            "userNamespaceFileDescriptor",
            userns_idx,
        )
        .boolean(
            "readOnly",
            flags.contains(DissectImageFlags::MOUNT_READ_ONLY),
        )
        .string("mode", mode)
        .boolean(
            "allowInteractiveAuthentication",
            flags.contains(DissectImageFlags::ALLOW_INTERACTIVE_AUTH),
        );
    let mut reply = call(vl, "MountDirectory", parameters)?;

    let mut p = FdReply::default();
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .map_err(|e| log_debug_errno!(Errno::from(e), "Failed to parse MountImage() reply"))?;
    reply
        .take_fd(p.idx as usize)
        .map_err(|e| log_debug_errno!(e, "Failed to take mount fd from Varlink connection"))
}

pub fn mountfsd_mount_directory(
    vl: Option<&mut Varlink>,
    path: &str,
    userns_fd: Option<BorrowedFd>,
    flags: DissectImageFlags,
) -> Result<OwnedFd> {
    let open_flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_PATH;
    let directory_fd = open(path, open_flags, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open '{path}'"))?;
    mountfsd_mount_directory_fd(vl, directory_fd.as_fd(), userns_fd, flags)
}

/// Creates a directory that belongs to the foreign UID range. Without a `mode` it is 0700.
pub fn mountfsd_make_directory_fd(
    vl: Option<&mut Varlink>,
    parent_fd: BorrowedFd,
    name: &str,
    mode: Option<libc::mode_t>,
    flags: DissectImageFlags,
) -> Result<OwnedFd> {
    static TABLE: &[json::DispatchField<FdReply>] = sd_varlink::dispatch_table! { FdReply;
        "directoryFileDescriptor", _, json::dispatch_uint32, idx, json::MANDATORY;
    };

    let mut own = None;
    let vl = link(vl, &mut own, mountfsd_connect)?;
    let parent_idx = push(vl, parent_fd, "parent")?;
    let mode = mode.filter(|m| *m != 0o700);
    let parameters = Builder::new()
        .unsigned("parentFileDescriptor", parent_idx)
        .string("name", name)
        .pair_condition(mode.is_some(), "mode", mode)
        .boolean(
            "allowInteractiveAuthentication",
            flags.contains(DissectImageFlags::ALLOW_INTERACTIVE_AUTH),
        );
    let mut reply = call(vl, "MakeDirectory", parameters)?;

    let mut p = FdReply::default();
    json::dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS,
        &mut p,
    )
    .map_err(|e| log_debug_errno!(Errno::from(e), "Failed to parse MountImage() reply"))?;
    reply
        .take_fd(p.idx as usize)
        .map_err(|e| log_debug_errno!(e, "Failed to take directory fd from Varlink connection"))
}

pub fn mountfsd_make_directory(
    vl: Option<&mut Varlink>,
    path: &str,
    mode: Option<libc::mode_t>,
    flags: DissectImageFlags,
) -> Result<OwnedFd> {
    let parent = path_extract_directory(path)
        .map_err(|e| log_debug_errno!(e, "Failed to extract parent directory from '{path}'"))?;
    let dirname = path_extract_filename(path)
        .map_err(|e| log_debug_errno!(e, "Failed to extract directory name from '{path}'"))?;
    let fd = open(
        parent.as_str(),
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open '{parent}'"))?;
    mountfsd_make_directory_fd(vl, fd.as_fd(), &dirname, mode, flags)
}

/// Runs something in a child in that user namespace. Fails if the child does.
fn in_userns(
    name: &str,
    userns_fd: BorrowedFd,
    fds: &[BorrowedFd],
    f: impl FnOnce() -> Result,
) -> Result {
    let mut except: Vec<_> = fds
        .iter()
        .chain([&userns_fd])
        .map(AsRawFd::as_raw_fd)
        .collect();
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::WAIT
        | ForkFlags::REOPEN_LOG;
    if let ForkResult::Child(_) = pidref_safe_fork_full(name, None, &mut except, flags)? {
        let r = namespace_enter(NamespaceFds {
            userns: Some(userns_fd),
            ..Default::default()
        })
        .map_err(|e| log_debug_errno!(e, "Failed to join user namespace"))
        .and_then(|()| f());
        // SAFETY: ends the child without running what the parent has registered for its own exit.
        unsafe {
            libc::_exit(if r.is_ok() {
                libc::EXIT_SUCCESS
            } else {
                libc::EXIT_FAILURE
            })
        }
    }
    Ok(())
}

/// Copies a tree in the user namespace `userns_fd`, which maps the foreign UID range that both directories belong to.
pub fn copy_tree_at_foreign(
    source_fd: BorrowedFd,
    target_fd: BorrowedFd,
    userns_fd: BorrowedFd,
) -> Result {
    in_userns("copy-tree", userns_fd, &[source_fd, target_fd], || {
        let flags = CopyFlags::HARDLINKS
            | CopyFlags::MERGE_EMPTY
            | CopyFlags::MERGE_APPLY_STAT
            | CopyFlags::SAME_MOUNT
            | CopyFlags::ALL_XATTRS;
        copy_tree_at(source_fd, "", target_fd, "", None, None, flags)
            .map_err(|e| log_debug_errno!(e, "Failed to copy tree"))
    })
}

/// Empties the directory. If that is not possible it is only logged.
pub fn remove_tree_foreign(path: &str, userns_fd: BorrowedFd) -> Result {
    let tree_fd =
        mountfsd_mount_directory(None, path, Some(userns_fd), DissectImageFlags::FOREIGN_UID)?;
    in_userns("rm-tree", userns_fd, &[tree_fd.as_fd()], || {
        let dfd = fd_reopen(tree_fd.as_fd(), OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
            .map_err(|e| log_debug_errno!(e, "Failed to reopen tree fd"))?;
        let flags = RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME | RemoveFlags::CHMOD;
        if let Err(e) = rm_rf_children(dfd, flags, None) {
            log_debug_errno!(
                e,
                "Failed to empty '{path}' directory in foreign UID mode, ignoring"
            );
        }
        Ok(())
    })
}
