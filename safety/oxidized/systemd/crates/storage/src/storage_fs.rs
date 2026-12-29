//! systemd-storage-fs, regular files and directories as volumes: `src/storage/storage-fs.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::{FallocateFlags, FcntlArg, OFlag, fallocate, fcntl};
use nix::sys::stat::{Mode, fchmod, fstat};
use nix::unistd::{Gid, Uid, UnlinkatFlags, fchown, ftruncate, unlinkat};
use sd_basic::chase::{ChaseFlags, chase_and_open, chase_and_openat, chaseat};
use sd_basic::chattr_util::{FS_NOCOW_FL, chattr_fd};
use sd_basic::errno::errno_is_ioctl_not_supported;
use sd_basic::fd_util::XAT_FDROOT;
use sd_basic::fs_util::{XOpenFlags, rename_noreplace, xopenat_full};
use sd_basic::glob_util::fnmatch;
use sd_basic::missing_syscall::{
    MOUNT_ATTR_NODEV, MOUNT_ATTR_NOEXEC, MOUNT_ATTR_NOSUID, MOUNT_ATTR_RDONLY, MountAttr,
    mount_setattr,
};
use sd_basic::mount_util::open_tree_attr_with_fallback;
use sd_basic::path_lookup::state_directory_generic;
use sd_basic::path_util::filename_is_valid;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::{
    FileStat, MODE_INVALID, fd_is_read_only_fs, inode_type_to_string, stat_verify_block,
    stat_verify_directory, stat_verify_regular,
};
use sd_basic::string_table;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile_at, open_tmpfile_linkable_at, tempfn_random,
};
use sd_basic::uid_classification::{
    FOREIGN_UID_BASE, FOREIGN_UID_MIN, gid_is_foreign, uid_is_foreign,
};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno};
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_device::{Device, log_device_debug_errno};
use sd_machine_shared::storage_util::{
    CreateMode, VolumeType, storage_template_name_is_valid, storage_volume_name_is_valid,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, SYSTEM, USER, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_varlink::interfaces::varlink_io_systemd_storage_provider::VL_INTERFACE_IO_SYSTEMD_STORAGE_PROVIDER;
use sd_varlink::json::{Builder, FormatFlags, Value};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags};

mod parameters;
use parameters::{AcquireParameters, dispatch_match_name};

const OPTIONS: &[Opt] = &[HELP, VERSION, SYSTEM, USER, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-storage-fs"],
        abstract_: "Expose regular files and directories as storage volumes.",
        man_pages: &["systemd-storage-fs(8)"],
        ..CommandDescription::EMPTY
    })],
    options: OPTIONS,
};

struct Service {
    daemon: Daemon<Self>,
    runtime_scope: RuntimeScope,
}

application!(Service, daemon);

type Link = VarlinkLink<Service>;

string_table! {
    enum Template {
        SparseFile = "sparse-file",
        AllocatedFile = "allocated-file",
        Directory = "directory",
        Subvolume = "subvolume",
    }
}

fn volume_type_from_template(t: Template) -> VolumeType {
    match t {
        Template::SparseFile | Template::AllocatedFile => VolumeType::Reg,
        Template::Directory | Template::Subvolume => VolumeType::Dir,
    }
}

