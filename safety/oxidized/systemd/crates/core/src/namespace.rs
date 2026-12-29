//! `src/core/namespace.c`: the types of the sandboxing settings, and the file system part of the
//! sandbox itself.

use std::cmp::Ordering;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::mount::{MntFlags, MsFlags, mount};
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::stat::{Mode, SFlag, fchmod, lstat, mknod, stat};
use nix::unistd::{AccessFlags, access, geteuid, mkdir, symlinkat};
use sd_basic::base_filesystem::base_filesystem_create;
use sd_basic::chase::{CHASE_MAX, ChaseFlags, chase, chase_fd};
use sd_basic::dev_setup::dev_setup;
use sd_basic::errno::{
    errno_is_device_absent, errno_is_disk_space, errno_is_not_supported, errno_is_privilege,
    errno_of,
};
use sd_basic::escape::shell_escape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::{AT_FDCWD, format_proc_fd_path};
use sd_basic::filesystems::OVERLAYFS_SUPER_MAGIC;
use sd_basic::fs_util::{open_mkdir, symlink_idempotent};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::sd_id128_get_boot;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::label_util::{LabelFixFlags, label_fix_full};
use sd_basic::lock_util::posix_lock;
use sd_basic::log::LOG_DEBUG;
use sd_basic::loopback_setup::loopback_setup;
use sd_basic::missing_syscall::{
    FSCONFIG_CMD_CREATE, FSMOUNT_CLOEXEC, FSOPEN_CLOEXEC, MOUNT_ATTR_NODEV, MOUNT_ATTR_NOEXEC,
    MOUNT_ATTR_NOSUID, MOVE_MOUNT_F_EMPTY_PATH, MountAttr, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE,
    fsconfig_cmd, fsconfig_set, fsmount, fsopen, move_mount, open_tree,
};
use sd_basic::mkdir::{mkdir_label, mkdir_p, mkdir_p_label, mkdir_parents, mkdir_parents_label};
use sd_basic::mount_options::MountOptions;
use sd_basic::mount_util::{
    bind_mount_submounts, bind_remount_one_with_mountinfo, bind_remount_recursive_with_mountinfo,
    make_fsmount, make_mount_point_inode_from_path, mode_to_inaccessible_node,
    mount_exchange_graceful, mount_nofollow_verbose, mount_option_mangle, mount_switch_root,
    open_tree_attr_with_fallback, path_get_mount_info_at, remount_idmap_fd, umount_recursive,
};
use sd_basic::mountpoint_util::{
    NESTED_TMPFS_LIMITS, TMPFS_LIMITS_EMPTY_OR_ALMOST, TMPFS_LIMITS_PRIVATE_DEV, TMPFS_LIMITS_RUN,
    is_mount_point_at, path_is_mount_point, path_is_mount_point_full,
};
use sd_basic::namespace_util::{
    NamespaceSelection, NamespaceType, Namespaces, clone_flag_to_namespace_type, fd_is_namespace,
    is_our_namespace, namespace_enter, namespace_open_by_type, pidref_namespace_open,
    userns_acquire,
};
use sd_basic::nsflags::namespace_single_flag_to_string;
use sd_basic::os_util::{Extension, ImageClass, load_extension_release_pairs, parse_os_release};
use sd_basic::path_util::{
    empty_to_root, path_compare, path_equal, path_extract_directory, path_extract_filename,
    path_is_absolute, path_join, path_startswith, prefixed_path_strv_contains,
};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::selinux_util::{mac_selinux_create_file_clear, mac_selinux_create_file_prepare};
use sd_basic::socket_util::{receive_one_fd, send_one_fd, socketpair};
use sd_basic::stat_util::{fd_is_fs_type, is_dir, is_symlink, stat_verify_device_node};
use sd_basic::tmpfile_util::{mkdtemp_malloc, tempfn_random};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::user_util::{
    GID_INVALID, GID_NOBODY, UID_INVALID, UID_NOBODY, gid_is_valid, uid_is_valid,
};
use sd_basic::vpick::{
    PICK_FILTER_IMAGE_DIR, PICK_FILTER_IMAGE_RAW, PickFilter, PickFlags, path_pick,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_warning_errno, log_warning_errno_field, string_table,
};
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, ExtensionReleaseData, VeritySettings, dissect_loop_device,
    dissected_image_decrypt, dissected_image_guess_verity_roothash,
    dissected_image_load_verity_sig_partition, dissected_image_mount,
    dissected_image_new_from_existing_verity, dissected_image_relinquish,
    mountfsd_mount_directory_fd, mountfsd_mount_image_fd, verity_dissect_and_mount,
    verity_settings_load,
};
use sd_dissect::extension_util::{extension_release_validate, parse_env_extension_hierarchies};
use sd_dissect::loop_util::{LO_FLAGS_PARTSCAN, LoopDevice, loop_device_flock, loop_device_make};
use sd_dissect::mstack::{
    MStack, MStackFlags, mstack_bind_mounts, mstack_make_mounts, mstack_open_images,
};
use sd_shared::cryptsetup_util::dlopen_cryptsetup;
use sd_varlink::Varlink;

string_table! {
    pub enum ProtectHome {
        No = "no",
        Yes = "yes",
        ReadOnly = "read-only",
        Tmpfs = "tmpfs",
    }
}

string_table! {
    pub enum ProtectHostname {
        No = "no",
        Yes = "yes",
        Private = "private",
    }
}

string_table! {
    pub enum ProtectSystem {
        No = "no",
        Yes = "yes",
        Full = "full",
        Strict = "strict",
    }
}

string_table! {
    pub enum ProtectProc {
        Default = "default",
        Noaccess = "noaccess",
        Invisible = "invisible",
        Ptraceable = "ptraceable",
    }
}

string_table! {
    pub enum ProcSubset {
        All = "all",
        Pid = "pid",
    }
}

string_table! {
    pub enum PrivateBPF {
        No = "no",
        Yes = "yes",
    }
}

string_table! {
    pub enum PrivateTmp {
        No = "no",
        Connected = "connected",
        Disconnected = "disconnected",
    }
}

string_table! {
    pub enum PrivateUsers {
        No = "no",
        OnlySelf = "self",
        Identity = "identity",
        Full = "full",
        Managed = "managed",
    }
}

string_table! {
    pub enum ProtectControlGroups {
        No = "no",
        Yes = "yes",
        Private = "private",
        Strict = "strict",
    }
}

string_table! {
    pub enum PrivatePIDs {
        No = "no",
        Yes = "yes",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BindMount {
    pub source: String,
    pub destination: String,
    pub read_only: bool,
    pub nodev: bool,
    pub nosuid: bool,
    pub noexec: bool,
    pub recursive: bool,
    pub ignore_enoent: bool,
    pub idmapped: bool,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TemporaryFileSystem {
    pub path: String,
    pub options: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountImageType {
    Discrete,
    Extension,
}

#[derive(Clone, Debug)]
pub struct MountImage {
    pub source: String,
    /// Not used for extension images.
    pub destination: Option<String>,
    pub mount_options: Option<MountOptions>,
    pub ignore_enoent: bool,
    pub kind: MountImageType,
}

/// Upstream's `const ImagePolicy*`, where `None` is the built-in default.
pub type OptionalImagePolicy = Option<ImagePolicy>;

/// A disk image, directory or mstack that was opened early on. The paths are only for messages, except
/// that `directory` is where a root directory gets mounted.
#[derive(Default)]
pub struct PinnedResource {
    pub directory_fd: Option<OwnedFd>,
    pub directory: Option<String>,
    pub image_fd: Option<OwnedFd>,
    pub image: Option<String>,
    pub mstack_loaded: Option<MStack>,
    pub mstack: Option<String>,
}

pub fn pinned_resource_is_set(p: Option<&PinnedResource>) -> bool {
    p.is_some_and(|p| {
        p.directory_fd.is_some()
            || p.directory.is_some()
            || p.image_fd.is_some()
            || p.image.is_some()
            || p.mstack_loaded.is_some()
            || p.mstack.is_some()
    })
}

/// How to set up the file systems of a service.
pub struct NamespaceParameters<'a> {
    pub runtime_scope: RuntimeScope,

    pub rootfs: Option<&'a mut PinnedResource>,
    pub root_image_options: Option<&'a MountOptions>,
    pub root_image_policy: Option<&'a ImagePolicy>,

    pub read_write_paths: &'a [String],
    pub read_only_paths: &'a [String],
    pub inaccessible_paths: &'a [String],
    pub exec_paths: &'a [String],
    pub no_exec_paths: &'a [String],
    pub empty_directories: &'a [String],
    /// Alternating sources and destinations.
    pub symlinks: &'a [String],

    pub bind_mounts: &'a [BindMount],
    pub temporary_filesystems: &'a [TemporaryFileSystem],
    pub mount_images: &'a [MountImage],
    pub mount_image_policy: Option<&'a ImagePolicy>,

    pub tmp_dir: Option<&'a str>,
    pub var_tmp_dir: Option<&'a str>,

    pub creds_path: Option<&'a str>,
    pub log_namespace: Option<&'a str>,

    /// `MS_SHARED` and so on, 0 is the default.
    pub mount_propagation_flag: u64,
    pub verity: Option<&'a mut VeritySettings>,

    pub extension_images: &'a [MountImage],
    pub extension_image_policy: Option<&'a ImagePolicy>,
    pub extension_directories: &'a [String],

    pub propagate_dir: Option<&'a str>,
    pub incoming_dir: Option<&'a str>,

    pub private_namespace_dir: Option<&'a str>,
    pub host_notify_socket: Option<&'a str>,
    pub notify_socket_path: Option<&'a str>,
    pub host_os_release_stage: Option<&'a str>,

    pub ignore_protect_paths: bool,

    pub protect_kernel_tunables: bool,
    pub protect_kernel_modules: bool,
    pub protect_kernel_logs: bool,

    pub private_dev: bool,
    pub private_network: bool,
    pub private_ipc: bool,

    pub mount_apivfs: bool,
    pub bind_log_sockets: bool,
    pub mount_nosuid: bool,

    pub protect_control_groups: ProtectControlGroups,
    pub protect_home: ProtectHome,
    pub protect_hostname: ProtectHostname,
    pub protect_system: ProtectSystem,
    pub protect_proc: ProtectProc,
    pub proc_subset: ProcSubset,
    pub private_bpf: PrivateBPF,
    pub private_tmp: PrivateTmp,
    pub private_var_tmp: PrivateTmp,
    pub private_pids: PrivatePIDs,
    pub private_users: PrivateUsers,

    /// The helper that configures the bpffs we open, see `mount_bpffs()`. It is unset once reaped.
    pub bpffs_pidref: Option<&'a mut PidRef>,
    pub bpffs_socket_fd: Option<BorrowedFd<'a>>,
    pub bpffs_errno_pipe: Option<BorrowedFd<'a>>,

    pub mountfsd_link: Option<&'a mut Varlink>,
}

impl NamespaceParameters<'_> {
    /// Nothing is sandboxed until fields are set.
    pub fn new(runtime_scope: RuntimeScope) -> Self {
        Self {
            runtime_scope,
            rootfs: None,
            root_image_options: None,
            root_image_policy: None,
            read_write_paths: &[],
            read_only_paths: &[],
            inaccessible_paths: &[],
            exec_paths: &[],
            no_exec_paths: &[],
            empty_directories: &[],
            symlinks: &[],
            bind_mounts: &[],
            temporary_filesystems: &[],
            mount_images: &[],
            mount_image_policy: None,
            tmp_dir: None,
            var_tmp_dir: None,
            creds_path: None,
            log_namespace: None,
            mount_propagation_flag: 0,
            verity: None,
            extension_images: &[],
            extension_image_policy: None,
            extension_directories: &[],
            propagate_dir: None,
            incoming_dir: None,
            private_namespace_dir: None,
            host_notify_socket: None,
            notify_socket_path: None,
            host_os_release_stage: None,
            ignore_protect_paths: false,
            protect_kernel_tunables: false,
            protect_kernel_modules: false,
            protect_kernel_logs: false,
            private_dev: false,
            private_network: false,
            private_ipc: false,
            mount_apivfs: false,
            bind_log_sockets: false,
            mount_nosuid: false,
            protect_control_groups: ProtectControlGroups::No,
            protect_home: ProtectHome::No,
            protect_hostname: ProtectHostname::No,
            protect_system: ProtectSystem::No,
            protect_proc: ProtectProc::Default,
            proc_subset: ProcSubset::All,
            private_bpf: PrivateBPF::No,
            private_tmp: PrivateTmp::No,
            private_var_tmp: PrivateTmp::No,
            private_pids: PrivatePIDs::No,
            private_users: PrivateUsers::No,
            bpffs_pidref: None,
            bpffs_socket_fd: None,
            bpffs_errno_pipe: None,
            mountfsd_link: None,
        }
    }
}

/// Why [`setup_namespace`] failed, and at which path, if it was about a particular one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamespaceError {
    pub errno: Errno,
    pub path: Option<String>,
}

impl From<Errno> for NamespaceError {
    fn from(errno: Errno) -> Self {
        Self { errno, path: None }
    }
}

/// Mounted in place of directories that could not be created.
pub const RUN_SYSTEMD_EMPTY: &str = "/run/systemd/empty";

pub fn temporary_filesystem_add(
    t: &mut Vec<TemporaryFileSystem>,
    path: &str,
    options: Option<&str>,
) {
    let options = options.filter(|o| !o.is_empty()).map(Into::into);
    t.push(TemporaryFileSystem {
        path: path.into(),
        options,
    });
}

/// Removes what `setup_tmp_dir_one()` created, unless something is in there already.
pub fn namespace_cleanup_tmpdir(p: &str) {
    if p != RUN_SYSTEMD_EMPTY {
        let _ = std::fs::remove_dir(path_join(&[p, "tmp"]));
        let _ = std::fs::remove_dir(p);
    }
}

fn make_tmp_prefix(prefix: &str) -> Result {
    // Don't do anything unless we know the dir is actually missing.
    match access(prefix, AccessFlags::F_OK) {
        Err(Errno::ENOENT) => {}
        r => return r,
    }

    {
        let _umask = UmaskGuard::new(0o000);
        mkdir_parents(prefix, 0o755)?;
    }

    let t = tempfn_random(prefix, None)?;
    // The umask changes this mode, but fchmod() is needed for the sticky bit anyway.
    let fd = open_mkdir(&t, OFlag::O_EXCL | OFlag::O_CLOEXEC, 0o777)?;
    if let Err(e) = fchmod(&fd, Mode::from_bits_truncate(0o1777)) {
        let _ = std::fs::remove_dir(&t);
        return Err(e);
    }
    if let Err(e) = nix::fcntl::renameat(AT_FDCWD, t.as_str(), AT_FDCWD, prefix) {
        let _ = std::fs::remove_dir(&t);
        // It's fine if someone else created the directory by now.
        return if matches!(e, Errno::EEXIST | Errno::ENOTEMPTY) {
            Ok(())
        } else {
            Err(e)
        };
    }
    Ok(())
}

/// Creates a private directory for `/tmp` or `/var/tmp`, the `prefix`. If the file system is
/// read-only or full, the unit gets an empty read-only directory instead.
pub fn setup_tmp_dir_one(id: &str, prefix: &str) -> Result<String> {
    // With the boot ID obsolete directories are easily identified after a reboot.
    let boot_id = sd_id128_get_boot()?;
    let template = format!("{prefix}/systemd-private-{boot_id}-{id}-XXXXXX");
    make_tmp_prefix(prefix)?;

    let r = {
        let _umask = UmaskGuard::new(0o077);
        mkdtemp_malloc(Some(&template))
    };
    let d = match r {
        Ok(d) => d,
        Err(e) if e == Errno::EROFS || errno_is_disk_space(e) => {
            let _umask = UmaskGuard::new(0o000);
            mkdir_p(RUN_SYSTEMD_EMPTY, 0o500)?;
            return Ok(RUN_SYSTEMD_EMPTY.into());
        }
        Err(e) => return Err(e),
    };

    let inner_dir = path_join(&[&d, "tmp"]);
    let r = {
        let _umask = UmaskGuard::new(0o000);
        mkdir(inner_dir.as_str(), Mode::from_bits_truncate(0o1777))
    };
    if let Err(e) = r {
        let _ = std::fs::remove_dir(&d);
        return Err(e);
    }
    if let Err(e) = label_fix_full(
        AT_FDCWD,
        Some(&inner_dir),
        Some(prefix),
        LabelFixFlags::empty(),
        None,
    ) {
        let _ = std::fs::remove_dir(&inner_dir);
        let _ = std::fs::remove_dir(&d);
        return Err(e);
    }
    Ok(d)
}

/// Drops the POSIX lock of a storage socket.
pub(crate) struct StorageLock<'a>(BorrowedFd<'a>);

