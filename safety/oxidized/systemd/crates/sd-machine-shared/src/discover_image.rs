//! src/shared/discover-image.c: images of machines, portable services and extensions.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::{FileStat, Mode, fstat, mkdirat, stat};
use nix::unistd::unlink;
use sd_basic::btrfs_util::{
    BtrfsRemoveFlags, BtrfsSnapshotFlags, btrfs_defrag, btrfs_might_be_subvol,
    btrfs_qgroup_set_limit, btrfs_quota_enable, btrfs_quota_scan_ongoing, btrfs_subvol_auto_qgroup,
    btrfs_subvol_get_info_fd, btrfs_subvol_get_subtree_quota_fd, btrfs_subvol_remove,
    btrfs_subvol_set_read_only, btrfs_subvol_set_subtree_quota_limit, btrfs_subvol_snapshot_at,
};
use sd_basic::chase::{
    ChaseFlags, Chased, chase, chase_and_access, chase_and_opendirat_full, chaseat,
    chaseat_prefix_root,
};
use sd_basic::chattr_util::{FS_IMMUTABLE_FL, chattr_fd, chattr_path, read_attr_at, read_attr_fd};
use sd_basic::copy::{CopyFlags, copy_file_atomic};
use sd_basic::dirent_util::read_entries_all;
use sd_basic::env_file::load_env_file_pairs;
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::{AT_FDCWD, XAT_FDROOT, fd_reopen, fd_reopen_condition};
use sd_basic::filesystems::BTRFS_SUPER_MAGIC;
use sd_basic::fs_util::{open_mkdir_at, rename_noreplace};
use sd_basic::hostname_setup::read_etc_hostname;
use sd_basic::id128::{Id128, id128_get_machine};
use sd_basic::image_policy::ImagePolicy;
use sd_basic::label_util::btrfs_subvol_make_label;
use sd_basic::lock_util::{LockFile, make_lock_file, make_lock_file_for};
use sd_basic::mountpoint_util::{
    FileHandle, MountId, is_name_to_handle_at_fatal_error, name_to_handle_at_try_fid,
    path_get_mnt_id_at, path_get_unique_mnt_id_at,
};
use sd_basic::namespace_util::{NamespaceFds, namespace_enter};
use sd_basic::os_util::{
    Extension, ImageClass, image_name_is_valid, load_extension_release_pairs, load_os_release_pairs,
};
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::path_util::{
    empty_or_root, empty_to_root, file_in_same_dir, path_equal, path_extract_directory,
    path_extract_filename, path_join, path_make_absolute_cwd, path_simplify, path_startswith,
    skip_leading_slash,
};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::recurse_dir::{
    RecurseDirEvent, RecurseDirFlags, RecurseDirItem, RecurseDirResult, recurse_dir_at,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf, rm_rf_children};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::stat_util::{fd_is_fs_type, fd_verify_block, path_is_fs_type};
use sd_basic::time::{Usec, timespec_load};
use sd_basic::uid_classification::uid_is_foreign;
use sd_basic::vpick::{PickFilter, PickFlags, PickResult, path_pick};
use sd_basic::xattr_util::fd_getcrtime;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_warning_errno,
};
use sd_dissect::blockdev_util::blockdev_get_device_size;
use sd_dissect::dissect_image::{
    DissectImageFlags, VeritySettings, copy_tree_at_foreign, dissect_loop_device,
    dissected_image_acquire_metadata, dissected_image_decrypt,
    dissected_image_guess_verity_roothash, dissected_image_load_verity_sig_partition,
    mountfsd_connect, mountfsd_make_directory, mountfsd_mount_directory,
    mountfsd_mount_directory_fd,
};
use sd_dissect::extension_util::extension_has_forbidden_content;
use sd_dissect::loop_util::{LO_FLAGS_PARTSCAN, loop_device_make_by_path};
use sd_dissect::mstack::{mstack_is_foreign_uid_owned, mstack_is_read_only, mstack_load};
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_allocate_userns};
use sd_varlink::json::{Builder, Value};

const BLKROSET: libc::c_ulong = 0x125d;
const BLKROGET: libc::c_ulong = 0x125e;

sd_basic::string_table! {
    pub enum ImageType {
        Directory = "directory",
        Subvolume = "subvolume",
        Raw = "raw",
        Block = "block",
        Mstack = "mstack",
    }
}

#[derive(Clone, Debug)]
pub struct Image {
    pub image_type: ImageType,
    /// `None` if it was opened by its path.
    pub class: Option<ImageClass>,
    pub name: String,
    pub path: String,
    /// What the image itself says, see [`image_is_read_only`].
    pub read_only: bool,

    /// 0 if not known, like `mtime`.
    pub crtime: Usec,
    pub mtime: Usec,

    pub fh: Option<FileHandle>,
    pub on_mount_id: u64,
    pub inode: u64,

    /// `u64::MAX` if not known, like the three below.
    pub usage: u64,
    pub usage_exclusive: u64,
    pub limit: u64,
    pub limit_exclusive: u64,

    pub hostname: Option<String>,
    pub machine_id: Id128,
    /// This and the following lists alternate between names and values.
    pub machine_info: Vec<String>,
    pub os_release: Vec<String>,
    pub sysext_release: Vec<String>,
    pub confext_release: Vec<String>,

    /// The above six are filled in, [`image_read_metadata`] was successful.
    pub metadata_valid: bool,
    /// [`image_find`] is known to find the image by its name.
    pub discoverable: bool,
    /// A directory or subvolume that belongs to the foreign UID range.
    pub foreign_uid_owned: bool,
}

/// Where to look for images of a class, the first one with a name wins. The first directories of each are only meant for
/// symlinks. Extensions extend /usr/, and overlayfs refuses a layer that is below another one, so there are no sysexts there.
pub fn image_search_path(class: ImageClass) -> &'static [&'static str] {
    match class {
        ImageClass::Machine => &[
            "/etc/machines",
            "/run/machines",
            "/var/lib/machines",
            "/var/lib/container",
            "/usr/local/lib/machines",
            "/usr/lib/machines",
        ],
        ImageClass::Portable => &[
            "/etc/portables",
            "/run/portables",
            "/var/lib/portables",
            "/usr/local/lib/portables",
            "/usr/lib/portables",
        ],
        ImageClass::Sysext => &["/etc/extensions", "/run/extensions", "/var/lib/extensions"],
        ImageClass::Confext => &[
            "/run/confexts",
            "/var/lib/confexts",
            "/usr/local/lib/confexts",
            "/usr/lib/confexts",
        ],
    }
}

/// What systemd-stub picked up is in /.extra/, for this UKI and for all of them. The latter comes last as it is not trusted.
fn image_search_path_initrd(class: ImageClass) -> &'static [&'static str] {
    match class {
        ImageClass::Machine | ImageClass::Portable => image_search_path(class),
        ImageClass::Sysext => &[
            "/etc/extensions",
            "/run/extensions",
            "/var/lib/extensions",
            "/.extra/sysext",
            "/.extra/global_sysext",
        ],
        ImageClass::Confext => &[
            "/run/confexts",
            "/var/lib/confexts",
            "/usr/local/lib/confexts",
            "/.extra/confext",
            "/.extra/global_confext",
        ],
    }
}

fn image_class_suffix_to_string(class: Option<ImageClass>) -> Option<&'static str> {
    match class? {
        ImageClass::Sysext => Some(".sysext"),
        ImageClass::Confext => Some(".confext"),
        ImageClass::Machine | ImageClass::Portable => None,
    }
}

fn image_root_to_string(class: ImageClass) -> &'static str {
    match class {
        ImageClass::Machine => "/var/lib/machines",
        ImageClass::Portable => "/var/lib/portables",
        ImageClass::Sysext => "/var/lib/extensions",
        ImageClass::Confext => "/var/lib/confexts",
    }
}