fn open_storage_dir(scope: RuntimeScope) -> Result<OwnedFd> {
    let state_dir = state_directory_generic(scope, "")
        .map_err(|e| log_error_errno!(e, "Failed to get state directory path"))?;
    let state_fd = chase_and_open(
        &state_dir,
        None,
        ChaseFlags::TRIGGER_AUTOFS | ChaseFlags::MKDIR_0755 | ChaseFlags::MUST_BE_DIRECTORY,
        OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_DIRECTORY,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open '{state_dir}'"))?;

    let open = || {
        chase_and_openat(
            XAT_FDROOT,
            state_fd.as_fd(),
            "storage",
            ChaseFlags::TRIGGER_AUTOFS | ChaseFlags::MUST_BE_DIRECTORY,
            OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        )
    };
    // It is created if it does not exist, and opened again if another instance of us was faster. Once is enough, since
    // nobody removes it.
    let storage_fd = match open() {
        Err(Errno::ENOENT) => {
            let flags = OFlag::O_EXCL
                | OFlag::O_CREAT
                | OFlag::O_CLOEXEC
                | OFlag::O_DIRECTORY
                | OFlag::O_NOFOLLOW;
            let xopen_flags = XOpenFlags::LABEL | XOpenFlags::SUBVOLUME;
            match xopenat_full(state_fd.as_fd(), "storage", flags, xopen_flags, 0o700) {
                Err(Errno::EEXIST) => open(),
                r => r,
            }
        }
        r => r,
    };
    storage_fd.map_err(|e| log_error_errno!(e, "Failed to open '{state_dir}/storage/'"))
}

/// What there is to say about a volume apart from its name.
struct Volume {
    size: Option<u64>,
    used: Option<u64>,
    read_only: bool,
}

/// `None` if it is no type of inode that can be a volume.
fn describe_volume(name: &str, pin_fd: BorrowedFd, st: &FileStat) -> Option<Volume> {
    let mut v = Volume {
        size: None,
        used: None,
        read_only: false,
    };
    match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => {
            v.read_only = st.st_mode & 0o222 == 0;
            v.size = Some(st.st_size as u64);
            v.used = Some(st.st_blocks as u64 * 512);
        }
        libc::S_IFDIR => match fd_is_read_only_fs(pin_fd) {
            Ok(b) => v.read_only = b,
            Err(e) => {
                log_debug_errno_field!(e, "Failed to determine if '{name}' is read-only, ignoring");
            }
        },
        libc::S_IFBLK => match Device::new_from_stat_rdev(st) {
            Err(e) => {
                log_debug_errno!(e, "Failed to acquire device for '{name}', ignoring");
            }
            Ok(dev) => {
                match dev.sysattr_bool("ro") {
                    Ok(b) => v.read_only = b,
                    Err(e) => {
                        log_device_debug_errno!(
                            &dev,
                            e,
                            "Failed to get read/only state of '{name}', ignoring"
                        );
                    }
                }
                match dev.sysattr_u64("size") {
                    // Always in units of 512, whatever the size of sectors is.
                    Ok(size) => v.size = size.checked_mul(512),
                    Err(e) => {
                        log_device_debug_errno!(
                            &dev,
                            e,
                            "Failed to acquire size of device '{name}', ignoring"
                        );
                    }
                }
            }
        },
        _ => {
            log_debug!("Volume of unexpected inode type, ignoring: {name}");
            return None;
        }
    }
    Some(v)
}

fn vl_method_list_volumes(
    m: &mut Service,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let match_name = dispatch_match_name(link, parameters)?;
    let fd = open_storage_dir(m.runtime_scope)?;
    let dentries = readdir_all(fd.as_fd(), RecurseDirFlags::SORT)?;
    link.set_sentinel(Some("io.systemd.StorageProvider.NoSuchVolume"))?;

    for d in &dentries {
        if !matches!(
            d.kind,
            libc::DT_REG | libc::DT_DIR | libc::DT_LNK | libc::DT_BLK | libc::DT_UNKNOWN
        ) {
            continue;
        }
        let Some(name) = d.name() else {
            continue;
        };
        let Some(n) = name.strip_suffix(".volume") else {
            continue;
        };
        if !storage_volume_name_is_valid(n) {
            continue;
        }
        if match_name
            .as_ref()
            .is_some_and(|p| !fnmatch(p, n, libc::FNM_NOESCAPE))
        {
            continue;
        }
        let pin_fd = match pin_volume(fd.as_fd(), name) {
            Ok(pin_fd) => pin_fd,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to stat() '{name}' in storage directory, ignoring"
                );
                continue;
            }
        };
        let st = fstat(&pin_fd)
            .map_err(|e| log_debug_errno!(e, "Failed to stat() '{name}' in storage directory"))?;
        let Some(v) = describe_volume(name, pin_fd.as_fd(), &st) else {
            continue;
        };
        link.reply(
            Builder::new()
                .string("name", n)
                .string("type", inode_type_to_string(st.st_mode))
                .boolean("readOnly", v.read_only)
                .non_null("sizeBytes", v.size)
                .non_null("usedBytes", v.used),
        )?;
    }
    Ok(())
}