impl<'a> StorageLock<'a> {
    pub(crate) fn new(fd: BorrowedFd<'a>) -> Result<Self> {
        posix_lock(fd, libc::LOCK_EX)?;
        Ok(Self(fd))
    }
}

impl Drop for StorageLock<'_> {
    fn drop(&mut self) {
        let _ = posix_lock(self.0, libc::LOCK_UN);
    }
}

/// The socket pair stores a reference to a namespace. Whoever runs this first creates the
/// namespace, which returns true, all others join it.
pub fn setup_shareable_ns(ns_storage_socket: &[OwnedFd; 2], nsflag: i32) -> Result<bool> {
    let ns_name = namespace_single_flag_to_string(nsflag as u64).ok_or(Errno::EINVAL)?;
    let _lock = StorageLock::new(ns_storage_socket[0].as_fd())?;

    match receive_one_fd(
        ns_storage_socket[0].as_fd(),
        libc::MSG_PEEK | libc::MSG_DONTWAIT,
    ) {
        Ok(ns) => return setns(ns, CloneFlags::from_bits_retain(nsflag)).map(|()| false),
        Err(Errno::EAGAIN) => {}
        Err(e) => return Err(e),
    }

    unshare(CloneFlags::from_bits_retain(nsflag))?;
    if nsflag == libc::CLONE_NEWNET {
        let _ = loopback_setup();
    }

    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
    let ns = open(
        format!("/proc/self/ns/{ns_name}").as_str(),
        flags,
        Mode::empty(),
    )?;
    send_one_fd(ns_storage_socket[1].as_fd(), ns.as_fd(), libc::MSG_DONTWAIT)?;
    Ok(true)
}

/// If nothing is stored yet, stores the namespace `path` refers to, and returns true. To be called
/// ahead of [`setup_shareable_ns`], which would create a new one.
pub fn open_shareable_ns_path(
    ns_storage_socket: &[OwnedFd; 2],
    path: &str,
    nsflag: i32,
) -> Result<bool> {
    let kind = clone_flag_to_namespace_type(nsflag as u64).ok_or(Errno::EINVAL)?;
    let _lock = StorageLock::new(ns_storage_socket[0].as_fd())?;

    match receive_one_fd(
        ns_storage_socket[0].as_fd(),
        libc::MSG_PEEK | libc::MSG_DONTWAIT,
    ) {
        Ok(_) => return Ok(false),
        Err(Errno::EAGAIN) => {}
        Err(e) => return Err(e),
    }

    let ns = open(
        path,
        OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    if !fd_is_namespace(ns.as_fd(), Some(kind))? {
        return Err(Errno::EINVAL);
    }
    send_one_fd(ns_storage_socket[1].as_fd(), ns.as_fd(), libc::MSG_DONTWAIT)?;
    Ok(true)
}

const DEV_MOUNT_OPTIONS: MsFlags = MsFlags::MS_NOSUID
    .union(MsFlags::MS_STRICTATIME)
    .union(MsFlags::MS_NOEXEC);

string_table! {
    /// Ordered by priority: of several entries for a path the first one wins.
    enum MountMode {
        Inaccessible = "inaccessible",
        Overlay = "overlay",
        Image = "image",
        Bind = "bind",
        BindRecursive = "bind-recursive",
        PrivateTmp = "private-tmp",
        PrivateDev = "private-dev",
        BindDev = "bind-dev",
        EmptyDir = "empty-dir",
        PrivateSysfs = "private-sysfs",
        BindSysfs = "bind-sysfs",
        Procfs = "procfs",
        PrivateCgroup2fs = "private-cgroup2fs",
        ReadOnly = "read-only",
        ReadWrite = "read-write",
        Noexec = "noexec",
        Exec = "exec",
        Tmpfs = "tmpfs",
        Run = "run",
        /// These three are mounted outside of the root directory, for the following ones to use.
        PrivateTmpfs = "private-tmpfs",
        ExtensionDirectory = "extension-directory",
        ExtensionImage = "extension-image",
        Mqueuefs = "mqueuefs",
        ReadWriteImplicit = "read-write-implicit",
        Bpffs = "bpffs",
    }
}

impl MountMode {
    fn is_outside_root(self) -> bool {
        matches!(
            self,
            Self::ExtensionImage | Self::ExtensionDirectory | Self::PrivateTmpfs
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MountEntryState {
    Pending,
    Applied,
    Skipped,
}

#[derive(Clone, Debug)]
struct MountEntry<'a> {
    path: String,
    /// What the path was before the root directory was prepended, or before a symlink was followed.
    unprefixed_path: Option<String>,
    mode: MountMode,
    /// Whether the path may be missing.
    ignore: bool,
    /// Whether the root directory is part of the path already.
    has_prefix: bool,
    read_only: bool,
    nosuid: bool,
    noexec: bool,
    exec: bool,
    /// The mode to create the source directory with, if it does not exist.
    create_source_dir: Option<libc::mode_t>,
    state: MountEntryState,
    source: Option<String>,
    options: Option<String>,
    /// For new file systems, without `MS_RDONLY`, which is `read_only`.
    flags: MsFlags,
    n_followed: u32,
    image_options: Option<&'a MountOptions>,
    overlay_layers: Vec<String>,
    verity: VeritySettings,
    /// Images of other classes are skipped.
    filter_class: Option<ImageClass>,
    /// The owner that `UID_NOBODY` and `GID_NOBODY` of the file system are mapped to.
    idmap: Option<(libc::uid_t, libc::gid_t)>,
}

impl MountEntry<'_> {
    fn new(path: impl Into<String>, mode: MountMode) -> Self {
        Self {
            path: path.into(),
            unprefixed_path: None,
            mode,
            ignore: false,
            has_prefix: false,
            read_only: false,
            nosuid: false,
            noexec: false,
            exec: false,
            create_source_dir: None,
            state: MountEntryState::Pending,
            source: None,
            options: None,
            flags: MsFlags::empty(),
            n_followed: 0,
            image_options: None,
            overlay_layers: Vec::new(),
            verity: VeritySettings::default(),
            filter_class: None,
            idmap: None,
        }
    }

    fn unprefixed_path(&self) -> &str {
        self.unprefixed_path.as_deref().unwrap_or(&self.path)
    }

    fn consume_prefix(&mut self, new_path: String) {
        self.unprefixed_path = Some(std::mem::replace(&mut self.path, new_path));
        self.has_prefix = true;
    }

    fn is_read_only(&self) -> bool {
        self.read_only || matches!(self.mode, MountMode::ReadOnly | MountMode::Inaccessible)
    }

    fn is_noexec(&self) -> bool {
        use MountMode as M;
        self.noexec
            || matches!(
                self.mode,
                M::Noexec
                    | M::Inaccessible
                    | M::PrivateSysfs
                    | M::BindSysfs
                    | M::Procfs
                    | M::PrivateCgroup2fs
            )
    }

    fn is_exec(&self) -> bool {
        self.exec || self.mode == MountMode::Exec
    }

    fn source(&self) -> &str {
        self.source.as_deref().unwrap_or_default()
    }

    fn should_propagate_to_submounts(&self) -> bool {
        !matches!(
            self.mode,
            MountMode::EmptyDir | MountMode::Tmpfs | MountMode::PrivateTmpfs
        )
    }
}

type MountList<'a> = Vec<MountEntry<'a>>;

/// An entry of the tables below.
struct StaticMount {
    path: &'static str,
    mode: MountMode,
    ignore: bool,
    read_only: bool,
    /// Of the tmpfs.
    options: Option<(&'static str, &'static str)>,
    flags: MsFlags,
}

const fn fixed(path: &'static str, mode: MountMode, ignore: bool) -> StaticMount {
    StaticMount {
        path,
        mode,
        ignore,
        read_only: false,
        options: None,
        flags: MsFlags::empty(),
    }
}

const fn home_tmpfs(path: &'static str, mode: &'static str) -> StaticMount {
    StaticMount {
        read_only: true,
        options: Some((mode, TMPFS_LIMITS_EMPTY_OR_ALMOST)),
        flags: MsFlags::MS_NODEV.union(MsFlags::MS_STRICTATIME),
        ..fixed(path, MountMode::Tmpfs, true)
    }
}

const BIND_LOG_SOCKETS: [&str; 3] = [
    "/run/systemd/journal/socket",
    "/run/systemd/journal/stdout",
    "/run/systemd/journal/dev-log",
];

/// `MountAPIVFS=`, overridden by whatever else is configured for these paths.
const APIVFS_TABLE: &[StaticMount] = &[
    fixed("/proc", MountMode::Procfs, false),
    fixed("/dev", MountMode::BindDev, false),
    fixed("/sys", MountMode::BindSysfs, false),
    StaticMount {
        options: Some(("mode=0755", TMPFS_LIMITS_RUN)),
        flags: MsFlags::MS_NOSUID
            .union(MsFlags::MS_NODEV)
            .union(MsFlags::MS_STRICTATIME),
        ..fixed("/run", MountMode::Run, false)
    },
];

const PROTECT_KERNEL_TUNABLES_PROC_TABLE: &[StaticMount] = &[
    fixed("/proc/acpi", MountMode::ReadOnly, true),
    fixed("/proc/apm", MountMode::ReadOnly, true),
    fixed("/proc/asound", MountMode::ReadOnly, true),
    fixed("/proc/bus", MountMode::ReadOnly, true),
    fixed("/proc/fs", MountMode::ReadOnly, true),
    fixed("/proc/irq", MountMode::ReadOnly, true),
    fixed("/proc/kallsyms", MountMode::Inaccessible, true),
    fixed("/proc/kcore", MountMode::Inaccessible, true),
    fixed("/proc/latency_stats", MountMode::ReadOnly, true),
    fixed("/proc/mtrr", MountMode::ReadOnly, true),
    fixed("/proc/scsi", MountMode::ReadOnly, true),
    fixed("/proc/sys", MountMode::ReadOnly, true),
    fixed("/proc/sysrq-trigger", MountMode::ReadOnly, true),
    fixed("/proc/timer_stats", MountMode::ReadOnly, true),
];

const PROTECT_KERNEL_TUNABLES_SYS_TABLE: &[StaticMount] = &[
    fixed("/sys", MountMode::ReadOnly, false),
    // This one is up to ProtectControlGroups=.
    fixed("/sys/fs/cgroup", MountMode::ReadWriteImplicit, false),
    fixed("/sys/fs/selinux", MountMode::ReadWriteImplicit, true),
    fixed("/sys/kernel/debug", MountMode::ReadOnly, true),
    fixed("/sys/kernel/tracing", MountMode::ReadOnly, true),
];

const PRIVATE_BPF_NO_TABLE: &[StaticMount] = &[fixed("/sys/fs/bpf", MountMode::ReadOnly, true)];

const PROTECT_KERNEL_MODULES_TABLE: &[StaticMount] =
    &[fixed("/usr/lib/modules", MountMode::Inaccessible, true)];

const PROTECT_KERNEL_LOGS_PROC_TABLE: &[StaticMount] =
    &[fixed("/proc/kmsg", MountMode::Inaccessible, true)];
const PROTECT_KERNEL_LOGS_DEV_TABLE: &[StaticMount] =
    &[fixed("/dev/kmsg", MountMode::Inaccessible, true)];

const PROTECT_HOME_READ_ONLY_TABLE: &[StaticMount] = &[
    fixed("/home", MountMode::ReadOnly, true),
    fixed("/run/user", MountMode::ReadOnly, true),
    fixed("/root", MountMode::ReadOnly, true),
];

const PROTECT_HOME_TMPFS_TABLE: &[StaticMount] = &[
    home_tmpfs("/home", "mode=0755"),
    home_tmpfs("/run/user", "mode=0755"),
    home_tmpfs("/root", "mode=0700"),
];

const PROTECT_HOME_YES_TABLE: &[StaticMount] = &[
    fixed("/home", MountMode::Inaccessible, true),
    fixed("/run/user", MountMode::Inaccessible, true),
    fixed("/root", MountMode::Inaccessible, true),
];

const PROTECT_CONTROL_GROUPS_YES_TABLE: &[StaticMount] =
    &[fixed("/sys/fs/cgroup", MountMode::ReadOnly, false)];
const PROTECT_CONTROL_GROUPS_PRIVATE_TABLE: &[StaticMount] =
    &[fixed("/sys/fs/cgroup", MountMode::PrivateCgroup2fs, false)];
const PROTECT_CONTROL_GROUPS_STRICT_TABLE: &[StaticMount] = &[StaticMount {
    read_only: true,
    ..fixed("/sys/fs/cgroup", MountMode::PrivateCgroup2fs, false)
}];

const PROTECT_SYSTEM_YES_TABLE: &[StaticMount] = &[
    fixed("/usr", MountMode::ReadOnly, false),
    fixed("/boot", MountMode::ReadOnly, true),
    fixed("/efi", MountMode::ReadOnly, true),
];

const PROTECT_SYSTEM_FULL_TABLE: &[StaticMount] = &[
    fixed("/usr", MountMode::ReadOnly, false),
    fixed("/boot", MountMode::ReadOnly, true),
    fixed("/efi", MountMode::ReadOnly, true),
    fixed("/etc", MountMode::ReadOnly, false),
];

/// Everything but what other settings are about, which are meant to be orthogonal.
const PROTECT_SYSTEM_STRICT_TABLE: &[StaticMount] = &[
    fixed("/", MountMode::ReadOnly, false),
    fixed("/proc", MountMode::ReadWriteImplicit, false),
    fixed("/sys", MountMode::ReadWriteImplicit, false),
    fixed("/dev", MountMode::ReadWriteImplicit, false),
    fixed("/home", MountMode::ReadWriteImplicit, true),
    fixed("/run/user", MountMode::ReadWriteImplicit, true),
    fixed("/root", MountMode::ReadWriteImplicit, true),
];

const PROTECT_HOSTNAME_YES_TABLE: &[StaticMount] = &[
    fixed("/proc/sys/kernel/hostname", MountMode::ReadOnly, false),
    fixed("/proc/sys/kernel/domainname", MountMode::ReadOnly, false),
];

fn append_access_mounts(
    ml: &mut MountList,
    paths: &[String],
    mode: MountMode,
    forcibly_require_prefix: bool,
) -> Result {
    for i in paths {
        let e = i.strip_prefix('-').unwrap_or(i);
        let ignore = e.len() < i.len();
        let path = e.strip_prefix('+').unwrap_or(e);
        let needs_prefix = path.len() < e.len();
        if !path_is_absolute(path) {
            log_debug!("Path is not absolute: {path}");
            return Err(Errno::EINVAL);
        }
        ml.push(MountEntry {
            ignore,
            has_prefix: !needs_prefix && !forcibly_require_prefix,
            ..MountEntry::new(path, mode)
        });
    }
    Ok(())
}

/// Readable but empty directories, like the "/private/" boundary of DynamicUser=1.
fn append_empty_dir_mounts(ml: &mut MountList, paths: &[String]) {
    ml.extend(paths.iter().map(|path| MountEntry {
        read_only: true,
        options: Some(format!("mode=0755{TMPFS_LIMITS_EMPTY_OR_ALMOST}")),
        flags: MsFlags::MS_NOSUID
            | MsFlags::MS_NOEXEC
            | MsFlags::MS_NODEV
            | MsFlags::MS_STRICTATIME,
        ..MountEntry::new(path, MountMode::EmptyDir)
    }));
}

fn append_bind_mounts(ml: &mut MountList, binds: &[BindMount]) {
    ml.extend(binds.iter().map(|b| MountEntry {
        read_only: b.read_only,
        nosuid: b.nosuid,
        noexec: b.noexec,
        flags: if b.nodev {
            MsFlags::MS_NODEV
        } else {
            MsFlags::empty()
        },
        source: Some(b.source.clone()),
        ignore: b.ignore_enoent,
        idmap: b.idmapped.then_some((b.uid, b.gid)),
        ..MountEntry::new(
            &b.destination,
            if b.recursive {
                MountMode::BindRecursive
            } else {
                MountMode::Bind
            },
        )
    }));
}

fn load_verity(image: &str) -> Result<VeritySettings> {
    let mut verity = VeritySettings::default();
    verity_settings_load(&mut verity, image, None, None)
        .map_err(|e| log_debug_errno!(e, "Failed to check verity root hash of {image}"))?;
    Ok(verity)
}

fn append_mount_images<'a>(ml: &mut MountList<'a>, mount_images: &'a [MountImage]) -> Result {
    for m in mount_images {
        ml.push(MountEntry {
            source: Some(m.source.clone()),
            image_options: m.mount_options.as_ref(),
            ignore: m.ignore_enoent,
            verity: load_verity(&m.source)?,
            ..MountEntry::new(
                m.destination.as_deref().unwrap_or_default(),
                MountMode::Image,
            )
        });
    }
    Ok(())
}

/// The version of the extension to use, `None` if it does not exist, which may be ignored.
fn pick_extension(path: &str, filter: PickFilter, ignore_enoent: bool) -> Result<Option<String>> {
    let flags = PickFlags::ARCHITECTURE | PickFlags::TRIES;
    match path_pick(None, AT_FDCWD, AT_FDCWD, path, &[filter], flags) {
        Err(Errno::ENOENT) | Ok(None) if ignore_enoent => Ok(None),
        Err(e) => Err(e),
        Ok(None) => {
            log_debug!("No matching entry in .v/ directory {path} found.");
            Err(Errno::ENOENT)
        }
        Ok(Some(result)) => Ok(Some(result.path)),
    }
}

/// Each extension is mounted in our private directory first, which the service does not see, and each
/// hierarchy then becomes an overlay of what the extensions have for it.
fn append_extensions<'a>(
    ml: &mut MountList<'a>,
    root: &str,
    private_namespace_dir: Option<&str>,
    hierarchies: &[String],
    mount_images: &'a [MountImage],
    extension_directories: &[String],
) -> Result {
    if (mount_images.is_empty() && extension_directories.is_empty()) || hierarchies.is_empty() {
        return Ok(());
    }
    let private_namespace_dir = private_namespace_dir.ok_or(Errno::EINVAL)?;

    let mut overlays: Vec<Vec<String>> = vec![Vec::new(); hierarchies.len()];
    let mut mount_point = |i: usize| {
        let mount_point = format!("{private_namespace_dir}/unit-extensions/{i}");
        for (overlay, hierarchy) in overlays.iter_mut().zip(hierarchies) {
            overlay.push(path_join(&[&mount_point, hierarchy]));
        }
        mount_point
    };

    for (i, m) in mount_images.iter().enumerate() {
        let Some(path) = pick_extension(&m.source, PICK_FILTER_IMAGE_RAW, m.ignore_enoent)? else {
            continue;
        };
        let verity = load_verity(&path)?;
        ml.push(MountEntry {
            image_options: m.mount_options.as_ref(),
            ignore: m.ignore_enoent,
            source: Some(path),
            has_prefix: true,
            verity,
            ..MountEntry::new(mount_point(i), MountMode::ExtensionImage)
        });
    }

    // Bind mounted in the same place as the images, to check that they are valid trees.
    let mut n = mount_images.len();
    for directory in extension_directories {
        let e = directory.strip_prefix('-').unwrap_or(directory);
        let ignore = e.len() < directory.len();
        let e = e.strip_prefix('+').unwrap_or(e);
        let Some(path) = pick_extension(e, PICK_FILTER_IMAGE_DIR, ignore)? else {
            continue;
        };
        ml.push(MountEntry {
            source: Some(path),
            ignore,
            has_prefix: true,
            read_only: true,
            ..MountEntry::new(mount_point(n), MountMode::ExtensionDirectory)
        });
        n += 1;
    }

    for (hierarchy, overlay_layers) in hierarchies.iter().zip(overlays) {
        ml.push(MountEntry {
            overlay_layers,
            has_prefix: true,
            // If the image has to exist, that failed earlier.
            ignore: true,
            ..MountEntry::new(path_join(&[root, hierarchy]), MountMode::Overlay)
        });
    }
    Ok(())
}

