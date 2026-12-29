//! src/portable/portable.c: attaching images to the system, and detaching them.

use std::io::BufReader;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use indexmap::{IndexMap, IndexSet};
use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sched::{CloneFlags, setns};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{UnlinkatFlags, faccessat, mkdir, pipe2, unlinkat};
use sd_basic::chase::{
    ChaseFlags, chase_and_openat, chase_and_opendirat_full, chaseat_prefix_root,
};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::copy::{CopyFlags, copy_bytes, copy_file_atomic, copy_tree};
use sd_basic::data_fd_util::copy_data_fd;
use sd_basic::dirent_util::{Dirent, read_entries};
use sd_basic::env_file::{load_env_file_pairs_fd, parse_env_file_fd};
use sd_basic::errno::{errno_is_xattr_absent, strerror};
use sd_basic::escape::xescape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{LONG_LINE_MAX, WriteStringFileFlags, read_line, write_string_file};
use sd_basic::fs_util::symlink_atomic;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::image_policy::{ImagePolicy, image_policy_to_string, image_policy_union};
use sd_basic::install::{
    SearchFlags, UnitFileState, unit_file_exists_full, unit_file_lookup_state,
};
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LogContext};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::namespace_util::detach_mount_namespace_userns;
use sd_basic::os_util::{
    Extension, ImageClass, open_extension_release_at, open_os_release_at, path_extract_image_name,
};
use sd_basic::path_lookup::{
    LookupPaths, LookupPathsFlags, config_directory_generic, lookup_paths_init,
    runtime_directory_generic,
};
use sd_basic::path_util::{
    filename_is_valid, last_path_component, path_equal, path_extract_filename, path_join,
    path_simplify,
};
use sd_basic::pidref::KillOnDrop;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
    read_errno, report_errno_and_exit,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_messages::{SD_MESSAGE_PORTABLE_ATTACHED, SD_MESSAGE_PORTABLE_DETACHED};
use sd_basic::selinux_util::{
    dlopen_libselinux, mac_selinux_create_file_clear, mac_selinux_create_file_prepare_label,
    mac_selinux_use,
};
use sd_basic::socket_util::{receive_one_fd_iov, send_one_fd_iov};
use sd_basic::string_util::string_has_cc;
use sd_basic::strv::{strv_env_pairs_get, strv_find_first_field, strv_split_and_extend};
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, link_tmpfile, mkdtemp_malloc, open_tmpfile_linkable,
};
use sd_basic::uid_classification::uid_is_foreign;
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::vpick::{PICK_FILTER_IMAGE_ANY, PickFlags, PickResult, path_pick};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_struct,
};
use sd_bus::names::{
    BUS_ERROR_NO_MATCHING_UNIT_FILES, BUS_ERROR_NO_SUCH_UNIT, BUS_ERROR_UNIT_EXISTS,
    SD_BUS_ERROR_INVALID_ARGS,
};
use sd_bus::{Bus, BusResult, Error, Variant};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, VeritySettings, copy_tree_at_foreign, dissect_loop_device,
    dissected_image_guess_verity_roothash, dissected_image_load_verity_sig_partition,
    dissected_image_mount, dissected_image_name_from_path, image_policy_new_from_dissected,
    mountfsd_connect, mountfsd_make_directory, mountfsd_mount_directory_fd,
    mountfsd_mount_image_fd, verity_settings_load,
};
use sd_dissect::extension_util::extension_release_validate;
use sd_dissect::loop_util::{LO_FLAGS_PARTSCAN, loop_device_make_by_path_at};
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_allocate_userns};
use sd_machine_shared::discover_image::{
    Image, ImageType, image_find_harder, image_in_search_path,
};
use sd_machine_shared::portable_util::{find_portable_profile, portable_profile_dirs};

/// The first line of our 20-portable.conf says that we created the drop-in, and for which images.
const PORTABLE_DROPIN_MARKER_BEGIN: &str = "# Drop-in created for image '";
const PORTABLE_DROPIN_MARKER_END: &str = "', do not edit.";

const PICK_FLAGS: PickFlags = PickFlags::ARCHITECTURE
    .union(PickFlags::TRIES)
    .union(PickFlags::RESOLVE);

const UID_INVALID: libc::uid_t = libc::uid_t::MAX;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct PortableFlags: u64 {
        // The first three are public API on the bus.
        const RUNTIME = 1 << 0;
        const FORCE_ATTACH = 1 << 1;
        const FORCE_EXTENSION = 1 << 2;
        const PREFER_COPY = 1 << 3;
        const PREFER_SYMLINK = 1 << 4;
        const MIXED_COPY_LINK = 1 << 5;
        const REATTACH = 1 << 6;
        const MASK_PUBLIC = 7;
    }
}

sd_basic::string_table! {
    pub enum PortableChangeType {
        Copy = "copy",
        Symlink = "symlink",
        Unlink = "unlink",
        Write = "write",
        Mkdir = "mkdir",
    }
}

sd_basic::string_table! {
    pub enum PortableState {
        Detached = "detached",
        Attached = "attached",
        AttachedRuntime = "attached-runtime",
        Enabled = "enabled",
        EnabledRuntime = "enabled-runtime",
        Running = "running",
        RunningRuntime = "running-runtime",
    }
}

/// Something that was changed in the file system. Failures are returned, never recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortableChange {
    pub change_type: PortableChangeType,
    pub path: String,
    pub source: Option<String>,
}

/// A unit file or release file of an image.
#[derive(Debug)]
pub struct PortableMetadata {
    pub fd: OwnedFd,
    /// Not known if the file is in a disk image, since there is no path to it outside of the mount namespace it was in.
    pub source: Option<String>,
    /// With several layers, the image that this is from.
    pub image_path: Option<String>,
    /// That of the unit, or the path of a release file.
    pub name: String,
    /// That the unit file has in the image, for the copy.
    pub selinux_label: Option<String>,
}

pub type UnitFiles = IndexMap<String, PortableMetadata>;

fn is_release(name: &str) -> bool {
    name == "/etc/os-release"
        || name.starts_with("/usr/lib/extension-release.d/extension-release.")
        || name.starts_with("/etc/extension-release.d/extension-release.")
}

fn prefix_match(unit: &str, prefix: &str) -> bool {
    // Only complete words.
    unit.strip_prefix(prefix)
        .is_some_and(|p| p.is_empty() || p.starts_with(['-', '.', '@']))
}

fn unit_match(unit: &str, matches: &[String]) -> bool {
    let Some(dot) = unit.rfind('.') else {
        return false;
    };
    matches!(
        &unit[dot..],
        ".service" | ".socket" | ".target" | ".timer" | ".path"
    ) && (matches.is_empty() || matches.iter().any(|i| prefix_match(unit, i)))
}

pub fn portable_metadata_to_sorted(unit_files: &UnitFiles) -> Vec<&PortableMetadata> {
    let mut sorted: Vec<_> = unit_files.values().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    sorted
}

/// Name, label and content in one datagram, the latter as a descriptor that is not in the way of the file system it came from.
fn send_metadata(
    socket_fd: BorrowedFd,
    name: &str,
    selinux_label: Option<&str>,
    fd: BorrowedFd,
) -> Result {
    let data_fd = copy_data_fd(fd)?;
    let iov = [name, selinux_label.unwrap_or_default()]
        .join("\0")
        .into_bytes();
    send_one_fd_iov(socket_fd, Some(data_fd.as_fd()), &iov, 0)
}

fn get_selinux_label(fd: BorrowedFd, name: &str) -> Option<String> {
    if !mac_selinux_use() {
        return None;
    }
    let r = dlopen_libselinux(LOG_DEBUG).and_then(|lib| lib.fgetfilecon(fd));
    r.unwrap_or_else(|e| {
        if !errno_is_xattr_absent(e) {
            log_debug_errno!(
                e,
                "Failed to get SELinux file context from '{name}', ignoring"
            );
        }
        None
    })
}

fn receive_portable_metadata(
    socket_fd: BorrowedFd,
    path: &str,
) -> Result<(Option<PortableMetadata>, UnitFiles)> {
    let mut os_release = None;
    let mut unit_files = UnitFiles::new();
    let mut iov = vec![0; (libc::PATH_MAX + libc::NAME_MAX) as usize + 2];
    loop {
        let (n, fd) = match receive_one_fd_iov(socket_fd, &mut iov, 0) {
            Err(Errno::EIO) => break,
            Err(e) => return Err(log_debug_errno!(e, "Failed to receive item")),
            Ok(r) => r,
        };
        let mut parts = iov[..n].splitn(2, |b| *b == 0);
        let name = parts.next().unwrap_or_default();
        let label = parts.next().unwrap_or_default();
        // An empty datagram without a descriptor is the same as the end.
        if name.is_empty() && fd.is_none() {
            break;
        }
        let (Some(fd), false, Ok(name)) = (fd, name.is_empty(), std::str::from_utf8(name)) else {
            log_debug!("Invalid item sent from child.");
            return Err(Errno::EINVAL);
        };
        let add = PortableMetadata {
            fd,
            source: None,
            image_path: Some(path.into()),
            name: name.into(),
            selinux_label: (!label.is_empty()).then(|| String::from_utf8_lossy(label).into_owned()),
        };
        if is_release(name) {
            os_release = Some(add);
        } else if name.starts_with('/') {
            log_debug!("Invalid item sent from child.");
            return Err(Errno::EINVAL);
        } else {
            unit_files.insert(name.into(), add);
        }
    }
    Ok((os_release, unit_files))
}