fn vl_method_list_templates(
    _: &mut Service,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let match_name = dispatch_match_name(link, parameters)?;
    link.set_sentinel(Some("io.systemd.StorageProvider.NoSuchTemplate"))?;
    for t in Template::ALL {
        if match_name
            .as_ref()
            .is_some_and(|p| !fnmatch(p, t.as_str(), libc::FNM_NOESCAPE))
        {
            continue;
        }
        link.reply(
            Builder::new()
                .string("name", t.as_str())
                .string("type", volume_type_from_template(*t).as_str()),
        )?;
    }
    Ok(())
}

fn pin_volume(storage_fd: BorrowedFd, filename: &str) -> Result<OwnedFd> {
    chaseat(XAT_FDROOT, storage_fd, filename, ChaseFlags::TRIGGER_AUTOFS)?.into_fd()
}

/// `ENOMEDIUM` if the template is not for directories.
fn create_volume_dir(storage_fd: BorrowedFd, filename: &str, t: Template) -> Result<OwnedFd> {
    let xopen_flags = match t {
        Template::Directory => XOpenFlags::empty(),
        Template::Subvolume => XOpenFlags::SUBVOLUME,
        Template::SparseFile | Template::AllocatedFile => return Err(Errno::ENOMEDIUM),
    };
    let flags = OFlag::O_CREAT
        | OFlag::O_EXCL
        | OFlag::O_RDONLY
        | OFlag::O_DIRECTORY
        | OFlag::O_CLOEXEC
        | OFlag::O_NOFOLLOW;

    let tf = tempfn_random(filename, None)?;
    let volume_fd = xopenat_full(storage_fd, &tf, flags, xopen_flags, 0o700)?;
    let fill = || {
        let root_fd = xopenat_full(volume_fd.as_fd(), "root", flags, xopen_flags, 0o755)?;
        let owner = (
            Uid::from_raw(FOREIGN_UID_MIN),
            Gid::from_raw(FOREIGN_UID_MIN),
        );
        fchown(&root_fd, Some(owner.0), Some(owner.1))
            .and_then(|()| rename_noreplace(storage_fd, &tf, storage_fd, filename))
            .inspect_err(|_| {
                let _ = unlinkat(&volume_fd, "root", UnlinkatFlags::RemoveDir);
            })?;
        Ok(root_fd)
    };
    fill().inspect_err(|_| {
        let _ = unlinkat(storage_fd, tf.as_str(), UnlinkatFlags::RemoveDir);
    })
}

/// `ENOMEDIUM` if the template is not for files.
fn create_volume_reg(
    storage_fd: BorrowedFd,
    filename: &str,
    t: Template,
    create_size: u64,
) -> Result<OwnedFd> {
    let sparse = match t {
        Template::SparseFile => true,
        Template::AllocatedFile => false,
        Template::Directory | Template::Subvolume => return Err(Errno::ENOMEDIUM),
    };
    let (fd, tf) =
        open_tmpfile_linkable_at(storage_fd, filename, OFlag::O_RDWR | OFlag::O_CLOEXEC)?;
    let mut tf = TmpfileCleanup::new(storage_fd, tf);

    match chattr_fd(fd.as_fd(), FS_NOCOW_FL, FS_NOCOW_FL) {
        Err(e) if !errno_is_ioctl_not_supported(e) => return Err(e),
        _ => {}
    }
    if create_size > 0 {
        let size = i64::try_from(create_size).map_err(|_e| Errno::EFBIG)?;
        if sparse {
            ftruncate(&fd, size)?;
        } else {
            fallocate(&fd, FallocateFlags::empty(), 0, size)?;
        }
    }
    fchmod(&fd, Mode::from_bits_truncate(0o600))?;
    link_tmpfile_at(
        fd.as_fd(),
        storage_fd,
        tf.path(),
        filename,
        LinkTmpfileFlags::empty(),
    )?;
    tf.disarm();
    Ok(fd)
}