fn append_tmpfs_mounts(ml: &mut MountList, tmpfs: &[TemporaryFileSystem]) -> Result {
    for t in tmpfs {
        if !path_is_absolute(&t.path) {
            log_debug!("Path is not absolute: {}", t.path);
            return Err(Errno::EINVAL);
        }
        let options = format!(
            "mode=0755{NESTED_TMPFS_LIMITS},{}",
            t.options.as_deref().unwrap_or_default()
        );
        let (flags, options) =
            mount_option_mangle(Some(&options), MsFlags::MS_NODEV | MsFlags::MS_STRICTATIME)
                .map_err(|e| log_debug_errno!(e, "Failed to parse mount option '{options}'"))?;
        ml.push(MountEntry {
            read_only: flags.contains(MsFlags::MS_RDONLY),
            options,
            flags: flags - MsFlags::MS_RDONLY,
            ..MountEntry::new(&t.path, MountMode::Tmpfs)
        });
    }
    Ok(())
}

fn private_tmpfs(path: impl Into<String>) -> MountEntry<'static> {
    MountEntry {
        options: Some(format!("mode=0700{NESTED_TMPFS_LIMITS}")),
        flags: MsFlags::MS_NODEV | MsFlags::MS_STRICTATIME,
        ..MountEntry::new(path, MountMode::PrivateTmpfs)
    }
}

fn append_private_tmp_one(
    ml: &mut MountList,
    mode: PrivateTmp,
    path: &str,
    connected_source: Option<&str>,
) {
    match (mode, connected_source) {
        // Without a source it was suppressed, as it would be made inaccessible anyway.
        (PrivateTmp::No, _) | (PrivateTmp::Connected, None) => {}
        (PrivateTmp::Connected, Some(source)) => ml.push(MountEntry {
            read_only: source == RUN_SYSTEMD_EMPTY,
            source: Some(source.into()),
            ..MountEntry::new(path, MountMode::PrivateTmp)
        }),
        (PrivateTmp::Disconnected, _) => ml.push(private_tmpfs(path)),
    }
}

fn append_private_tmp(ml: &mut MountList, p: &NamespaceParameters) -> Result {
    if (p.private_tmp, p.private_var_tmp) != (PrivateTmp::Disconnected, PrivateTmp::Disconnected) {
        append_private_tmp_one(ml, p.private_tmp, "/tmp/", p.tmp_dir);
        append_private_tmp_one(ml, p.private_var_tmp, "/var/tmp/", p.var_tmp_dir);
        return Ok(());
    }

    // Both share a tmpfs.
    let dir = path_join(&[
        p.private_namespace_dir.ok_or(Errno::EINVAL)?,
        "unit-private-tmp",
    ]);
    let bind = |name, path| MountEntry {
        source: Some(path_join(&[&dir, name])),
        create_source_dir: Some(0o1777),
        ..MountEntry::new(path, MountMode::Bind)
    };
    let binds = [bind("tmp", "/tmp/"), bind("var-tmp", "/var/tmp/")];
    ml.push(MountEntry {
        has_prefix: true,
        ..private_tmpfs(dir)
    });
    ml.extend(binds);
    Ok(())
}

fn append_static_mounts(ml: &mut MountList, mounts: &[StaticMount], ignore_protect: bool) {
    ml.extend(mounts.iter().map(|m| MountEntry {
        ignore: m.ignore || ignore_protect,
        read_only: m.read_only,
        options: m.options.map(|(mode, limits)| format!("{mode}{limits}")),
        flags: m.flags,
        ..MountEntry::new(m.path, m.mode)
    }));
}

fn append_protect_control_groups(
    ml: &mut MountList,
    protect: ProtectControlGroups,
    ignore_protect: bool,
) {
    let table = match protect {
        ProtectControlGroups::No => return,
        ProtectControlGroups::Yes => PROTECT_CONTROL_GROUPS_YES_TABLE,
        ProtectControlGroups::Private => PROTECT_CONTROL_GROUPS_PRIVATE_TABLE,
        ProtectControlGroups::Strict => PROTECT_CONTROL_GROUPS_STRICT_TABLE,
    };
    append_static_mounts(ml, table, ignore_protect);
}

fn append_protect_home(ml: &mut MountList, protect_home: ProtectHome, ignore_protect: bool) {
    let table = match protect_home {
        ProtectHome::No => return,
        ProtectHome::ReadOnly => PROTECT_HOME_READ_ONLY_TABLE,
        ProtectHome::Tmpfs => PROTECT_HOME_TMPFS_TABLE,
        ProtectHome::Yes => PROTECT_HOME_YES_TABLE,
    };
    append_static_mounts(ml, table, ignore_protect);
}

fn append_protect_system(ml: &mut MountList, protect_system: ProtectSystem, ignore_protect: bool) {
    let table = match protect_system {
        ProtectSystem::No => return,
        ProtectSystem::Strict => PROTECT_SYSTEM_STRICT_TABLE,
        ProtectSystem::Yes => PROTECT_SYSTEM_YES_TABLE,
        ProtectSystem::Full => PROTECT_SYSTEM_FULL_TABLE,
    };
    append_static_mounts(ml, table, ignore_protect);
}

fn append_private_bpf(
    ml: &mut MountList,
    private_bpf: PrivateBPF,
    protect_kernel_tunables: bool,
    ignore_protect: bool,
) {
    match private_bpf {
        PrivateBPF::No if protect_kernel_tunables => {
            append_static_mounts(ml, PRIVATE_BPF_NO_TABLE, ignore_protect)
        }
        PrivateBPF::No => {}
        PrivateBPF::Yes => ml.push(MountEntry {
            // If not set, the bpffs of the host is made read-only when this fails.
            ignore: !protect_kernel_tunables,
            ..MountEntry::new("/sys/fs/bpf", MountMode::Bpffs)
        }),
    }
}

/// Those that others are made from come first, then the paths are in order, with what contains
/// something ahead of it.
fn mount_path_compare(a: &MountEntry, b: &MountEntry) -> Ordering {
    let first = |mode| (b.mode == mode).cmp(&(a.mode == mode));
    first(MountMode::ExtensionImage)
        .then_with(|| first(MountMode::ExtensionDirectory))
        .then_with(|| first(MountMode::PrivateTmpfs))
        .then_with(|| path_compare(&a.path, &b.path))
        .then_with(|| a.mode.cmp(&b.mode))
}

fn prefix_where_needed(ml: &mut MountList, root_directory: &str) {
    for me in ml.iter_mut().filter(|me| !me.has_prefix) {
        me.consume_prefix(path_join(&[root_directory, &me.path]));
    }
}

/// overlayfs refuses the same directory twice, and compares file systems rather than mounts. This
/// only finds images of the same root hash.
fn verity_has_later_duplicates(later: &[MountEntry], needle: &MountEntry) -> bool {
    !needle.verity.root_hash.is_empty()
        && later.iter().any(|m| {
            m.mode == MountMode::ExtensionImage && m.verity.root_hash == needle.verity.root_hash
        })
}

/// This and the following functions expect the list to be sorted.
fn drop_duplicates(ml: &mut MountList) {
    let duplicate: Vec<bool> = (0..ml.len())
        .map(|i| {
            ml[i].mode == MountMode::ExtensionImage
                && verity_has_later_duplicates(&ml[i + 1..], &ml[i])
        })
        .collect();

    let mut kept: MountList = Vec::with_capacity(ml.len());
    for (f, duplicate) in std::mem::take(ml).into_iter().zip(duplicate) {
        // The first one has the most restrictive mode. What is mounted already has to stay.
        if let Some(previous) = kept.last_mut()
            && path_equal(&f.path, &previous.path)
            && f.state == MountEntryState::Pending
            && previous.state == MountEntryState::Pending
        {
            log_debug!("{} ({}) is duplicate.", f.path, f.mode);
            previous.read_only |= f.is_read_only();
            previous.noexec |= f.is_noexec();
            previous.exec |= f.is_exec();
            continue;
        }
        if duplicate {
            log_debug!("Skipping duplicate extension image {}", f.source());
            continue;
        }
        kept.push(f);
    }
    *ml = kept;
}

fn drop_inaccessible(ml: &mut MountList) {
    let mut clear: Option<String> = None;
    ml.retain(|f| {
        if let Some(clear) = &clear
            && path_startswith(&f.path, clear).is_some()
        {
            log_debug!("{} is masked by {clear}.", f.path);
            return false;
        }
        clear = (f.mode == MountMode::Inaccessible).then(|| f.path.clone());
        true
    });
}

/// Drops what the closest parent has the same access mode as.
fn drop_nop(ml: &mut MountList) {
    let mut kept: MountList = Vec::with_capacity(ml.len());
    for f in std::mem::take(ml) {
        if matches!(
            f.mode,
            MountMode::ReadOnly | MountMode::ReadWrite | MountMode::ReadWriteImplicit
        ) && let Some(found) = kept
            .iter()
            .rev()
            .find(|p| path_startswith(&f.path, &p.path).is_some())
            && found.mode == f.mode
        {
            log_debug!(
                "{} ({}) is made redundant by {} ({})",
                f.path,
                f.mode,
                found.path,
                found.mode
            );
            continue;
        }
        kept.push(f);
    }
    *ml = kept;
}

fn drop_outside_root(ml: &mut MountList, root_directory: &str) {
    ml.retain(|f| {
        if !f.mode.is_outside_root() && path_startswith(&f.path, root_directory).is_none() {
            log_debug!("{} is outside of root directory.", f.path);
            return false;
        }
        true
    });
}

fn sort_and_drop_unused_mounts(ml: &mut MountList, root_directory: &str) {
    ml.sort_by(mount_path_compare);

    drop_duplicates(ml);
    drop_outside_root(ml, root_directory);
    drop_inaccessible(ml);
    drop_nop(ml);
}

/// `ENXIO` if there is no such node to clone.
fn clone_device_node(node: &str, temporary_mount: &str, make_devnode: &mut bool) -> Result {
    let st = match stat(node) {
        Err(Errno::ENOENT) => {
            log_debug_errno_field!(
                Errno::ENOENT,
                "Device node '{node}' to clone does not exist."
            );
            return Err(Errno::ENXIO);
        }
        r => {
            r.map_err(|e| log_debug_errno!(e, "Failed to stat() device node '{node}' to clone"))?
        }
    };
    stat_verify_device_node(&st)
        .map_err(|e| log_debug_errno!(e, "Cannot clone device node '{node}'"))?;

    let dn = format!("{temporary_mount}{node}");
    let mut made = false;
    if *make_devnode {
        let kind = SFlag::from_bits_truncate(st.st_mode);
        // The label of the original, which the policy knows by its path.
        let _ = mac_selinux_create_file_prepare(node, st.st_mode, None);
        let r = mknod(
            dn.as_str(),
            kind,
            Mode::from_bits_truncate(st.st_mode),
            st.st_rdev,
        );
        mac_selinux_create_file_clear();
        match r {
            Ok(()) => made = true,
            // Do not try again for the other nodes either.
            Err(Errno::EPERM) => *make_devnode = false,
            Err(e) => return Err(log_debug_errno!(e, "Failed to mknod '{node}'")),
        }
    }
    if !made {
        match mknod(dn.as_str(), SFlag::S_IFREG, Mode::empty(), 0) {
            Err(e) if e != Errno::EEXIST => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to mknod dummy device node for '{node}'"
                ));
            }
            _ => {}
        }
        // This is good enough, as these nodes belong to root and have no ACLs.
        mount_nofollow_verbose(LOG_DEBUG, Some(node), &dn, None, MsFlags::MS_BIND, None)?;
    }

    // Symlinks like /dev/char/1:9 to ../urandom.
    let Some(bn) = path_startswith(node, "/dev/") else {
        return Ok(());
    };
    let kind = if st.st_mode & libc::S_IFMT == libc::S_IFCHR {
        "char"
    } else {
        "block"
    };
    let (major, minor) = (libc::major(st.st_rdev), libc::minor(st.st_rdev));
    let sl = format!("{temporary_mount}/dev/{kind}/{major}:{minor}");
    let _ = mkdir_parents(&sl, 0o755);
    let t = format!("../{bn}");
    if let Err(e) = symlinkat(t.as_str(), AT_FDCWD, sl.as_str()) {
        log_debug_errno!(e, "Failed to symlink '{t}' to '{sl}', ignoring");
    }
    Ok(())
}

