//! `src/coredump/coredump-submit.c`: stores a core file, and logs what is known about it with a stack trace.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{AT_FDCWD, OFlag};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use nix::sys::stat::{Mode, fchmod, fstat};
use nix::unistd::{Whence, lseek, unlink};
use sd_basic::acl_util::{AclPerm, fd_add_uid_acl_permission};
use sd_basic::capability_util::drop_privileges;
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::coredump_util::{Auxv, ELFCLASS32, ELFCLASS64, parse_auxv};
use sd_basic::escape::xescape;
use sd_basic::id128::sd_id128_get_boot;
use sd_basic::io_util::loop_read;
use sd_basic::json::Value;
use sd_basic::log::{LOG_ERR, LOG_INFO, LOG_WARNING, Record, log_dispatch};
use sd_basic::memory_util::page_size;
use sd_basic::missing_syscall::{MountAttr, mount_setattr, move_mount, open_tree};
use sd_basic::mkdir::{mkdir_p_label, mkdir_parents_label};
use sd_basic::namespace_util::{NamespaceSelection, detach_mount_namespace, pidref_namespace_open};
use sd_basic::path_util::path_equal_filename;
use sd_basic::pidref::pidref_is_set;
use sd_basic::process_util::{ForkFlags, ForkResult, namespace_fork};
use sd_basic::sd_messages::SD_MESSAGE_TRUNCATED_CORE;
use sd_basic::socket_util::{receive_one_fd, send_one_fd};
use sd_basic::stat_util::{fd_is_temporary_fs, vfs_free_bytes};
use sd_basic::string_util::yes_no;
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile, open_tmpfile_linkable};
use sd_basic::uid_classification::{uid_is_dynamic, uid_is_greeter, uid_is_system};
use sd_basic::user_util::{UserCredsFlags, get_user_creds};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_info_errno,
    log_struct, log_warning_errno,
};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BusLocator, bus_get_property_value};
use sd_compress::{DEFAULT_COMPRESSION, compress_stream, default_compression_extension};
use sd_journal::code_location;
use sd_journal::journal_send::{journal_fd_nonblock, sd_journal_sendv_with_location};
use sd_shared::elf_util::{
    ElfObject, ElfObjectWants, dlopen_dw_has_dwfl_set_sysroot, parse_elf_object,
};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::coredump_config::{CoredumpConfig, CoredumpStorage, coredump_storage_size_max};
use crate::coredump_context::{
    CoredumpContext, SUID_DUMP_USER, coredump_context_build_iovw, coredump_context_is_journald,
    coredump_context_is_pid1, iovw_put_string_field,
};
use crate::coredump_vacuum::coredump_vacuum;

/// However little memory there is, this much is stored, to have the headers at least.
const PROCESS_SIZE_MIN: u64 = 4 * 1024 * 1024;

const UNIT_SELF: BusLocator = BusLocator {
    destination: "org.freedesktop.systemd1",
    path: "/org/freedesktop/systemd1/unit/self",
    interface: "org.freedesktop.systemd1.Service",
};

const MOUNT_TREE_ROOT: &str = "/run/systemd/mount-rootfs";

const UID_NOBODY: libc::uid_t = 65534;

/// A temporary file, deleted when dropped if it has a name and still has it.
struct Tmpfile(Option<String>);

impl Tmpfile {
    fn name(&self) -> &str {
        self.0.as_deref().unwrap_or("(unnamed temporary file)")
    }
}

impl Drop for Tmpfile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = unlink(path.as_str());
        }
    }
}

fn make_filename(context: &CoredumpContext) -> Result<String> {
    Ok(format!(
        "/var/lib/systemd/coredump/core.{}.{}.{}.{}.{}",
        xescape(&context.comm, "./ "),
        context.uid,
        sd_id128_get_boot()?,
        context.pidref.pid,
        context.timestamp
    ))
}