struct ExtractParameters<'a> {
    scope: RuntimeScope,
    image_path: &'a str,
    matches: &'a [String],
    path_is_extension: bool,
    relax_extension_release_check: bool,
}

/// Collects the os-release or extension-release file and all matching units of the tree at `rfd`. For disk images this
/// runs in a child process where the image is mounted, and sends all of it to `socket_fd`.
fn extract_now(
    p: &ExtractParameters,
    rfd: BorrowedFd,
    image_name: &str,
    socket_fd: Option<BorrowedFd>,
) -> Result<(Option<PortableMetadata>, UnitFiles)> {
    let (os_release_id, r) = if p.path_is_extension {
        let open = |image_class| {
            open_extension_release_at(
                rfd,
                Some(Extension {
                    image_class,
                    name: image_name,
                    relax_extension_release_check: p.relax_extension_release_check,
                }),
            )
        };
        let mut directory = "/usr/lib";
        let mut r = open(ImageClass::Sysext);
        if matches!(r, Err(Errno::ENOENT)) {
            r = open(ImageClass::Confext);
            directory = "/etc";
        }
        let r = r.map_err(|e| {
            log_error_errno!(e, "Failed to open extension release from '{image_name}'")
        })?;
        (
            format!("{directory}/extension-release.d/extension-release.{image_name}"),
            Ok(r),
        )
    } else {
        ("/etc/os-release".into(), open_os_release_at(rfd))
    };
    let os_release = match r {
        Err(e) => {
            log_debug_errno!(e, "Couldn't acquire os-release file, ignoring");
            None
        }
        Ok((path, fd)) => {
            // We get an O_PATH descriptor.
            let fd = sd_basic::fd_util::fd_reopen(fd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC)?;
            if let Some(socket_fd) = socket_fd {
                send_metadata(socket_fd, &os_release_id, None, fd.as_fd())
                    .map_err(|e| log_debug_errno!(e, "Failed to send os-release file"))?;
            }
            Some(PortableMetadata {
                fd,
                source: Some(path),
                image_path: None,
                name: os_release_id,
                selinux_label: None,
            })
        }
    };

    // Services of a user are where all users have theirs.
    let scope = if p.scope == RuntimeScope::User {
        RuntimeScope::Global
    } else {
        RuntimeScope::System
    };
    let paths = lookup_paths_init(scope, LookupPathsFlags::SPLIT_USR, None)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire lookup paths"))?;

    let mut unit_files = UnitFiles::new();
    for i in &paths.search_path {
        let (relative, mut d) = match chase_and_opendirat_full(rfd, rfd, i, ChaseFlags::empty()) {
            Ok(r) => r,
            Err(e) => {
                log_debug_errno!(e, "Failed to open unit path '{i}', ignoring");
                continue;
            }
        };
        let resolved = chaseat_prefix_root(&relative, Some(p.image_path))?;
        for de in
            read_entries(&mut d).map_err(|e| log_debug_errno!(e, "Failed to read directory"))?
        {
            let Some(name) = de.name() else { continue };
            if !unit_name_is_valid(name, UnitNameFlags::ANY)
                || !unit_match(name, p.matches)
                || unit_files.contains_key(name)
                || !matches!(de.kind, libc::DT_LNK | libc::DT_REG)
            {
                continue;
            }
            let open_flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
            let fd = match chase_and_openat(
                rfd,
                d.as_fd(),
                name,
                ChaseFlags::MUST_BE_REGULAR,
                open_flags,
            ) {
                Ok(fd) => fd,
                Err(e) => {
                    log_debug_errno!(e, "Failed to open unit file '{name}', ignoring");
                    continue;
                }
            };
            match fstat(&fd) {
                Err(e) => {
                    log_debug_errno!(e, "Failed to stat unit file '{name}', ignoring");
                    continue;
                }
                Ok(st) if st.st_size <= 0 => {
                    log_debug!("Unit file '{name}' is empty, ignoring.");
                    continue;
                }
                Ok(_) => {}
            }
            let selinux_label = get_selinux_label(fd.as_fd(), name);
            if let Some(socket_fd) = socket_fd {
                send_metadata(socket_fd, name, selinux_label.as_deref(), fd.as_fd())
                    .map_err(|e| log_debug_errno!(e, "Failed to send unit metadata to parent"))?;
            }
            let m = PortableMetadata {
                fd,
                source: Some(path_join(&[&resolved, name])),
                image_path: Some(p.image_path.into()),
                name: name.into(),
                selinux_label,
            };
            unit_files.insert(name.into(), m);
        }
    }
    Ok((os_release, unit_files))
}

/// Forks, has the child run `f`, which sends what it finds to the socket, and receives that.
fn extract_in_child(
    name: &str,
    flags: ForkFlags,
    path: &str,
    f: impl FnOnce(BorrowedFd) -> Result,
) -> Result<(Option<PortableMetadata>, UnitFiles)> {
    let (receiver, sender) = socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to allocated SOCK_SEQPACKET socket"))?;
    let (errno_receiver, errno_sender) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;

    let mut child = match pidref_safe_fork(
        name,
        flags | ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL,
    )? {
        ForkResult::Child(_) => {
            drop((receiver, errno_receiver));
            let r = f(sender.as_fd());
            report_errno_and_exit(errno_sender.as_fd(), r)
        }
        ForkResult::Parent(pidref) => KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        },
    };
    drop((sender, errno_sender));

    let found = receive_portable_metadata(receiver.as_fd(), path)?;
    let status =
        pidref_wait_for_terminate_and_check(Some(name), &child.pidref, WaitFlags::empty())?;
    // It is reaped.
    child.pidref.take();
    if status != libc::EXIT_SUCCESS {
        read_errno(errno_receiver.as_fd()).map_err(|e| {
            log_debug_errno!(e, "Failed to extract portable metadata from '{path}'")
        })?;
        log_debug!("Child failed.");
        return Err(Errno::EPROTO);
    }
    Ok(found)
}

fn allocate_userns() -> Result<OwnedFd> {
    nsresource_allocate_userns(None, None, NSRESOURCE_UIDS_64K)
        .map_err(|e| log_debug_errno!(e, "Failed to allocate user namespace"))
}

fn extract_from_directory(
    p: &ExtractParameters,
    rfd: BorrowedFd,
    uid: libc::uid_t,
) -> Result<(Option<PortableMetadata>, UnitFiles)> {
    let path = p.image_path;
    let image_name = path_extract_filename(path)
        .map_err(|e| log_debug_errno!(e, "Failed to extract image name from path '{path}'"))?;
    if p.scope != RuntimeScope::User || !uid_is_foreign(uid) {
        return extract_now(p, rfd, &image_name, None);
    }

    let userns_fd = allocate_userns()?;
    let mfd = mountfsd_mount_directory_fd(
        None,
        rfd,
        Some(userns_fd.as_fd()),
        DissectImageFlags::FOREIGN_UID,
    )?;
    extract_in_child("(sd-extract)", ForkFlags::REOPEN_LOG, path, |socket_fd| {
        setns(&userns_fd, CloneFlags::CLONE_NEWUSER)
            .map_err(|e| log_debug_errno!(e, "Failed to join userns"))?;
        extract_now(p, mfd.as_fd(), &image_name, Some(socket_fd)).map(drop)
    })
}

struct RemoveDirectory(String);