fn bind_mount_device_dir(temporary_mount: &str, dir: &str) -> Result {
    let t = format!("{temporary_mount}{dir}");
    let _ = mkdir(t.as_str(), Mode::from_bits_truncate(0o755));
    mount_nofollow_verbose(LOG_DEBUG, Some(dir), &t, None, MsFlags::MS_BIND, None)
}

fn settle_runtime_dir(scope: RuntimeScope) -> String {
    if scope == RuntimeScope::User {
        format!("/run/user/{}", geteuid())
    } else {
        "/run/".into()
    }
}

/// A directory that is removed when dropped.
struct TemporaryDirectory(String);

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// The same, with something mounted on it.
struct TemporaryMount(String);

impl TemporaryMount {
    /// For a mount that was moved somewhere else.
    fn into_directory(self) -> TemporaryDirectory {
        TemporaryDirectory(std::mem::take(&mut std::mem::ManuallyDrop::new(self).0))
    }
}

impl Drop for TemporaryMount {
    fn drop(&mut self) {
        let _ = umount_recursive(&self.0, MntFlags::empty());
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn create_temporary_mount_point(scope: RuntimeScope) -> Result<TemporaryDirectory> {
    let template = path_join(&[&settle_runtime_dir(scope), "systemd/namespace-XXXXXX"]);
    mkdtemp_malloc(Some(&template))
        .map(TemporaryDirectory)
        .map_err(|e| log_debug_errno!(e, "Failed to create temporary directory '{template}'"))
}

fn mount_private_dev(m: &MountEntry, p: &NamespaceParameters) -> Result {
    let temporary_mount = create_temporary_mount_point(p.runtime_scope)?;
    let t = temporary_mount.0.as_str();
    let dev = TemporaryMount(path_join(&[t, "dev"]));

    let _ = mkdir(dev.0.as_str(), Mode::from_bits_truncate(0o755));
    let options = format!("mode=0755{TMPFS_LIMITS_PRIVATE_DEV}");
    mount_nofollow_verbose(
        LOG_DEBUG,
        Some("tmpfs"),
        &dev.0,
        Some("tmpfs"),
        DEV_MOUNT_OPTIONS,
        Some(&options),
    )?;
    label_fix_full(
        AT_FDCWD,
        Some(&dev.0),
        Some("/dev"),
        LabelFixFlags::empty(),
        None,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to fix label of '{}' as /dev/", dev.0))?;

    bind_mount_device_dir(t, "/dev/pts")?;

    // If /dev/ptmx is a device node, /dev/pts/ptmx cannot be used, as nobody has access to it. In
    // containers it is a symlink to that.
    let mut can_mknod = true;
    if is_symlink("/dev/ptmx").map_err(|e| {
        log_debug_errno!(e, "Failed to detect whether /dev/ptmx is a symlink or not")
    })? {
        let devptmx = format!("{t}/dev/ptmx");
        symlinkat("pts/ptmx", AT_FDCWD, devptmx.as_str())
            .map_err(|e| log_debug_errno!(e, "Failed to create symlink '{devptmx}' to pts/ptmx"))?;
    } else {
        clone_device_node("/dev/ptmx", t, &mut can_mknod)?;
    }

    bind_mount_device_dir(t, "/dev/shm")?;
    for d in ["/dev/mqueue", "/dev/hugepages"] {
        let _ = bind_mount_device_dir(t, d);
    }

    // Without a root directory of its own we assume that the service sees /run/systemd/journal/. If
    // not, accessing /dev/log is ENOENT either way.
    if !pinned_resource_is_set(p.rootfs.as_deref()) || p.bind_log_sockets {
        let devlog = format!("{t}/dev/log");
        if let Err(e) = symlinkat("/run/systemd/journal/dev-log", AT_FDCWD, devlog.as_str()) {
            log_debug_errno!(
                e,
                "Failed to create symlink '{devlog}' to /run/systemd/journal/dev-log, ignoring"
            );
        }
    }

    for d in [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/random",
        "/dev/urandom",
        "/dev/tty",
    ] {
        match clone_device_node(d, t, &mut can_mknod) {
            Err(e) if e != Errno::ENXIO => return Err(e),
            _ => {}
        }
    }
    dev_setup(Some(t), UID_INVALID, GID_INVALID);

    // With RootDirectory= it is likely that it does not exist.
    let _ = mkdir_p_label(&m.path, 0o755);
    if let Err(e) = umount_recursive(&m.path, MntFlags::empty()) {
        log_debug_errno!(
            e,
            "Failed to unmount directories below '{}', ignoring",
            m.path
        );
    }
    mount_nofollow_verbose(
        LOG_DEBUG,
        Some(&dev.0),
        &m.path,
        None,
        MsFlags::MS_MOVE,
        None,
    )?;
    drop(dev.into_directory());
    Ok(())
}

/// Bind mounts the directory of the host, unless something is mounted there already. Returns whether
/// it did.
fn mount_bind_api(m: &MountEntry, source: &str) -> Result<bool> {
    let _ = mkdir_p_label(&m.path, 0o755);
    if path_is_mount_point(&m.path).map_err(|e| {
        log_debug_errno!(e, "Unable to determine whether {source} is already mounted")
    })? {
        return Ok(false);
    }
    mount_nofollow_verbose(
        LOG_DEBUG,
        Some(source),
        &m.path,
        None,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None,
    )?;
    Ok(true)
}

/// Mounts a new instance of the file system. Without the privileges for that, what is mounted there
/// already is used, or else the instance of the host. Returns whether anything was mounted.
fn mount_private_apivfs(
    fstype: &str,
    entry_path: &str,
    bind_source: &str,
    opts: Option<&str>,
    scope: RuntimeScope,
) -> Result<bool> {
    enum Instance {
        Detached(OwnedFd),
        Temporary(TemporaryDirectory),
    }

    let flags = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
    let instance = match make_fsmount(LOG_DEBUG, fstype, fstype, flags, opts, None) {
        Ok(fd) => Some(Instance::Detached(fd)),
        Err(e) if errno_is_privilege(e) => None,
        Err(e) if errno_is_not_supported(e) => {
            // No mount_setattr(), which is from Linux 5.12.
            let t = create_temporary_mount_point(scope)?;
            match mount_nofollow_verbose(LOG_DEBUG, Some(fstype), &t.0, Some(fstype), flags, opts) {
                Ok(()) => Some(Instance::Temporary(t)),
                Err(e) if errno_is_privilege(e) => None,
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(log_debug_errno!(e, "Failed to make file system mount")),
    };

    let _ = mkdir_p_label(entry_path, 0o755);

    let Some(instance) = instance else {
        // Most likely we are in a user manager in an unprivileged user namespace.
        if path_is_mount_point(entry_path).map_err(|e| {
            log_debug_errno!(
                e,
                "Unable to determine whether '{entry_path}' is already mounted"
            )
        })? {
            return Ok(false);
        }
        let flags = MsFlags::MS_BIND | MsFlags::MS_REC;
        mount_nofollow_verbose(LOG_DEBUG, Some(bind_source), entry_path, None, flags, None)?;
        return Ok(true);
    };

    if let Err(e) = umount_recursive(entry_path, MntFlags::empty()) {
        log_debug_errno!(
            e,
            "Failed to unmount directories below '{entry_path}', ignoring"
        );
    }
    match &instance {
        Instance::Detached(fd) => move_mount(
            fd.as_fd(),
            "",
            AT_FDCWD,
            entry_path,
            MOVE_MOUNT_F_EMPTY_PATH,
        )
        .map_err(|e| log_debug_errno!(e, "Failed to attach '{fstype}' to '{entry_path}'"))?,
        Instance::Temporary(t) => {
            mount_nofollow_verbose(
                LOG_DEBUG,
                Some(&t.0),
                entry_path,
                None,
                MsFlags::MS_MOVE,
                None,
            )?;
        }
    }

    // nspawn mounts things over files in there, such as the boot ID.
    let _ = bind_mount_submounts(bind_source, entry_path);
    Ok(true)
}

fn mount_procfs(m: &MountEntry, p: &NamespaceParameters) -> Result<bool> {
    let opts =
        (p.protect_proc != ProtectProc::Default || p.proc_subset != ProcSubset::All).then(|| {
            let hidepid = if p.protect_proc == ProtectProc::Default {
                "off"
            } else {
                p.protect_proc.as_str()
            };
            let subset = if p.proc_subset == ProcSubset::All {
                String::new()
            } else {
                format!(",subset={}", p.proc_subset)
            };
            format!("hidepid={hidepid}{subset}")
        });
    // Always a new instance if possible, one that belongs to our user namespace and has our options.
    mount_private_apivfs("proc", &m.path, "/proc", opts.as_deref(), p.runtime_scope)
}

fn mount_tmpfs(m: &MountEntry) -> Result {
    let _ = mkdir_p_label(&m.path, 0o755);
    let _ = umount_recursive(&m.path, MntFlags::empty());
    mount_nofollow_verbose(
        LOG_DEBUG,
        Some("tmpfs"),
        &m.path,
        Some("tmpfs"),
        m.flags,
        m.options.as_deref(),
    )?;

    let inner_path = m.unprefixed_path();
    label_fix_full(
        AT_FDCWD,
        Some(&m.path),
        Some(inner_path),
        LabelFixFlags::empty(),
        None,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to fix label of '{}' as '{inner_path}'", m.path))
}

fn mount_run(m: &MountEntry) -> Result<bool> {
    match path_is_mount_point(&m.path) {
        Ok(true) => return Ok(false),
        Ok(false) | Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Unable to determine whether /run is already mounted"
            ));
        }
    }
    mount_tmpfs(m)?;
    Ok(true)
}

fn mount_mqueuefs(m: &MountEntry) -> Result<bool> {
    let _ = mkdir_p_label(&m.path, 0o755);
    let _ = umount_recursive(&m.path, MntFlags::empty());
    match mount_nofollow_verbose(
        LOG_DEBUG,
        Some("mqueue"),
        &m.path,
        Some("mqueue"),
        m.flags,
        m.options.as_deref(),
    ) {
        // The kernel may be built without message queues.
        Err(Errno::ENODEV) => Ok(false),
        r => r.map(|()| true),
    }
}

/// The variable of os-release that says which extensions of the class fit.
fn level_env(class: ImageClass) -> &'static str {
    if class == ImageClass::Confext {
        "CONFEXT_LEVEL"
    } else {
        "SYSEXT_LEVEL"
    }
}

/// The error if os-release has no ID, without which no extension can be matched.
fn os_release_id_missing(root_directory: Option<&str>) -> Errno {
    let root = empty_to_root(root_directory);
    log_debug!("'ID' field not found or empty in 'os-release' data of OS tree '{root}'.");
    Errno::EINVAL
}

fn mount_image(
    m: &mut MountEntry,
    root_directory: Option<&str>,
    image_policy: Option<&ImagePolicy>,
    runtime_scope: RuntimeScope,
) -> Result<bool> {
    let mut rdata = ExtensionReleaseData::default();
    let mut required_class = None;
    if m.mode == MountMode::ExtensionImage {
        let root = empty_to_root(root_directory);
        let keys = [
            "ID",
            "ID_LIKE",
            "VERSION_ID",
            level_env(ImageClass::Sysext),
            level_env(ImageClass::Confext),
        ];
        let [id, id_like, version_id, sysext_level, confext_level] =
            parse_os_release(Some(root), keys).map_err(|e| {
                log_debug_errno!(e, "Failed to acquire 'os-release' data of OS tree '{root}'")
            })?;
        if id.as_deref().unwrap_or_default().is_empty() {
            return Err(os_release_id_missing(root_directory));
        }
        rdata = ExtensionReleaseData {
            os_release_id: id,
            os_release_id_like: id_like,
            os_release_version_id: version_id,
            os_release_sysext_level: sysext_level,
            os_release_confext_level: confext_level,
            os_release_extension_scope: None,
        };
        required_class = m.filter_class;
    }

    let source = m.source.as_deref().unwrap_or_default();
    match verity_dissect_and_mount(
        None,
        source,
        Some(&m.path),
        m.image_options,
        image_policy,
        None,
        Some(&rdata),
        required_class,
        Some(&mut m.verity),
        runtime_scope,
    ) {
        Ok(_) => Ok(true),
        Err(Errno::ENOENT) if m.ignore => Ok(false),
        Err(Errno::ESTALE) if rdata.os_release_id.is_some() => {
            let field = |name: &str, value: &Option<String>| {
                value
                    .as_ref()
                    .map(|v| format!(" {name}={v}"))
                    .unwrap_or_default()
            };
            log_error!(
                "Failed to mount image {source}, extension-release metadata does not match the lower layer's: ID={} ID_LIKE='{}'{}{}{}",
                rdata.os_release_id.as_deref().unwrap_or_default(),
                rdata.os_release_id_like.as_deref().unwrap_or_default(),
                field("VERSION_ID", &rdata.os_release_version_id),
                field(
                    level_env(ImageClass::Sysext),
                    &rdata.os_release_sysext_level
                ),
                field(
                    level_env(ImageClass::Confext),
                    &rdata.os_release_confext_level
                )
            );
            Err(Errno::ESTALE)
        }
        Err(Errno::ENOCSI) => {
            log_debug!("Image {source} does not match the expected class, ignoring");
            Ok(false)
        }
        Err(e) => Err(log_debug_errno!(
            e,
            "Failed to mount image {source} on {}",
            m.path
        )),
    }
}

fn mount_overlay(m: &MountEntry) -> Result<bool> {
    // Not every extension has all hierarchies, which can only be told now that they are mounted. The
    // topmost layer comes first in lowerdir=, and the directory itself last.
    let mut layers = Vec::new();
    for o in m.overlay_layers.iter().rev() {
        match is_dir(o, false) {
            Ok(true) => layers.push(shell_escape(o, ",:")),
            Err(Errno::ENOENT) => {}
            r => {
                let e = r.err().unwrap_or(Errno::ENOTDIR);
                log_debug_errno!(
                    e,
                    "Failed to check whether overlay layer source path '{o}' exists, ignoring"
                );
            }
        }
    }
    if layers.is_empty() {
        let options = m.options.as_deref().unwrap_or("(null)");
        log_debug!("None of the overlays specified in '{options}' exist at the source, skipping.");
        return Ok(false);
    }
    let options = format!("lowerdir={}:{}", layers.join(":"), m.path);

    let _ = mkdir_p_label(&m.path, 0o755);
    let what = Some("systemd-extensions");
    match mount_nofollow_verbose(
        LOG_DEBUG,
        what,
        &m.path,
        Some("overlay"),
        MsFlags::MS_RDONLY,
        Some(&options),
    ) {
        Err(Errno::ENOENT) if m.ignore => Ok(false),
        r => r.map(|()| true),
    }
}

/// Opens a bpffs, lets the helper, which kept the privileges for that, configure it, and mounts it.
fn mount_bpffs(m: &MountEntry, p: &mut NamespaceParameters) -> Result {
    let (Some(pidref), Some(socket_fd), Some(errno_pipe)) = (
        p.bpffs_pidref.as_deref_mut(),
        p.bpffs_socket_fd,
        p.bpffs_errno_pipe,
    ) else {
        return Err(Errno::EINVAL);
    };

    let fs_fd =
        fsopen("bpf", FSOPEN_CLOEXEC).map_err(|e| log_debug_errno!(e, "Failed to fsopen"))?;
    send_one_fd(socket_fd, fs_fd.as_fd(), 0)
        .map_err(|e| log_debug_errno!(e, "Failed to send bpffs fd to child"))?;

    if pidref_wait_for_terminate_and_check(Some("(sd-bpffs)"), pidref, WaitFlags::empty())? != 0 {
        let mut error = [0; size_of::<i32>()];
        let n = nix::unistd::read(errno_pipe, &mut error)
            .map_err(|e| log_debug_errno!(e, "Failed to read from the bpffs helper errno pipe"))?;
        if n != error.len() {
            log_debug!("Short read from the bpffs helper errno pipe.");
            return Err(Errno::EIO);
        }
        let e = Errno::from_raw(i32::from_ne_bytes(error).saturating_abs());
        return Err(log_debug_errno!(e, "bpffs helper exited with error"));
    }
    drop(pidref.take());

    let mnt_fd =
        fsmount(fs_fd.as_fd(), 0, 0).map_err(|e| log_debug_errno!(e, "Failed to fsmount bpffs"))?;
    move_mount(
        mnt_fd.as_fd(),
        "",
        AT_FDCWD,
        &m.path,
        MOVE_MOUNT_F_EMPTY_PATH,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to move bpffs mount to {}", m.path))
}

/// Follows a single symlink, since that may change the order in which things have to be mounted.
/// Returns whether there was none left.
fn follow_symlink(root_directory: Option<&str>, m: &mut MountEntry) -> Result<bool> {
    let flags = ChaseFlags::STEP | ChaseFlags::NONEXISTENT | ChaseFlags::TRIGGER_AUTOFS;
    let target = chase(&m.path, root_directory, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to chase symlinks '{}'", m.path))?;
    if target.exists {
        return Ok(true);
    }
    if m.n_followed >= CHASE_MAX {
        log_debug!("Symlink loop on '{}'.", m.path);
        return Err(Errno::ELOOP);
    }
    log_debug!(
        "Followed mount entry path symlink {} {} {}.",
        m.path,
        glyph(Glyph::ArrowRight),
        target.path
    );
    m.consume_prefix(target.path);
    m.n_followed += 1;
    Ok(false)
}

fn mount_bind(m: &MountEntry, what: &str, recursive: bool, make: bool) -> Result {
    let flags = MsFlags::MS_BIND
        | if recursive {
            MsFlags::MS_REC
        } else {
            MsFlags::empty()
        };
    let mount = || mount_nofollow_verbose(LOG_DEBUG, Some(what), &m.path, None, flags, None);
    let failed = |e| log_debug_errno!(e, "Failed to mount {what} to {}", m.path);
    match mount() {
        Err(Errno::ENOENT) if make => {}
        r => return r.map_err(failed),
    }

    // Either the source or the destination is missing.
    let ignore_existing = |r| if r == Err(Errno::EEXIST) { Ok(()) } else { r };
    ignore_existing(mkdir_parents(&m.path, 0o755)).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to create parent directories of destination mount point node '{}'",
            m.path
        )
    })?;
    ignore_existing(make_mount_point_inode_from_path(what, &m.path, 0o755)).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to create destination mount point node '{}'",
            m.path
        )
    })?;
    mount().map_err(failed)
}