/// Whether the user may read the core file: only if nothing suggests that the privileges of the process were
/// changed.
fn grant_user_access(core_fd: BorrowedFd<'_>, context: &CoredumpContext) -> Result<bool> {
    let Some(auxv) = &context.auxv else {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::ENODATA,
            "No auxv data, not adjusting permissions."
        ));
    };

    let mut elf = [0; libc::EI_NIDENT];
    match nix::sys::uio::pread(core_fd, &mut elf, 0) {
        Ok(n) if n == elf.len() => {}
        Ok(_) => {
            return Err(log_full_synthetic!(
                LOG_WARNING,
                Errno::EIO,
                "Failed to pread from coredump fd: Unexpected EOF"
            ));
        }
        Err(e) => return Err(log_warning_errno!(e, "Failed to pread from coredump fd")),
    }
    let refuse = |why: &str| {
        log_full_synthetic!(
            LOG_INFO,
            Errno::EUCLEAN,
            "{why}, not adjusting permissions."
        )
    };
    if elf[..4] != [libc::ELFMAG0, libc::ELFMAG1, libc::ELFMAG2, libc::ELFMAG3]
        || elf[libc::EI_VERSION] != libc::EV_CURRENT as u8
    {
        return Err(refuse("Core file does not have ELF header"));
    }
    if ![ELFCLASS32, ELFCLASS64].contains(&elf[libc::EI_CLASS])
        || ![libc::ELFDATA2LSB, libc::ELFDATA2MSB].contains(&elf[libc::EI_DATA])
    {
        return Err(refuse("Core file has strange ELF class"));
    }
    if (elf[libc::EI_DATA] == libc::ELFDATA2LSB) != cfg!(target_endian = "little") {
        return Err(refuse("Core file has non-native endianness"));
    }

    let mut a = Auxv::default();
    parse_auxv(LOG_WARNING, elf[libc::EI_CLASS], auxv, &mut a)?;

    let ret = context.dumpable == SUID_DUMP_USER
        && a.at_secure == Some(false)
        && a.uid.is_some()
        && a.uid == a.euid
        && a.gid.is_some()
        && a.gid == a.egid;
    let id = |id: Option<u32>| id.unwrap_or(u32::MAX);
    log_debug!(
        "Will {} access (dumpable={} uid={} euid={} gid={} egid={} at_secure={})",
        if ret { "permit" } else { "restrict" },
        context.dumpable,
        id(a.uid),
        id(a.euid),
        id(a.gid),
        id(a.egid),
        yes_no(a.at_secure != Some(false))
    );
    Ok(ret)
}

/// Lets users read, but not write or delete, their own core files.
fn fix_acl(fd: BorrowedFd<'_>, uid: libc::uid_t, allow_user: bool) {
    if !allow_user
        || uid_is_system(uid)
        || uid_is_dynamic(uid)
        || uid_is_greeter(uid)
        || uid == UID_NOBODY
    {
        return;
    }
    if let Err(e) = fd_add_uid_acl_permission(fd, uid, AclPerm::READ) {
        log_error_errno!(e, "Failed to adjust ACL of the coredump");
    }
}

fn fix_xattr(fd: BorrowedFd<'_>, context: &CoredumpContext) {
    use std::os::fd::AsRawFd;
    let set = |xattr: &std::ffi::CStr, val: &str| {
        if val.is_empty() {
            return;
        }
        // SAFETY: name and value outlive the call. Failure only means that there is less to see.
        unsafe {
            libc::fsetxattr(
                fd.as_raw_fd(),
                xattr.as_ptr(),
                val.as_ptr().cast(),
                val.len(),
                libc::XATTR_CREATE,
            )
        };
    };
    set(c"user.coredump.pid", &context.pidref.pid.to_string());
    set(c"user.coredump.uid", &context.uid.to_string());
    set(c"user.coredump.gid", &context.gid.to_string());
    set(c"user.coredump.signal", &context.signo.to_string());
    set(c"user.coredump.timestamp", &context.timestamp.to_string());
    set(c"user.coredump.rlimit", &context.rlimit.to_string());
    set(
        c"user.coredump.hostname",
        context.hostname.as_deref().unwrap_or_default(),
    );
    set(c"user.coredump.comm", &context.comm);
    set(
        c"user.coredump.exe",
        context.exe.as_deref().unwrap_or_default(),
    );
    if pidref_is_set(&context.tidref) {
        set(c"user.coredump.tid", &context.tidref.pid.to_string());
        set(
            c"user.coredump.thread_name",
            context.thread_name.as_deref().unwrap_or_default(),
        );
    }
}

fn fix_permissions_and_link(
    fd: BorrowedFd<'_>,
    filename: &Tmpfile,
    target: &str,
    context: &CoredumpContext,
    allow_user: bool,
) -> Result {
    let _ = fchmod(fd, Mode::from_bits_truncate(0o640));
    fix_acl(fd, context.uid, allow_user);
    fix_xattr(fd, context);
    link_tmpfile(fd, filename.0.as_deref(), target, LinkTmpfileFlags::SYNC)
        .map_err(|e| log_error_errno!(e, "Failed to move coredump {target} into place"))
}