/// A volume that is open, or one that only is pinned so far.
enum VolumeFd {
    Real(OwnedFd),
    Pinned(OwnedFd),
}

impl VolumeFd {
    fn stat(&self) -> Result<FileStat> {
        match self {
            Self::Real(fd) | Self::Pinned(fd) => fstat(fd),
        }
    }
}

/// Creates a volume that does not exist yet. `Err` with the name of an error if the client gets that.
fn create_volume(
    storage_fd: BorrowedFd,
    filename: &str,
    p: &mut AcquireParameters,
    template: Option<Template>,
) -> Result<std::result::Result<VolumeFd, &'static str>> {
    let request_as = *p
        .request_as
        .get_or_insert(template.map_or(VolumeType::Dir, volume_type_from_template));
    let created = match request_as {
        VolumeType::Dir => create_volume_dir(
            storage_fd,
            filename,
            template.unwrap_or(Template::Subvolume),
        ),
        VolumeType::Reg => {
            if p.create_size == u64::MAX {
                return Ok(Err("io.systemd.StorageProvider.CreateSizeRequired"));
            }
            create_volume_reg(
                storage_fd,
                filename,
                template.unwrap_or(Template::SparseFile),
                p.create_size,
            )
        }
        // They can be links in the directory, but we do not make any.
        VolumeType::Blk => return Ok(Err("io.systemd.StorageProvider.CreateNotSupported")),
    };
    match created {
        Err(Errno::ENOMEDIUM) => Ok(Err("io.systemd.StorageProvider.BadTemplate")),
        Err(Errno::EEXIST) if p.create_mode == Some(CreateMode::New) => {
            Ok(Err("io.systemd.StorageProvider.VolumeExists"))
        }
        // Somebody was faster. Try this only once.
        Err(Errno::EEXIST) => Ok(Ok(VolumeFd::Pinned(pin_volume(storage_fd, filename)?))),
        r => Ok(Ok(VolumeFd::Real(r?))),
    }
}

/// `None` if the volume has another type than requested.
fn settle_volume_type(st: &FileStat, request_as: Option<VolumeType>) -> Result<Option<VolumeType>> {
    let actual = match st.st_mode & libc::S_IFMT {
        libc::S_IFREG => Some(VolumeType::Reg),
        libc::S_IFDIR => Some(VolumeType::Dir),
        libc::S_IFBLK => Some(VolumeType::Blk),
        _ => None,
    };
    match (request_as, actual) {
        (Some(requested), Some(actual)) => Ok((requested == actual).then_some(actual)),
        (None, Some(actual)) => Ok(Some(actual)),
        (Some(requested), None) => {
            // Other types have an error each.
            match requested {
                VolumeType::Reg => stat_verify_regular(st),
                VolumeType::Dir => stat_verify_directory(st),
                VolumeType::Blk => stat_verify_block(st),
            }?;
            Ok(Some(requested))
        }
        (None, None) => {
            log_debug!("Unexpected inode type, refusing.");
            Err(Errno::EBADF)
        }
    }
}