impl Drop for RemoveDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn dissect_for_system(
    path: &str,
    rfd: BorrowedFd,
    verity: &mut VeritySettings,
    image_policy: Option<&ImagePolicy>,
    flags: DissectImageFlags,
) -> BusResult<DissectedImage> {
    let d = loop_device_make_by_path_at(
        rfd,
        "",
        Some(OFlag::O_RDONLY),
        u32::MAX,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_SH,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to set up loopback device for {path}"))?;
    let mut m = dissect_loop_device(&d, Some(verity), None, image_policy, None, flags).map_err(|e| {
        let message = match e {
            Errno::ENOPKG => format!("Couldn't identify a suitable partition table or file system in '{path}'."),
            Errno::EADDRNOTAVAIL => format!("No root partition for specified root hash found in '{path}'."),
            Errno::ENOTUNIQ => format!("Multiple suitable root partitions found in image '{path}'."),
            Errno::ENXIO => format!("No suitable root partition found in image '{path}'."),
            Errno::EPROTONOSUPPORT => format!(
                "Device '{path}' is loopback block device with partition scanning turned off, please turn it on."
            ),
            _ => return e.into(),
        };
        Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
    })?;
    dissected_image_load_verity_sig_partition(&mut m, d.fd(), verity)
        .map_err(|e| log_debug_errno!(e, "Failed to load verity sig partition for '{path}'"))?;
    dissected_image_guess_verity_roothash(&mut m, verity)
        .map_err(|e| log_debug_errno!(e, "Failed to guess verity roothash for '{path}'"))?;
    Ok(m)
}

fn extract_from_disk_image(
    p: &ExtractParameters,
    rfd: BorrowedFd,
    image_policy: Option<&ImagePolicy>,
) -> BusResult<(Option<PortableMetadata>, UnitFiles, ImagePolicy)> {
    let path = p.image_path;
    let mut flags = DissectImageFlags::READ_ONLY
        | DissectImageFlags::GENERIC_ROOT
        | DissectImageFlags::REQUIRE_ROOT
        | DissectImageFlags::DISCARD_ON_LOOP
        | DissectImageFlags::RELAX_VAR_CHECK
        | DissectImageFlags::USR_NO_ROOT
        | DissectImageFlags::ADD_PARTITION_DEVICES
        | DissectImageFlags::PIN_PARTITION_DEVICES
        | DissectImageFlags::VERITY_SHARE
        | DissectImageFlags::ALLOW_USERSPACE_VERITY;
    if p.path_is_extension {
        flags |= DissectImageFlags::VALIDATE_OS_EXT;
        flags.set(
            DissectImageFlags::RELAX_EXTENSION_CHECK,
            p.relax_extension_release_check,
        );
    } else {
        flags |= DissectImageFlags::VALIDATE_OS;
    }

    let mut verity = VeritySettings::default();
    verity_settings_load(&mut verity, path, None, None)
        .map_err(|e| log_debug_errno!(e, "Failed to read verity artifacts for {path}"))?;
    flags.set(
        DissectImageFlags::NO_PARTITION_TABLE,
        verity.data_path.is_some(),
    );

    let tmpdir = mkdtemp_malloc(Some("/tmp/inspect-XXXXXX"))
        .map_err(|e| log_debug_errno!(e, "Failed to create temporary directory"))?;
    let tmpdir = RemoveDirectory(tmpdir);

    let user = p.scope == RuntimeScope::User;
    let userns_fd = if user { Some(allocate_userns()?) } else { None };
    let userns = userns_fd.as_ref().map(AsFd::as_fd);
    let mut m = if user {
        mountfsd_mount_image_fd(None, rfd, userns, None, image_policy, Some(&verity), flags)?
    } else {
        dissect_for_system(path, rfd, &mut verity, image_policy, flags)?
    };
    if m.image_name.is_none() {
        m.image_name = dissected_image_name_from_path(path)?;
    }
    let pinned_image_policy = image_policy_new_from_dissected(&m, Some(&verity));

    // The image is mounted in the mount namespace of the child only.
    let fork_flags = if user {
        ForkFlags::empty()
    } else {
        ForkFlags::NEW_MOUNTNS | ForkFlags::MOUNTNS_SLAVE
    };
    let (os_release, unit_files) =
        extract_in_child("(sd-dissect)", fork_flags, path, |socket_fd| {
            if let Some(userns) = userns {
                detach_mount_namespace_userns(userns)
                    .map_err(|e| log_debug_errno!(e, "Failed to detach mount namespace"))?;
            }
            dissected_image_mount(
                &mut m,
                Some(&tmpdir.0),
                UID_INVALID,
                UID_INVALID,
                userns,
                flags,
            )
            .map_err(|e| log_debug_errno!(e, "Failed to mount dissected image '{path}'"))?;
            let mfd = nix::fcntl::open(
                tmpdir.0.as_str(),
                OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| log_debug_errno!(e, "Failed to open '{}'", tmpdir.0))?;
            let image_name = m.image_name.clone().unwrap_or_default();
            extract_now(p, mfd.as_fd(), &image_name, Some(socket_fd)).map(drop)
        })?;
    Ok((os_release, unit_files, pinned_image_policy))
}

/// The policy is one that only accepts the image as it is now, for disk images.
fn portable_extract_by_path(
    p: &ExtractParameters,
    image_policy: Option<&ImagePolicy>,
) -> BusResult<(PortableMetadata, UnitFiles, Option<ImagePolicy>)> {
    let path = p.image_path;
    let rfd = nix::fcntl::open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open '{path}'"))?;
    let st = fstat(&rfd).map_err(|e| log_debug_errno!(e, "Failed to stat '{path}'"))?;

    let (os_release, unit_files, pinned_image_policy) =
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            let (os_release, unit_files) = extract_from_directory(p, rfd.as_fd(), st.st_uid)?;
            (os_release, unit_files, None)
        } else {
            let (os_release, unit_files, policy) =
                extract_from_disk_image(p, rfd.as_fd(), image_policy)?;
            (os_release, unit_files, Some(policy))
        };
    let Some(os_release) = os_release else {
        let what = if p.path_is_extension {
            "extension-release"
        } else {
            "os-release"
        };
        return Err(Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            format!("Image '{path}' lacks {what} data, refusing."),
        ));
    };
    Ok((os_release, unit_files, pinned_image_policy))
}

/// Resolves .v/ directories, for paths only: a simple name does not exist as a file.
fn pick_image(name_or_path: &str) -> Result<Option<PickResult>> {
    if !name_or_path.starts_with('/') {
        return Ok(None);
    }
    match path_pick(
        None,
        AT_FDCWD,
        AT_FDCWD,
        name_or_path,
        &PICK_FILTER_IMAGE_ANY,
        PICK_FLAGS,
    )? {
        Some(result) => Ok(Some(result)),
        None => {
            log_debug!("No matching entry in .v/ directory {name_or_path} found.");
            Err(Errno::ENOENT)
        }
    }
}

struct Extracted {
    image: Image,
    extension_images: IndexMap<String, Image>,
    extension_releases: UnitFiles,
    os_release: PortableMetadata,
    unit_files: UnitFiles,
    /// `None` if the images do not restrict them.
    valid_prefixes: Option<Vec<String>>,
    pinned_root_image_policy: Option<ImagePolicy>,
    pinned_ext_image_policy: Option<ImagePolicy>,
}

/// What of the os-release file of the image matters for extensions.
struct HostRelease {
    id: String,
    id_like: Option<String>,
    version_id: Option<String>,
    sysext_level: Option<String>,
    confext_level: Option<String>,
}

fn read_host_release(
    scope: RuntimeScope,
    name_or_path: &str,
    os_release: &PortableMetadata,
) -> BusResult<(HostRelease, Option<Vec<String>>)> {
    let keys = [
        "ID",
        "ID_LIKE",
        "VERSION_ID",
        "SYSEXT_LEVEL",
        "CONFEXT_LEVEL",
        "PORTABLE_PREFIXES",
        "PORTABLE_SCOPE",
    ];
    let [
        id,
        id_like,
        version_id,
        sysext_level,
        confext_level,
        prefixes,
        portable_scope,
    ] = parse_env_file_fd(os_release.fd.as_fd(), &os_release.name, keys)?;
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        let message = format!("Image {name_or_path} os-release metadata lacks the ID field");
        return Err(Error::from_errno(Errno::ESTALE, message));
    };
    let mut valid_prefixes = None;
    if let Some(prefixes) = prefixes {
        let mut l = Vec::new();
        strv_split_and_extend(&mut l, &prefixes, None, false)?;
        valid_prefixes = Some(l);
    }

    let portable_scope = match portable_scope.as_deref() {
        None => Some(RuntimeScope::System),
        Some("any") => None,
        Some(s) => Some(RuntimeScope::from_string(s).ok_or_else(|| {
            let message = format!("Invalid PORTABLE_SCOPE value '{s}' in image {name_or_path}.");
            Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
        })?),
    };
    if let Some(s) = portable_scope.filter(|s| *s != scope) {
        let message = format!(
            "Image {name_or_path} portable scope '{s}' incompatible with portabled runtime scope '{scope}'."
        );
        return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message));
    }
    Ok((
        HostRelease {
            id,
            id_like,
            version_id,
            sysext_level,
            confext_level,
        },
        valid_prefixes,
    ))
}

/// Refuses an extension that the units could not be started with later.
fn validate_extension_release(
    ext: &Image,
    host: &HostRelease,
    extension_release: &[String],
) -> BusResult {
    let validate = |level: &Option<String>, class| {
        extension_release_validate(
            &ext.path,
            &host.id,
            host.id_like.as_deref(),
            host.version_id.as_deref(),
            level.as_deref(),
            Some("portable"),
            extension_release,
            class,
        )
    };
    match validate(&host.sysext_level, ImageClass::Sysext)
        .or_else(|_| validate(&host.confext_level, ImageClass::Confext))
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::from_errno(
            Errno::ESTALE,
            format!(
                "Image {} extension-release metadata does not match the root's",
                ext.path
            ),
        )),
        Err(e) => Err(Error::from_errno(
            e,
            format!(
                "Failed to compare image {} extension-release metadata with the root's os-release: {}",
                ext.path,
                strerror(e)
            ),
        )),
    }
}