/// Whether the extension in the directory of the host fits the root directory. False if it is of
/// another class than wanted, or may be missing.
fn check_extension_directory(m: &MountEntry, root_directory: Option<&str>) -> Result<bool> {
    let source = m.source();
    let name = path_extract_filename(source)
        .map_err(|e| log_debug_errno!(e, "Failed to extract extension name from {source}"))?;
    let load = |image_class| {
        let extension = Extension {
            image_class,
            name: &name,
            relax_extension_release_check: false,
        };
        load_extension_release_pairs(Some(source), Some(extension))
    };

    let mut class = ImageClass::Sysext;
    let mut r = load(m.filter_class.unwrap_or(class));
    if r == Err(Errno::ENOENT) {
        if m.filter_class.is_some() {
            return Ok(false);
        }
        r = load(ImageClass::Confext);
        if r.is_ok() {
            class = ImageClass::Confext;
        }
    }
    let extension_release = match r {
        Err(Errno::ENOENT) if m.ignore => return Ok(false),
        r => r.map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to acquire 'extension-release' data of extension tree {source}"
            )
        })?,
    };

    let root = empty_to_root(root_directory);
    let [id, id_like, version_id, level] = parse_os_release(
        Some(root),
        ["ID", "ID_LIKE", "VERSION_ID", level_env(class)],
    )
    .map_err(|e| log_debug_errno!(e, "Failed to acquire 'os-release' data of OS tree '{root}'"))?;
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return Err(os_release_id_missing(root_directory));
    };

    // Without a scope, as both system and portable extensions are welcome.
    if !extension_release_validate(
        &name,
        &id,
        id_like.as_deref(),
        version_id.as_deref(),
        level.as_deref(),
        None,
        &extension_release,
        class,
    )
    .map_err(|e| {
        log_debug_errno!(e, "Failed to compare directory {name} extension-release metadata with the root's os-release")
    })? {
        log_debug!("Directory {name} extension-release metadata does not match the root's.");
        return Err(Errno::ESTALE);
    }
    Ok(true)
}

/// Resolves the source of a bind mount, as mount() would follow symlinks on its own. False if it does
/// not exist, but may.
fn chase_bind_source(m: &mut MountEntry) -> Result<bool> {
    let source = m.source.take().unwrap_or_default();
    // For one on a tmpfs we just created, for example.
    if let Some(mode) = m.create_source_dir {
        mkdir_p(&source, mode)
            .map_err(|e| log_debug_errno!(e, "Failed to create source directory {source}"))?;
        label_fix_full(
            AT_FDCWD,
            Some(&source),
            Some(m.unprefixed_path()),
            LabelFixFlags::empty(),
            None,
        )
        .map_err(|e| log_error_errno!(e, "Failed to set label of the source directory {source}"))?;
    }

    // Sources are relative to the host, not to the root directory.
    match chase(
        &source,
        None,
        ChaseFlags::TRAIL_SLASH | ChaseFlags::TRIGGER_AUTOFS,
    ) {
        Err(Errno::ENOENT) if m.ignore => {
            log_debug_errno_field!(Errno::ENOENT, "Path '{source}' does not exist, ignoring.");
            Ok(false)
        }
        Err(e) if m.ignore && errno_is_privilege(e) => {
            log_debug_errno!(e, "Path '{source}' is not accessible, ignoring");
            Ok(false)
        }
        Err(e) => Err(log_debug_errno!(e, "Failed to follow symlinks on {source}")),
        Ok(chased) => {
            log_debug!(
                "Followed source symlinks {source} {} {}.",
                glyph(Glyph::ArrowRight),
                chased.path
            );
            m.source = Some(chased.path);
            Ok(true)
        }
    }
}

fn setup_idmap(m: &MountEntry, uid: libc::uid_t, gid: libc::gid_t) -> Result {
    log_debug!("Setting an id-mapped mount on {}", m.path);

    // The files are owned by nobody, see setup_exec_directory(). Root is mapped as well, so that
    // create_symlinks_from_tuples() can work in there.
    let map =
        |nobody: u32, id: u32| format!("{nobody} {id} 1\n{}", if id != 0 { "0 0 1\n" } else { "" });
    let userns_fd = userns_acquire(&map(UID_NOBODY, uid), &map(GID_NOBODY, gid), true)
        .map_err(|e| log_error_errno!(e, "Failed to allocate user namespace"))?;
    remount_idmap_fd(
        &[&m.path],
        userns_fd.as_fd(),
        MOUNT_ATTR_NOSUID | MOUNT_ATTR_NOEXEC | MOUNT_ATTR_NODEV,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create an id-mapped mount"))?;

    log_debug!(
        "ID-mapped mount created successfully for {} from {UID_NOBODY} to {uid}",
        m.path
    );
    Ok(())
}

/// Returns whether to go on with the mount and make it read-only and so on, which is not the case if it
/// was skipped.
fn apply_one_mount(
    root_directory: &str,
    m: &mut MountEntry,
    p: &mut NamespaceParameters,
) -> Result<bool> {
    log_debug!("Applying namespace mount on {}", m.path);

    if m.mode == MountMode::Bpffs {
        match mount_bpffs(m, p) {
            Ok(()) => return Ok(true),
            Err(e) if errno_is_not_supported(e) || errno_is_privilege(e) => {
                if m.ignore {
                    log_debug_errno!(e, "Failed to mount new bpffs instance, ignoring");
                    return Ok(false);
                }
                log_debug_errno!(
                    e,
                    "Failed to mount new bpffs instance at {}, will make read-only, ignoring",
                    m.path
                );
                m.mode = MountMode::ReadOnly;
                m.ignore = true;
            }
            Err(e) => return Err(e),
        }
    }

    let (what, rbind, make) = match m.mode {
        MountMode::Inaccessible => {
            let _ = umount_recursive(&m.path, MntFlags::empty());
            let target = match lstat(m.path.as_str()) {
                Err(Errno::ENOENT) if m.ignore => return Ok(false),
                r => r.map_err(|e| {
                    log_debug_errno!(
                        e,
                        "Failed to lstat() {} to determine what to mount over it",
                        m.path
                    )
                })?,
            };
            // For root this is always the directory of the system, as the user manager of root would
            // only have a socket to mount over device nodes.
            let scope = if geteuid().is_root() {
                RuntimeScope::System
            } else {
                RuntimeScope::User
            };
            let Ok(node) =
                mode_to_inaccessible_node(Some(&settle_runtime_dir(scope)), target.st_mode)
            else {
                log_debug!(
                    "File type not supported for inaccessible mounts. Note that symlinks are not allowed."
                );
                return Err(Errno::ELOOP);
            };
            (node, true, false)
        }

        MountMode::ReadOnly
        | MountMode::ReadWrite
        | MountMode::ReadWriteImplicit
        | MountMode::Exec
        | MountMode::Noexec => {
            match path_is_mount_point_full(&m.path, Some(root_directory), 0) {
                Err(Errno::ENOENT) if m.ignore => return Ok(false),
                Err(e) => {
                    return Err(log_debug_errno!(
                        e,
                        "Failed to determine whether {} is already a mount point",
                        m.path
                    ));
                }
                Ok(true) => return Ok(true),
                Ok(false) => {}
            }
            (m.path.clone(), true, false)
        }

        MountMode::ExtensionDirectory | MountMode::Bind | MountMode::BindRecursive => {
            if m.mode == MountMode::ExtensionDirectory
                && !check_extension_directory(m, Some(root_directory))?
            {
                return Ok(false);
            }
            if !chase_bind_source(m)? {
                return Ok(false);
            }
            (
                m.source().to_owned(),
                m.mode == MountMode::BindRecursive,
                true,
            )
        }

        MountMode::EmptyDir | MountMode::PrivateTmpfs | MountMode::Tmpfs => {
            return mount_tmpfs(m).map(|()| true);
        }
        MountMode::PrivateTmp => (m.source().to_owned(), true, true),
        MountMode::PrivateDev => return mount_private_dev(m, p).map(|()| true),
        MountMode::BindDev => return mount_bind_api(m, "/dev"),
        MountMode::PrivateSysfs => {
            return mount_private_apivfs("sysfs", &m.path, "/sys", None, p.runtime_scope);
        }
        MountMode::BindSysfs => return mount_bind_api(m, "/sys"),
        MountMode::Procfs => return mount_procfs(m, p),
        MountMode::PrivateCgroup2fs => {
            return mount_private_apivfs(
                "cgroup2",
                &m.path,
                "/sys/fs/cgroup",
                None,
                p.runtime_scope,
            );
        }
        MountMode::Run => return mount_run(m),
        MountMode::Mqueuefs => return mount_mqueuefs(m),
        MountMode::Image => return mount_image(m, None, p.mount_image_policy, p.runtime_scope),
        MountMode::ExtensionImage => {
            return mount_image(
                m,
                Some(root_directory),
                p.extension_image_policy,
                p.runtime_scope,
            );
        }
        MountMode::Overlay => return mount_overlay(m),
        #[expect(
            clippy::unreachable,
            reason = "handled above, C has assert_not_reached() here"
        )]
        MountMode::Bpffs => unreachable!(),
    };

    mount_bind(m, &what, rbind, make)?;
    log_debug!("Successfully mounted {what} to {}", m.path);

    if let Some((uid, gid)) = m.idmap
        && uid_is_valid(uid)
        && gid_is_valid(gid)
    {
        setup_idmap(m, uid, gid)?;
    }
    Ok(true)
}

/// Changes the flags of an entry, `submounts` telling whether those of what is mounted inside as well.
fn remount_entry<T: AsRef<str>>(
    m: &MountEntry,
    new_flags: MsFlags,
    flags_mask: MsFlags,
    submounts: bool,
    deny_list: &[T],
    proc_self_mountinfo: &File,
) -> Result {
    let r = if submounts {
        let mountinfo = Some(proc_self_mountinfo);
        bind_remount_recursive_with_mountinfo(&m.path, new_flags, flags_mask, deny_list, mountinfo)
    } else {
        bind_remount_one_with_mountinfo(&m.path, new_flags, flags_mask, proc_self_mountinfo)
    };
    match r {
        Err(Errno::ENOENT) if m.ignore => Ok(()),
        r => r.map_err(|e| {
            let and = if submounts { " and its submounts" } else { "" };
            log_debug_errno!(e, "Failed to re-mount '{}'{and}", m.path)
        }),
    }
}

/// Never makes anything writable, so as not to undo what a container manager did.
fn make_read_only(m: &MountEntry, deny_list: &[&str], proc_self_mountinfo: &File) -> Result {
    if m.state != MountEntryState::Applied {
        return Ok(());
    }
    let mut flags = MsFlags::empty();
    flags.set(
        MsFlags::MS_RDONLY,
        m.is_read_only() || m.mode == MountMode::PrivateDev,
    );
    flags.set(MsFlags::MS_NOSUID, m.nosuid);
    if flags.is_empty() {
        return Ok(());
    }
    // Not for /dev, where submounts like /dev/shm stay writable.
    let submounts = m.is_read_only() && m.should_propagate_to_submounts();
    remount_entry(m, flags, flags, submounts, deny_list, proc_self_mountinfo)
}

fn make_noexec(m: &MountEntry, deny_list: &[&str], proc_self_mountinfo: &File) -> Result {
    if m.state != MountEntryState::Applied {
        return Ok(());
    }
    let new_flags = if m.is_noexec() {
        MsFlags::MS_NOEXEC
    } else if m.is_exec() {
        MsFlags::empty()
    } else {
        return Ok(());
    };
    let submounts = m.should_propagate_to_submounts();
    remount_entry(
        m,
        new_flags,
        MsFlags::MS_NOEXEC,
        submounts,
        deny_list,
        proc_self_mountinfo,
    )
}

fn make_nosuid(m: &MountEntry, proc_self_mountinfo: &File) -> Result {
    if m.state != MountEntryState::Applied {
        return Ok(());
    }
    let submounts = m.should_propagate_to_submounts();
    remount_entry::<&str>(
        m,
        MsFlags::MS_NOSUID,
        MsFlags::MS_NOSUID,
        submounts,
        &[],
        proc_self_mountinfo,
    )
}