struct ExternalCoredump {
    filename: String,
    /// The file on disk if that is a compressed one.
    node_fd: Option<OwnedFd>,
    /// Not compressed. `None` if it did not fit into memory.
    data_fd: Option<OwnedFd>,
    size: u64,
    compressed_size: u64,
    truncated: bool,
}

/// With the storage in memory the core file might be what makes the kernel kill us, or fill the file system. So use
/// less than half of what is available, 1K is for metadata: if the core file does not fit, what was written
/// can be compressed, deleted, and the rest be compressed on the fly.
fn limit_size_on_tmpfs(fd: BorrowedFd<'_>, max_size: u64) -> u64 {
    let mut cgroup_limit = u64::MAX;
    match Bus::open_system() {
        Err(e) => drop(log_info_errno!(
            e,
            "Failed to connect to system bus, skipping MemoryAvailable check"
        )),
        Ok(bus) => match bus_get_property_value::<u64>(&bus, &UNIT_SELF, "MemoryAvailable") {
            Ok(limit) => cgroup_limit = limit,
            Err(e) => {
                log_full_errno_field!(
                    LOG_WARNING,
                    e,
                    "Failed to query MemoryAvailable for current unit, falling back to static config \
                     settings: {}",
                    e.bus_error_message()
                );
            }
        },
    }

    let max_size = max_size
        .min(cgroup_limit)
        .min(vfs_free_bytes(fd).unwrap_or(u64::MAX))
        .max(PROCESS_SIZE_MIN)
        .saturating_sub(1024)
        / 2;
    log_debug!(
        "Limiting core file size to {max_size} bytes due to cgroup and/or filesystem limits."
    );
    max_size
}

fn save_external_coredump(
    config: &CoredumpConfig,
    context: &CoredumpContext,
) -> Result<ExternalCoredump> {
    let pid = context.pidref.pid;
    let comm = &context.comm;
    let input_fd = context.input_fd.as_ref().ok_or(Errno::EBADF)?;

    // The kernel uses ELF_EXEC_PAGESIZE, which is usually the same.
    if context.rlimit < page_size() as u64 {
        return Err(log_full_synthetic!(
            LOG_INFO,
            Errno::EBADSLT,
            "Resource limits disable core dumping for process {pid} ({comm})."
        ));
    }
    let process_limit = config
        .process_size_max
        .max(coredump_storage_size_max(config));
    if process_limit == 0 {
        log_debug!("Limits for coredump processing and storage are both 0, not dumping core.");
        return Err(Errno::EBADSLT);
    }
    let mut max_size = context.rlimit.min(process_limit);

    let fname = make_filename(context)
        .map_err(|e| log_error_errno!(e, "Failed to determine coredump file name"))?;
    let _ = mkdir_parents_label(&fname, 0o755);

    let open = |fname: &str| {
        open_tmpfile_linkable(fname, OFlag::O_RDWR | OFlag::O_CLOEXEC)
            .map(|(fd, tmp)| (fd, Tmpfile(tmp)))
            .map_err(|e| {
                log_error_errno!(e, "Failed to create temporary file for coredump {fname}")
            })
    };
    let (fd, tmp) = open(&fname)?;

    let storage_on_tmpfs = fd_is_temporary_fs(fd.as_fd()).unwrap_or(false);
    if storage_on_tmpfs && config.compress {
        max_size = limit_size_on_tmpfs(fd.as_fd(), max_size);
    }

    let truncated = copy_bytes(input_fd.as_fd(), fd.as_fd(), max_size, CopyFlags::empty())
        .map_err(|e| log_error_errno!(e, "Cannot store coredump of {pid} ({comm})"))?;
    let allow_user = grant_user_access(fd.as_fd(), context).unwrap_or(false);

    if config.compress {
        lseek(&fd, 0, Whence::SeekSet)
            .map_err(|e| log_error_errno!(e, "Failed to seek on coredump {fname}"))?;
        let fn_compressed = format!("{fname}{}", default_compression_extension());
        let (fd_compressed, tmp_compressed) = open(&fn_compressed)?;
        let compress = |from: BorrowedFd<'_>| {
            compress_stream(DEFAULT_COMPRESSION, from, fd_compressed.as_fd(), max_size)
                .map_err(|e| log_error_errno!(e, "Failed to compress {}", tmp_compressed.name()))
        };

        let mut size = compress(fd.as_fd())?;
        let mut data_fd = Some(fd);
        if truncated && storage_on_tmpfs {
            drop(tmp);
            data_fd = None;
            size += compress(input_fd.as_fd())?;
        }

        fix_permissions_and_link(
            fd_compressed.as_fd(),
            &tmp_compressed,
            &fn_compressed,
            context,
            allow_user,
        )?;
        let st = fstat(&fd_compressed).map_err(|e| {
            log_error_errno!(e, "Failed to fstat core file {}", tmp_compressed.name())
        })?;
        return Ok(ExternalCoredump {
            filename: fn_compressed,
            node_fd: Some(fd_compressed),
            data_fd,
            size,
            compressed_size: st.st_size as u64,
            truncated,
        });
    }

    if truncated {
        log_struct!(
            LOG_INFO,
            ["SIZE_LIMIT" => max_size, "MESSAGE_ID" => SD_MESSAGE_TRUNCATED_CORE],
            "Core file was truncated to {max_size} bytes."
        );
    }
    fix_permissions_and_link(fd.as_fd(), &tmp, &fname, context, allow_user).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to fix permissions and finalize coredump {} into {fname}",
            tmp.name()
        )
    })?;
    let st =
        fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to fstat core file {}", tmp.name()))?;
    lseek(&fd, 0, Whence::SeekSet)
        .map_err(|e| log_error_errno!(e, "Failed to seek on coredump {fname}"))?;
    Ok(ExternalCoredump {
        filename: fname,
        node_fd: None,
        data_fd: Some(fd),
        size: st.st_size as u64,
        compressed_size: u64::MAX,
        truncated,
    })
}