fn extract_image_and_extensions(
    scope: RuntimeScope,
    name_or_path: &str,
    matches: &[String],
    extension_image_paths: &[String],
    validate_extension: bool,
    relax_extension_release_check: bool,
    image_policy: Option<&ImagePolicy>,
) -> BusResult<Extracted> {
    let find = |path: &str| image_find_harder(Some(scope), ImageClass::Portable, path, None);
    let picked = pick_image(name_or_path)?;
    let name_or_path = picked.as_ref().map_or(name_or_path, |r| &r.path);
    let image = find(name_or_path)?;
    let mut extension_images = IndexMap::new();
    for p in extension_image_paths {
        let picked = pick_image(p)?;
        let new = find(picked.as_ref().map_or(p.as_str(), |r| &r.path))?;
        if extension_images.contains_key(&new.name) {
            return Err(Errno::EEXIST.into());
        }
        extension_images.insert(new.name.clone(), new);
    }

    let parameters = ExtractParameters {
        scope,
        image_path: &image.path,
        matches,
        path_is_extension: false,
        relax_extension_release_check: false,
    };
    let (os_release, mut unit_files, pinned_root_image_policy) =
        portable_extract_by_path(&parameters, image_policy)?;

    let mut valid_prefixes = None;
    let mut host = None;
    if validate_extension {
        let r = read_host_release(scope, name_or_path, &os_release)?;
        host = Some(r.0);
        valid_prefixes = r.1;
    }

    let mut extension_releases = UnitFiles::new();
    let mut pinned_ext_image_policy: Option<ImagePolicy> = None;
    for ext in extension_images.values() {
        let parameters = ExtractParameters {
            image_path: &ext.path,
            path_is_extension: true,
            relax_extension_release_check,
            ..parameters
        };
        let (release, extra_unit_files, policy) =
            portable_extract_by_path(&parameters, image_policy)?;
        for (name, m) in extra_unit_files {
            unit_files.entry(name).or_insert(m);
        }
        // There is one policy for all extension images.
        pinned_ext_image_policy = match (pinned_ext_image_policy, policy) {
            (Some(a), Some(b)) => Some(
                image_policy_union(Some(&a), Some(&b))
                    .map_err(|e| log_debug_errno!(e, "Failed to merge extension image policies"))?,
            ),
            (a, b) => a.or(b),
        };

        let extension_release = load_env_file_pairs_fd(release.fd.as_fd(), &release.name)?;
        if let Some(host) = &host {
            validate_extension_release(ext, host, &extension_release)?;
        }
        if let Some(e) = strv_env_pairs_get(&extension_release, "PORTABLE_PREFIXES") {
            strv_split_and_extend(valid_prefixes.get_or_insert_default(), e, None, true)?;
        }
        extension_releases.insert(ext.name.clone(), release);
    }
    if let Some(l) = &mut valid_prefixes {
        l.sort();
    }

    Ok(Extracted {
        image,
        extension_images,
        extension_releases,
        os_release,
        unit_files,
        valid_prefixes,
        pinned_root_image_policy,
        pinned_ext_image_policy,
    })
}

/// `'image' or any of its extensions 'a, b'`, without the quotes at both ends.
fn image_and_extensions(image: &str, extension_image_paths: &[String]) -> String {
    let extensions = extension_image_paths.join(", ");
    if extensions.is_empty() {
        return image.into();
    }
    format!("{image}' or any of its extensions '{extensions}")
}

fn no_matching_unit_files(image: &Image, extension_image_paths: &[String]) -> Error {
    let images = image_and_extensions(&image.path, extension_image_paths);
    Error::new(
        BUS_ERROR_NO_MATCHING_UNIT_FILES,
        format!("Couldn't find any matching unit files in image '{images}', refusing."),
    )
}

pub struct Metadata {
    pub os_release: PortableMetadata,
    pub extension_releases: UnitFiles,
    pub unit_files: UnitFiles,
}

pub fn portable_extract(
    scope: RuntimeScope,
    name_or_path: &str,
    matches: &[String],
    extension_image_paths: &[String],
    image_policy: Option<&ImagePolicy>,
    flags: PortableFlags,
) -> BusResult<Metadata> {
    let x = extract_image_and_extensions(
        scope,
        name_or_path,
        matches,
        extension_image_paths,
        false,
        flags.contains(PortableFlags::FORCE_EXTENSION),
        image_policy,
    )?;
    if x.unit_files.is_empty() {
        return Err(no_matching_unit_files(&x.image, extension_image_paths));
    }
    Ok(Metadata {
        os_release: x.os_release,
        extension_releases: x.extension_releases,
        unit_files: x.unit_files,
    })
}

const ACTIVE_STATES: [&str; 4] = ["activating", "active", "reloading", "deactivating"];

fn unit_file_is_active(bus: &Bus, name: &str) -> BusResult<bool> {
    if unit_name_is_valid(name, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
        let path = unit_dbus_path_from_name(name);
        let interface = Some("org.freedesktop.systemd1.Unit");
        let reply = bus
            .get_property(
                Some("org.freedesktop.systemd1"),
                &path,
                interface,
                "ActiveState",
            )
            .inspect_err(|e| {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e.errno(),
                    "Failed to retrieve unit state: {}",
                    e.bus_error_message()
                );
            })?;
        let Variant(state) = reply.read::<Variant<&str>>()?;
        return Ok(ACTIVE_STATES.contains(&state));
    }

    // Otherwise ask for as little as possible.
    if let Some((prefix, rest)) = name
        .split_once('@')
        .filter(|_| unit_name_is_valid(name, UnitNameFlags::TEMPLATE))
    {
        let pattern = format!("{prefix}@*{rest}");
        let args = (ACTIVE_STATES.as_slice(), [pattern.as_str()]);
        let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "ListUnitsByPatterns", &args)
            .inspect_err(|e| {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e.errno(),
                    "Failed to list units: {}",
                    e.bus_error_message()
                );
            })?;
        reply.enter_container(b'a', Some("(ssssssouso)"))?;
        return Ok(reply.enter_container(b'r', Some("ssssssouso"))?);
    }
    Err(Errno::EINVAL.into())
}

fn portable_changes_add(
    changes: &mut Vec<PortableChange>,
    change_type: PortableChangeType,
    path: &str,
    source: Option<&str>,
) {
    changes.push(PortableChange {
        change_type,
        path: path_simplify(path),
        source: source.map(path_simplify),
    });
}

fn root_setting_from_image(image_type: ImageType) -> &'static str {
    match image_type {
        ImageType::Directory | ImageType::Subvolume => "RootDirectory=",
        ImageType::Raw | ImageType::Block => "RootImage=",
        ImageType::Mstack => "RootMStack=",
    }
}

fn extension_setting_from_image(image_type: ImageType) -> Option<&'static str> {
    match image_type {
        ImageType::Directory | ImageType::Subvolume => Some("ExtensionDirectories="),
        ImageType::Raw | ImageType::Block => Some("ExtensionImages="),
        ImageType::Mstack => None,
    }
}

/// All images, separated by colons, so that nothing but exactly these can be detached later.
fn make_marker_text(image_path: &str, extension_images: &IndexMap<String, Image>) -> String {
    let mut text = format!("{PORTABLE_DROPIN_MARKER_BEGIN}{}", xescape(image_path, ":"));
    for ext in extension_images.values() {
        text += ":";
        text += &xescape(&ext.path, ":");
    }
    text + PORTABLE_DROPIN_MARKER_END + "\n"
}

fn append_release_log_fields(
    text: &mut String,
    release: Option<&PortableMetadata>,
    class: ImageClass,
    field_name: &str,
) -> Result {
    // The most specific ones first.
    let (field_ids, field_versions): (&[&str], &[&str]) = match class {
        ImageClass::Sysext => (
            &["SYSEXT_IMAGE_ID", "SYSEXT_ID"],
            &[
                "SYSEXT_IMAGE_VERSION",
                "SYSEXT_VERSION_ID",
                "SYSEXT_BUILD_ID",
            ],
        ),
        ImageClass::Confext => (
            &["CONFEXT_IMAGE_ID", "CONFEXT_ID"],
            &[
                "CONFEXT_IMAGE_VERSION",
                "CONFEXT_VERSION_ID",
                "CONFEXT_BUILD_ID",
            ],
        ),
        ImageClass::Machine | ImageClass::Portable => (
            &["IMAGE_ID", "ID"],
            &["IMAGE_VERSION", "VERSION_ID", "BUILD_ID"],
        ),
    };
    let Some(release) = release else {
        return Ok(());
    };
    let fields = load_env_file_pairs_fd(release.fd.as_fd(), &release.name)
        .map_err(|e| log_debug_errno!(e, "Failed to parse '{}'", release.name))?;
    let find = |names, what| {
        let value = strv_find_first_field(names, &fields)?;
        if string_has_cc(value, "") {
            log_debug!(
                "os-release file '{}' contains control characters in the {what} field, skipping.",
                release.name
            );
            return None;
        }
        Some(value)
    };
    let id = find(field_ids, "ID");
    let version = find(field_versions, "version");
    if id.is_none() && version.is_none() {
        return Ok(());
    }
    let l: Vec<&str> = [id, version].into_iter().flatten().collect();
    *text += &format!("LogExtraFields={field_name}={}\n", l.join("_"));
    Ok(())
}