fn namespace_parameters_mount_apivfs(p: &NamespaceParameters) -> bool {
    // These settings protect API file systems, which have to be there for that.
    p.mount_apivfs
        || p.protect_control_groups != ProtectControlGroups::No
        || p.protect_kernel_tunables
        || p.protect_proc != ProtectProc::Default
        || p.proc_subset != ProcSubset::All
        || p.private_bpf != PrivateBPF::No
        || p.private_pids != PrivatePIDs::No
}

fn create_symlinks_from_tuples(root: &str, symlinks: &[String]) -> Result {
    for [src, dst] in symlinks.as_chunks().0 {
        let (src_abs, dst_abs) = (path_join(&[root, src]), path_join(&[root, dst]));
        mkdir_parents_label(&dst_abs, 0o755).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to create parent directory for symlink '{dst_abs}'"
            )
        })?;
        symlink_idempotent(&src_abs, &dst_abs, true).map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to create symlink from '{src_abs}' to '{dst_abs}'"
            )
        })?;
    }
    Ok(())
}

/// The path of the entry as the service would see it.
fn mount_entry_error(root: &str, m: &MountEntry, errno: Errno) -> NamespaceError {
    NamespaceError {
        errno,
        path: Some(m.path.strip_prefix(root).unwrap_or(&m.path).into()),
    }
}

fn apply_mounts(
    ml: &mut MountList,
    root: &str,
    p: &mut NamespaceParameters,
) -> std::result::Result<(), NamespaceError> {
    if ml.is_empty() {
        return Ok(());
    }

    // Opened now, as with InaccessiblePaths=/proc for example it will not be available later on.
    let mountinfo = "/proc/self/mountinfo";
    let proc_self_mountinfo = File::open(mountinfo).map_err(|e| NamespaceError {
        errno: log_debug_errno!(errno_of(&e), "Failed to open {mountinfo}"),
        path: Some(mountinfo.into()),
    })?;

    // First round, all mounts. When a symlink was followed the entry may have to go elsewhere in the
    // order, or may need other mounts first.
    'again: loop {
        for m in ml
            .iter_mut()
            .filter(|m| m.state == MountEntryState::Pending)
        {
            let chase_root = (!m.mode.is_outside_root()).then_some(root);
            if !follow_symlink(chase_root, m).map_err(|e| mount_entry_error(root, m, e))? {
                sort_and_drop_unused_mounts(ml, root);
                continue 'again;
            }
            let applied = apply_one_mount(root, m, p).map_err(|e| mount_entry_error(root, m, e))?;
            m.state = if applied {
                MountEntryState::Applied
            } else {
                MountEntryState::Skipped
            };
        }
        break;
    }

    // While everything still is writable.
    create_symlinks_from_tuples(root, p.symlinks)
        .map_err(|e| log_debug_errno!(e, "Failed to set up symlinks inside mount namespace"))?;

    // Second round, read-only, third round, noexec, fourth round, nosuid.
    let deny_list: Vec<&str> = ml.iter().map(|m| m.path.as_str()).collect();
    for m in ml.iter() {
        make_read_only(m, &deny_list, &proc_self_mountinfo)
            .map_err(|e| mount_entry_error(root, m, e))?;
    }
    for m in ml.iter() {
        make_noexec(m, &deny_list, &proc_self_mountinfo)
            .map_err(|e| mount_entry_error(root, m, e))?;
    }
    if p.mount_nosuid {
        for m in ml.iter() {
            make_nosuid(m, &proc_self_mountinfo).map_err(|e| mount_entry_error(root, m, e))?;
        }
    }
    Ok(())
}

fn root_read_only(read_only_paths: &[String], protect_system: ProtectSystem) -> bool {
    protect_system == ProtectSystem::Strict || prefixed_path_strv_contains(read_only_paths, "/")
}

/// A bit sloppy, since combinations of settings that affect / are not considered.
fn home_read_only(p: &NamespaceParameters) -> bool {
    p.protect_home != ProtectHome::No
        || [p.read_only_paths, p.inaccessible_paths, p.empty_directories]
            .iter()
            .any(|paths| prefixed_path_strv_contains(paths, "/home"))
        || p.temporary_filesystems
            .iter()
            .any(|t| path_equal(&t.path, "/home"))
        || p.bind_mounts
            .iter()
            .any(|b| path_equal(&b.destination, "/home"))
}

fn namespace_read_only(p: &NamespaceParameters) -> bool {
    root_read_only(p.read_only_paths, p.protect_system)
        && home_read_only(p)
        && p.read_write_paths.is_empty()
}

fn open_own_userns() -> Result<OwnedFd> {
    namespace_open_by_type(NamespaceType::User)
        .map_err(|e| log_debug_errno!(e, "Failed to open our own user namespace"))
}

/// Dissects and decrypts the root image ourselves, which takes privileges.
fn open_root_image(
    p: &mut NamespaceParameters,
    flags: DissectImageFlags,
) -> Result<(DissectedImage, Option<Rc<LoopDevice>>)> {
    let Some((rootfs, image_fd)) = p
        .rootfs
        .as_deref()
        .and_then(|r| Some((r, r.image_fd.as_ref()?)))
    else {
        return Err(Errno::EINVAL);
    };
    let image = rootfs.image.as_deref().unwrap_or_default();
    let (options, policy) = (p.root_image_options, p.root_image_policy);

    // The fast path, if the verity device is open already and the policy pins the file system.
    let existing = p.verity.as_deref();
    match dissected_image_new_from_existing_verity(
        image,
        existing,
        options,
        policy,
        None,
        p.runtime_scope,
        flags,
    ) {
        Ok(dissected) => {
            log_debug!("Reusing pre-existing verity-protected root image {image}");
            return Ok((dissected, None));
        }
        Err(e) if errno_is_device_absent(e) || e == Errno::ENOPKG => {}
        Err(e) => return Err(e),
    }

    let partscan = !flags.contains(DissectImageFlags::NO_PARTITION_TABLE);
    let loop_device = loop_device_make(
        image_fd.as_fd(),
        flags
            .contains(DissectImageFlags::DEVICE_READ_ONLY)
            .then_some(OFlag::O_RDONLY),
        0,
        u64::MAX,
        u32::MAX,
        if partscan { LO_FLAGS_PARTSCAN } else { 0 },
        libc::LOCK_SH,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to create loop device for root image"))?;

    let mut dissected = dissect_loop_device(&loop_device, existing, options, policy, None, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to dissect image"))?;
    let mut default = VeritySettings::default();
    let verity = p.verity.as_deref_mut().unwrap_or(&mut default);
    dissected_image_load_verity_sig_partition(&mut dissected, loop_device.fd(), verity)?;
    dissected_image_guess_verity_roothash(&mut dissected, verity)?;
    dissected_image_decrypt(&mut dissected, None, None, Some(verity), policy, flags)
        .map_err(|e| log_debug_errno!(e, "Failed to decrypt dissected image"))?;
    Ok((dissected, Some(loop_device)))
}

/// Everything the settings ask for, not prefixed and sorted yet.
#[expect(
    clippy::too_many_lines,
    reason = "a part of C's setup_namespace(), one setting after the other"
)]
fn collect_mounts<'a>(
    p: &NamespaceParameters<'a>,
    root: &str,
    require_prefix: bool,
) -> Result<MountList<'a>> {
    // Both classes of extensions are welcome.
    let hierarchies = if p.extension_images.is_empty() && p.extension_directories.is_empty() {
        Vec::new()
    } else {
        parse_env_extension_hierarchies("SYSTEMD_SYSEXT_AND_CONFEXT_HIERARCHIES")?
    };

    let mut ml = MountList::new();
    append_access_mounts(
        &mut ml,
        p.read_write_paths,
        MountMode::ReadWrite,
        require_prefix,
    )?;
    append_access_mounts(
        &mut ml,
        p.read_only_paths,
        MountMode::ReadOnly,
        require_prefix,
    )?;
    append_access_mounts(
        &mut ml,
        p.inaccessible_paths,
        MountMode::Inaccessible,
        require_prefix,
    )?;
    append_access_mounts(&mut ml, p.exec_paths, MountMode::Exec, require_prefix)?;
    append_access_mounts(&mut ml, p.no_exec_paths, MountMode::Noexec, require_prefix)?;
    append_empty_dir_mounts(&mut ml, p.empty_directories);
    append_bind_mounts(&mut ml, p.bind_mounts);
    append_tmpfs_mounts(&mut ml, p.temporary_filesystems)?;
    append_private_tmp(&mut ml, p)?;
    append_mount_images(&mut ml, p.mount_images)?;
    append_extensions(
        &mut ml,
        root,
        p.private_namespace_dir,
        &hierarchies,
        p.extension_images,
        p.extension_directories,
    )?;

    if p.private_dev {
        ml.push(MountEntry {
            flags: DEV_MOUNT_OPTIONS,
            ..MountEntry::new("/dev", MountMode::PrivateDev)
        });
    }

    // With ProcSubset=pid the other paths in /proc do not exist, unless that option failed gracefully.
    let ignore_protect_proc = p.ignore_protect_paths || p.proc_subset == ProcSubset::Pid;
    if p.protect_kernel_tunables {
        append_static_mounts(
            &mut ml,
            PROTECT_KERNEL_TUNABLES_PROC_TABLE,
            ignore_protect_proc,
        );
        append_static_mounts(
            &mut ml,
            PROTECT_KERNEL_TUNABLES_SYS_TABLE,
            p.ignore_protect_paths,
        );
    }
    if p.protect_kernel_modules {
        append_static_mounts(
            &mut ml,
            PROTECT_KERNEL_MODULES_TABLE,
            p.ignore_protect_paths,
        );
    }
    if p.protect_kernel_logs {
        append_static_mounts(&mut ml, PROTECT_KERNEL_LOGS_PROC_TABLE, ignore_protect_proc);
        append_static_mounts(
            &mut ml,
            PROTECT_KERNEL_LOGS_DEV_TABLE,
            p.ignore_protect_paths,
        );
    }
    append_protect_control_groups(&mut ml, p.protect_control_groups, false);
    append_protect_home(&mut ml, p.protect_home, p.ignore_protect_paths);
    append_protect_system(&mut ml, p.protect_system, false);
    append_private_bpf(&mut ml, p.private_bpf, p.protect_kernel_tunables, false);
    if namespace_parameters_mount_apivfs(p) {
        append_static_mounts(&mut ml, APIVFS_TABLE, p.ignore_protect_paths);
    }

    // With ProtectHostname=private the service may change the name, as it is its own.
    if p.protect_hostname == ProtectHostname::Yes {
        append_static_mounts(&mut ml, PROTECT_HOSTNAME_YES_TABLE, ignore_protect_proc);
    }

    if p.private_network {
        ml.push(MountEntry::new("/sys", MountMode::PrivateSysfs));
    }
    if p.private_ipc {
        ml.push(MountEntry {
            flags: MsFlags::MS_NOSUID
                | MsFlags::MS_NODEV
                | MsFlags::MS_NOEXEC
                | MsFlags::MS_RELATIME,
            ..MountEntry::new("/dev/mqueue", MountMode::Mqueuefs)
        });
    }

    if let Some(creds_path) = p.creds_path {
        // Hide the credentials of others.
        let parent = if p.runtime_scope == RuntimeScope::System {
            "/run/credentials".into()
        } else {
            path_extract_directory(creds_path).map_err(|e| {
                log_debug_errno!(e, "Failed to extract parent directory from '{creds_path}'")
            })?
        };
        ml.push(MountEntry {
            read_only: true,
            options: Some(format!("mode=0755{TMPFS_LIMITS_EMPTY_OR_ALMOST}")),
            flags: MsFlags::MS_NODEV
                | MsFlags::MS_STRICTATIME
                | MsFlags::MS_NOSUID
                | MsFlags::MS_NOEXEC,
            ..MountEntry::new(parent, MountMode::Tmpfs)
        });
        ml.push(read_only_bind(creds_path, creds_path));
    }
    if p.creds_path.is_none() || p.runtime_scope != RuntimeScope::System {
        ml.push(MountEntry {
            ignore: true,
            ..MountEntry::new("/run/credentials", MountMode::Inaccessible)
        });
    }

    if let Some(log_namespace) = p.log_namespace {
        ml.push(MountEntry {
            mode: MountMode::BindRecursive,
            ..read_only_bind(
                &format!("/run/systemd/journal.{log_namespace}"),
                "/run/systemd/journal",
            )
        });
    } else if p.bind_log_sockets {
        append_bind_mounts(
            &mut ml,
            &BIND_LOG_SOCKETS.map(|path| BindMount {
                source: path.into(),
                destination: path.into(),
                read_only: true,
                nosuid: true,
                noexec: true,
                nodev: true,
                ignore_enoent: true,
                ..Default::default()
            }),
        );
    }

    if let Some((propagate_dir, incoming_dir)) = propagate_dirs(p) {
        ml.push(read_only_bind(propagate_dir, incoming_dir));
    }
    if let Some(path) = p.notify_socket_path {
        ml.push(read_only_bind(
            p.host_notify_socket.unwrap_or_default(),
            path,
        ));
    }
    if let Some(stage) = p.host_os_release_stage {
        // PID 1 updates it, and it is no reason to fail if it goes missing.
        ml.push(MountEntry {
            ignore: true,
            ..read_only_bind(stage, "/run/host/.os-release-stage/")
        });
    }
    Ok(ml)
}

fn read_only_bind(source: &str, path: &str) -> MountEntry<'static> {
    MountEntry {
        read_only: true,
        source: Some(source.into()),
        ..MountEntry::new(path, MountMode::Bind)
    }
}

/// Where mounts show up that are added while the service is running, outside and inside.
fn propagate_dirs<'a>(p: &NamespaceParameters<'a>) -> Option<(&'a str, &'a str)> {
    Some((
        p.propagate_dir.filter(|d| !d.is_empty())?,
        p.incoming_dir.filter(|d| !d.is_empty())?,
    ))
}

const MS_BIND_REC: MsFlags = MsFlags::MS_BIND.union(MsFlags::MS_REC);
const MS_SLAVE_REC: MsFlags = MsFlags::MS_SLAVE.union(MsFlags::MS_REC);