/// Returns whether the file is not there anymore. Those of journald and PID 1 stay, as the journal may not get
/// to know about them.
fn maybe_remove_external_coredump(
    config: &CoredumpConfig,
    context: &CoredumpContext,
    filename: &str,
    size: u64,
) -> Result<bool> {
    if config.storage != CoredumpStorage::None
        && (coredump_context_is_pid1(context) || coredump_context_is_journald(context))
    {
        return Ok(false);
    }
    if config.storage == CoredumpStorage::External && size <= config.external_size_max {
        return Ok(false);
    }
    match unlink(filename) {
        Ok(()) | Err(Errno::ENOENT) => Ok(true),
        Err(e) => Err(log_error_errno!(e, "Failed to unlink {filename}")),
    }
}

/// Clones the mount tree of the process, unless the one who sent the core file did.
fn acquire_pid_mount_tree_fd(config: &CoredumpConfig, context: &mut CoredumpContext) -> Result {
    if !dlopen_dw_has_dwfl_set_sysroot() {
        log_debug!("dwfl_set_sysroot() is not supported.");
        return Err(Errno::EOPNOTSUPP);
    }
    if context.mount_tree_fd.is_some() {
        return Ok(());
    }
    if !config.enter_namespace {
        log_debug!(
            "EnterNamespace=no so we won't use mount tree of the crashed process for generating backtrace."
        );
        return Err(Errno::EHOSTDOWN);
    }

    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::Datagram,
        None,
        SockFlag::SOCK_CLOEXEC,
    )
    .map_err(|e| log_error_errno!(e, "Failed to create socket pair"))?;
    let namespaces = pidref_namespace_open(
        &context.pidref,
        NamespaceSelection::MNTNS | NamespaceSelection::ROOT,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open mount namespace of crashing process"))?;
    let child = namespace_fork(
        "(sd-mount-tree-ns)",
        "(sd-mount-tree)",
        ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL | ForkFlags::LOG | ForkFlags::WAIT,
        namespaces.borrow(),
    )?;
    if let ForkResult::Child(_) = child {
        drop(ours);
        let r = open_tree(
            AT_FDCWD,
            "/",
            (libc::AT_NO_AUTOMOUNT | libc::AT_RECURSIVE | libc::AT_SYMLINK_NOFOLLOW) as u32
                | libc::OPEN_TREE_CLOEXEC
                | libc::OPEN_TREE_CLONE,
        )
        .map_err(|e| log_error_errno!(e, "Failed to clone mount tree"))
        .and_then(|fd| {
            send_one_fd(theirs.as_fd(), fd.as_fd(), 0)
                .map_err(|e| log_error_errno!(e, "Failed to send mount tree to parent"))
        });
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe {
            libc::_exit(if r.is_ok() {
                libc::EXIT_SUCCESS
            } else {
                libc::EXIT_FAILURE
            })
        }
    }
    drop(theirs);

    let fd = receive_one_fd(ours.as_fd(), libc::MSG_DONTWAIT)
        .map_err(|e| log_error_errno!(e, "Failed to receive mount tree"))?;
    context.mount_tree_fd = Some(fd);
    Ok(())
}