/// Files and then the directory they are in, that go away unless everything works out.
#[derive(Default)]
struct Rollback {
    files: Vec<String>,
    directory: Option<String>,
}

impl Rollback {
    fn disarm(mut self) {
        self.files.clear();
        self.directory = None;
    }
}

impl Drop for Rollback {
    fn drop(&mut self) {
        for f in &self.files {
            let _ = std::fs::remove_file(f);
        }
        if let Some(d) = &self.directory {
            let _ = std::fs::remove_dir(d);
        }
    }
}

struct Attachment<'a> {
    scope: RuntimeScope,
    x: &'a Extracted,
    profile: &'a str,
    flags: PortableFlags,
}

fn base_name(path: &str) -> Result<String> {
    path_extract_filename(path)
        .map_err(|e| log_debug_errno!(e, "Failed to extract basename from '{path}'"))
}

/// The [Service] section that has the unit run in the image.
fn append_service_section(text: &mut String, a: &Attachment, m: &PortableMetadata) -> Result {
    let x = a.x;
    let image_path = &x.image.path;
    let base = base_name(m.image_path.as_deref().unwrap_or(image_path))?;
    *text += &format!(
        "\n[Service]\n{}{image_path}\nEnvironment=PORTABLE={base}\nLogExtraFields=PORTABLE={base}\n",
        root_setting_from_image(x.image.image_type)
    );
    if let Some(policy) = &x.pinned_root_image_policy {
        *text += &format!(
            "RootImagePolicy={}\n",
            image_policy_to_string(Some(policy), true)
        );
    }

    // PORTABLE= is the image that the unit was found in. If that is not the only one, there are further fields for the
    // root image and for each extension.
    let os_release = Some(&x.os_release);
    if x.extension_images.is_empty() {
        append_release_log_fields(
            text,
            os_release,
            ImageClass::Portable,
            "PORTABLE_NAME_AND_VERSION",
        )?;
    } else {
        let root = base_name(image_path)?;
        *text +=
            &format!("Environment=PORTABLE_ROOT={root}\nLogExtraFields=PORTABLE_ROOT={root}\n");
        append_release_log_fields(
            text,
            os_release,
            ImageClass::Portable,
            "PORTABLE_ROOT_NAME_AND_VERSION",
        )?;
    }

    for ext in x.extension_images.values() {
        let Some(extension_setting) = extension_setting_from_image(ext.image_type) else {
            let e = Errno::EOPNOTSUPP;
            return Err(log_debug_errno!(
                e,
                "Image type '{}' not supported for extensions",
                ext.image_type
            ));
        };
        let is_tree = matches!(ext.image_type, ImageType::Directory | ImageType::Subvolume);
        // Tells PID 1 not to insist on the names of image and release file being the same.
        let relax = !is_tree && a.flags.contains(PortableFlags::FORCE_EXTENSION);
        *text += &format!(
            "\n{extension_setting}{}{}\nLogExtraFields=PORTABLE_EXTENSION={}\n",
            ext.path,
            if relax {
                ":x-systemd.relax-extension-release-check"
            } else {
                ""
            },
            base_name(&ext.path)?
        );
        if let Some(policy) = x.pinned_ext_image_policy.as_ref().filter(|_| !is_tree) {
            *text += &format!(
                "ExtensionImagePolicy={}\n",
                image_policy_to_string(Some(policy), true)
            );
        }
        // Usually only one or two of all possible fields are set.
        let release = x.extension_releases.get(&ext.name);
        for class in ImageClass::EXTENSIONS {
            append_release_log_fields(text, release, class, "PORTABLE_EXTENSION_NAME_AND_VERSION")?;
        }
    }
    Ok(())
}

fn install_chroot_dropin(
    a: &Attachment,
    m: &PortableMetadata,
    dropin_dir: &str,
    changes: &mut Vec<PortableChange>,
) -> Result<String> {
    let dropin = path_join(&[dropin_dir, "20-portable.conf"]);
    let mut text = make_marker_text(&a.x.image.path, &a.x.extension_images);
    if m.name.ends_with(".service") {
        append_service_section(&mut text, a, m)?;
    }
    let flags =
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC | WriteStringFileFlags::SYNC;
    write_string_file(&dropin, &text, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to write '{dropin}'"))?;
    portable_changes_add(changes, PortableChangeType::Write, &dropin, None);
    Ok(dropin)
}

/// A symlink, that has to be new unless attaching is forced.
fn make_symlink(from: &str, to: &str, flags: PortableFlags) -> Result {
    if flags.contains(PortableFlags::FORCE_ATTACH) {
        return symlink_atomic(from, to);
    }
    nix::unistd::symlinkat(from, AT_FDCWD, to)
}

fn install_profile_dropin(
    a: &Attachment,
    m: &PortableMetadata,
    dropin_dir: &str,
    changes: &mut Vec<PortableChange>,
) -> Result<Option<String>> {
    let profile = a.profile;
    let from = match find_portable_profile(a.scope, profile, &m.name) {
        Ok(from) => from,
        Err(Errno::ENOENT) => {
            log_debug_errno!(
                Errno::ENOENT,
                "Skipping link to profile '{profile}', as it does not exist"
            );
            return Ok(None);
        }
        Err(e) => return Err(log_debug_errno!(e, "Profile '{profile}' is not accessible")),
    };
    let dropin = path_join(&[dropin_dir, "10-profile.conf"]);
    let arrow = glyph(Glyph::ArrowRight);
    if a.flags.contains(PortableFlags::PREFER_COPY) {
        let mut copy_flags = CopyFlags::FSYNC;
        copy_flags.set(
            CopyFlags::REPLACE,
            a.flags.contains(PortableFlags::FORCE_ATTACH),
        );
        copy_file_atomic(&from, &dropin, 0o644, copy_flags)
            .map_err(|e| log_debug_errno!(e, "Failed to copy {from} {arrow} {dropin}"))?;
        portable_changes_add(changes, PortableChangeType::Copy, &dropin, Some(&from));
    } else {
        make_symlink(&from, &dropin, a.flags)
            .map_err(|e| log_debug_errno!(e, "Failed to link {from} {arrow} {dropin}"))?;
        portable_changes_add(changes, PortableChangeType::Symlink, &dropin, Some(&from));
    }
    Ok(Some(dropin))
}

#[expect(
    clippy::expect_used,
    reason = "lookup_paths_init() sets both for systems and users, an assertion in C, too"
)]
fn attached_path(paths: &LookupPaths, flags: PortableFlags) -> &str {
    let runtime = flags.contains(PortableFlags::RUNTIME);
    let path = if runtime {
        &paths.runtime_attached
    } else {
        &paths.persistent_attached
    };
    path.as_deref().expect("there is one for systems and users")
}