/// Moves this process to a mount namespace of its own and sets up the file systems in there.
///
/// `ENOANO` means that the namespace is not permitted or not supported, and nothing has happened yet.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors setup_namespace(), which is longer"
)]
pub fn setup_namespace(p: &mut NamespaceParameters) -> std::result::Result<(), NamespaceError> {
    let _umask = UmaskGuard::new(0);

    let mut dissect_image_flags = DissectImageFlags::GENERIC_ROOT
        | DissectImageFlags::REQUIRE_ROOT
        | DissectImageFlags::DISCARD_ON_LOOP
        | DissectImageFlags::RELAX_VAR_CHECK
        | DissectImageFlags::FSCK
        | DissectImageFlags::USR_NO_ROOT
        | DissectImageFlags::GROWFS
        | DissectImageFlags::ADD_PARTITION_DEVICES
        | DissectImageFlags::PIN_PARTITION_DEVICES
        | DissectImageFlags::ALLOW_USERSPACE_VERITY
        | DissectImageFlags::VERITY_SHARE;
    let mut mstack_flags = MStackFlags::empty();
    if namespace_read_only(p) {
        dissect_image_flags |= DissectImageFlags::READ_ONLY;
        mstack_flags |= MStackFlags::RDONLY;
    }

    let mut userns_fd: Option<OwnedFd> = None;
    let mut root_mount_fd: Option<OwnedFd> = None;
    let mut dissected_image = None;
    let mut loop_device = None;

    if let Some(directory_fd) = p.rootfs.as_deref().and_then(|r| r.directory_fd.as_ref()) {
        if p.private_users == PrivateUsers::Managed {
            // The files belong to the foreign UID range, which mountfsd can map.
            let fd = &*userns_fd.insert(open_own_userns()?);
            let link = p.mountfsd_link.as_deref_mut();
            root_mount_fd = Some(mountfsd_mount_directory_fd(
                link,
                directory_fd.as_fd(),
                Some(fd.as_fd()),
                dissect_image_flags,
            )?);
        } else {
            // The clone is not affected by making / a slave below.
            let flags = OPEN_TREE_CLONE
                | OPEN_TREE_CLOEXEC
                | (libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH | libc::AT_RECURSIVE) as u32;
            let attr = MountAttr {
                propagation: MsFlags::MS_SLAVE.bits(),
                ..Default::default()
            };
            root_mount_fd =
                match open_tree_attr_with_fallback(directory_fd.as_fd(), "", flags, &attr) {
                    Ok(fd) => Some(fd),
                    Err(e) if errno_is_privilege(e) || e == Errno::EINVAL => None,
                    Err(e) => {
                        return Err(
                            log_debug_errno!(e, "Failed to clone specified directory").into()
                        );
                    }
                };
        }
    }

    if p.rootfs.as_deref().is_some_and(|r| r.image_fd.is_some()) {
        let has_verity_data = p.verity.as_deref().is_some_and(|v| v.data_path.is_some());
        dissect_image_flags.set(DissectImageFlags::NO_PARTITION_TABLE, has_verity_data);

        dissected_image = Some(if p.runtime_scope == RuntimeScope::System {
            let (dissected, device) = open_root_image(p, dissect_image_flags)?;
            loop_device = device;
            dissected
        } else {
            let userns_fd = &*userns_fd.insert(open_own_userns()?);
            let image_fd = p
                .rootfs
                .as_deref()
                .and_then(|r| r.image_fd.as_ref())
                .ok_or(Errno::EINVAL)?;
            mountfsd_mount_image_fd(
                p.mountfsd_link.as_deref_mut(),
                image_fd.as_fd(),
                Some(userns_fd.as_fd()),
                p.root_image_options,
                p.root_image_policy,
                p.verity.as_deref(),
                dissect_image_flags,
            )?
        });
    }

    if let Some(mstack) = p
        .rootfs
        .as_deref_mut()
        .and_then(|r| r.mstack_loaded.as_mut())
    {
        if p.runtime_scope != RuntimeScope::System {
            userns_fd = Some(open_own_userns()?);
        }
        mstack_open_images(
            mstack,
            p.mountfsd_link.as_deref_mut(),
            userns_fd.as_ref().map(AsFd::as_fd),
            p.root_image_policy,
            None,
            mstack_flags,
        )?;
    }

    let directory = p.rootfs.as_deref().and_then(|r| r.directory.clone());
    let require_prefix = directory.is_none();
    let root = directory.clone().unwrap_or_else(|| {
        // PID 1 creates both early on, but not where we are run by test-execute.
        let _ = mkdir_p_label("/run/systemd", 0o755);
        // Everything is mounted here first instead of over /, which could hide mounts we still need.
        // All services can use the same directory, as each has its own namespace.
        let _ = mkdir_label(ROOT_MOUNT_POINT, 0o555);
        ROOT_MOUNT_POINT.into()
    });

    let mut ml = collect_mounts(p, &root, require_prefix)?;
    prefix_where_needed(&mut ml, &root);
    sort_and_drop_unused_mounts(&mut ml, &root);

    unshare(CloneFlags::CLONE_NEWNS).map_err(|e| {
        let e = log_debug_errno!(e, "Failed to unshare the mount namespace");
        // One that the caller can recognize, to go on without the namespace if that is acceptable.
        if errno_is_privilege(e) || errno_is_not_supported(e) {
            Errno::ENOANO
        } else {
            e
        }
    })?;

    if let Some((propagate_dir, _)) = propagate_dirs(p) {
        let _ = mkdir_p(propagate_dir, 0o600);
    }
    if !(p.extension_images.is_empty() && p.extension_directories.is_empty()) {
        let _ = mkdir_p(
            &format!(
                "{}/unit-extensions",
                p.private_namespace_dir.unwrap_or_default()
            ),
            0o600,
        );
    }

    // Nothing that is mounted from now on shows up in the parent.
    mount_nofollow_verbose(LOG_DEBUG, None, "/", None, MS_SLAVE_REC, None)?;

    // Without a clone and without a path, all that is left to try is the descriptor as it is.
    let rootfs = p.rootfs.as_deref_mut();
    let detached = root_mount_fd.as_ref().or_else(|| match &rootfs {
        Some(r) if r.directory.is_none() => r.directory_fd.as_ref(),
        _ => None,
    });
    if let Some(fd) = detached {
        move_mount(fd.as_fd(), "", AT_FDCWD, &root, MOVE_MOUNT_F_EMPTY_PATH)
            .map_err(|e| log_debug_errno!(e, "Failed to move detached mount to '{root}'"))?;
        mount_nofollow_verbose(LOG_DEBUG, None, &root, None, MS_SLAVE_REC, None)?;
    } else if directory.is_some() {
        if !path_is_mount_point_full(&root, None, libc::AT_SYMLINK_FOLLOW).map_err(|e| {
            log_debug_errno!(e, "Failed to detect that {root} is a mount point or not")
        })? {
            mount_nofollow_verbose(LOG_DEBUG, Some(&root), &root, None, MS_BIND_REC, None)?;
        }
    } else if let Some(mut dissected_image) = dissected_image {
        let userns_fd = userns_fd.as_ref().map(AsFd::as_fd);
        dissected_image_mount(
            &mut dissected_image,
            Some(&root),
            UID_INVALID,
            UID_INVALID,
            userns_fd,
            dissect_image_flags,
        )
        .map_err(|e| log_debug_errno!(e, "Failed to mount root image"))?;
        // From here on udevd may reread the partition table.
        if let Some(loop_device) = &loop_device {
            loop_device_flock(loop_device, libc::LOCK_UN).map_err(|e| {
                log_debug_errno!(e, "Failed to release lock on loopback block device")
            })?;
        }
        dissected_image_relinquish(&mut dissected_image)
            .map_err(|e| log_debug_errno!(e, "Failed to relinquish dissected image"))?;
    } else if let Some(mstack) = rootfs.and_then(|r| r.mstack_loaded.as_mut()) {
        mstack_make_mounts(mstack, &root, mstack_flags)?;
        mstack_bind_mounts(mstack, Some(&root), None, mstack_flags)?;
    } else {
        mount_nofollow_verbose(LOG_DEBUG, Some("/"), &root, None, MS_BIND_REC, None)?;
    }

    if pinned_resource_is_set(p.rootfs.as_deref()) {
        let _ = base_filesystem_create(&root, UID_INVALID, GID_INVALID);
    }

    apply_mounts(&mut ml, &root, p)?;

    let mut r = mount_switch_root(&root, MsFlags::empty());
    if r == Err(Errno::EINVAL) && directory.is_some() {
        // In a user namespace a mount of the parent namespace cannot be moved, but a mount of ours on
        // top of it can.
        mount_nofollow_verbose(LOG_DEBUG, Some(&root), &root, None, MS_BIND_REC, None)?;
        r = mount_switch_root(&root, MsFlags::empty());
    }
    r.map_err(|e| log_debug_errno!(e, "Failed to mount root with MS_MOVE"))?;

    // This is only possible now, as a shared mount cannot be moved.
    let propagation = match p.mount_propagation_flag {
        0 => MsFlags::MS_SHARED,
        flag => MsFlags::from_bits_retain(flag as libc::c_ulong),
    };
    let none = None::<&str>;
    mount(none, "/", none, propagation | MsFlags::MS_REC, none)
        .map_err(|e| log_debug_errno!(e, "Failed to remount '/' with desired mount flags"))?;

    // bind_mount_in_namespace() moves mounts into it, which takes a mount that is not shared.
    if let Some((_, incoming_dir)) = propagate_dirs(p) {
        mount(none, incoming_dir, none, MsFlags::MS_SLAVE, none)
            .map_err(|e| log_debug_errno!(e, "Failed to remount {incoming_dir} with MS_SLAVE"))?;
    }
    Ok(())
}

const ROOT_MOUNT_POINT: &str = "/run/systemd/mount-rootfs";

/// Whether the mount at the path is one of [`mount_overlay`].
fn is_extension_overlay(path: &str) -> Result<bool> {
    let flags =
        ChaseFlags::TRAIL_SLASH | ChaseFlags::MUST_BE_DIRECTORY | ChaseFlags::TRIGGER_AUTOFS;
    let fd = chase_fd(path, None, flags)?;
    let fd = fd.as_fd();
    if !is_mount_point_at(fd, "", 0)
        .map_err(|e| log_debug_errno!(e, "Unable to determine whether '{path}' is a mount point"))?
        || !fd_is_fs_type(fd, OVERLAYFS_SUPER_MAGIC)
            .map_err(|e| log_debug_errno!(e, "Failed to check if {path} is an overlayfs"))?
    {
        return Ok(false);
    }
    let info = path_get_mount_info_at(fd, "")
        .map_err(|e| log_debug_errno!(e, "Failed to get mount info for {path}"))?;
    Ok(info.source == "systemd-extensions")
}

/// Ends a child process.
fn exit_child(r: Result) -> ! {
    let status = if r.is_ok() {
        libc::EXIT_SUCCESS
    } else {
        libc::EXIT_FAILURE
    };
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(status) }
}

fn socket_pair() -> Result<(OwnedFd, OwnedFd)> {
    socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to create socket pair"))
}

fn unpeel_child(mount_path: &str, socket: BorrowedFd) -> Result {
    if is_extension_overlay(mount_path).map_err(|e| {
        log_debug_errno!(
            e,
            "Unable to determine whether '{mount_path}' is an extension overlay"
        )
    })? && umount_recursive(mount_path, MntFlags::MNT_DETACH)? == 0
    {
        // Possible if a previous reload deleted all extensions.
        log_debug!("No overlay layer unmountable from {mount_path}");
    }

    let dir_fd = open_tree(
        AT_FDCWD,
        mount_path,
        libc::AT_SYMLINK_NOFOLLOW as u32 | OPEN_TREE_CLONE,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to clone mount {mount_path}"))?;
    if fd_is_fs_type(dir_fd.as_fd(), OVERLAYFS_SUPER_MAGIC).map_err(|e| {
        log_debug_errno!(
            e,
            "Unable to determine whether '{mount_path}' is an overlay after opening mount tree"
        )
    })? {
        log_debug!("'{mount_path}' is still an overlay after opening mount tree");
        return Err(Errno::ENOTRECOVERABLE);
    }
    send_one_fd(socket, dir_fd.as_fd(), 0)
        .map_err(|e| log_debug_errno!(e, "Failed to send mount fd"))
}

/// The directory below the overlay, which is unmounted in another mount namespace for this, so that
/// the service does not notice.
fn unpeel_get_fd(mount_path: &str) -> Result<OwnedFd> {
    let (ours, theirs) = socket_pair()?;
    let flags = ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::WAIT
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    if let ForkResult::Child(_) = pidref_safe_fork("(sd-ns-unpeel)", flags)? {
        drop(ours);
        exit_child(unpeel_child(mount_path, theirs.as_fd()));
    }
    drop(theirs);

    let fs_fd = receive_one_fd(ours.as_fd(), 0)
        .map_err(|e| log_debug_errno!(e, "Failed to receive mount fd"))?;
    if fd_is_fs_type(fs_fd.as_fd(), OVERLAYFS_SUPER_MAGIC).map_err(|e| {
        log_debug_errno!(
            e,
            "Unable to determine if unpeeled directory refers to overlayfs"
        )
    })? {
        log_debug!("Unpeeled mount is still an overlayfs, something is weird, refusing.");
        return Err(Errno::ENOTRECOVERABLE);
    }
    Ok(fs_fd)
}

/// Replaces the overlay in the namespace of the service. The parent process, which sees the
/// extensions, configures the overlay in between: it gets the file system and what is below the old
/// overlay, and sends the former back.
fn unpeel_mount_and_setup_overlay(pair_fd: BorrowedFd, mount_path: &str) -> Result {
    let overlay_fs_fd = fsopen("overlay", FSOPEN_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to create overlay fs for {mount_path}"))?;
    send_one_fd(pair_fd, overlay_fs_fd.as_fd(), 0)
        .map_err(|e| log_debug_errno!(e, "Failed to send overlay fs fd to parent"))?;

    let dir_unpeeled_fd = unpeel_get_fd(mount_path)
        .map_err(|e| log_debug_errno!(e, "Failed to unpeel mount {mount_path}"))?;
    send_one_fd(pair_fd, dir_unpeeled_fd.as_fd(), 0)
        .map_err(|e| log_debug_errno!(e, "Failed to send {mount_path} fd to parent"))?;

    log_debug!("Waiting for configured overlay fs for {mount_path}");
    receive_one_fd(pair_fd, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to receive configured overlay"))?;

    let mount_fd = fsmount(overlay_fs_fd.as_fd(), FSMOUNT_CLOEXEC, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to create overlay mount"))?;
    mount_exchange_graceful(mount_fd.as_fd(), mount_path, true)
        .map_err(|e| log_debug_errno!(e, "Failed to move overlay to {mount_path}"))
}

/// The path of the hierarchy as the service sees it, without a leading slash if it was below the prefix.
fn overlay_mount_path<'a>(m: &'a MountEntry, overlay_prefix: &str) -> &'a str {
    path_startswith(m.unprefixed_path(), overlay_prefix).unwrap_or(m.unprefixed_path())
}

fn refresh_grandchild_proc(
    ml: &MountList,
    overlay_prefix: &str,
    ns: &Namespaces,
    pipe_fd: BorrowedFd,
) -> Result {
    namespace_enter(ns.borrow()).map_err(|e| log_debug_errno!(e, "Failed to enter namespace"))?;

    for m in ml.iter().filter(|m| m.mode == MountMode::Overlay) {
        let mount_path = path_join(&["/", overlay_mount_path(m, overlay_prefix)]);
        if m.overlay_layers.is_empty() {
            // Nothing extends this one anymore, so the original files have to appear again.
            if is_extension_overlay(&mount_path).map_err(|e| {
                log_debug_errno!(
                    e,
                    "Unable to determine whether '{mount_path}' is an extension overlay"
                )
            })? {
                log_debug!("No extensions for {mount_path}, undoing existing mount");
                let _ = umount_recursive(&mount_path, MntFlags::MNT_DETACH);
            }
            continue;
        }
        unpeel_mount_and_setup_overlay(pipe_fd, &mount_path)
            .map_err(|e| log_debug_errno!(e, "Failed to setup overlay mount for {mount_path}"))?;
    }
    Ok(())
}

/// The other side of [`unpeel_mount_and_setup_overlay`]. Until Linux 6.15 the layers have to stay open
/// until the overlay is attached.
fn handle_mount_from_grandchild(
    m: &MountEntry,
    overlay_prefix: &str,
    fd_layers: &mut Vec<OwnedFd>,
    pipe_fd: BorrowedFd,
) -> Result {
    let mount_path = overlay_mount_path(m, overlay_prefix);
    if m.overlay_layers.is_empty() {
        log_debug!("No layers for {mount_path}, skip setting up overlay");
        return Ok(());
    }

    let overlay_fs_fd = receive_one_fd(pipe_fd, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to receive overlay fs fd from grandchild"))?;
    let hierarchy_path_fd = receive_one_fd(pipe_fd, 0).map_err(|e| {
        log_debug_errno!(e, "Failed to receive fd from grandchild for {mount_path}")
    })?;

    // It has to be mounted in our namespace to be used as a layer.
    let moved = path_join(&[overlay_prefix, mount_path]);
    let _ = mkdir_p_label(&moved, 0o555);
    move_mount(
        hierarchy_path_fd.as_fd(),
        "",
        AT_FDCWD,
        &moved,
        MOVE_MOUNT_F_EMPTY_PATH,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to move mount for {mount_path}"))?;

    let mut lowerdir = Vec::new();
    for ol in &m.overlay_layers {
        let tree_fd = open_tree(AT_FDCWD, ol, 0)
            .map_err(|e| log_debug_errno!(e, "Failed to open_tree overlay layer '{ol}'"))?;
        lowerdir.push(format_proc_fd_path(tree_fd.as_fd()));
        fd_layers.push(tree_fd);
    }
    lowerdir.push(format_proc_fd_path(hierarchy_path_fd.as_fd()));
    let lowerdir = lowerdir.join(":");

    let fs = overlay_fs_fd.as_fd();
    fsconfig_set(fs, "lowerdir", Some(&lowerdir))
        .map_err(|e| log_debug_errno!(e, "Failed to set lowerdir={lowerdir}"))?;
    fsconfig_set(fs, "source", Some("systemd-extensions"))
        .map_err(|e| log_debug_errno!(e, "Failed to set source=systemd-extensions"))?;
    fsconfig_cmd(fs, FSCONFIG_CMD_CREATE)
        .map_err(|e| log_debug_errno!(e, "Failed to create overlay superblock"))?;

    send_one_fd(pipe_fd, fs, 0).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to signal overlay configuration complete for {mount_path}"
        )
    })
}

/// Mounts the extensions on the host. What turns out not to be a confext is dropped, also from the
/// layers of the overlays, where an empty list later on means that the overlay is to be removed.
fn refresh_apply_and_prune(p: &mut NamespaceParameters, ml: &mut MountList) -> Result {
    let mut dropped: Vec<String> = Vec::new();
    let mut kept = MountList::with_capacity(ml.len());
    for mut f in std::mem::take(ml) {
        if matches!(
            f.mode,
            MountMode::ExtensionDirectory | MountMode::ExtensionImage
        ) {
            f.filter_class = Some(ImageClass::Confext);
            if !apply_one_mount("/", &mut f, p)? {
                dropped.push(f.path);
                continue;
            }
        }
        kept.push(f);
    }
    for m in kept.iter_mut().filter(|m| m.mode == MountMode::Overlay) {
        m.overlay_layers
            .retain(|ol| dropped.iter().all(|d| path_startswith(ol, d).is_none()));
    }
    *ml = kept;
    Ok(())
}

fn refresh_child(
    p: &mut NamespaceParameters,
    ml: &mut MountList,
    overlay_prefix: &str,
    ns: &Namespaces,
) -> Result {
    let _ = mkdir_p_label(overlay_prefix, 0o555);
    refresh_apply_and_prune(p, ml)
        .map_err(|e| log_debug_errno!(e, "Failed to apply extensions for refreshing"))?;

    let (ours, theirs) = socket_pair()?;
    let name = "(sd-ns-refresh-exts-grandchild)";
    let grandchild = match pidref_safe_fork(name, ForkFlags::LOG | ForkFlags::DEATHSIG_SIGKILL)? {
        ForkResult::Child(_) => {
            drop(ours);
            exit_child(refresh_grandchild_proc(
                ml,
                overlay_prefix,
                ns,
                theirs.as_fd(),
            ));
        }
        ForkResult::Parent(pidref) => pidref,
    };
    drop(theirs);

    let mut fd_layers = Vec::new();
    for m in ml.iter().filter(|m| m.mode == MountMode::Overlay) {
        handle_mount_from_grandchild(m, overlay_prefix, &mut fd_layers, ours.as_fd())?;
    }

    let status = pidref_wait_for_terminate_and_check(Some(name), &grandchild, WaitFlags::empty())
        .map_err(|e| {
        log_debug_errno!(e, "Failed to wait for target namespace process to finish")
    })?;
    if status != libc::EXIT_SUCCESS {
        log_debug!("Target namespace fork did not succeed");
        return Err(Errno::EPROTO);
    }
    Ok(())
}

/// What [`refresh_extensions_in_namespace`] reads of upstream's `NamespaceParameters`.
pub struct RefreshExtensions<'a> {
    pub private_namespace_dir: &'a str,
    pub incoming_dir: &'a str,
    pub propagate_dir: &'a str,
    pub runtime_scope: RuntimeScope,
    pub extension_images: &'a [MountImage],
    pub extension_directories: &'a [String],
    pub extension_image_policy: Option<&'a ImagePolicy>,
}

