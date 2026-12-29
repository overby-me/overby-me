//! `src/shared/mstack.c`: `foo.mstack/` directories, which describe a stack of overlayfs layers and
//! bind mounts.

use std::cmp::Ordering;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::pipe2;
use sd_basic::chase::{ChaseFlags, chase_fd, chaseat_fd};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::{fd_dup, fd_get_path, fd_reopen_condition, format_proc_fd_path, is_fdcwd};
use sd_basic::fs_util::open_mkdir_at;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::missing_syscall::{
    FSCONFIG_CMD_CREATE, MOUNT_ATTR_RDONLY, MOVE_MOUNT_F_EMPTY_PATH, MOVE_MOUNT_T_EMPTY_PATH,
    MountAttr, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE, fsconfig_cmd, fsconfig_set, fsconfig_set_fd,
    fsmount, fsopen, mount_setattr, move_mount, open_tree,
};
use sd_basic::mount_util::{mount_fd_clone, open_tree_attr_with_fallback};
use sd_basic::path_util::{empty_or_root, empty_to_root, path_compare, path_equal, path_join};
use sd_basic::process_util::{
    ForkFlags, ForkResult, pidref_safe_fork, read_errno, report_errno_and_exit,
};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_children};
use sd_basic::stat_util::stat_verify_directory;
use sd_basic::string_util::strverscmp_improved;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_basic::uid_classification::uid_is_foreign;
use sd_basic::unit_name::unit_name_path_unescape;
use sd_basic::user_util::UID_INVALID;
use sd_basic::vpick::{PickFilter, PickFlags, path_pick};
use sd_basic::{Errno, Result, string_table};
use sd_varlink::Varlink;

use crate::dissect_image::{
    DissectImageFlags, DissectedImage, ImageFilter, VeritySettings, dissect_loop_device_and_warn,
    dissected_image_decrypt, dissected_image_guess_verity_roothash,
    dissected_image_load_verity_sig_partition, dissected_image_mount, dissected_image_relinquish,
    mountfsd_connect, mountfsd_mount_directory_fd, mountfsd_mount_image_fd,
};
use crate::loop_util::{LO_FLAGS_PARTSCAN, loop_device_flock, loop_device_make_by_path_at};