fn make_directory(path: &str, changes: &mut Vec<PortableChange>) -> Result {
    match mkdir(path, Mode::from_bits_truncate(0o755)) {
        Ok(()) => portable_changes_add(changes, PortableChangeType::Mkdir, path, None),
        Err(Errno::EEXIST) => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn copy_unit_file(m: &PortableMetadata, path: &str, flags: PortableFlags) -> Result {
    let mut link_flags = LinkTmpfileFlags::SYNC;
    link_flags.set(
        LinkTmpfileFlags::REPLACE,
        flags.contains(PortableFlags::FORCE_ATTACH),
    );
    let _ = mac_selinux_create_file_prepare_label(Some(path), m.selinux_label.as_deref());
    let r = open_tmpfile_linkable(path, OFlag::O_WRONLY | OFlag::O_CLOEXEC);
    mac_selinux_create_file_clear();
    let (fd, tmp) = r.map_err(|e| log_debug_errno!(e, "Failed to create unit file '{path}'"))?;
    let mut cleanup = Rollback {
        files: tmp.iter().cloned().collect(),
        directory: None,
    };
    copy_bytes(m.fd.as_fd(), fd.as_fd(), u64::MAX, CopyFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to copy unit file '{path}'"))?;
    nix::sys::stat::fchmod(&fd, Mode::from_bits_truncate(0o644))
        .map_err(|e| log_debug_errno!(e, "Failed to change unit file access mode for '{path}'"))?;
    link_tmpfile(fd.as_fd(), tmp.as_deref(), path, link_flags)
        .map_err(|e| log_debug_errno!(e, "Failed to install unit file '{path}'"))?;
    cleanup.files.clear();
    Ok(())
}

fn attach_unit_file(
    a: &Attachment,
    paths: &LookupPaths,
    m: &PortableMetadata,
    changes: &mut Vec<PortableChange>,
) -> Result {
    let where_ = attached_path(paths, a.flags);
    let _ = mkdir_parents(where_, 0o755);
    make_directory(where_, changes)
        .map_err(|e| log_debug_errno!(e, "Failed to create attach directory {where_}"))?;

    let path = path_join(&[where_, &m.name]);
    let dropin_dir = format!("{path}.d");
    let mut rollback = Rollback {
        files: Vec::new(),
        directory: Some(dropin_dir.clone()),
    };
    make_directory(&dropin_dir, changes)
        .map_err(|e| log_debug_errno!(e, "Failed to create drop-in directory {dropin_dir}"))?;

    // The unit itself comes last: as long as there are only drop-ins it does not exist for PID 1, should that be reloaded.
    rollback
        .files
        .push(install_chroot_dropin(a, m, &dropin_dir, changes)?);
    rollback
        .files
        .extend(install_profile_dropin(a, m, &dropin_dir, changes)?);

    match &m.source {
        Some(source) if a.flags.contains(PortableFlags::PREFER_SYMLINK) => {
            make_symlink(source, &path, a.flags)
                .map_err(|e| log_debug_errno!(e, "Failed to symlink unit file '{path}'"))?;
            portable_changes_add(changes, PortableChangeType::Symlink, &path, Some(source));
        }
        source => {
            copy_unit_file(m, &path, a.flags)?;
            portable_changes_add(changes, PortableChangeType::Copy, &path, source.as_deref());
        }
    }
    rollback.disarm();
    Ok(())
}

fn image_target_path(
    scope: RuntimeScope,
    image_path: &str,
    flags: PortableFlags,
) -> Result<String> {
    let where_ = if flags.contains(PortableFlags::RUNTIME) {
        runtime_directory_generic(scope, "portables")?
    } else {
        config_directory_generic(scope, "portables")?
    };
    Ok(path_join(&[&where_, last_path_component(image_path)]))
}

/// The copy belongs to the foreign UID range, whatever the original does.
fn copy_image_for_user(image_path: &str, target: &str) -> Result {
    let userns_fd = allocate_userns()?;
    let userns = Some(userns_fd.as_fd());
    let fd = nix::fcntl::open(
        image_path,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open '{image_path}'"))?;
    let st = fstat(&fd).map_err(|e| log_debug_errno!(e, "Failed to stat '{image_path}'"))?;

    let mut link = mountfsd_connect()?;
    let foreign = DissectImageFlags::FOREIGN_UID;
    let tree_fd = if uid_is_foreign(st.st_uid) {
        mountfsd_mount_directory_fd(Some(&mut link), fd.as_fd(), userns, foreign)?
    } else {
        fd
    };
    let directory_fd =
        mountfsd_make_directory(Some(&mut link), target, None, DissectImageFlags::empty())?;
    let copy_fd =
        mountfsd_mount_directory_fd(Some(&mut link), directory_fd.as_fd(), userns, foreign)?;
    copy_tree_at_foreign(tree_fd.as_fd(), copy_fd.as_fd(), userns_fd.as_fd())
}

/// Links the image into the search path, unless it is there, so that it can be found by its name. In mixed mode it is copied.
fn install_image(
    scope: RuntimeScope,
    image_path: &str,
    flags: PortableFlags,
    changes: &mut Vec<PortableChange>,
) -> Result {
    if image_in_search_path(Some(scope), ImageClass::Portable, None, image_path) {
        return Ok(());
    }
    let target = image_target_path(scope, image_path, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to generate image symlink path"))?;
    let _ = mkdir_parents(&target, 0o755);

    let arrow = glyph(Glyph::ArrowRight);
    let change_type = if flags.contains(PortableFlags::MIXED_COPY_LINK) {
        if scope == RuntimeScope::User {
            copy_image_for_user(image_path, &target)?;
        } else {
            let copy_flags = CopyFlags::FSYNC | CopyFlags::FSYNC_FULL | CopyFlags::SYNCFS;
            copy_tree(image_path, &target, None, None, copy_flags)
                .map_err(|e| log_debug_errno!(e, "Failed to copy {image_path} {arrow} {target}"))?;
        }
        PortableChangeType::Copy
    } else {
        nix::unistd::symlinkat(image_path, AT_FDCWD, target.as_str())
            .map_err(|e| log_debug_errno!(e, "Failed to link {image_path} {arrow} {target}"))?;
        PortableChangeType::Symlink
    };
    portable_changes_add(changes, change_type, &target, Some(image_path));
    Ok(())
}

fn install_image_and_extensions(a: &Attachment, changes: &mut Vec<PortableChange>) -> Result {
    for ext in a.x.extension_images.values() {
        install_image(a.scope, &ext.path, a.flags, changes)?;
    }
    install_image(a.scope, &a.x.image.path, a.flags, changes)
}

/// Logs with the same fields that LogExtraFields= gives to the messages of the units.
fn log_portable_verb<'a>(
    verb: &str,
    message_id: &str,
    image_path: &str,
    profile: &str,
    extensions: impl Iterator<Item = &'a str>,
    flags: PortableFlags,
) {
    let base_name = |path: &str| {
        path_extract_filename(path)
            .inspect_err(|e| {
                log_debug_errno!(*e, "Failed to extract basename from '{path}', ignoring");
            })
            .ok()
    };
    let root = base_name(image_path);
    let extensions: Vec<_> = extensions
        .filter_map(|e| Some((base_name(e)?, e)))
        .collect();
    let joined: Vec<&str> = extensions.iter().map(|(_, path)| *path).collect();
    let _context = LogContext::push(
        extensions
            .iter()
            .map(|(b, _)| format!("PORTABLE_EXTENSION={b}").into_bytes())
            .collect(),
    );

    let mut what = image_path.to_owned();
    if !joined.is_empty() {
        what += &format!("' and its extension(s) '{}", joined.join(", "));
    }
    if !profile.is_empty() {
        what += &format!("' using profile '{profile}");
    }
    log_struct!(
        LOG_INFO,
        ["MESSAGE_ID" => message_id, "PORTABLE_ROOT" => root.as_deref().unwrap_or("n/a")],
        "Successfully {verb}{} '{what}'",
        if flags.contains(PortableFlags::RUNTIME) { " ephemeral" } else { "" }
    );
}

/// Every change is added to `changes` as soon as it is done, also if something fails later.
#[allow(clippy::too_many_arguments)]
pub fn portable_attach(
    scope: RuntimeScope,
    bus: &Bus,
    name_or_path: &str,
    matches: &[String],
    profile: &str,
    extension_image_paths: &[String],
    image_policy: Option<&ImagePolicy>,
    flags: PortableFlags,
    changes: &mut Vec<PortableChange>,
) -> BusResult {
    portable_profile_validate(scope, profile)?;
    let x = extract_image_and_extensions(
        scope,
        name_or_path,
        matches,
        extension_image_paths,
        true,
        flags.contains(PortableFlags::FORCE_EXTENSION),
        image_policy,
    )?;

    if let Some(valid_prefixes) = &x.valid_prefixes
        && !matches.iter().all(|m| valid_prefixes.contains(m))
    {
        let message = format!(
            "Selected matches '{}' are not compatible with portable service image '{}', refusing. (Acceptable prefix matches are: {})",
            matches.join("', '"),
            image_and_extensions(&x.image.path, extension_image_paths),
            valid_prefixes.join(", ")
        );
        return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message));
    }
    if x.unit_files.is_empty() {
        return Err(no_matching_unit_files(&x.image, extension_image_paths));
    }

    let paths = lookup_paths_init(scope, LookupPathsFlags::empty(), None)?;
    if !flags.intersects(PortableFlags::REATTACH | PortableFlags::FORCE_ATTACH) {
        for name in x.unit_files.keys() {
            let exists = unit_file_exists_full(scope, &paths, SearchFlags::IGNORE_TEMPLATE, name)
                .map_err(|e| {
                let message = format!(
                    "Failed to determine whether unit '{name}' exists on the host: {}",
                    strerror(e)
                );
                Error::from_errno(e, message)
            })?;
            if exists.is_some() {
                let message = format!("Unit file '{name}' exists on the host already, refusing.");
                return Err(Error::new(BUS_ERROR_UNIT_EXISTS, message));
            }
            if unit_file_is_active(bus, name)? {
                let message = format!("Unit file '{name}' is active already, refusing.");
                return Err(Error::new(BUS_ERROR_UNIT_EXISTS, message));
            }
        }
    }

    let a = Attachment {
        scope,
        x: &x,
        profile,
        flags,
    };
    for item in x.unit_files.values() {
        attach_unit_file(&a, &paths, item, changes).map_err(|e| {
            Error::from_errno(
                e,
                format!("Failed to attach unit '{}': {}", item.name, strerror(e)),
            )
        })?;
    }
    // The symlink or copy is only for convenience.
    let _ = install_image_and_extensions(&a, changes);

    let extensions = x.extension_images.values().map(|ext| ext.path.as_str());
    log_portable_verb(
        "attached",
        SD_MESSAGE_PORTABLE_ATTACHED,
        &x.image.path,
        profile,
        extensions,
        flags,
    );
    Ok(())
}

/// Whether the marker has exactly these images, in this order, or unless `match_all` one of them.
fn marker_matches_images(
    marker: &str,
    name_or_path: &str,
    extension_image_paths: &[String],
    match_all: bool,
) -> Result<bool> {
    let extract_name = |path: &str| {
        path_extract_image_name(path)
            .map_err(|e| log_debug_errno!(e, "Failed to extract image name from {path}, ignoring"))
    };
    let mut marker = Some(marker);
    while marker.is_some_and(|m| !m.is_empty()) {
        for image_name_or_path in
            std::iter::once(name_or_path).chain(extension_image_paths.iter().map(String::as_str))
        {
            let flags = ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE;
            let Some(image) =
                extract_first_word(&mut marker, Some(":"), flags).inspect_err(|e| {
                    log_full_errno_field!(
                        LOG_DEBUG,
                        *e,
                        "Failed to parse marker: {}",
                        marker.unwrap_or_default()
                    );
                })?
            else {
                return Ok(false);
            };
            let base_image = extract_name(&image)?;
            let picked = match path_pick(
                None,
                AT_FDCWD,
                AT_FDCWD,
                image_name_or_path,
                &PICK_FILTER_IMAGE_ANY,
                PICK_FLAGS,
            ) {
                Err(Errno::ENOENT) => None,
                r => r?,
            };
            let mut matched = base_image == extract_name(image_name_or_path)?;
            if !matched && let Some(picked) = picked {
                matched = base_image == extract_name(&picked.path)?;
            }
            if matched != match_all {
                return Ok(matched);
            }
        }
    }
    Ok(match_all)
}

/// Returns the marker of the drop-in we created for a unit, if it is there and has these images. When detaching these have
/// to be all of them, otherwise this is about the state of one.
fn test_chroot_dropin(
    d: &Dir,
    where_: &str,
    fname: &str,
    name_or_path: &str,
    extension_image_paths: &[String],
    match_all: bool,
) -> Result<Option<String>> {
    let p = format!("{fname}.d/20-portable.conf");
    let fd = match openat(
        d,
        p.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to open {where_}/{p}"))?,
    };
    let line = read_line(&mut BufReader::new(std::fs::File::from(fd)), LONG_LINE_MAX)
        .map_err(|e| log_debug_errno!(e, "Failed to read from {where_}/{p}"))?
        .unwrap_or_default();
    let Some(marker) = line
        .strip_prefix(PORTABLE_DROPIN_MARKER_BEGIN)
        .and_then(|e| e.strip_suffix(PORTABLE_DROPIN_MARKER_END))
    else {
        return Ok(None);
    };
    let matched = marker_matches_images(marker, name_or_path, extension_image_paths, match_all)?;
    Ok(matched.then(|| marker.to_owned()))
}

/// The unit that a file or drop-in directory is for, and whether it is the latter. DisableUnitFilesWithFlags() may have
/// removed a unit that is a symlink, and leaves the drop-ins behind.
fn portable_attached_dirent_name(de: &Dirent) -> Option<(&str, bool)> {
    let name = de.name()?;
    let (unit_name, dropin) = match name.strip_suffix(".d") {
        Some(n) => (n, true),
        None => (name, false),
    };
    let kind = if dropin { libc::DT_DIR } else { libc::DT_REG };
    (unit_name_is_valid(unit_name, UnitNameFlags::ANY)
        && (de.kind == libc::DT_LNK || de.kind == kind))
        .then_some((unit_name, dropin))
}

/// `None` if there is no such directory, i.e. nothing is attached.
fn open_attached(where_: &str) -> Result<Option<(Dir, Vec<Dirent>)>> {
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let mut d = match Dir::open(where_, flags, Mode::empty()) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_debug_errno!(e, "Failed to open '{where_}' directory"))?,
    };
    let entries = read_entries(&mut d)
        .map_err(|e| log_debug_errno!(e, "Failed to enumerate '{where_}' directory"))?;
    Ok(Some((d, entries)))
}