fn open_pinned(
    pin_fd: BorrowedFd,
    filename: &str,
    type_: VolumeType,
    read_only: Option<bool>,
) -> Result<OwnedFd> {
    let is_dir = type_ == VolumeType::Dir;
    let mut xopen_flags = XOpenFlags::empty();
    xopen_flags.set(XOpenFlags::AUTO_RW_RO, read_only.is_none() && !is_dir);
    let mut open_flags = match read_only {
        Some(false) if !is_dir => OFlag::O_RDWR,
        _ => OFlag::O_RDONLY,
    };
    // The tree of a directory is one level below, so that the inode of the host can be owned by its root, and that of the
    // volume by a foreign user.
    let mut subdir = "";
    if is_dir {
        subdir = "root";
        open_flags |= OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    }
    let flags = open_flags | OFlag::O_CLOEXEC;
    xopenat_full(pin_fd, subdir, flags, xopen_flags, MODE_INVALID)
        .map_err(|e| log_debug_errno!(e, "Failed to reopen volume fd for '{filename}'"))
}

/// A mount of its own for a directory, in no relation to others, and with sane flags.
fn mount_volume_dir(
    real_fd: BorrowedFd,
    st: &FileStat,
    read_only: Option<bool>,
) -> Result<OwnedFd> {
    if !uid_is_foreign(st.st_uid) || !gid_is_foreign(st.st_gid) {
        log_debug!("Storage directory not owned by foreign UID/GID range.");
        return Err(Errno::EPERM);
    }
    let attr = MountAttr {
        attr_set: if read_only == Some(true) {
            MOUNT_ATTR_RDONLY
        } else {
            0
        },
        attr_clr: MOUNT_ATTR_NOSUID | MOUNT_ATTR_NOEXEC | MOUNT_ATTR_NODEV,
        propagation: libc::MS_PRIVATE,
        userns_fd: 0,
    };
    let flags = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC | libc::AT_SYMLINK_NOFOLLOW as u32;
    let mount_fd = open_tree_attr_with_fallback(real_fd, "", flags, &attr)
        .map_err(|e| log_debug_errno!(e, "Failed to generate per-volume mount"))?;

    // Now that it is disconnected it propagates again, as that is the default everywhere.
    let attr = MountAttr {
        attr_set: 0,
        attr_clr: 0,
        propagation: libc::MS_SHARED,
        userns_fd: 0,
    };
    let flags = (libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW) as u32;
    mount_setattr(mount_fd.as_fd(), "", flags, &attr)
        .map_err(|e| log_debug_errno!(e, "Failed to enable propagation on per-volume mount"))?;
    Ok(mount_fd)
}