fn image_root_runtime_to_string(class: ImageClass) -> &'static str {
    match class {
        ImageClass::Machine => "/run/machines",
        ImageClass::Portable => "/run/portables",
        ImageClass::Sysext => "/run/extensions",
        ImageClass::Confext => "/run/confexts",
    }
}

fn image_dirname_to_string(class: ImageClass) -> &'static str {
    match class {
        ImageClass::Machine => "machines",
        ImageClass::Portable => "portables",
        ImageClass::Sysext => "extensions",
        ImageClass::Confext => "confexts",
    }
}

const AUXILIARY_SUFFIXES: [&str; 9] = [
    ".nspawn",
    ".oci-config",
    ".roothash",
    ".roothash.p7s",
    ".usrhash",
    ".usrhash.p7s",
    ".verity",
    ".raw.tpmstate",
    ".raw.efinvramstate",
];

/// Everywhere a .nspawn file for the image may be, the one next to it being the last.
fn image_settings_path(image: &Image, scope: RuntimeScope) -> Result<Vec<String>> {
    let name = format!("{}.nspawn", image.name);
    let locations = match scope {
        RuntimeScope::System => [
            SdPath::SystemConfiguration,
            SdPath::SystemRuntime,
            SdPath::SystemLibraryPrivate,
        ],
        RuntimeScope::User => [
            SdPath::UserConfiguration,
            SdPath::UserRuntime,
            SdPath::UserLibraryPrivate,
        ],
        #[expect(
            clippy::unreachable,
            reason = "images belong to the system or to a user, an assertion in C, too"
        )]
        RuntimeScope::Global => unreachable!("images belong to the system or to a user"),
    };
    let mut l: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !l.contains(&path) {
            l.push(path);
        }
    };
    for location in locations {
        match sd_path_lookup(location, Some("systemd/nspawn")) {
            Ok(s) => add(path_join(&[&s, &name])),
            Err(Errno::ENXIO) => {}
            Err(_) => return Err(Errno::ENOMEM),
        }
    }
    match file_in_same_dir(&image.path, &name) {
        Ok(p) => add(p),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to generate .nspawn settings path from image path, ignoring"
            );
        }
    }
    Ok(l)
}

fn image_auxiliary_path(image: &Image, suffix: &str) -> Result<String> {
    file_in_same_dir(&image.path, &format!("{}{suffix}", image.name))
}

/// The name of an image, and the suffixes that were removed. One of `format_suffixes` has to be there, that of the class may.
fn extract_image_basename(
    path: &str,
    class_suffix: Option<&str>,
    format_suffixes: Option<&[&str]>,
) -> Result<(String, String)> {
    let filename = path_extract_filename(path)?;
    let mut name = filename.as_str();
    if let Some(suffixes) = format_suffixes {
        name = suffixes
            .iter()
            .find_map(|s| name.strip_suffix(s))
            .ok_or(Errno::EINVAL)?;
    }
    if let Some(suffix) = class_suffix {
        name = name.strip_suffix(suffix).unwrap_or(name);
    }
    if !image_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    Ok((name.to_owned(), filename[name.len()..].to_owned()))
}

/// Returns false if the numbers are not to be relied on at the moment.
fn image_update_quota(i: &mut Image, fd: Option<BorrowedFd>) -> Result<bool> {
    if image_is_vendor(i) || image_is_host(i) {
        return Err(Errno::EROFS);
    }
    if i.image_type != ImageType::Subvolume {
        return Err(Errno::EOPNOTSUPP);
    }

    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let opened = match fd {
        None => Some(nix::fcntl::open(i.path.as_str(), flags, Mode::empty())?),
        Some(fd) => fd_reopen_condition(fd, flags, OFlag::O_PATH)?,
    };
    let fd = opened
        .as_ref()
        .map(AsFd::as_fd)
        .or(fd)
        .ok_or(Errno::EBADF)?;

    if btrfs_quota_scan_ongoing(fd)? {
        return Ok(false);
    }
    let quota = btrfs_subvol_get_subtree_quota_fd(fd, 0)?;
    i.usage = quota.referenced;
    i.usage_exclusive = quota.exclusive;
    i.limit = quota.referenced_max;
    i.limit_exclusive = quota.exclusive_max;
    Ok(true)
}

/// The file handle, and the ID of the mount.
fn get_file_handle(fd: BorrowedFd) -> Result<(Option<FileHandle>, u64)> {
    match name_to_handle_at_try_fid(fd, "", MountId::PreferUnique, libc::AT_EMPTY_PATH) {
        Ok(n) => {
            let id = n
                .unique_mnt_id
                .or(n.mnt_id.map(|id| id as u64))
                .ok_or(Errno::EUNATCH)?;
            return Ok((Some(n.handle), id));
        }
        Err(e) if is_name_to_handle_at_fatal_error(e) => return Err(e),
        Err(_) => {}
    }
    // Directories on overlayfs have no handles on older kernels.
    match path_get_unique_mnt_id_at(fd, "") {
        Err(e) if errno_is_not_supported(e) || e == Errno::EUNATCH => {
            Ok((None, path_get_mnt_id_at(fd, "")? as u64))
        }
        r => Ok((None, r?)),
    }
}

fn is_on_read_only_file_system(fd: BorrowedFd) -> bool {
    // SAFETY: the path is a constant.
    let r = Errno::result(unsafe {
        libc::faccessat(
            fd.as_raw_fd(),
            c"".as_ptr(),
            libc::W_OK,
            libc::AT_EACCESS | libc::AT_EMPTY_PATH,
        )
    });
    r == Err(Errno::EROFS)
}