string_table! {
    /// `ImageType` of upstream's discover-image.h.
    pub enum ImageType {
        Directory = "directory",
        Subvolume = "subvolume",
        Raw = "raw",
        Block = "block",
        Mstack = "mstack",
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MStackFlags: u32 {
        /// Create the inode to mount on.
        const MKDIR = 1 << 0;
        const RDONLY = 1 << 1;
    }
}

string_table! {
    /// The order is that in which they are mounted. "rw" has to be behind the layers, since read-only it is the topmost
    /// of them.
    pub enum MStackMountType {
        /// Used as root, the layers and "rw" are for /usr/ only then.
        Root = "root",
        /// A lower, read-only layer of the overlayfs.
        Layer = "layer",
        /// The upper layer of the overlayfs, with the subdirectories "data" and "work".
        Rw = "rw",
        /// Mounted on top of the overlayfs.
        Bind = "bind",
        Robind = "robind",
    }
}

use MStackMountType as T;

pub struct MStackMount {
    pub mount_type: MStackMountType,
    pub what: String,
    pub what_fd: OwnedFd,
    pub mount_fd: Option<OwnedFd>,
    /// Of layers.
    pub sort_key: Option<String>,
    /// Of bind mounts.
    pub r#where: Option<String>,
    pub image_type: ImageType,
    pub dissected_image: Option<DissectedImage>,
}

#[derive(Default)]
pub struct MStack {
    pub path: Option<String>,
    pub mounts: Vec<MStackMount>,
    /// The root is a tmpfs that is thrown away.
    pub has_tmpfs_root: bool,
    pub has_overlayfs: bool,
    /// Index of the mount that is the root, if one is.
    pub root_mount: Option<usize>,
    pub root_mount_fd: Option<OwnedFd>,
    pub usr_mount_fd: Option<OwnedFd>,
}

impl MStackMount {
    /// What to mount, the most processed form of it that there is.
    fn fd(&self) -> Result<BorrowedFd<'_>> {
        match (&self.dissected_image, &self.mount_fd) {
            (Some(m), _) => {
                let fd = m.partition(PartitionDesignator::Root).fsmount_fd.as_ref();
                fd.map(|f| f.as_fd()).ok_or(Errno::EBADF)
            }
            (None, Some(fd)) => Ok(fd.as_fd()),
            (None, None) => Ok(self.what_fd.as_fd()),
        }
    }

    fn is_ro(&self, flags: MStackFlags) -> bool {
        flags.contains(MStackFlags::RDONLY) || matches!(self.mount_type, T::Layer | T::Robind)
    }

    /// For log messages.
    fn name(&self) -> &str {
        self.sort_key
            .as_deref()
            .or(self.r#where.as_deref())
            .unwrap_or(self.mount_type.as_str())
    }
}

fn duplicate(what: &str) -> Errno {
    log_debug!("Duplicate {what}, refusing.");
    Errno::ENOTUNIQ
}

/// Adds the entry `fname` of the directory.
fn mstack_load_one(mstack: &mut MStack, dir: &str, dir_fd: BorrowedFd, fname: &str) -> Result {
    let mut what_fd = openat(
        dir_fd,
        fname,
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open {dir}/{fname}"))?;
    let mut st =
        fstat(&what_fd).map_err(|e| log_debug_errno!(e, "Failed to stat {dir}/{fname}"))?;
    let kind = |st: &nix::sys::stat::FileStat| st.st_mode & libc::S_IFMT;

    let mut what = fname.to_owned();
    let mut unsuffixed = fname;
    let image_type = match kind(&st) {
        libc::S_IFDIR => match fname.strip_suffix(".v") {
            None => ImageType::Directory,
            Some(stem) => {
                // A directory of versions, of which the newest is meant.
                let raw_stem = stem.strip_suffix(".raw");
                unsuffixed = raw_stem.unwrap_or(stem);
                let filter = PickFilter {
                    type_mask: if raw_stem.is_some() {
                        1 << libc::DT_REG
                    } else {
                        1 << libc::DT_DIR | 1 << libc::DT_BLK
                    },
                    basename: None,
                    version: None,
                    architecture: None,
                    suffix: raw_stem.map(|_| ".raw"),
                };
                let result = path_pick(
                    Some(dir),
                    dir_fd,
                    dir_fd,
                    fname,
                    &[filter],
                    PickFlags::ARCHITECTURE,
                )
                .map_err(|e| log_debug_errno!(e, "Failed to resolve '{fname}' directory"))?;
                let Some(result) = result else {
                    log_debug!("Found no suitable entry in '{fname}'.");
                    return Err(Errno::ENOENT);
                };
                (what, what_fd, st) = (result.path, result.fd, result.st);
                match kind(&st) {
                    libc::S_IFDIR => ImageType::Directory,
                    libc::S_IFREG => ImageType::Raw,
                    _ => ImageType::Block,
                }
            }
        },
        libc::S_IFREG => {
            unsuffixed = fname.strip_suffix(".raw").ok_or_else(|| {
                log_debug!("Unexpected suffix of '{dir}/{fname}', refusing.");
                Errno::EBADMSG
            })?;
            ImageType::Raw
        }
        libc::S_IFBLK => ImageType::Block,
        _ => {
            log_debug!("Unexpected inode type of '{dir}/{fname}', refusing.");
            return Err(Errno::EBADMSG);
        }
    };

    let parameter = |prefix| unsuffixed.strip_prefix(prefix).filter(|p| !p.is_empty());
    let has = |t: T| mstack.mounts.iter().any(|m| m.mount_type == t);
    let (mount_type, mut sort_key, mut location) = (parameter("layer@"), None, None);
    let mount_type = if let Some(p) = mount_type {
        // One can be a file and the other a directory, or have several versions.
        if mstack
            .mounts
            .iter()
            .any(|m| m.mount_type == T::Layer && m.sort_key.as_deref() == Some(p))
        {
            return Err(duplicate(&format!("layer '{p}'")));
        }
        log_debug!(
            "Found mstack layer '{p}' ('{what}', owned by UID {})",
            st.st_uid
        );
        sort_key = Some(p.to_owned());
        T::Layer
    } else if unsuffixed == "rw" {
        if has(T::Rw) {
            return Err(duplicate("rw entry"));
        }
        log_debug!("Found mstack rw layer ('{what}')");
        T::Rw
    } else if let Some((t, p)) = parameter("bind@")
        .map(|p| (T::Bind, p))
        .or_else(|| Some((T::Robind, parameter("robind@")?)))
    {
        let p = unit_name_path_unescape(p).inspect_err(|e| {
            log_debug_errno_field!(e, "Cannot unescape path '{p}' of '{dir}/{fname}'");
        })?;
        let same = |m: &MStackMount| {
            matches!(m.mount_type, T::Bind | T::Robind)
                && path_equal(m.r#where.as_deref().unwrap_or_default(), &p)
        };
        if mstack.mounts.iter().any(same) {
            return Err(duplicate("bind entry"));
        }
        log_debug!(
            "Found mstack bind layer '{}' ('{what}')",
            empty_to_root(Some(&p))
        );
        location = Some(p);
        t
    } else if unsuffixed == "root" {
        if has(T::Root) {
            return Err(duplicate("root entry"));
        }
        log_debug!("Found mstack root layer ('{what}')");
        T::Root
    } else {
        log_debug!("Unrecognized entry '{dir}/{fname}', refusing");
        return Err(Errno::EBADMSG);
    };

    mstack.mounts.push(MStackMount {
        mount_type,
        what,
        what_fd,
        mount_fd: None,
        sort_key,
        r#where: location,
        image_type,
        dissected_image: None,
    });
    Ok(())
}

fn mount_compare(a: &MStackMount, b: &MStackMount) -> Ordering {
    let by_path = match (&a.r#where, &b.r#where) {
        (Some(a), Some(b)) => path_compare(a, b),
        (a, b) => a.is_some().cmp(&b.is_some()),
    };
    (a.mount_type as u32)
        .cmp(&(b.mount_type as u32))
        .then(by_path)
        .then_with(|| {
            strverscmp_improved(
                a.sort_key.as_deref().unwrap_or_default(),
                b.sort_key.as_deref().unwrap_or_default(),
            )
        })
}

fn is_bind(t: MStackMountType) -> bool {
    matches!(t, T::Bind | T::Robind)
}

/// Sorts the mounts, and drops or simplifies those that need not be the way they are.
fn mstack_normalize(mstack: &mut MStack) -> Result {
    let mounts = &mut mstack.mounts;
    mounts.sort_by(mount_compare);

    let mut n_layers = mounts.iter().filter(|m| m.mount_type == T::Layer).count();
    let mut has_rw = mounts.iter().any(|m| m.mount_type == T::Rw);
    let mut has_root = mounts.iter().any(|m| m.mount_type == T::Root);
    let at_root = |m: &MStackMount| is_bind(m.mount_type) && empty_or_root(m.r#where.as_deref());
    let mut has_root_bind = mounts.iter().any(at_root);
    let has_usr_bind = mounts.iter().any(|m| {
        is_bind(m.mount_type) && m.r#where.as_deref().is_some_and(|w| path_equal(w, "/usr"))
    });

    // Nothing would be seen of the overlayfs.
    if has_root_bind || has_root && has_usr_bind {
        mounts.retain(|m| !matches!(m.mount_type, T::Layer | T::Rw));
        (n_layers, has_rw) = (0, false);
    }

    // A single layer does not need an overlayfs.
    if n_layers + usize::from(has_rw) == 1 {
        for m in mounts.iter_mut() {
            m.mount_type = match m.mount_type {
                T::Layer => T::Robind,
                T::Rw => T::Bind,
                _ => continue,
            };
            if has_root {
                let flags =
                    OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
                m.what_fd = openat(&m.what_fd, "usr", flags, Mode::empty())
                    .map_err(|e| log_debug_errno!(e, "Failed to open /usr/ subdir"))?;
                m.what = path_join(&[&m.what, "usr"]);
                m.r#where = Some("/usr".to_owned());
            } else {
                m.r#where = Some("/".to_owned());
                has_root_bind = true;
            }
        }
        (n_layers, has_rw) = (0, false);
    }

    if has_root_bind {
        mounts.retain(|m| m.mount_type != T::Root);
        has_root = false;
    }

    mounts.sort_by(mount_compare);
    mstack.root_mount = mounts
        .iter()
        .rposition(|m| m.mount_type == T::Root || at_root(m));
    mstack.has_tmpfs_root = n_layers == 0 && !has_rw && !has_root_bind && !has_root;
    mstack.has_overlayfs = n_layers > 0 || has_rw;
    Ok(())
}

/// Reads the directory. That is `dir_fd`, or with `AT_FDCWD` it is `dir`. `ENOTUNIQ` if entries contradict each other,
/// `EBADMSG` for an entry that is none.
pub fn mstack_load(dir: Option<&str>, dir_fd: BorrowedFd) -> Result<MStack> {
    let mut mstack = MStack {
        path: dir.map(str::to_owned),
        ..Default::default()
    };
    let name = dir.unwrap_or("n/a");
    let own;
    let dir_fd = if is_fdcwd(dir_fd) {
        let path = dir.filter(|d| !d.is_empty()).unwrap_or(".");
        own = open(path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty())
            .map_err(|e| log_debug_errno!(e, "Failed to open '{name}'"))?;
        own.as_fd()
    } else {
        let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        match fd_reopen_condition(dir_fd, flags, OFlag::O_PATH | OFlag::O_DIRECTORY)
            .map_err(|e| log_debug_errno!(e, "Failed to reopen '{name}'"))?
        {
            Some(fd) => {
                own = fd;
                own.as_fd()
            }
            None => dir_fd,
        }
    };
    for de in readdir_all(dir_fd, RecurseDirFlags::IGNORE_DOT)? {
        let fname = de.name.to_str().ok().ok_or(Errno::EILSEQ)?;
        mstack_load_one(&mut mstack, name, dir_fd, fname)?;
    }
    mstack_normalize(&mut mstack)?;
    Ok(mstack)
}

/// Does what a disk image takes with our own privileges, up to a mount that is not attached anywhere.
fn open_image(
    m: &MStackMount,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    flags: MStackFlags,
    dissect_flags: DissectImageFlags,
) -> Result<DissectedImage> {
    let what = &m.what;
    let open_flags = flags
        .contains(MStackFlags::RDONLY)
        .then_some(OFlag::O_RDONLY);
    let l = loop_device_make_by_path_at(
        m.what_fd.as_fd(),
        "",
        open_flags,
        u32::MAX,
        LO_FLAGS_PARTSCAN,
        libc::LOCK_SH,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to allocate loopback device for '{what}'"))?;
    let mut verity = VeritySettings::default();
    let mut image = dissect_loop_device_and_warn(
        &l,
        Some(&verity),
        None,
        image_policy,
        image_filter,
        dissect_flags,
    )?;
    if !image.partition(PartitionDesignator::Root).found {
        log_debug!("Currently images without root partition are not supported.");
        return Err(Errno::EOPNOTSUPP);
    }
    dissected_image_load_verity_sig_partition(&mut image, l.fd(), &mut verity).map_err(|e| {
        log_debug_errno!(e, "Failed to load Verity signature partition of '{what}'")
    })?;
    dissected_image_guess_verity_roothash(&mut image, &mut verity)
        .map_err(|e| log_debug_errno!(e, "Failed to guess Verity root hash of '{what}'"))?;
    dissected_image_decrypt(
        &mut image,
        None,
        None,
        Some(&verity),
        image_policy,
        dissect_flags,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to decrypt image '{what}'"))?;
    dissected_image_mount(
        &mut image,
        None,
        UID_INVALID,
        UID_INVALID,
        None,
        dissect_flags,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to mount image '{what}'"))?;
    loop_device_flock(&l, libc::LOCK_UN)
        .map_err(|e| log_debug_errno!(e, "Failed to unlock loopback block device"))?;
    dissected_image_relinquish(&mut image)
        .map_err(|e| log_debug_errno!(e, "Failed to relinquish DM and loopback block devices"))?;
    Ok(image)
}

/// Makes mounts of all layers, none of which is attached anywhere yet. With a user namespace that is up to mountfsd.
pub fn mstack_open_images(
    mstack: &mut MStack,
    mountfsd_link: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    flags: MStackFlags,
) -> Result {
    let mut own = None;
    let mut link = mountfsd_link;
    if userns_fd.is_some() && link.is_none() {
        link = Some(own.insert(mountfsd_connect()?));
    }

    for m in &mut mstack.mounts {
        let read_only = m.is_ro(flags);
        let mut dissect_flags = DissectImageFlags::DISCARD
            | DissectImageFlags::GENERIC_ROOT
            | DissectImageFlags::REQUIRE_ROOT
            | DissectImageFlags::MOUNT_ROOT_ONLY
            | DissectImageFlags::FSCK
            | DissectImageFlags::USR_NO_ROOT
            | DissectImageFlags::GROWFS
            | DissectImageFlags::ADD_PARTITION_DEVICES
            | DissectImageFlags::PIN_PARTITION_DEVICES
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        dissect_flags.set(DissectImageFlags::READ_ONLY, read_only);
        dissect_flags.set(DissectImageFlags::FOREIGN_UID, userns_fd.is_some());

        if matches!(m.image_type, ImageType::Raw | ImageType::Block) {
            m.dissected_image = Some(match userns_fd {
                Some(_) => mountfsd_mount_image_fd(
                    link.as_deref_mut(),
                    m.what_fd.as_fd(),
                    userns_fd,
                    None,
                    image_policy,
                    None,
                    dissect_flags,
                )?,
                None => open_image(m, image_policy, image_filter, flags, dissect_flags)?,
            });
            log_debug!("Acquired mstack DDI layer '{}'", m.name());
        } else {
            m.mount_fd = Some(match userns_fd {
                Some(_) => mountfsd_mount_directory_fd(
                    link.as_deref_mut(),
                    m.what_fd.as_fd(),
                    userns_fd,
                    dissect_flags,
                )?,
                None => {
                    let attr = MountAttr {
                        attr_set: if read_only { MOUNT_ATTR_RDONLY } else { 0 },
                        attr_clr: if read_only { 0 } else { MOUNT_ATTR_RDONLY },
                        propagation: libc::MS_PRIVATE,
                        userns_fd: 0,
                    };
                    let open_flags =
                        OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | libc::AT_EMPTY_PATH as u32;
                    open_tree_attr_with_fallback(m.fd()?, "", open_flags, &attr).map_err(|e| {
                        log_debug_errno!(e, "Failed to create bind mount inode '{}'", m.name())
                    })?
                }
            });
            log_debug!("Acquired bind mount for layer '{}'.", m.name());
        }
    }
    Ok(())
}

fn fsconfig_add_layer(sb_fd: BorrowedFd, key: &str, layer_fd: BorrowedFd) -> Result {
    log_debug!(
        "Adding '{key}' as layer '{}' to overlayfs.",
        fd_get_path(layer_fd).unwrap_or_default()
    );
    match fsconfig_set_fd(sb_fd, key, layer_fd) {
        Err(e) if e == Errno::EBADF || errno_is_not_supported(e) => {
            // overlayfs takes descriptors since Linux 6.13.
            let path = format_proc_fd_path(layer_fd);
            log_debug_errno!(
                e,
                "FSCONFIG_SET_FD for layer '{key}' failed, falling back to FSCONFIG_SET with '{path}'"
            );
            fsconfig_set(sb_fd, key, Some(&path))
        }
        r => r,
    }
}

/// Opens a subdirectory of the "rw" layer, and creates it if necessary.
fn open_rw_subdir(temp_fd: BorrowedFd, name: &str) -> Result<OwnedFd> {
    open_mkdir_at(temp_fd, name, OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW, 0o755)
        .map_err(|e| log_debug_errno!(e, "Failed to open '{name}' directory below 'rw' layer"))
}

/// In a child with a mount namespace of its own: configures the file system and creates it.
fn configure_overlayfs(
    mstack: &MStack,
    sb_fd: BorrowedFd,
    temp_mount_dir: &str,
    flags: MStackFlags,
    writable: bool,
) -> Result {
    // The kernel wants the topmost layer first.
    for m in mstack
        .mounts
        .iter()
        .rev()
        .filter(|m| matches!(m.mount_type, T::Rw | T::Layer))
    {
        // The mounts have to belong to our user namespace.
        let cloned_fd = mount_fd_clone(m.fd()?, false, None)?;
        // As long as a mount is not attached overlayfs wants the upper directory to be the root of it, while upper and
        // work directory have to be siblings on the same mount. Attaching it for a moment gets around that.
        move_mount(
            cloned_fd.as_fd(),
            "",
            sd_basic::fd_util::AT_FDCWD,
            temp_mount_dir,
            MOVE_MOUNT_F_EMPTY_PATH,
        )?;
        let temp_fd = open(
            temp_mount_dir,
            OFlag::O_PATH | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;

        let add = |key: &str, fd: &OwnedFd, sub: &str| {
            fsconfig_add_layer(sb_fd, key, fd.as_fd())
                .map_err(|e| log_debug_errno!(e, "Failed to set mount layer {key}={}{sub}", m.what))
        };
        if m.mount_type == T::Layer {
            add("lowerdir+", &temp_fd, "")?;
        } else if m.is_ro(flags) {
            let open_flags = OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY;
            match openat(&temp_fd, "data", open_flags, Mode::empty()) {
                Ok(data_fd) => add("lowerdir+", &data_fd, "/data")?,
                // Nothing was ever written.
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err(log_debug_errno!(
                        e,
                        "Failed to open 'data' directory below 'rw' layer"
                    ));
                }
            }
        } else {
            let data_fd = open_rw_subdir(temp_fd.as_fd(), "data")?;
            add("upperdir", &data_fd, "/data")?;
            let work_fd = open_rw_subdir(temp_fd.as_fd(), "work")?;
            let dup_fd = fd_dup(work_fd.as_fd())
                .map_err(|e| log_debug_errno!(e, "Failed to duplicate work fd"))?;
            if let Err(e) = rm_rf_children(dup_fd, RemoveFlags::PHYSICAL, None) {
                log_debug_errno!(
                    e,
                    "Failed to empty 'work' directory below 'rw' layer, ignoring"
                );
            }
            add("workdir", &work_fd, "/work")?;
        }
    }

    if !writable {
        fsconfig_set(sb_fd, "ro", None)
            .map_err(|e| log_debug_errno!(e, "Failed to set read-only mount flag"))?;
    }
    fsconfig_set(sb_fd, "userxattr", None)
        .map_err(|e| log_debug_errno!(e, "Failed to set userxattr mount flag"))?;
    set_source(mstack, sb_fd)?;
    // This has to happen while the layers are attached.
    fsconfig_cmd(sb_fd, FSCONFIG_CMD_CREATE)
        .map_err(|e| log_debug_errno!(e, "Failed to realize overlayfs"))
}

fn set_source(mstack: &MStack, sb_fd: BorrowedFd) -> Result {
    fsconfig_set(
        sb_fd,
        "source",
        Some(mstack.path.as_deref().unwrap_or("mstack")),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to set mount source"))
}

fn rdonly_attr(read_only: bool, propagation: u64) -> MountAttr {
    MountAttr {
        attr_set: if read_only { MOUNT_ATTR_RDONLY } else { 0 },
        attr_clr: if read_only { 0 } else { MOUNT_ATTR_RDONLY },
        propagation,
        userns_fd: 0,
    }
}

fn mstack_make_overlayfs(
    mstack: &MStack,
    temp_mount_dir: &str,
    flags: MStackFlags,
) -> Result<Option<OwnedFd>> {
    const FSOPEN_CLOEXEC: u32 = 1;
    const FSMOUNT_CLOEXEC: u32 = 1;

    if !mstack.has_overlayfs {
        return Ok(None);
    }
    let writable =
        !flags.contains(MStackFlags::RDONLY) && mstack.mounts.iter().any(|m| m.mount_type == T::Rw);
    let sb_fd = fsopen("overlay", FSOPEN_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to create overlayfs"))?;
    let (errno_read, errno_write) =
        pipe2(OFlag::O_CLOEXEC).map_err(|e| log_debug_errno!(e, "Failed to open pipe"))?;

    let fork_flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::REOPEN_LOG
        | ForkFlags::WAIT
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    match pidref_safe_fork("(layerfd)", fork_flags) {
        Ok(ForkResult::Child(_)) => {
            let r = configure_overlayfs(mstack, sb_fd.as_fd(), temp_mount_dir, flags, writable);
            report_errno_and_exit(errno_write.as_fd(), r);
        }
        Ok(ForkResult::Parent(_)) => {}
        Err(e) => {
            drop(errno_write);
            return Err(match read_errno(errno_read.as_fd()) {
                Err(q) if q != Errno::EIO => q,
                _ => e,
            });
        }
    }

    let fd = fsmount(sb_fd.as_fd(), FSMOUNT_CLOEXEC, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to create mount fd"))?;
    mount_setattr(
        fd.as_fd(),
        "",
        libc::AT_EMPTY_PATH as u32,
        &rdonly_attr(!writable, 0),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to mark root bind mount read-only"))?;
    Ok(Some(fd))
}

/// Puts the layers together. `temp_mount_dir` is needed for a moment, invisibly to others.
pub fn mstack_make_mounts(mstack: &mut MStack, temp_mount_dir: &str, flags: MStackFlags) -> Result {
    let mut overlayfs_mnt_fd = mstack_make_overlayfs(mstack, temp_mount_dir, flags)?;
    if overlayfs_mnt_fd.is_some() {
        log_debug!("Acquired mstack overlayfs mount.");
    }

    if let Some(i) = mstack.root_mount {
        let fd = fd_dup(mstack.mounts[i].fd()?)
            .map_err(|e| log_debug_errno!(e, "Failed to create root bind mount"))?;
        mstack.root_mount_fd = Some(fd);
        log_debug!("Acquired mstack root bind mount.");
    } else if mstack.has_tmpfs_root {
        let sb_fd =
            fsopen("tmpfs", 1).map_err(|e| log_debug_errno!(e, "Failed to create tmpfs"))?;
        set_source(mstack, sb_fd.as_fd())?;
        fsconfig_set(sb_fd.as_fd(), "mode", Some("0755"))
            .map_err(|e| log_debug_errno!(e, "Failed to set mount source"))?;
        fsconfig_cmd(sb_fd.as_fd(), FSCONFIG_CMD_CREATE)
            .map_err(|e| log_debug_errno!(e, "Failed to realize tmpfs"))?;
        let fd = fsmount(sb_fd.as_fd(), 1, 0)
            .map_err(|e| log_debug_errno!(e, "Failed to create mount fd"))?;
        mstack.root_mount_fd = Some(fd);
        log_debug!("Acquired root tmpfs mount.");
    }

    // If there is a root, the overlayfs is only for /usr/.
    if let (true, Some(overlayfs), Some(i)) = (
        mstack.root_mount_fd.is_some(),
        &overlayfs_mnt_fd,
        mstack.root_mount,
    ) {
        let open_flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | libc::AT_SYMLINK_NOFOLLOW as u32;
        let fd = open_tree(overlayfs.as_fd(), "usr", open_flags)
            .map_err(|e| log_debug_errno!(e, "Failed to create bind mount inode '/usr/'"))?;
        let attr = rdonly_attr(mstack.mounts[i].is_ro(flags), libc::MS_PRIVATE);
        mount_setattr(fd.as_fd(), "", libc::AT_EMPTY_PATH as u32, &attr)
            .map_err(|e| log_debug_errno!(e, "Failed to mark usr bind mount read-only"))?;
        mstack.usr_mount_fd = Some(fd);
        log_debug!("Acquired mstack overlayfs '/usr/' submount.");
    }
    if mstack.root_mount_fd.is_none() {
        mstack.root_mount_fd = overlayfs_mnt_fd.take();
    }
    Ok(())
}

/// Attaches everything to `where_`, or if there is a `where_fd` to that, which has to be the same directory. Returns
/// the root of it.
pub fn mstack_bind_mounts(
    mstack: &mut MStack,
    where_: Option<&str>,
    where_fd: Option<BorrowedFd>,
    flags: MStackFlags,
) -> Result<OwnedFd> {
    let where_ = where_.ok_or(Errno::EINVAL)?;
    let own;
    let where_fd = match where_fd {
        Some(fd) if !is_fdcwd(fd) => fd,
        Some(_) => {
            let open_flags = OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_DIRECTORY;
            own = open(".", open_flags, Mode::empty())
                .map_err(|e| log_debug_errno!(e, "Failed to open current working directory"))?;
            own.as_fd()
        }
        None => {
            let mut chase_flags = ChaseFlags::MUST_BE_DIRECTORY;
            chase_flags.set(ChaseFlags::MKDIR_0755, flags.contains(MStackFlags::MKDIR));
            own = chase_fd(where_, None, chase_flags)
                .map_err(|e| log_debug_errno!(e, "Failed to open '{where_}'"))?;
            own.as_fd()
        }
    };
    let attach = |fd: BorrowedFd, to: BorrowedFd| {
        move_mount(
            fd,
            "",
            to,
            "",
            MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
        )
    };

    let root_mount_fd = mstack.root_mount_fd.as_ref().ok_or(Errno::EBADF)?;
    attach(root_mount_fd.as_fd(), where_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to attach mstack root mount to '{where_}'"))?;
    log_debug!("Attached mstack root mount to '{where_}'.");
    let open_flags = OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    let root_fd = open(where_, open_flags, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to mount root mount '{where_}'"))?;
    let mount_point = |path: &str, name: &str| {
        let chase_flags =
            ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY;
        chaseat_fd(root_fd.as_fd(), root_fd.as_fd(), path, chase_flags)
            .map_err(|e| log_debug_errno!(e, "Failed to open mount point inode '{name}'"))
    };

    if let Some(fd) = &mstack.usr_mount_fd {
        attach(fd.as_fd(), mount_point("usr", where_)?.as_fd())
            .map_err(|e| log_debug_errno!(e, "Failed to attach bind mount to '/usr/' subdir"))?;
        log_debug!("Attached mstack '/usr/' mount to '{where_}/usr/'.");
    }
    for (i, m) in mstack.mounts.iter().enumerate() {
        if !is_bind(m.mount_type) || Some(i) == mstack.root_mount {
            continue;
        }
        let path = m.r#where.as_deref().unwrap_or_default();
        // Upstream only knows of directories here, not of images.
        attach(m.fd()?, mount_point(path, path)?.as_fd())
            .map_err(|e| log_debug_errno!(e, "Failed to attach bind mount to '{path}' subdir"))?;
        log_debug!("Attached mstack '{path}/' mount to '{where_}/{path}/'.");
    }

    // The root was writable up to now, as mount points may have been created. And what is mounted from now on is to
    // propagate, only that it is disconnected from the host.
    let attr = rdonly_attr(flags.contains(MStackFlags::RDONLY), libc::MS_SHARED);
    mount_setattr(
        root_fd.as_fd(),
        "",
        (libc::AT_EMPTY_PATH | libc::AT_RECURSIVE) as u32,
        &attr,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to mark root bind mount read-only"))?;
    Ok(root_fd)
}

/// The four calls above in one.
#[allow(clippy::too_many_arguments)]
pub fn mstack_apply(
    dir: Option<&str>,
    dir_fd: BorrowedFd,
    where_: Option<&str>,
    temp_mount_dir: Option<&str>,
    mountfsd_link: Option<&mut Varlink>,
    userns_fd: Option<BorrowedFd>,
    image_policy: Option<&ImagePolicy>,
    image_filter: Option<&ImageFilter>,
    flags: MStackFlags,
) -> Result<OwnedFd> {
    struct RemoveDir(String);
    impl Drop for RemoveDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    let mut mstack = mstack_load(dir, dir_fd)?;
    mstack_open_images(
        &mut mstack,
        mountfsd_link,
        userns_fd,
        image_policy,
        image_filter,
        flags,
    )?;
    let own;
    let temp_mount_dir = match temp_mount_dir {
        Some(d) => d,
        None => {
            own = RemoveDir(mkdtemp_malloc(Some("/tmp/mstack-temporary-XXXXXX"))?);
            &own.0
        }
    };
    mstack_make_mounts(&mut mstack, temp_mount_dir, flags)?;
    mstack_bind_mounts(&mut mstack, where_, None, flags)
}

/// Whether nothing in it could be written to.
pub fn mstack_is_read_only(mstack: &MStack) -> bool {
    !mstack.has_tmpfs_root
        && !mstack
            .mounts
            .iter()
            .any(|m| matches!(m.mount_type, T::Root | T::Rw | T::Bind))
}

/// Whether any of the directories belongs to the foreign UID range.
pub fn mstack_is_foreign_uid_owned(mstack: &MStack) -> Result<bool> {
    for m in &mstack.mounts {
        if !matches!(m.image_type, ImageType::Directory | ImageType::Subvolume) {
            continue;
        }
        let st = fstat(&m.what_fd)?;
        stat_verify_directory(&st)?;
        if uid_is_foreign(st.st_uid) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
#[path = "tests/mstack.rs"]
mod tests;