/// Mounts the current versions of the extensions of a running service over the old ones. For a child
/// process of the manager, since it opens images.
///
/// A child of ours mounts the extensions in a namespace of its own. Its child enters the namespace of the
/// service and gets at the directories below the old overlays, on which the new ones are put.
pub fn refresh_extensions_in_namespace(
    target: &PidRef,
    hierarchy_env: &str,
    p: &RefreshExtensions,
) -> Result {
    log_debug!("Refreshing extensions in-namespace for hierarchy '{hierarchy_env}'");

    let which = NamespaceSelection::PIDNS | NamespaceSelection::MNTNS | NamespaceSelection::ROOT;
    let ns = pidref_namespace_open(target, which)
        .map_err(|e| log_debug_errno!(e, "Failed to open namespace"))?;
    let mntns = ns.mntns.as_ref().ok_or(Errno::EBADF)?;
    if is_our_namespace(mntns.as_fd(), NamespaceType::Mount)
        .map_err(|e| log_debug_errno!(e, "Failed to check if target namespace is separate"))?
    {
        log_debug!("Target namespace is not separate, cannot reload extensions");
        return Err(Errno::EINVAL);
    }

    // For the child, which is not going to see our files.
    let _ = dlopen_cryptsetup(LOG_DEBUG);

    let hierarchies = parse_env_extension_hierarchies(hierarchy_env)?;
    let mut ml = MountList::new();
    append_extensions(
        &mut ml,
        ROOT_MOUNT_POINT,
        Some(p.private_namespace_dir),
        &hierarchies,
        p.extension_images,
        p.extension_directories,
    )?;
    sort_and_drop_unused_mounts(&mut ml, ROOT_MOUNT_POINT);
    if ml.is_empty() {
        return Ok(());
    }

    let mut p = NamespaceParameters {
        private_namespace_dir: Some(p.private_namespace_dir),
        incoming_dir: Some(p.incoming_dir),
        propagate_dir: Some(p.propagate_dir),
        extension_images: p.extension_images,
        extension_directories: p.extension_directories,
        extension_image_policy: p.extension_image_policy,
        ..NamespaceParameters::new(p.runtime_scope)
    };
    let flags = ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::WAIT
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    if let ForkResult::Child(_) = pidref_safe_fork("(sd-ns-refresh-exts)", flags)? {
        exit_child(refresh_child(&mut p, &mut ml, ROOT_MOUNT_POINT, &ns));
    }
    Ok(())
}

fn bpf_delegate_to_string(u: u64, table: &[&str]) -> String {
    if u == u64::MAX {
        return "any".into();
    }
    let names: Vec<String> = (0..64)
        .filter(|i| u >> i & 1 != 0)
        .map(|i| table.get(i).map_or_else(|| i.to_string(), |s| (*s).into()))
        .collect();
    names.join(",")
}

/// Unknown names are ignored, with a warning.
fn bpf_delegate_from_string(s: &str, table: &[&str]) -> Result<u64> {
    if s == "any" {
        return Ok(u64::MAX);
    }
    let mut mask = 0;
    let mut p = Some(s);
    loop {
        let word = extract_first_word(&mut p, Some(","), ExtractFlags::empty()).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to parse delegate options \"{}\"",
                p.unwrap_or_default()
            )
        })?;
        let Some(word) = word else { return Ok(mask) };
        match table.iter().position(|n| *n == word) {
            Some(i) => mask |= 1 << i,
            None => {
                log_warning_errno_field!(
                    Errno::EINVAL,
                    "Unknown BPF delegate option, ignoring: {word}"
                );
            }
        }
    }
}

pub fn bpf_delegate_commands_from_string(s: &str) -> Result<u64> {
    bpf_delegate_from_string(s, BPF_DELEGATE_CMD)
}

pub fn bpf_delegate_commands_to_string(u: u64) -> String {
    bpf_delegate_to_string(u, BPF_DELEGATE_CMD)
}

pub fn bpf_delegate_maps_from_string(s: &str) -> Result<u64> {
    bpf_delegate_from_string(s, BPF_DELEGATE_MAP_TYPE)
}

pub fn bpf_delegate_maps_to_string(u: u64) -> String {
    bpf_delegate_to_string(u, BPF_DELEGATE_MAP_TYPE)
}

pub fn bpf_delegate_programs_from_string(s: &str) -> Result<u64> {
    bpf_delegate_from_string(s, BPF_DELEGATE_PROG_TYPE)
}

pub fn bpf_delegate_programs_to_string(u: u64) -> String {
    bpf_delegate_to_string(u, BPF_DELEGATE_PROG_TYPE)
}

pub fn bpf_delegate_attachments_from_string(s: &str) -> Result<u64> {
    bpf_delegate_from_string(s, BPF_DELEGATE_ATTACH_TYPE)
}

pub fn bpf_delegate_attachments_to_string(u: u64) -> String {
    bpf_delegate_to_string(u, BPF_DELEGATE_ATTACH_TYPE)
}

// What upstream generates from linux/bpf.h, in the order of the enums there. The generator skips
// `BPF_PROG_TYPE_SYSCALL`, so that `BPFProgTypeNetfilter` really stands for the former.

const BPF_DELEGATE_CMD: &[&str] = &[
    "BPFMapCreate",
    "BPFMapLookupElem",
    "BPFMapUpdateElem",
    "BPFMapDeleteElem",
    "BPFMapGetNextKey",
    "BPFProgLoad",
    "BPFObjPin",
    "BPFObjGet",
    "BPFProgAttach",
    "BPFProgDetach",
    "BPFProgTestRun",
    "BPFProgGetNextId",
    "BPFMapGetNextId",
    "BPFProgGetFdById",
    "BPFMapGetFdById",
    "BPFObjGetInfoByFd",
    "BPFProgQuery",
    "BPFRawTracepointOpen",
    "BPFBtfLoad",
    "BPFBtfGetFdById",
    "BPFTaskFdQuery",
    "BPFMapLookupAndDeleteElem",
    "BPFMapFreeze",
    "BPFBtfGetNextId",
    "BPFMapLookupBatch",
    "BPFMapLookupAndDeleteBatch",
    "BPFMapUpdateBatch",
    "BPFMapDeleteBatch",
    "BPFLinkCreate",
    "BPFLinkUpdate",
    "BPFLinkGetFdById",
    "BPFLinkGetNextId",
    "BPFEnableStats",
    "BPFIterCreate",
    "BPFLinkDetach",
    "BPFProgBindMap",
    "BPFTokenCreate",
    "BPFProgStreamReadByFd",
    "BPFProgAssocStructOps",
];

const BPF_DELEGATE_MAP_TYPE: &[&str] = &[
    "BPFMapTypeUnspec",
    "BPFMapTypeHash",
    "BPFMapTypeArray",
    "BPFMapTypeProgArray",
    "BPFMapTypePerfEventArray",
    "BPFMapTypePercpuHash",
    "BPFMapTypePercpuArray",
    "BPFMapTypeStackTrace",
    "BPFMapTypeCgroupArray",
    "BPFMapTypeLruHash",
    "BPFMapTypeLruPercpuHash",
    "BPFMapTypeLpmTrie",
    "BPFMapTypeArrayOfMaps",
    "BPFMapTypeHashOfMaps",
    "BPFMapTypeDevmap",
    "BPFMapTypeSockmap",
    "BPFMapTypeCpumap",
    "BPFMapTypeXskmap",
    "BPFMapTypeSockhash",
    "BPFMapTypeCgroupStorageDeprecated",
    "BPFMapTypeReuseportSockarray",
    "BPFMapTypePercpuCgroupStorageDeprecated",
    "BPFMapTypeQueue",
    "BPFMapTypeStack",
    "BPFMapTypeSkStorage",
    "BPFMapTypeDevmapHash",
    "BPFMapTypeStructOps",
    "BPFMapTypeRingbuf",
    "BPFMapTypeInodeStorage",
    "BPFMapTypeTaskStorage",
    "BPFMapTypeBloomFilter",
    "BPFMapTypeUserRingbuf",
    "BPFMapTypeCgrpStorage",
    "BPFMapTypeArena",
    "BPFMapTypeInsnArray",
    "BPFMapTypeRhash",
];

const BPF_DELEGATE_PROG_TYPE: &[&str] = &[
    "BPFProgTypeUnspec",
    "BPFProgTypeSocketFilter",
    "BPFProgTypeKprobe",
    "BPFProgTypeSchedCls",
    "BPFProgTypeSchedAct",
    "BPFProgTypeTracepoint",
    "BPFProgTypeXdp",
    "BPFProgTypePerfEvent",
    "BPFProgTypeCgroupSkb",
    "BPFProgTypeCgroupSock",
    "BPFProgTypeLwtIn",
    "BPFProgTypeLwtOut",
    "BPFProgTypeLwtXmit",
    "BPFProgTypeSockOps",
    "BPFProgTypeSkSkb",
    "BPFProgTypeCgroupDevice",
    "BPFProgTypeSkMsg",
    "BPFProgTypeRawTracepoint",
    "BPFProgTypeCgroupSockAddr",
    "BPFProgTypeLwtSeg6local",
    "BPFProgTypeLircMode2",
    "BPFProgTypeSkReuseport",
    "BPFProgTypeFlowDissector",
    "BPFProgTypeCgroupSysctl",
    "BPFProgTypeRawTracepointWritable",
    "BPFProgTypeCgroupSockopt",
    "BPFProgTypeTracing",
    "BPFProgTypeStructOps",
    "BPFProgTypeExt",
    "BPFProgTypeLsm",
    "BPFProgTypeSkLookup",
    "BPFProgTypeNetfilter",
];

const BPF_DELEGATE_ATTACH_TYPE: &[&str] = &[
    "BPFCgroupInetIngress",
    "BPFCgroupInetEgress",
    "BPFCgroupInetSockCreate",
    "BPFCgroupSockOps",
    "BPFSkSkbStreamParser",
    "BPFSkSkbStreamVerdict",
    "BPFCgroupDevice",
    "BPFSkMsgVerdict",
    "BPFCgroupInet4Bind",
    "BPFCgroupInet6Bind",
    "BPFCgroupInet4Connect",
    "BPFCgroupInet6Connect",
    "BPFCgroupInet4PostBind",
    "BPFCgroupInet6PostBind",
    "BPFCgroupUdp4Sendmsg",
    "BPFCgroupUdp6Sendmsg",
    "BPFLircMode2",
    "BPFFlowDissector",
    "BPFCgroupSysctl",
    "BPFCgroupUdp4Recvmsg",
    "BPFCgroupUdp6Recvmsg",
    "BPFCgroupGetsockopt",
    "BPFCgroupSetsockopt",
    "BPFTraceRawTp",
    "BPFTraceFentry",
    "BPFTraceFexit",
    "BPFModifyReturn",
    "BPFLsmMac",
    "BPFTraceIter",
    "BPFCgroupInet4Getpeername",
    "BPFCgroupInet6Getpeername",
    "BPFCgroupInet4Getsockname",
    "BPFCgroupInet6Getsockname",
    "BPFXdpDevmap",
    "BPFCgroupInetSockRelease",
    "BPFXdpCpumap",
    "BPFSkLookup",
    "BPFXdp",
    "BPFSkSkbVerdict",
    "BPFSkReuseportSelect",
    "BPFSkReuseportSelectOrMigrate",
    "BPFPerfEvent",
    "BPFTraceKprobeMulti",
    "BPFLsmCgroup",
    "BPFStructOps",
    "BPFNetfilter",
    "BPFTcxIngress",
    "BPFTcxEgress",
    "BPFTraceUprobeMulti",
    "BPFCgroupUnixConnect",
    "BPFCgroupUnixSendmsg",
    "BPFCgroupUnixRecvmsg",
    "BPFCgroupUnixGetpeername",
    "BPFCgroupUnixGetsockname",
    "BPFNetkitPrimary",
    "BPFNetkitPeer",
    "BPFTraceKprobeSession",
    "BPFTraceUprobeSession",
    "BPFTraceFsession",
    "BPFTraceFentryMulti",
    "BPFTraceFexitMulti",
    "BPFTraceFsessionMulti",
];

#[cfg(test)]
#[path = "tests/namespace.rs"]
mod tests;