/// Follows symlinks, as the directories may have symlinks to trees, raw files and block devices elsewhere. Who does not want
/// that passes a resolved path, and what it refers to. `ENOENT` if there is no such image, and `EMEDIUMTYPE` if the file does
/// not look like one. `None` only if it was not `wanted`, but is there.
#[expect(
    clippy::too_many_lines,
    reason = "one function in C, too: what follows for each kind of file from the same few facts"
)]
fn image_make(
    c: Option<ImageClass>,
    pretty: Option<&str>,
    inode: Option<(BorrowedFd, &FileStat)>,
    path: &str,
    wanted: bool,
) -> Result<Option<Image>> {
    debug_assert!(path.starts_with('/'), "the path of an image is absolute");

    let opened;
    let (fd, st) = match inode {
        Some((fd, st)) => (fd, *st),
        None => {
            opened = nix::fcntl::open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())?;
            (opened.as_fd(), fstat(&opened)?)
        }
    };
    let mut read_only = path_startswith(path, "/usr").is_some() || is_on_read_only_file_system(fd);
    let (fh, on_mount_id) = get_file_handle(fd)?;

    let kind = st.st_mode & libc::S_IFMT;
    let image_new = |image_type, name: String, read_only, crtime, mtime| Image {
        image_type,
        class: c,
        name,
        path: path_simplify(path),
        read_only,
        crtime,
        mtime,
        fh: fh.clone(),
        on_mount_id,
        inode: st.st_ino,
        usage: u64::MAX,
        usage_exclusive: u64::MAX,
        limit: u64::MAX,
        limit_exclusive: u64::MAX,
        hostname: None,
        machine_id: Id128::default(),
        machine_info: Vec::new(),
        os_release: Vec::new(),
        sysext_release: Vec::new(),
        confext_release: Vec::new(),
        metadata_valid: false,
        discoverable: false,
        foreign_uid_owned: false,
    };
    let basename = |class_suffix, format_suffixes| match pretty {
        Some(p) => Ok(p.to_owned()),
        None => extract_image_basename(path, class_suffix, format_suffixes).map(|(name, _)| name),
    };
    let class_suffix = image_class_suffix_to_string(c);

    if kind == libc::S_IFDIR {
        if !wanted {
            return Ok(None);
        }
        if path.ends_with(".mstack") {
            let crtime = fd_getcrtime(fd).unwrap_or_else(|e| {
                log_debug_errno!(e, "Unable to read creation time of '{path}', ignoring");
                0
            });
            let name = basename(class_suffix, Some(&[".mstack"]))?;
            let mstack = match mstack_load(Some(path), fd) {
                Ok(mstack) => {
                    read_only = read_only || mstack_is_read_only(&mstack);
                    Some(mstack)
                }
                Err(e) => {
                    log_debug_errno!(e, "Failed to load mstack '{path}', ignoring");
                    read_only = true;
                    None
                }
            };
            let mut image = image_new(ImageType::Mstack, name, read_only, crtime, 0);
            if let Some(mstack) = mstack {
                image.foreign_uid_owned = mstack_is_foreign_uid_owned(&mstack).unwrap_or_else(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to determine if mstack '{path}' is foreign UID owned, assuming it is not"
                    );
                    false
                });
            }
            return Ok(Some(image));
        }

        let name = basename(class_suffix, None)?;
        if btrfs_might_be_subvol(&st) && fd_is_fs_type(fd, BTRFS_SUPER_MAGIC)? {
            let info = btrfs_subvol_get_info_fd(fd)?;
            let mut image = image_new(
                ImageType::Subvolume,
                name,
                info.read_only || read_only,
                info.otime,
                info.ctime,
            );
            image.foreign_uid_owned = uid_is_foreign(st.st_uid);
            let _ = image_update_quota(&mut image, Some(fd));
            return Ok(Some(image));
        }

        let crtime = fd_getcrtime(fd).unwrap_or(0);
        let file_attr = read_attr_fd(fd).unwrap_or(0);
        // No mtime, since it would only be that of the directory at the top.
        let mut image = image_new(
            ImageType::Directory,
            name,
            read_only || file_attr & FS_IMMUTABLE_FL != 0,
            crtime,
            0,
        );
        image.foreign_uid_owned = uid_is_foreign(st.st_uid);
        return Ok(Some(image));
    }

    if kind == libc::S_IFREG && (path.ends_with(".raw") || pretty.is_some()) {
        if !wanted {
            return Ok(None);
        }
        let crtime = fd_getcrtime(fd).unwrap_or(0);
        let name = basename(class_suffix, Some(&[".raw"]))?;
        let mtime = timespec_load(&libc::timespec {
            tv_sec: st.st_mtime,
            tv_nsec: st.st_mtime_nsec,
        });
        let mut image = image_new(
            ImageType::Raw,
            name,
            st.st_mode & 0o222 == 0 || read_only,
            crtime,
            mtime,
        );
        image.usage = st.st_blocks as u64 * 512;
        image.usage_exclusive = image.usage;
        image.limit = st.st_size as u64;
        image.limit_exclusive = image.limit;
        return Ok(Some(image));
    }

    if kind == libc::S_IFBLK {
        if !wanted {
            return Ok(None);
        }
        let name = basename(None, None)?;
        let mut size = u64::MAX;
        match fd_reopen(
            fd,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        ) {
            Err(e) => {
                log_debug_errno!(e, "Failed to open block device '{path}', ignoring");
            }
            Ok(block_fd) => {
                if !read_only {
                    let mut state: libc::c_int = 0;
                    // SAFETY: the kernel writes an int.
                    match Errno::result(unsafe {
                        libc::ioctl(block_fd.as_raw_fd(), BLKROGET as _, &raw mut state)
                    }) {
                        Ok(_) => read_only = state != 0,
                        Err(e) => {
                            log_debug_errno!(
                                e,
                                "Failed to issue BLKROGET on device '{path}', ignoring"
                            );
                        }
                    }
                }
                match blockdev_get_device_size(block_fd.as_fd()) {
                    Ok(s) => size = s,
                    Err(e) => {
                        log_debug_errno!(
                            e,
                            "Failed to issue BLKGETSIZE64 on device '{path}', ignoring"
                        );
                    }
                }
            }
        }
        let mut image = image_new(
            ImageType::Block,
            name,
            st.st_mode & 0o222 == 0 || read_only,
            0,
            0,
        );
        if size != 0 {
            (
                image.usage,
                image.usage_exclusive,
                image.limit,
                image.limit_exclusive,
            ) = (size, size, size, size);
        }
        return Ok(Some(image));
    }

    Err(Errno::EMEDIUMTYPE)
}

/// Without a scope the directories of the user come first, and then those of the system.
fn pick_image_search_path(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    root: Option<&str>,
) -> Result<Vec<String>> {
    match scope {
        None => {
            let mut a = pick_image_search_path(Some(RuntimeScope::User), class, root)?;
            a.extend(pick_image_search_path(
                Some(RuntimeScope::System),
                class,
                root,
            )?);
            Ok(a)
        }
        Some(RuntimeScope::System) => {
            let is_initrd = match chase_and_access(
                "/etc/initrd-release",
                root,
                ChaseFlags::PREFIX_ROOT,
                libc::F_OK,
            ) {
                Ok(()) => true,
                Err(Errno::ENOENT) => false,
                Err(e) => return Err(e),
            };
            let search = if is_initrd {
                image_search_path_initrd(class)
            } else {
                image_search_path(class)
            };
            Ok(search.iter().map(|s| s.to_string()).collect())
        }
        Some(RuntimeScope::User) => {
            if !matches!(class, ImageClass::Machine | ImageClass::Portable) {
                return Ok(Vec::new());
            }
            let mut search = Vec::new();
            for d in [
                SdPath::UserRuntime,
                SdPath::UserStatePrivate,
                SdPath::UserLibraryPrivate,
            ] {
                match sd_path_lookup(d, Some(image_dirname_to_string(class))) {
                    // $XDG_RUNTIME_DIR is not set.
                    Err(Errno::ENXIO) => {}
                    r => search.push(r?),
                }
            }
            Ok(search)
        }
        #[expect(
            clippy::unreachable,
            reason = "images belong to the system or to a user, an assertion in C, too"
        )]
        Some(RuntimeScope::Global) => unreachable!("images belong to the system or to a user"),
    }
}

fn make_possible_filenames(class: ImageClass, image_name: &str) -> Vec<String> {
    let mut l = Vec::new();
    for v_suffix in ["", ".v"] {
        for format_suffix in ["", ".raw", ".mstack"] {
            if let Some(class_suffix) = image_class_suffix_to_string(Some(class)) {
                l.push(format!(
                    "{image_name}{class_suffix}{format_suffix}{v_suffix}"
                ));
            }
            l.push(format!("{image_name}{format_suffix}{v_suffix}"));
        }
    }
    l
}

/// `None` for the root directory of the host. All paths we look at are absolute.
fn open_root(root: Option<&str>) -> Result<Option<OwnedFd>> {
    let Some(root) = root else { return Ok(None) };
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH;
    match nix::fcntl::open(root, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to open root directory '{root}'"
        )),
    }
}

/// The entry of a .v/ directory to use, `fname_path` being the path that ends in `.v`.
fn pick_version(
    root: Option<&str>,
    rfd: BorrowedFd,
    fname_path: &str,
    basename: &str,
    suffix: &str,
) -> Option<PickResult> {
    let type_mask = if suffix.ends_with(".raw") {
        1 << libc::DT_REG | 1 << libc::DT_BLK
    } else {
        1 << libc::DT_DIR
    };
    let filter = PickFilter {
        type_mask,
        basename: Some(basename),
        suffix: Some(suffix),
        ..Default::default()
    };
    let flags = PickFlags::ARCHITECTURE | PickFlags::TRIES | PickFlags::RESOLVE;
    let (shown_root, shown_path) = (empty_to_root(root), skip_leading_slash(fname_path));
    match path_pick(root, rfd, rfd, fname_path, &[filter], flags) {
        Ok(Some(result)) => Some(result),
        Ok(None) => {
            log_debug!(
                "Found versioned directory '{shown_root}{shown_path}', without matching entry, skipping."
            );
            None
        }
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to pick versioned image on '{shown_root}{shown_path}', skipping"
            );
            None
        }
    }
}