/// The units that were attached from these images, and the images themselves as far as they are outside of the search path.
fn find_attached(
    scope: RuntimeScope,
    bus: &Bus,
    (d, entries): (&Dir, &[Dirent]),
    where_: &str,
    name_or_path: &str,
    extension_image_paths: &[String],
    flags: PortableFlags,
) -> BusResult<(IndexSet<String>, Vec<String>)> {
    let mut unit_files = IndexSet::new();
    let mut markers: Vec<String> = Vec::new();
    for de in entries {
        let Some((unit_name, _)) = portable_attached_dirent_name(de) else {
            continue;
        };
        if unit_files.contains(unit_name) {
            continue;
        }
        let Some(marker) = test_chroot_dropin(
            d,
            where_,
            unit_name,
            name_or_path,
            extension_image_paths,
            true,
        )?
        else {
            continue;
        };
        if !flags.intersects(PortableFlags::REATTACH | PortableFlags::FORCE_ATTACH)
            && unit_file_is_active(bus, unit_name)?
        {
            let message = format!("Unit file '{unit_name}' is active, can't detach.");
            return Err(Error::new(BUS_ERROR_UNIT_EXISTS, message));
        }
        unit_files.insert(unit_name.to_owned());

        let mut p = Some(marker.as_str());
        let extract_flags = ExtractFlags::UNESCAPE_SEPARATORS | ExtractFlags::RETAIN_ESCAPE;
        while let Some(image) =
            extract_first_word(&mut p, Some(":"), extract_flags).inspect_err(|e| {
                log_full_errno_field!(
                    LOG_DEBUG,
                    *e,
                    "Failed to parse marker: {}",
                    p.unwrap_or_default()
                );
            })?
        {
            if image.starts_with('/')
                && !image_in_search_path(Some(scope), ImageClass::Portable, None, &image)
                && !markers.iter().any(|m| path_equal(m, &image))
            {
                markers.push(image);
            }
        }
    }
    Ok((unit_files, markers))
}

pub fn portable_detach(
    scope: RuntimeScope,
    bus: &Bus,
    name_or_path: &str,
    extension_image_paths: &[String],
    flags: PortableFlags,
    changes: &mut Vec<PortableChange>,
) -> BusResult {
    let paths = lookup_paths_init(scope, LookupPathsFlags::empty(), None)?;
    let where_ = attached_path(&paths, flags);
    let not_found = || {
        let images = image_and_extensions(name_or_path, extension_image_paths);
        let message = format!(
            "No unit files associated with '{images}' found attached to the system. Image not attached?"
        );
        log_debug!("{message}");
        Error::new(BUS_ERROR_NO_SUCH_UNIT, message)
    };
    let Some((d, entries)) = open_attached(where_)? else {
        return Err(not_found());
    };
    let (unit_files, markers) = find_attached(
        scope,
        bus,
        (&d, &entries),
        where_,
        name_or_path,
        extension_image_paths,
        flags,
    )?;
    if unit_files.is_empty() {
        return Err(not_found());
    }

    // Goes on after an error, and returns the first one.
    let mut ret = Ok(());
    let mut remove = |name: &str, what: &str, unlink_flags| match unlinkat(&d, name, unlink_flags) {
        Ok(()) => {
            portable_changes_add(
                changes,
                PortableChangeType::Unlink,
                &path_join(&[where_, name]),
                None,
            );
        }
        Err(e) => {
            log_debug_errno!(e, "Can't remove {what} {where_}/{name}");
            if e != Errno::ENOENT {
                ret = ret.and(Err(e));
            }
        }
    };
    for item in &unit_files {
        remove(item, "unit file", UnlinkatFlags::NoRemoveDir);
        for suffix in [".d/10-profile.conf", ".d/20-portable.conf"] {
            remove(
                &format!("{item}{suffix}"),
                "drop-in",
                UnlinkatFlags::NoRemoveDir,
            );
        }
        remove(
            &format!("{item}.d"),
            "drop-in directory",
            UnlinkatFlags::RemoveDir,
        );
    }

    for item in &markers {
        let target = match image_target_path(scope, item, flags) {
            Ok(target) => target,
            Err(e) => {
                log_debug_errno!(e, "Failed to determine image path for '{item}', ignoring");
                continue;
            }
        };
        let remove_flags = RemoveFlags::ROOT
            | RemoveFlags::PHYSICAL
            | RemoveFlags::MISSING_OK
            | RemoveFlags::SYNCFS;
        match rm_rf(&target, remove_flags) {
            Ok(()) => portable_changes_add(changes, PortableChangeType::Unlink, &target, None),
            Err(e) => {
                log_debug_errno!(e, "Can't remove image '{target}'");
                if e != Errno::ENOENT {
                    ret = ret.and(Err(e));
                }
            }
        }
    }

    // Only works if nothing else is attached.
    if std::fs::remove_dir(where_).is_ok() {
        portable_changes_add(changes, PortableChangeType::Unlink, where_, None);
    }

    let extensions = extension_image_paths.iter().map(String::as_str);
    log_portable_verb(
        "detached",
        SD_MESSAGE_PORTABLE_DETACHED,
        name_or_path,
        "",
        extensions,
        flags,
    );
    Ok(ret?)
}