/// Makes the files that the process saw available to libdw.
fn attach_mount_tree(config: &CoredumpConfig, context: &mut CoredumpContext) -> Result {
    acquire_pid_mount_tree_fd(config, context)?;
    let mount_tree_fd = context.mount_tree_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();

    detach_mount_namespace()
        .map_err(|e| log_warning_errno!(e, "Failed to detach mount namespace"))?;
    mkdir_p_label(MOUNT_TREE_ROOT, 0o555)
        .map_err(|e| log_warning_errno!(e, "Failed to create directory"))?;

    // Without MOUNT_ATTR_NOSYMFOLLOW: libdwfl has to resolve symlinks, and does that with RESOLVE_IN_ROOT.
    let attr = MountAttr {
        attr_set: libc::MOUNT_ATTR_RDONLY
            | libc::MOUNT_ATTR_NOSUID
            | libc::MOUNT_ATTR_NODEV
            | libc::MOUNT_ATTR_NOEXEC,
        propagation: libc::MS_SLAVE,
        ..Default::default()
    };
    mount_setattr(mount_tree_fd, "", libc::AT_EMPTY_PATH as u32, &attr)
        .map_err(|e| log_warning_errno!(e, "Failed to change properties of mount tree"))?;
    move_mount(
        mount_tree_fd,
        "",
        AT_FDCWD,
        MOUNT_TREE_ROOT,
        libc::MOVE_MOUNT_F_EMPTY_PATH,
    )
    .map_err(|e| log_warning_errno!(e, "Failed to attach mount tree"))
}

fn change_uid_gid(context: &CoredumpContext) -> Result {
    let (mut uid, mut gid) = (context.uid, context.gid);
    if uid_is_system(uid) {
        (uid, gid) = match get_user_creds("systemd-coredump", UserCredsFlags::empty()) {
            Ok(creds) => (creds.uid, creds.gid),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Cannot resolve systemd-coredump user. Proceeding to dump core as root"
                );
                (0, 0)
            }
        };
    }
    drop_privileges(uid, gid, 0)
}

fn allocate_journal_field(fd: BorrowedFd<'_>, size: usize) -> Result<Vec<u8>> {
    const NAME: &[u8] = b"COREDUMP=";
    lseek(fd, 0, Whence::SeekSet).map_err(|e| log_warning_errno!(e, "Failed to seek"))?;
    let mut field = Vec::new();
    if field.try_reserve_exact(NAME.len() + size).is_err() {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::ENOMEM,
            "Failed to allocate memory for coredump, coredump will not be stored."
        ));
    }
    field.extend_from_slice(NAME);
    field.resize(NAME.len() + size, 0);

    let n = loop_read(fd, &mut field[NAME.len()..], false)
        .map_err(|e| log_error_errno!(e, "Failed to read core data"))?;
    if n < size {
        return Err(log_error_synthetic!(Errno::EIO, "Core data too short."));
    }
    Ok(field)
}