/// `None` only if the image was not `wanted`, but exists.
fn image_find_internal(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    name: &str,
    root: Option<&str>,
    wanted: bool,
) -> Result<Option<Image>> {
    if !image_name_is_valid(name) {
        return Err(Errno::ENOENT);
    }
    let names = make_possible_filenames(class, name);
    let root_fd = open_root(root)?;
    let rfd = root_fd.as_ref().map_or(XAT_FDROOT, AsFd::as_fd);
    let found = |image: Option<Image>| {
        Ok(image.map(|mut i| {
            i.discoverable = true;
            i
        }))
    };

    for s in pick_image_search_path(scope, class, root)? {
        let search_path = match chase_and_opendirat_full(rfd, rfd, &s, ChaseFlags::empty()) {
            Ok((p, _)) => p,
            Err(Errno::ENOENT) => continue,
            Err(e) => return Err(e),
        };
        for fname in &names {
            let fname_path = path_join(&[&search_path, fname]);
            // Symlinks are only followed inside of the root directory.
            let Chased {
                path: chased_path,
                fd,
                ..
            } = match chaseat(rfd, rfd, &fname_path, ChaseFlags::empty()) {
                Err(Errno::ENOENT) => continue,
                r => r?,
            };
            let mut fd = fd.ok_or(Errno::ENOENT)?;
            let mut resolved_file = chaseat_prefix_root(&chased_path, root)?;
            let mut st = fstat(&fd)?;
            let kind = st.st_mode & libc::S_IFMT;

            if fname.ends_with(".raw") {
                if kind != libc::S_IFREG {
                    log_debug!("Ignoring non-regular file '{fname}' with .raw suffix.");
                    continue;
                }
            } else if fname.ends_with(".mstack") {
                if kind != libc::S_IFDIR {
                    log_debug!("Ignoring non-directory '{fname}' with .mstack suffix.");
                    continue;
                }
            } else if fname.ends_with(".v") {
                if kind != libc::S_IFDIR {
                    log_debug!("Ignoring non-directory file '{fname}' with .v suffix.");
                    continue;
                }
                // Upstream aborts if it is the name itself that ends in .v, which anybody may ask the daemons for.
                let Some(suffix) = fname[name.len()..].strip_suffix(".v") else {
                    continue;
                };
                let Some(picked) = pick_version(root, rfd, &fname_path, name, suffix) else {
                    continue;
                };
                resolved_file = path_join(&[root.unwrap_or_default(), &picked.path]);
                st = picked.st;
                fd = picked.fd;
            } else if !matches!(kind, libc::S_IFDIR | libc::S_IFBLK) {
                log_debug!(
                    "Ignoring non-directory and non-block device file '{fname}' without suffix."
                );
                continue;
            }

            match image_make(
                Some(class),
                Some(name),
                Some((fd.as_fd(), &st)),
                &resolved_file,
                wanted,
            ) {
                Err(Errno::ENOENT | Errno::EMEDIUMTYPE) => {}
                r => return found(r?),
            }
        }
    }

    if scope == Some(RuntimeScope::System) && class == ImageClass::Machine && name == ".host" {
        return found(image_make(
            Some(class),
            Some(".host"),
            None,
            empty_to_root(root),
            wanted,
        )?);
    }
    Err(Errno::ENOENT)
}

/// `ENOENT` if there is none. Without a scope images of the user win over those of the system.
pub fn image_find(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    name: &str,
    root: Option<&str>,
) -> Result<Image> {
    image_find_internal(scope, class, name, root, true)?.ok_or(Errno::ENOENT)
}

/// What upstream does with `image_find(..., NULL)`: does not look into the image.
pub fn image_exists(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    name: &str,
    root: Option<&str>,
) -> Result<bool> {
    match image_find_internal(scope, class, name, root, false) {
        Ok(_) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Nobody checks whether [`image_find`] would find the image by its name, so it is not `discoverable`.
pub fn image_from_path(path: &str) -> Result<Image> {
    let image = if path_equal(path, "/") {
        image_make(Some(ImageClass::Machine), Some(".host"), None, "/", true)?
    } else {
        image_make(None, None, None, &path_make_absolute_cwd(path)?, true)?
    };
    image.ok_or(Errno::ENOENT)
}

pub fn image_find_harder(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    name_or_path: &str,
    root: Option<&str>,
) -> Result<Image> {
    if image_name_is_valid(name_or_path) {
        return image_find(scope, class, name_or_path, root);
    }
    image_from_path(name_or_path)
}

/// All images, by name.
pub fn image_discover(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    root: Option<&str>,
) -> Result<IndexMap<String, Image>> {
    let mut images = IndexMap::new();
    let root_fd = open_root(root)?;
    let rfd = root_fd.as_ref().map_or(XAT_FDROOT, AsFd::as_fd);
    let class_suffix = image_class_suffix_to_string(Some(class));

    for s in pick_image_search_path(scope, class, root)? {
        let (search_path, mut d) = match chase_and_opendirat_full(rfd, rfd, &s, ChaseFlags::empty())
        {
            Err(Errno::ENOENT) => continue,
            r => r?,
        };
        for de in read_entries_all(&mut d)? {
            let Some(fname) = de.name() else {
                log_debug_errno_field!(
                    Errno::EINVAL,
                    "Skipping directory entry '{}', which doesn't look like an image.",
                    de.name.to_string_lossy()
                );
                continue;
            };
            // Temporary files of sysupdate
            if fname.starts_with(".sysupdate.") {
                continue;
            }

            let fname_path = path_join(&[&search_path, fname]);
            let Chased {
                path: chased_path,
                fd,
                ..
            } = match chaseat(rfd, rfd, &fname_path, ChaseFlags::empty()) {
                Err(Errno::ENOENT) => continue,
                r => r?,
            };
            let mut fd = fd.ok_or(Errno::ENOENT)?;
            let mut resolved_file = chaseat_prefix_root(&chased_path, root)?;
            let mut st = fstat(&fd)?;

            let basename = match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => extract_image_basename(fname, class_suffix, Some(&[".raw"])),
                libc::S_IFDIR => {
                    if let Some(nov) = fname.strip_suffix(".v") {
                        let (name, suffix) = match extract_image_basename(
                            nov,
                            class_suffix,
                            Some(&[".raw", ".mstack", ""]),
                        ) {
                            Ok(v) => v,
                            Err(e) => {
                                log_debug_errno_field!(
                                    e,
                                    "Skipping directory entry '{fname}', which doesn't look like a versioned image."
                                );
                                continue;
                            }
                        };
                        let Some(picked) = pick_version(root, rfd, &fname_path, &name, &suffix)
                        else {
                            continue;
                        };
                        resolved_file = path_join(&[root.unwrap_or_default(), &picked.path]);
                        st = picked.st;
                        fd = picked.fd;
                        Ok((name, suffix))
                    } else {
                        extract_image_basename(fname, class_suffix, Some(&[".mstack", ""]))
                    }
                }
                libc::S_IFBLK => extract_image_basename(fname, None, None),
                _ => {
                    log_debug!(
                        "Skipping directory entry '{fname}', which is neither regular file, directory nor block device."
                    );
                    continue;
                }
            };
            let (pretty, _) = match basename {
                Ok(v) => v,
                Err(e) => {
                    log_debug_errno_field!(
                        e,
                        "Skipping directory entry '{fname}', which doesn't look like an image."
                    );
                    continue;
                }
            };
            if images.contains_key(&pretty) {
                continue;
            }

            match image_make(
                Some(class),
                Some(&pretty),
                Some((fd.as_fd(), &st)),
                &resolved_file,
                true,
            ) {
                Err(Errno::ENOENT | Errno::EMEDIUMTYPE) => {}
                r => {
                    if let Some(image) = r? {
                        images.insert(
                            pretty,
                            Image {
                                discoverable: true,
                                ..image
                            },
                        );
                    }
                }
            }
        }
    }

    if scope == Some(RuntimeScope::System)
        && class == ImageClass::Machine
        && !images.contains_key(".host")
        && let Some(image) =
            image_make(Some(class), Some(".host"), None, empty_to_root(root), true)?
    {
        images.insert(
            ".host".into(),
            Image {
                discoverable: true,
                ..image
            },
        );
    }
    Ok(images)
}

/// In the child process: removes everything in the tree as root of the user namespace.
fn remove_foreign_children(path: &str, userns_fd: BorrowedFd, tree_fd: BorrowedFd) -> Result {
    if let Err(e) = namespace_enter(NamespaceFds {
        userns: Some(userns_fd),
        ..Default::default()
    }) {
        return Err(log_debug_errno!(e, "Failed to join user namespace"));
    }
    let dfd = match fd_reopen(tree_fd, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC) {
        Ok(fd) => fd,
        Err(e) => return Err(log_error_errno!(e, "Failed to reopen tree fd")),
    };
    let flags = RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME | RemoveFlags::CHMOD;
    if let Err(e) = rm_rf_children(dfd, flags, None) {
        return Err(log_error_errno!(
            e,
            "Failed to empty '{path}' directory in foreign UID mode"
        ));
    }
    Ok(())
}

fn unpriv_remove_cb(
    event: RecurseDirEvent,
    item: &RecurseDirItem,
    userns_fd: BorrowedFd,
) -> Result<RecurseDirResult> {
    if event == RecurseDirEvent::Enter
        && let (Some(sx), Some(inode_fd)) = (item.sx, item.inode_fd)
        && u32::from(sx.stx_mode) & libc::S_IFMT == libc::S_IFDIR
        && uid_is_foreign(sx.stx_uid)
    {
        let tree_fd = mountfsd_mount_directory_fd(
            None,
            inode_fd,
            Some(userns_fd),
            DissectImageFlags::FOREIGN_UID,
        )?;
        let path = empty_to_root(item.path);
        let mut except_fds = [userns_fd.as_raw_fd(), tree_fd.as_raw_fd()];
        let flags = ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::WAIT
            | ForkFlags::REOPEN_LOG;
        match pidref_safe_fork_full("rm-tree", None, &mut except_fds, flags) {
            Ok(ForkResult::Parent(_)) => {}
            Ok(ForkResult::Child(_)) => {
                let r = remove_foreign_children(path, userns_fd, tree_fd.as_fd());
                // SAFETY: ends the child without running anything of the parent.
                unsafe {
                    libc::_exit(if r.is_ok() {
                        libc::EXIT_SUCCESS
                    } else {
                        libc::EXIT_FAILURE
                    })
                }
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Process that was supposed to remove subtree '{path}' failed, ignoring"
                );
            }
        }
        // It is empty now.
        return Ok(RecurseDirResult::UnlinkGraceful);
    }
    Ok(if event == RecurseDirEvent::Leave {
        RecurseDirResult::UnlinkGraceful
    } else {
        RecurseDirResult::Continue
    })
}