fn portable_get_state_internal(
    scope: RuntimeScope,
    bus: &Bus,
    name_or_path: &str,
    extension_image_paths: &[String],
    flags: PortableFlags,
) -> BusResult<PortableState> {
    let paths = lookup_paths_init(scope, LookupPathsFlags::empty(), None)?;
    let where_ = attached_path(&paths, flags);
    let Some((d, entries)) = open_attached(where_)? else {
        return Ok(PortableState::Detached);
    };

    let (mut found_enabled, mut found_running) = (false, false);
    let mut unit_files = IndexSet::new();
    for de in &entries {
        let Some((unit_name, dropin)) = portable_attached_dirent_name(de) else {
            continue;
        };
        if unit_files.contains(unit_name) {
            continue;
        }
        if dropin {
            // Leave it to the entry of the unit if there is one, which says whether it is enabled.
            match faccessat(
                &d,
                unit_name,
                nix::unistd::AccessFlags::F_OK,
                AtFlags::AT_SYMLINK_NOFOLLOW,
            ) {
                Ok(()) => continue,
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    log_debug_errno!(e, "Failed to check if '{where_}/{unit_name}' exists");
                    return Err(e.into());
                }
            }
        }
        if test_chroot_dropin(
            &d,
            where_,
            unit_name,
            name_or_path,
            extension_image_paths,
            false,
        )?
        .is_none()
        {
            continue;
        }
        if !dropin {
            let state = unit_file_lookup_state(scope, &paths, unit_name).map_err(|e| {
                log_debug_errno!(e, "Failed to determine unit file state of '{unit_name}'")
            })?;
            found_enabled |= !matches!(
                state,
                UnitFileState::Static
                    | UnitFileState::Disabled
                    | UnitFileState::Linked
                    | UnitFileState::LinkedRuntime
            );
        }
        found_running |= unit_file_is_active(bus, unit_name)?;
        unit_files.insert(unit_name.to_owned());
    }

    let runtime = flags.contains(PortableFlags::RUNTIME);
    let (state, runtime_state) = if found_running {
        (PortableState::Running, PortableState::RunningRuntime)
    } else if found_enabled {
        (PortableState::Enabled, PortableState::EnabledRuntime)
    } else if !unit_files.is_empty() {
        (PortableState::Attached, PortableState::AttachedRuntime)
    } else {
        (PortableState::Detached, PortableState::Detached)
    };
    Ok(if runtime { runtime_state } else { state })
}

/// Looks into the runtime directories only if there is nothing in the regular ones.
pub fn portable_get_state(
    scope: RuntimeScope,
    bus: &Bus,
    name_or_path: &str,
    extension_image_paths: &[String],
    flags: PortableFlags,
) -> BusResult<PortableState> {
    let get =
        |flags| portable_get_state_internal(scope, bus, name_or_path, extension_image_paths, flags);
    match get(flags - PortableFlags::RUNTIME)? {
        PortableState::Detached => get(flags | PortableFlags::RUNTIME),
        state => Ok(state),
    }
}

pub fn portable_get_profiles(scope: RuntimeScope) -> Result<Vec<String>> {
    let flags =
        ConfFilesFlags::DIRECTORY | ConfFilesFlags::BASENAME | ConfFilesFlags::FILTER_MASKED;
    conf_files_list_strv(None, None, flags, &portable_profile_dirs(scope)?)
}

pub fn portable_profile_validate(scope: RuntimeScope, profile: &str) -> BusResult {
    if !filename_is_valid(profile) {
        let message = format!("Profile name '{profile}' is not valid.");
        return Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message));
    }
    let profiles = portable_get_profiles(scope).map_err(|e| {
        Error::from_errno(
            e,
            format!("Failed to enumerate portable profiles: {}", strerror(e)),
        )
    })?;
    if profiles.iter().any(|p| p == profile) {
        return Ok(());
    }
    let mut message = format!("Profile '{profile}' does not exist, refusing.");
    if !profiles.is_empty() {
        message += &format!(" (Available profiles are: {})", profiles.join(", "));
    }
    Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sd_basic::memfd_util::memfd_new_and_seal;

    fn strings(l: &[&str]) -> Vec<String> {
        l.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn matches() {
        for unit in [
            "foo.service",
            "foo-bar.service",
            "foo@.socket",
            "foo@1.timer",
            "foo.path",
            "foo.target",
        ] {
            assert!(unit_match(unit, &strings(&["x", "foo"])), "{unit}");
            assert!(unit_match(unit, &[]), "{unit}");
        }
        for unit in ["foobar.service", "fo.service", "foo.mount", "foo", "x.foo"] {
            assert!(!unit_match(unit, &strings(&["foo"])), "{unit}");
        }
        assert!(unit_match("foo-bar.service", &strings(&["foo-bar"])));
        assert!(!unit_match("foo-bar.service", &strings(&["foo-baz"])));
    }

    #[test]
    fn marker() {
        let text = make_marker_text("/a/b:c.raw", &IndexMap::new());
        assert_eq!(
            text,
            "# Drop-in created for image '/a/b\\x3ac.raw', do not edit.\n"
        );

        let marker = "/x/minimal_0.raw:/x/app0.raw";
        let t = |image: &str, extensions: &[&str], all| {
            marker_matches_images(marker, image, &strings(extensions), all)
        };
        assert_eq!(t("minimal_0", &["app0"], true), Ok(true));
        assert_eq!(t("/y/minimal_1.raw", &["/y/app0.raw"], true), Ok(true));
        assert_eq!(t("app0", &["minimal"], true), Ok(false));
        assert_eq!(t("minimal", &["app0", "app1"], true), Ok(false));
        assert_eq!(t("minimal", &["app1"], true), Ok(false));
        // The state of one of them.
        assert_eq!(t("minimal", &[], false), Ok(true));
        assert_eq!(t("app0", &[], false), Ok(true));
        assert_eq!(t("app1", &[], false), Ok(false));
        // The second round finds no first image any more.
        assert_eq!(t("minimal", &[], true), Ok(false));
    }

    #[test]
    fn release_log_fields() {
        let t = |content: &str, class| {
            let release = PortableMetadata {
                fd: memfd_new_and_seal(Some("release"), content.as_bytes()).unwrap(),
                source: None,
                image_path: None,
                name: "/etc/os-release".into(),
                selinux_label: None,
            };
            let mut text = String::new();
            append_release_log_fields(&mut text, Some(&release), class, "X").unwrap();
            text
        };
        assert_eq!(
            t("ID=foo\nVERSION_ID=1\n", ImageClass::Portable),
            "LogExtraFields=X=foo_1\n"
        );
        assert_eq!(
            t("ID=foo\nIMAGE_ID=bar\nBUILD_ID=7", ImageClass::Portable),
            "LogExtraFields=X=bar_7\n"
        );
        assert_eq!(
            t("VERSION_ID=1\n", ImageClass::Portable),
            "LogExtraFields=X=1\n"
        );
        assert_eq!(t("ID=foo\n", ImageClass::Sysext), "");
        assert_eq!(
            t("SYSEXT_ID=foo\n", ImageClass::Sysext),
            "LogExtraFields=X=foo\n"
        );
        assert_eq!(t("CONFEXT_ID=foo\n", ImageClass::Sysext), "");
    }

    #[test]
    fn metadata_through_a_socket() {
        let (receiver, sender) = socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::SOCK_CLOEXEC,
        )
        .unwrap();
        let fd = |content: &str| memfd_new_and_seal(Some("x"), content.as_bytes()).unwrap();
        send_metadata(
            sender.as_fd(),
            "/etc/os-release",
            None,
            fd("ID=foo\n").as_fd(),
        )
        .unwrap();
        send_metadata(sender.as_fd(), "b.service", None, fd("[Service]\n").as_fd()).unwrap();
        let label = Some("system_u:object_r:systemd_unit_file_t:s0");
        send_metadata(sender.as_fd(), "a.service", label, fd("[Unit]\n").as_fd()).unwrap();
        drop(sender);
        let (os_release, units) = receive_portable_metadata(receiver.as_fd(), "/image").unwrap();
        let os_release = os_release.unwrap();
        assert_eq!(os_release.name, "/etc/os-release");
        assert_eq!(
            parse_env_file_fd(os_release.fd.as_fd(), "x", ["ID"]),
            Ok([Some("foo".into())])
        );
        let sorted = portable_metadata_to_sorted(&units);
        assert_eq!(
            sorted.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["a.service", "b.service"]
        );
        assert_eq!(sorted[0].image_path.as_deref(), Some("/image"));
        assert_eq!(
            [&sorted[0].selinux_label, &sorted[1].selinux_label].map(Option::as_deref),
            [label, None]
        );
    }
}