pub fn coredump_submit(config: &CoredumpConfig, context: &mut CoredumpContext) -> Result {
    let _ = coredump_vacuum(None, config.keep_free, config.max_use);

    // Always to disk first if that is possible, even if it does not stay there.
    let coredump = save_external_coredump(config, context).ok();
    let written = coredump.is_some();
    let mut filename = None;
    if let Some(c) = &coredump {
        let size = if c.node_fd.is_some() {
            c.compressed_size
        } else {
            c.size
        };
        // Later we lack the privileges to delete it. We keep the descriptor.
        if maybe_remove_external_coredump(config, context, &c.filename, size)? {
            if config.storage == CoredumpStorage::External {
                log_info!(
                    "The core will not be stored: size {size} is greater than {} (the configured maximum)",
                    config.external_size_max
                );
            }
        } else {
            filename = Some(c.filename.as_str());
        }
        let exclude_fd = c.node_fd.as_ref().or(c.data_fd.as_ref()).map(AsFd::as_fd);
        let _ = coredump_vacuum(exclude_fd, config.keep_free, config.max_use);
    }

    let root = attach_mount_tree(config, context)
        .is_ok()
        .then_some(MOUNT_TREE_ROOT);

    // The credentials that journald sees decide who gets access to the message, so become the user whose process
    // this was. The memory for the core file is accounted to him as well.
    change_uid_gid(context).map_err(|e| log_error_errno!(e, "Failed to drop privileges"))?;

    let mut parsed = ElfObject::default();
    if let Some(c) = &coredump {
        if c.size > config.process_size_max {
            log_debug!(
                "Not generating stack trace: core size {} is greater than {} (the configured maximum)",
                c.size,
                config.process_size_max
            );
        } else if let Some(fd) = &c.data_fd {
            let skip = context.comm.starts_with("systemd-coredum");
            let want = ElfObjectWants::TEXT | ElfObjectWants::PACKAGE_METADATA;
            parsed = parse_elf_object(fd.as_fd(), context.exe.as_deref(), root, skip, want)
                .unwrap_or_default();
        }
    }

    coredump_context_build_iovw(context)?;

    let mut core_message = format!(
        "Process {} ({}) of user {} {}",
        context.pidref.pid,
        context.comm,
        context.uid,
        if written {
            "dumped core."
        } else {
            "terminated abnormally without generating a coredump."
        }
    );
    let is_journald = coredump_context_is_journald(context);
    if is_journald && let Some(filename) = filename {
        core_message += "\nCoredump diverted to ";
        core_message += filename;
    }
    if let Some(stacktrace) = &parsed.text {
        core_message += "\n\n";
        core_message += stacktrace;
    }
    if is_journald {
        // Logging to the journal may well fail. The target is something safe at this point.
        log_dispatch(&Record {
            level: LOG_ERR,
            error: 0,
            file: file!(),
            line: line!(),
            func: module_path!(),
            prefix: None,
            message: &core_message,
            fields: &[],
            extra: &[],
        });
    }

    let iovw = &mut context.iovw;
    iovw_put_string_field(iovw, "MESSAGE=", core_message);
    if let Some(filename) = filename {
        iovw_put_string_field(iovw, "COREDUMP_FILENAME=", filename);
    }
    if coredump.as_ref().is_some_and(|c| c.truncated) {
        iovw_put_string_field(iovw, "COREDUMP_TRUNCATED=", "1");
    }

    if let Some(json_metadata) = &parsed.package_metadata {
        iovw_put_string_field(iovw, "COREDUMP_PACKAGE_JSON=", json_metadata.to_string());

        // Separate fields are only there for the main module, if we know which one that is.
        if let (Some(exe), Some(modules)) = (&context.exe, json_metadata.as_object()) {
            for (_, module) in modules
                .iter()
                .filter(|(name, _)| path_equal_filename(name, exe))
            {
                for (field, key) in [
                    ("COREDUMP_PACKAGE_NAME=", "name"),
                    ("COREDUMP_PACKAGE_VERSION=", "version"),
                ] {
                    if let Some(t) = module.get(key).and_then(Value::as_str) {
                        iovw_put_string_field(iovw, field, t);
                    }
                }
            }
        }
    }

    if config.storage == CoredumpStorage::Journal
        && let Some(ExternalCoredump {
            data_fd: Some(fd),
            size,
            ..
        }) = &coredump
    {
        if *size <= config.journal_size_max {
            match allocate_journal_field(fd.as_fd(), *size as usize) {
                Ok(field) => iovw.push(field),
                Err(e) => drop(log_warning_errno!(
                    e,
                    "Failed to attach the core to the journal entry"
                )),
            }
        } else {
            log_info!(
                "The core will not be stored: size {size} is greater than {} (the configured maximum)",
                config.journal_size_max
            );
        }
    }

    // Waiting for journald while it dumps core would be a deadlock.
    if is_journald {
        journal_fd_nonblock(true)
            .map_err(|e| log_error_errno!(e, "Failed to make journal socket non-blocking"))?;
    }
    let iov: Vec<_> = context.iovw.iter().map(Vec::as_slice).collect();
    let r = sd_journal_sendv_with_location(&code_location!(), &iov);
    if is_journald {
        journal_fd_nonblock(false)
            .map_err(|e| log_error_errno!(e, "Failed to make journal socket blocking"))?;
    }
    match r {
        Err(Errno::EAGAIN) if is_journald => {
            log_warning_errno!(Errno::EAGAIN, "Failed to log journal coredump, ignoring");
            Ok(())
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to log coredump")),
    }
}