fn allocate_userns() -> Result<OwnedFd> {
    nsresource_allocate_userns(None, None, NSRESOURCE_UIDS_64K)
        .map_err(|e| log_debug_errno!(e, "Failed to allocate transient user namespace"))
}

/// The main directory of an mstack, and maybe a .v/ directory or two in it, may belong to the user, and others in it to the
/// foreign UID range. So this descends the tree, removes the latter in a user namespace, and the rest directly.
fn unprivileged_remove(i: &Image) -> Result {
    let userns_fd = allocate_userns()?;
    let flags = RecurseDirFlags::IGNORE_DOT
        | RecurseDirFlags::ENSURE_TYPE
        | RecurseDirFlags::SAME_MOUNT
        | RecurseDirFlags::INODE_FD
        | RecurseDirFlags::TOPLEVEL;
    recurse_dir_at(
        AT_FDCWD,
        Some(&i.path),
        libc::STATX_TYPE | libc::STATX_UID,
        Some(u32::MAX),
        flags,
        &mut |event, item| unpriv_remove_cb(event, item, userns_fd.as_fd()),
    )
    .map(drop)
}

fn unlink_graceful(path: &str) {
    match unlink(path) {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(e) => {
            log_debug_errno!(e, "Failed to unlink {path}, ignoring");
        }
    }
}

pub fn image_remove(i: &Image, scope: RuntimeScope) -> Result {
    if image_is_vendor(i) || image_is_host(i) {
        return Err(Errno::EROFS);
    }
    let settings = image_settings_path(i, scope)?;

    // Do not interfere with a running nspawn.
    let _locks = image_path_lock(scope, &i.path, libc::LOCK_EX | libc::LOCK_NB, true)?;

    match i.image_type {
        ImageType::Subvolume => {
            // It may be a symlink.
            if unlink(i.path.as_str()).is_err() {
                btrfs_subvol_remove(
                    &i.path,
                    BtrfsRemoveFlags::RECURSIVE | BtrfsRemoveFlags::QUOTA,
                )?;
            }
        }
        ImageType::Directory | ImageType::Mstack => {
            if i.image_type == ImageType::Directory {
                let _ = chattr_path(&i.path, 0, FS_IMMUTABLE_FL);
            }
            if i.foreign_uid_owned {
                let _ = unprivileged_remove(i);
            }
            rm_rf(
                &i.path,
                RemoveFlags::ROOT | RemoveFlags::PHYSICAL | RemoveFlags::SUBVOLUME,
            )?;
        }
        // Keep device nodes, and remove symlinks to them.
        ImageType::Block if path_startswith(&i.path, "/dev").is_some() => {}
        ImageType::Block | ImageType::Raw => unlink(i.path.as_str())?,
    }

    for j in settings {
        unlink_graceful(&j);
    }
    for suffix in AUXILIARY_SUFFIXES {
        unlink_graceful(&image_auxiliary_path(i, suffix)?);
    }
    Ok(())
}

fn rename_auxiliary_file(path: &str, new_name: &str, suffix: &str) -> Result {
    let rs = file_in_same_dir(path, &format!("{new_name}{suffix}"))?;
    rename_noreplace(AT_FDCWD, path, AT_FDCWD, &rs)
}