fn vl_method_acquire(m: &mut Service, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    let mut p = AcquireParameters::dispatch(link, parameters)?;
    let error = |name: &str| link.error(name, Value::NULL);
    if !storage_volume_name_is_valid(&p.name) {
        return link.error_invalid_parameter_name("name");
    }
    if p.create_mode.is_none() {
        return error("io.systemd.StorageProvider.CreateNotSupported");
    }
    if !p.create_size_is_valid() {
        return link.error_invalid_parameter_name("createSizeBytes");
    }
    let mut template = None;
    if let Some(t) = p.template.as_deref().filter(|t| !t.is_empty()) {
        if !storage_template_name_is_valid(t) {
            return link.error_invalid_parameter_name("template");
        }
        template = Template::from_string(t);
        if template.is_none() {
            return error("io.systemd.StorageProvider.NoSuchTemplate");
        }
    }
    if p.read_only == Some(true) {
        if p.create_mode == Some(CreateMode::New) {
            return link.error_invalid_parameter_name("readOnly");
        }
        p.create_mode = Some(CreateMode::Open);
    }

    // With the suffix no temporary file is taken for a volume.
    let filename = format!("{}.volume", p.name);
    if !filename_is_valid(&filename) {
        return link.error_invalid_parameter_name("name");
    }

    if m.runtime_scope != RuntimeScope::User {
        let action = "io.systemd.storage.fs.acquire";
        if !varlink_verify_polkit_async(m, link, None, action, &[("name", &p.name)])? {
            return Ok(());
        }
    }

    let storage_fd = open_storage_dir(m.runtime_scope)?;
    let volume = match pin_volume(storage_fd.as_fd(), &filename) {
        Ok(_) if p.create_mode == Some(CreateMode::New) => {
            return error("io.systemd.StorageProvider.VolumeExists");
        }
        Ok(fd) => VolumeFd::Pinned(fd),
        Err(Errno::ENOENT) if p.create_mode == Some(CreateMode::Open) => {
            return error("io.systemd.StorageProvider.NoSuchVolume");
        }
        Err(Errno::ENOENT) => {
            match create_volume(storage_fd.as_fd(), &filename, &mut p, template)? {
                Ok(volume) => volume,
                Err(name) => return error(name),
            }
        }
        Err(e) => return Err(e),
    };

    let mut st = volume.stat()?;
    let Some(type_) = settle_volume_type(&st, p.request_as)? else {
        return error("io.systemd.StorageProvider.WrongType");
    };
    let mut real_fd = match volume {
        VolumeFd::Real(fd) => fd,
        VolumeFd::Pinned(pin_fd) => {
            let fd = open_pinned(pin_fd.as_fd(), &filename, type_, p.read_only)?;
            // For a directory this is another inode.
            if type_ == VolumeType::Dir {
                st = fstat(&fd)?;
            }
            fd
        }
    };

    let ro = match type_ {
        VolumeType::Reg | VolumeType::Blk => {
            let flags = OFlag::from_bits_retain(fcntl(&real_fd, FcntlArg::F_GETFL)?);
            flags & OFlag::O_ACCMODE == OFlag::O_RDONLY
        }
        VolumeType::Dir => {
            real_fd = mount_volume_dir(real_fd.as_fd(), &st, p.read_only)?;
            fd_is_read_only_fs(real_fd.as_fd())?
        }
    };
    if p.read_only == Some(false) && ro {
        return error("io.systemd.StorageProvider.ReadOnlyVolume");
    }

    let idx = link.push_fd(real_fd)?;
    let mut reply = Builder::new()
        .unsigned("fileDescriptorIndex", idx as u64)
        .string("type", inode_type_to_string(st.st_mode))
        .boolean("readOnly", ro);
    if type_ == VolumeType::Dir {
        reply = reply
            .unsigned("baseUID", FOREIGN_UID_BASE)
            .unsigned("baseGID", FOREIGN_UID_BASE);
    }
    link.reply(reply)
}

fn vl_server(runtime_scope: RuntimeScope) -> Result {
    let server: VarlinkServer<Service> = varlink_server_new(
        ServerFlags::HANDLE_SIGINT
            | ServerFlags::HANDLE_SIGTERM
            | ServerFlags::ALLOW_FD_PASSING_OUTPUT
            | ServerFlags::INHERIT_USERDATA,
    );
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_STORAGE_PROVIDER)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.StorageProvider.Acquire", vl_method_acquire),
            (
                "io.systemd.StorageProvider.ListVolumes",
                vl_method_list_volumes,
            ),
            (
                "io.systemd.StorageProvider.ListTemplates",
                vl_method_list_templates,
            ),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    Daemon::new()
        .and_then(|daemon| {
            let mut m = Service {
                daemon,
                runtime_scope,
            };
            varlink_server_loop_auto(&mut m, server)
        })
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}

/// `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<RuntimeScope>> {
    let mut runtime_scope = RuntimeScope::System;
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "system" => runtime_scope = RuntimeScope::System,
            "user" => runtime_scope = RuntimeScope::User,
            "help" => {
                CLI.command_print_help(None)?;
                return Ok(None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            _ => {
                CLI.introspect_cli(FormatFlags::OFF)?;
                return Ok(None);
            }
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    Ok(Some(runtime_scope))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if let Some(runtime_scope) = parse_argv(argv)? {
        vl_server(runtime_scope)?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