pub fn image_rename(i: &mut Image, new_name: &str, scope: RuntimeScope) -> Result {
    if !image_name_is_valid(new_name) {
        return Err(Errno::EINVAL);
    }
    if image_is_vendor(i) || image_is_host(i) {
        return Err(Errno::EROFS);
    }
    let settings = image_settings_path(i, scope)?;

    // Do not interfere with a running nspawn, and make sure that nobody takes the new name after we checked it.
    let _locks = image_path_lock(scope, &i.path, libc::LOCK_EX | libc::LOCK_NB, true)?;
    let _name_lock = image_name_lock(scope, new_name, libc::LOCK_EX | libc::LOCK_NB)?;
    if image_exists(Some(scope), ImageClass::Machine, new_name, None)? {
        return Err(Errno::EEXIST);
    }

    let mut immutable = false;
    let new_path = match i.image_type {
        ImageType::Directory => {
            // Something immutable cannot be renamed.
            immutable = read_attr_at(AT_FDCWD, &i.path).unwrap_or(0) & FS_IMMUTABLE_FL != 0;
            if immutable {
                let _ = chattr_path(&i.path, 0, FS_IMMUTABLE_FL);
            }
            file_in_same_dir(&i.path, new_name)
        }
        ImageType::Subvolume => file_in_same_dir(&i.path, new_name),
        // udev gives the names.
        ImageType::Block if path_startswith(&i.path, "/dev").is_some() => Err(Errno::EROFS),
        ImageType::Block => file_in_same_dir(&i.path, new_name),
        ImageType::Raw => file_in_same_dir(&i.path, &format!("{new_name}.raw")),
        ImageType::Mstack => Err(Errno::EOPNOTSUPP),
    }?;

    rename_noreplace(AT_FDCWD, &i.path, AT_FDCWD, &new_path)?;
    if immutable {
        let _ = chattr_path(&new_path, FS_IMMUTABLE_FL, FS_IMMUTABLE_FL);
    }

    for j in settings {
        match rename_auxiliary_file(&j, new_name, ".nspawn") {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to rename settings file '{j}', ignoring");
            }
        }
    }
    let mut ret = Ok(());
    for suffix in AUXILIARY_SUFFIXES {
        let aux = match image_auxiliary_path(i, suffix) {
            Ok(aux) => aux,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to generate auxiliary path for image '{}' suffix '{suffix}'",
                    i.name
                );
                ret = ret.and(Err(e));
                continue;
            }
        };
        match rename_auxiliary_file(&aux, new_name, suffix) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to rename auxiliary file '{aux}', ignoring");
            }
        }
    }

    i.path = new_path;
    i.name = new_name.to_owned();
    ret
}

fn clone_auxiliary_file(path: &str, new_name: &str, suffix: &str) -> Result {
    let rs = file_in_same_dir(path, &format!("{new_name}{suffix}"))?;
    copy_file_atomic(path, &rs, 0o664, CopyFlags::empty())
}

/// `filename` is an entry in it, or empty.
fn get_pool_directory(scope: RuntimeScope, class: ImageClass, filename: &str) -> Result<String> {
    let root = match scope {
        RuntimeScope::System => sd_path_lookup(SdPath::SystemStatePrivate, None)?,
        RuntimeScope::User => sd_path_lookup(SdPath::UserStatePrivate, None)?,
        RuntimeScope::Global => return Err(Errno::EOPNOTSUPP),
    };
    Ok(path_join(&[
        &root,
        image_dirname_to_string(class),
        filename,
    ]))
}

fn unprivileged_clone(i: &Image, new_path: &str, read_only: bool) -> Result {
    let userns_fd = allocate_userns()?;
    let userns = Some(userns_fd.as_fd());
    let mut link = mountfsd_connect()?;

    let tree_fd = mountfsd_mount_directory(
        Some(&mut link),
        &i.path,
        userns,
        DissectImageFlags::FOREIGN_UID,
    )?;
    let new_fd =
        mountfsd_make_directory(Some(&mut link), new_path, None, DissectImageFlags::empty())?;
    let target_fd = mountfsd_mount_directory_fd(
        Some(&mut link),
        new_fd.as_fd(),
        userns,
        DissectImageFlags::FOREIGN_UID,
    )?;
    drop(link);

    copy_tree_at_foreign(tree_fd.as_fd(), target_fd.as_fd(), userns_fd.as_fd())?;

    // As for clones of other directories.
    if read_only {
        let _ = chattr_fd(new_fd.as_fd(), FS_IMMUTABLE_FL, FS_IMMUTABLE_FL);
    }
    Ok(())
}

pub fn image_clone(i: &Image, new_name: &str, read_only: bool, scope: RuntimeScope) -> Result {
    if !image_name_is_valid(new_name) {
        return Err(Errno::EINVAL);
    }
    let settings = image_settings_path(i, scope)?;

    // Nobody shall take the name after we checked it.
    let _name_lock = image_name_lock(scope, new_name, libc::LOCK_EX | libc::LOCK_NB)?;
    let class = i.class.ok_or(Errno::EOPNOTSUPP)?;
    if image_exists(Some(scope), class, new_name, None)? {
        return Err(Errno::EEXIST);
    }

    match i.image_type {
        ImageType::Subvolume | ImageType::Directory => {
            // This makes a subvolume if possible, even if the source is a plain directory.
            let new_path = get_pool_directory(scope, class, new_name)?;
            if i.foreign_uid_owned {
                unprivileged_clone(i, &new_path, read_only)?;
            } else {
                let mut flags = BtrfsSnapshotFlags::FALLBACK_COPY
                    | BtrfsSnapshotFlags::FALLBACK_DIRECTORY
                    | BtrfsSnapshotFlags::FALLBACK_IMMUTABLE
                    | BtrfsSnapshotFlags::RECURSIVE
                    | BtrfsSnapshotFlags::QUOTA;
                flags.set(BtrfsSnapshotFlags::READ_ONLY, read_only);
                btrfs_subvol_snapshot_at(AT_FDCWD, &i.path, AT_FDCWD, &new_path, flags)?;
                // Unless the source had quota groups that were copied.
                let _ = btrfs_subvol_auto_qgroup(&new_path, 0, true);
            }
        }
        ImageType::Raw => {
            let new_path = get_pool_directory(scope, class, &format!("{new_name}.raw"))?;
            let mode = if read_only { 0o444 } else { 0o644 };
            copy_file_atomic(
                &i.path,
                &new_path,
                mode,
                CopyFlags::CRTIME | CopyFlags::NOCOW_AFTER,
            )?;
        }
        ImageType::Block | ImageType::Mstack => return Err(Errno::EOPNOTSUPP),
    }

    for j in settings {
        match clone_auxiliary_file(&j, new_name, ".nspawn") {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to clone settings {j}, ignoring");
            }
        }
    }
    for suffix in AUXILIARY_SUFFIXES {
        let aux = image_auxiliary_path(i, suffix)?;
        match clone_auxiliary_file(&aux, new_name, suffix) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to clone auxiliary file '{aux}', ignoring");
            }
        }
    }
    Ok(())
}

pub fn image_read_only(i: &mut Image, b: bool, scope: RuntimeScope) -> Result {
    if image_is_vendor(i) || image_is_host(i) || image_is_hidden(i) {
        return Err(Errno::EROFS);
    }
    // Do not interfere with a running nspawn.
    let _locks = image_path_lock(scope, &i.path, libc::LOCK_EX | libc::LOCK_NB, true)?;

    match i.image_type {
        // Only for the subvolume at the top.
        ImageType::Subvolume => btrfs_subvol_set_read_only(&i.path, b)?,
        ImageType::Directory => {
            // The access mode of the directory has an effect on the container itself. This protects the directory at the top
            // at least, and can be read back.
            chattr_path(
                &i.path,
                if b { FS_IMMUTABLE_FL } else { 0 },
                FS_IMMUTABLE_FL,
            )?;
        }
        ImageType::Raw => {
            let st = stat(i.path.as_str())?;
            let mode = st.st_mode & 0o444 | if b { 0 } else { 0o200 };
            nix::sys::stat::fchmodat(
                AT_FDCWD,
                i.path.as_str(),
                Mode::from_bits_truncate(mode),
                nix::sys::stat::FchmodatFlags::FollowSymlink,
            )?;
            // Nothing will fragment it again.
            if b {
                let _ = btrfs_defrag(&i.path);
            }
        }
        ImageType::Block => {
            let flags = OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
            let fd = nix::fcntl::open(i.path.as_str(), flags, Mode::empty())?;
            fd_verify_block(fd.as_fd())?;
            let state = libc::c_int::from(b);
            // SAFETY: the kernel reads an int.
            Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), BLKROSET as _, &raw const state) })?;
        }
        ImageType::Mstack => return Err(Errno::EOPNOTSUPP),
    }
    i.read_only = b;
    Ok(())
}

fn make_lock_dir(scope: RuntimeScope) -> Result {
    let p = runtime_directory_generic(scope, "systemd")?;
    let pfd = open_mkdir_at(AT_FDCWD, &p, OFlag::O_CLOEXEC, 0o755)?;
    let nfd = open_mkdir_at(pfd.as_fd(), "nspawn", OFlag::O_CLOEXEC, 0o755)?;
    match mkdirat(&nfd, "locks", Mode::S_IRWXU) {
        Err(Errno::EEXIST) => Ok(()),
        r => r,
    }
}

/// Both are given up when dropped. There may be none, if locks are turned off, or for the host.
#[derive(Debug, Default)]
pub struct ImagePathLock {
    pub global: Option<LockFile>,
    pub local: Option<LockFile>,
}

/// Takes two locks: a local one next to the image, which may be shared over NFS, and with `global` one in /run/ by device and
/// inode number, which also works for a tree that is a mount point. `EBUSY` for an exclusive lock on the host, `EAGAIN` or
/// `EBUSY` if somebody else has the image.
pub fn image_path_lock(
    scope: RuntimeScope,
    path: &str,
    operation: i32,
    global: bool,
) -> Result<ImagePathLock> {
    if !path.starts_with('/') {
        return Err(Errno::EINVAL);
    }
    let exclusive = match operation & (libc::LOCK_SH | libc::LOCK_EX) {
        libc::LOCK_SH => false,
        libc::LOCK_EX => true,
        _ => return Err(Errno::EINVAL),
    };
    if getenv_bool("SYSTEMD_NSPAWN_LOCK") == Ok(false) {
        return Ok(ImagePathLock::default());
    }

    // Nothing may manipulate the image we run from, so shared locks, which are allowed for containers that use it read-only,
    // need not be taken.
    if path_equal(path, "/") {
        return if exclusive {
            Err(Errno::EBUSY)
        } else {
            Ok(ImagePathLock::default())
        };
    }

    let mut p = None;
    if global {
        match stat(path) {
            Err(e) => {
                log_debug_errno!(e, "Failed to stat() image '{path}', not locking image");
            }
            Ok(st) => {
                let dir = runtime_directory_generic(scope, "systemd/nspawn/locks")?;
                p = Some(match st.st_mode & libc::S_IFMT {
                    libc::S_IFBLK => {
                        format!(
                            "{dir}/block-{}:{}",
                            libc::major(st.st_rdev),
                            libc::minor(st.st_rdev)
                        )
                    }
                    libc::S_IFDIR | libc::S_IFREG => {
                        format!("{dir}/inode-{}:{}", st.st_dev, st.st_ino)
                    }
                    _ => return Err(Errno::ENOTTY),
                });
            }
        }
    }

    let mut locks = ImagePathLock::default();
    // Block devices belong to this host, the other lock is enough for them.
    if path_startswith(path, "/dev/").is_none() {
        match make_lock_file_for(path, operation) {
            Ok(l) => locks.local = Some(l),
            Err(Errno::EROFS) if !exclusive => {
                log_debug_errno!(
                    Errno::EROFS,
                    "Failed to create shared lock for '{path}', ignoring"
                );
            }
            Err(e) => return Err(e),
        }
    }
    if let Some(p) = p {
        let _ = make_lock_dir(scope);
        locks.global = Some(make_lock_file(&p, operation)?);
    }
    Ok(locks)
}

/// `u64::MAX` for no limit.
pub fn image_set_limit(i: &mut Image, referenced_max: u64) -> Result {
    if image_is_vendor(i) || image_is_host(i) {
        return Err(Errno::EROFS);
    }
    if i.image_type != ImageType::Subvolume {
        return Err(Errno::EOPNOTSUPP);
    }
    // For the subvolume itself as well, since once there were no quotas for subtrees.
    let _ = btrfs_qgroup_set_limit(&i.path, 0, referenced_max);
    let _ = btrfs_subvol_auto_qgroup(&i.path, 0, true);
    btrfs_subvol_set_subtree_quota_limit(&i.path, 0, referenced_max)?;
    let _ = image_update_quota(i, None);
    Ok(())
}

pub fn image_set_pool_limit(scope: RuntimeScope, class: ImageClass, referenced_max: u64) -> Result {
    let pool = image_get_pool_path(scope, class)?;
    match btrfs_qgroup_set_limit(&pool, 0, referenced_max) {
        Ok(()) => {}
        Err(e) if errno_is_not_supported(e) => return Err(e),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to set limit on btrfs quota group for '{pool}', ignoring"
            );
        }
    }
    match btrfs_subvol_set_subtree_quota_limit(&pool, 0, referenced_max) {
        Ok(()) => Ok(()),
        Err(e) if errno_is_not_supported(e) => Err(e),
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to set subtree quota limit for '{pool}'"
        )),
    }
}

pub fn image_get_pool_path(scope: RuntimeScope, class: ImageClass) -> Result<String> {
    get_pool_directory(scope, class, "")
}

fn open_pool(scope: RuntimeScope, class: ImageClass) -> Result<OwnedFd> {
    let pool = image_get_pool_path(scope, class)?;
    nix::fcntl::open(
        pool.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
}

pub fn image_get_pool_usage(scope: RuntimeScope, class: ImageClass) -> Result<u64> {
    Ok(btrfs_subvol_get_subtree_quota_fd(open_pool(scope, class)?.as_fd(), 0)?.referenced)
}

pub fn image_get_pool_limit(scope: RuntimeScope, class: ImageClass) -> Result<u64> {
    Ok(btrfs_subvol_get_subtree_quota_fd(open_pool(scope, class)?.as_fd(), 0)?.referenced_max)
}

fn check_btrfs(path: &str) -> Result<bool> {
    match path_is_fs_type(path, BTRFS_SUPER_MAGIC) {
        Err(Errno::ENOENT) => path_is_fs_type(&path_extract_directory(path)?, BTRFS_SUPER_MAGIC),
        r => r,
    }
}

pub fn image_setup_pool(
    scope: RuntimeScope,
    class: ImageClass,
    use_btrfs_subvol: bool,
    use_btrfs_quota: bool,
) -> Result {
    let pool = image_get_pool_path(scope, class)?;
    if !check_btrfs(&pool)? || !use_btrfs_subvol {
        return Ok(());
    }
    let _ = btrfs_subvol_make_label(&pool);
    if !use_btrfs_quota {
        return Ok(());
    }
    if let Err(e) = btrfs_quota_enable(&pool, true) {
        log_warning_errno!(e, "Failed to enable quota for {pool}, ignoring");
    }
    if let Err(e) = btrfs_subvol_auto_qgroup(&pool, 0, true) {
        log_warning_errno!(
            e,
            "Failed to set up default quota hierarchy for {pool}, ignoring"
        );
    }
    Ok(())
}

fn read_directory_metadata(i: &mut Image) -> Result {
    if i.class == Some(ImageClass::Sysext) && extension_has_forbidden_content(&i.path)? {
        log_debug!("Conflicting content found in image {}, refusing.", i.name);
        return Err(Errno::ENOMEDIUM);
    }

    let chase_in_image = |what: &str| match chase(
        what,
        Some(&i.path),
        ChaseFlags::PREFIX_ROOT | ChaseFlags::TRAIL_SLASH,
    ) {
        Ok(c) => Some(c.path),
        Err(Errno::ENOENT) => None,
        Err(e) => {
            log_debug_errno!(e, "Failed to chase {what} in image {}", i.name);
            None
        }
    };
    let hostname = chase_in_image("/etc/hostname").and_then(|path| {
        read_etc_hostname(Some(&path), false)
            .inspect_err(|e| {
                log_debug_errno!(*e, "Failed to read /etc/hostname of image {}", i.name);
            })
            .ok()
    });
    let machine_id = id128_get_machine(Some(&i.path)).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to read machine ID in image {}, ignoring", i.name);
        Id128::default()
    });
    let machine_info = chase_in_image("/etc/machine-info").map_or_else(Vec::new, |path| {
        load_env_file_pairs(&path).unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to parse machine-info data of {}", i.name);
            Vec::new()
        })
    });
    let os_release = load_os_release_pairs(Some(&i.path)).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to read os-release in image, ignoring");
        Vec::new()
    });
    let extension_release = |image_class: ImageClass| {
        let extension = Extension {
            image_class,
            name: &i.name,
            relax_extension_release_check: false,
        };
        load_extension_release_pairs(Some(&i.path), Some(extension)).unwrap_or_else(|e| {
            log_debug_errno!(
                e,
                "Failed to read {}-release in image, ignoring",
                image_class.as_str()
            );
            Vec::new()
        })
    };
    let sysext_release = extension_release(ImageClass::Sysext);
    let confext_release = extension_release(ImageClass::Confext);

    i.hostname = hostname;
    i.machine_id = machine_id;
    i.machine_info = machine_info;
    i.os_release = os_release;
    i.sysext_release = sysext_release;
    i.confext_release = confext_release;
    Ok(())
}

fn read_device_metadata(
    i: &mut Image,
    root: Option<&str>,
    image_policy: Option<&ImagePolicy>,
) -> Result {
    let flags = DissectImageFlags::GENERIC_ROOT
        | DissectImageFlags::REQUIRE_ROOT
        | DissectImageFlags::RELAX_VAR_CHECK
        | DissectImageFlags::READ_ONLY
        | DissectImageFlags::USR_NO_ROOT
        | DissectImageFlags::ADD_PARTITION_DEVICES
        | DissectImageFlags::PIN_PARTITION_DEVICES
        | DissectImageFlags::VALIDATE_OS
        | DissectImageFlags::VALIDATE_OS_EXT
        | DissectImageFlags::ALLOW_USERSPACE_VERITY;
    let path = &i.path;
    let mut verity = VeritySettings::default();

    let d = loop_device_make_by_path(
        path,
        Some(OFlag::O_RDONLY),
        u32::MAX,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_SH,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to create loopback device of '{path}'"))?;
    let mut m = dissect_loop_device(&d, Some(&verity), None, image_policy, None, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to dissect image '{path}'"))?;
    dissected_image_load_verity_sig_partition(&mut m, d.fd(), &mut verity).map_err(|e| {
        log_debug_errno!(e, "Failed to load Verity signature partition of '{path}'")
    })?;
    dissected_image_guess_verity_roothash(&mut m, &mut verity)
        .map_err(|e| log_debug_errno!(e, "Failed to guess Verity root hash of '{path}'"))?;
    dissected_image_decrypt(&mut m, root, None, Some(&verity), image_policy, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to decrypt image '{path}'"))?;

    // Not the name of the file behind the loop device.
    m.image_name = Some(i.name.clone());
    dissected_image_acquire_metadata(&mut m, None, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire metadata from image '{path}'"))?;

    i.hostname = m.hostname.take();
    i.machine_id = m.machine_id;
    i.machine_info = std::mem::take(&mut m.machine_info);
    i.os_release = std::mem::take(&mut m.os_release);
    i.sysext_release = std::mem::take(&mut m.sysext_release);
    i.confext_release = std::mem::take(&mut m.confext_release);
    Ok(())
}

/// Reads host name, machine ID and the release files. `ENOMEDIUM` if a sysext contains what it must not.
pub fn image_read_metadata(
    i: &mut Image,
    root: Option<&str>,
    image_policy: Option<&ImagePolicy>,
    scope: RuntimeScope,
) -> Result {
    let _locks = image_path_lock(scope, &i.path, libc::LOCK_SH | libc::LOCK_NB, true)?;
    match i.image_type {
        ImageType::Subvolume | ImageType::Directory => read_directory_metadata(i)?,
        ImageType::Raw | ImageType::Block => read_device_metadata(i, root, image_policy)?,
        ImageType::Mstack => return Err(Errno::EOPNOTSUPP),
    }
    i.metadata_valid = true;
    Ok(())
}

/// Locks the name of an image, wherever it is. `None` if locks are turned off, and `EBUSY` for the host.
pub fn image_name_lock(
    scope: RuntimeScope,
    name: &str,
    operation: i32,
) -> Result<Option<LockFile>> {
    if name == ".host" {
        return Err(Errno::EBUSY);
    }
    if !image_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    if getenv_bool("SYSTEMD_NSPAWN_LOCK") == Ok(false) {
        return Ok(None);
    }
    let _ = make_lock_dir(scope);
    let p = runtime_directory_generic(scope, "systemd/nspawn/locks")?;
    make_lock_file(&format!("{p}/name-{name}"), operation).map(Some)
}

/// WARNING: this is always false. Upstream compares each directory with itself rather than with the image, and what
/// systemd-portabled does (a symlink for every image that is attached) relies on the result being what it is.
pub fn image_in_search_path(
    scope: Option<RuntimeScope>,
    class: ImageClass,
    root: Option<&str>,
    _image: &str,
) -> bool {
    let Ok(search) = pick_image_search_path(scope, class, root) else {
        return false;
    };
    search.iter().any(|path| {
        let q = if empty_or_root(root) {
            Some(path.as_str())
        } else {
            path_startswith(path, root.unwrap_or("/"))
        };
        let Some(p) = q.and_then(|q| path_startswith(q, path)) else {
            return false;
        };
        let filename = p.split('/').next().unwrap_or_default();
        !filename.is_empty() && p[filename.len()..].trim_start_matches('/').is_empty()
    })
}

/// The release file for the class, empty for a class that has none.
pub fn image_extension_release(image: &Image, class: ImageClass) -> &[String] {
    match class {
        ImageClass::Sysext => &image.sysext_release,
        ImageClass::Confext => &image.confext_release,
        ImageClass::Machine | ImageClass::Portable => &[],
    }
}

pub fn image_is_hidden(i: &Image) -> bool {
    i.name.starts_with('.')
}

/// Hidden images are read-only too: whoever wants to change one is to make a copy.
pub fn image_is_read_only(i: &Image) -> bool {
    image_is_hidden(i) || i.read_only
}

pub fn image_is_vendor(i: &Image) -> bool {
    path_startswith(&i.path, "/usr").is_some()
}

pub fn image_is_host(i: &Image) -> bool {
    i.name == ".host" || path_equal(&i.path, "/")
}

pub fn image_to_json(img: &Image) -> Value {
    let known = |b: Builder, name: &str, v: u64| b.pair_condition(v != u64::MAX, name, v);
    let mut b = Builder::new()
        .string("Type", img.image_type.as_str())
        .string("Class", img.class.map(ImageClass::as_str))
        .string("Name", img.name.as_str())
        .string("Path", img.path.as_str())
        .pair("ReadOnly", image_is_read_only(img))
        .pair_condition(img.crtime != 0, "CreationTimestamp", img.crtime)
        .pair_condition(img.mtime != 0, "ModificationTimestamp", img.mtime);
    b = known(b, "Usage", img.usage);
    b = known(b, "UsageExclusive", img.usage_exclusive);
    b = known(b, "Limit", img.limit);
    known(b, "LimitExclusive", img.limit_exclusive).build()
}

/// Where to download images of this class to.
pub fn image_root_pick(scope: RuntimeScope, c: ImageClass, runtime: bool) -> Result<String> {
    match scope {
        RuntimeScope::System if runtime => Ok(image_root_runtime_to_string(c).into()),
        RuntimeScope::System => Ok(image_root_to_string(c).into()),
        RuntimeScope::User => sd_path_lookup(
            if runtime {
                SdPath::UserRuntime
            } else {
                SdPath::UserStatePrivate
            },
            Some("machines"),
        ),
        RuntimeScope::Global => Err(Errno::EOPNOTSUPP),
    }
}

#[cfg(test)]
#[path = "tests/discover_image.rs"]
mod tests;
