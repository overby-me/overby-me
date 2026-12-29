//! What vmspawn.c starts or prepares before QEMU: virtiofsd, a TPM, keys, images and kernels.

use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sched::{CloneFlags, unshare};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{AccessFlags, access};
use sd_basic::build_path::invoke_callout_binary;
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::errno::errno_of;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::fd_util::fd_cloexec;
use sd_basic::fork_notify::{ForkNotify, fork_notify};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{XOpenFlags, xopenat_full};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::machine_credential::{MachineCredentialContext, machine_credential_add};
use sd_basic::missing_syscall::{MOVE_MOUNT_F_EMPTY_PATH, move_mount};
use sd_basic::mkdir::mkdir_p;
use sd_basic::namespace_util::{NamespaceFds, namespace_enter};
use sd_basic::path_util::{find_executable, path_join};
use sd_basic::process_util::{ForkFlags, ForkResult, execvp_safe, pidref_safe_fork_full};
use sd_basic::random_util::random_u64;
use sd_basic::rm_rf::RemoveOnDrop;
use sd_basic::socket_address::{bind, sockaddr_un_set_path};
use sd_basic::socket_util::socket;
use sd_basic::strv::strv_find_startswith;
use sd_basic::sync_util::fsync_full;
use sd_basic::tmpfile_util::tempfn_random_child;
use sd_basic::uid_classification::FOREIGN_UID_MIN;
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info};
use sd_boot_shared::bootspec::{
    BootConfig, BootEntryType, boot_config_default_entry, boot_config_load,
    boot_config_select_special_entries,
};
use sd_dissect::dissect_image::{
    DissectImageFlags, dissect_image_file_and_warn, mountfsd_mount_directory_fd,
};
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_allocate_userns};
use sd_machine_shared::machine_bind_user::MachineBindUserContext;
use sd_shared::log_error_synthetic;
use sd_tpm2::swtpm_util::manufacture_swtpm;
use sd_varlink::json::{FormatFlags, format as json_format};

use super::events::listen;
use super::options::Args;
use crate::vmspawn_mount::RuntimeMount;

/// Where a tree with foreign ownership is for virtiofsd, in a mount namespace of its own.
const MOUNT_ROOTFS: &str = "/run/systemd/mount-rootfs";

fn exit_child() -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

/// Starts a software TPM, which first gets keys and certificates if it is new. Returns the path of its socket.
pub fn start_tpm(
    args: &Args,
    swtpm: &str,
    runtime_dir: &str,
    sd_socket_activate: &str,
) -> Result<(String, ForkNotify)> {
    let listen_address = path_join(&[runtime_dir, "tpm.sock"]);
    // swtpm would not say why it fails.
    sockaddr_un_set_path(&listen_address)
        .map_err(|e| log_error_errno!(e, "TPM socket path '{listen_address}' is too long"))?;

    let state_dir = match &args.tpm_state_path {
        Some(path) => path.clone(),
        None => path_join(&[runtime_dir, "tpm"]),
    };
    mkdir_p(&state_dir, 0o700)
        .map_err(|e| log_error_errno!(e, "Failed to create TPM state directory '{state_dir}'"))?;
    manufacture_swtpm(&state_dir, None)?;

    let state = format!("dir={state_dir}");
    let argv = [
        sd_socket_activate,
        "--listen",
        &listen_address,
        swtpm,
        "socket",
        "--tpm2",
        "--tpmstate",
        &state,
        "--ctrl",
        "type=unixio,fd=3",
    ]
    .map(str::to_owned);
    let child = fork_notify(&argv, None)?;
    Ok((listen_address, child))
}

fn find_virtiofsd() -> Result<String> {
    let failed = |e: Errno| log_error_errno!(e, "Error while searching for virtiofsd");
    match find_executable("virtiofsd") {
        Err(Errno::ENOENT) => {}
        r => return r.map_err(failed),
    }
    for file in ["/usr/libexec/virtiofsd", "/usr/lib/virtiofsd"] {
        match access(file, AccessFlags::X_OK) {
            Ok(()) => return Ok(file.to_owned()),
            Err(Errno::ENOENT | Errno::EACCES) => {}
            Err(e) => return Err(failed(e)),
        }
    }
    Err(log_error_synthetic!(
        Errno::ENOENT,
        "Failed to find virtiofsd binary."
    ))
}

/// Whose files in a directory are whose in the machine.
#[derive(Clone, Copy)]
pub struct UidMap {
    pub source: libc::uid_t,
    pub target: libc::uid_t,
    pub range: libc::uid_t,
}

fn listen_on_unix_socket(path: &str) -> Result<OwnedFd> {
    let address = sockaddr_un_set_path(path)
        .map_err(|e| log_error_errno!(e, "Failed to prepare unix socket '{path}'"))?;
    let sock = socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_error_errno!(e, "Failed to create unix socket"))?;
    bind(sock.as_fd(), &address)
        .map_err(|e| log_error_errno!(e, "Failed to bind unix socket to '{path}'"))?;
    listen(sock.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to listen on unix socket '{path}'"))?;
    Ok(sock)
}

/// A tree that belongs to nobody on this machine, mapped to a range of users that is ours for the time being.
fn map_foreign_directory(directory: &str) -> Result<(OwnedFd, OwnedFd)> {
    let userns_fd = nsresource_allocate_userns(None, None, NSRESOURCE_UIDS_64K)
        .map_err(|e| log_error_errno!(e, "Failed to allocate user namespace for virtiofsd"))?;
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_PATH;
    let directory_fd = open(directory, flags, Mode::empty())
        .map_err(|e| log_error_errno!(e, "Failed to open '{directory}'"))?;
    let mapped_fd = mountfsd_mount_directory_fd(
        None,
        directory_fd.as_fd(),
        Some(userns_fd.as_fd()),
        DissectImageFlags::FOREIGN_UID,
    )?;
    Ok((userns_fd, mapped_fd))
}

fn exec_virtiofsd(argv: &[String], sock: &OwnedFd, foreign: Option<&(OwnedFd, OwnedFd)>) -> ! {
    if let Some((userns_fd, mapped_fd)) = foreign {
        let ns = NamespaceFds {
            userns: Some(userns_fd.as_fd()),
            ..Default::default()
        };
        if let Err(e) = namespace_enter(ns) {
            log_error_errno!(e, "Failed to enter user namespace for virtiofsd");
            exit_child();
        }
        if let Err(e) = unshare(CloneFlags::CLONE_NEWNS) {
            log_error_errno!(e, "Failed to unshare mount namespace");
            exit_child();
        }
        if let Err(e) = move_mount(
            mapped_fd.as_fd(),
            "",
            AT_FDCWD,
            MOUNT_ROOTFS,
            MOVE_MOUNT_F_EMPTY_PATH,
        ) {
            log_error_errno!(
                e,
                "Failed to move mount file descriptor to '{MOUNT_ROOTFS}'"
            );
            exit_child();
        }
    }
    if let Err(e) = fd_cloexec(sock.as_fd(), false) {
        log_error_errno!(e, "Failed to disable cloexec on socket");
        exit_child();
    }
    log_error_errno!(
        invoke_callout_binary(&argv[0], argv),
        "Failed to execute '{}'",
        argv[0]
    );
    exit_child()
}

/// Shares a directory with the machine. Returns the path of the socket for QEMU.
pub fn start_virtiofsd(
    directory: &str,
    map: UidMap,
    runtime_dir: &str,
) -> Result<(String, ForkNotify)> {
    let virtiofsd = find_virtiofsd()?;
    let is_foreign = map.source == FOREIGN_UID_MIN;

    // There can be several of them.
    let listen_address = format!("{runtime_dir}/sock-{:x}", random_u64());
    let sock = listen_on_unix_socket(&listen_address)?;

    let mut argv: Vec<String> = [
        virtiofsd.as_str(),
        "--shared-dir",
        if is_foreign { MOUNT_ROOTFS } else { directory },
        "--xattr",
        "--fd",
        &sock.as_raw_fd().to_string(),
        // QEMU does not support them.
        "--no-announce-submounts",
        "--log-level=error",
        "--modcaps=-mknod",
    ]
    .map(str::to_owned)
    .into();

    let mut foreign = None;
    if is_foreign {
        foreign = Some(map_foreign_directory(directory)?);
    } else if ![map.source, map.target, map.range].contains(&UID_INVALID)
        && map.source != map.target
    {
        let m = format!("map:{}:{}:{}", map.target, map.source, map.range);
        argv.extend(["--translate-uid", &m, "--translate-gid", &m].map(str::to_owned));
    }

    let mut except_fds: Vec<RawFd> = vec![sock.as_raw_fd()];
    if let Some((userns_fd, mapped_fd)) = &foreign {
        except_fds.extend([userns_fd.as_raw_fd(), mapped_fd.as_raw_fd()]);
    }
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::REOPEN_LOG
        | ForkFlags::REARRANGE_STDIO;
    let stdio = [-libc::EBADF, libc::STDOUT_FILENO, libc::STDERR_FILENO];
    match pidref_safe_fork_full("(virtiofsd)", Some(stdio), &mut except_fds, flags)? {
        ForkResult::Child(_) => exec_virtiofsd(&argv, &sock, foreign.as_ref()),
        ForkResult::Parent(child) => Ok((listen_address, ForkNotify::new(child))),
    }
}

/// `--bind-user=`: the guest gets the records as credentials, and the home directories as mounts.
pub fn bind_user_setup(
    context: &MachineBindUserContext,
    credentials: &mut MachineCredentialContext,
    mounts: &mut Vec<RuntimeMount>,
) -> Result {
    for d in &context.data {
        let (user, group) = (&d.payload_user, &d.payload_group);
        let formatted = json_format(&user.json, FormatFlags::NEWLINE)
            .map_err(|e| log_error_errno!(e, "Failed to format JSON user record"))?;
        let name = user.user_name.as_deref().unwrap_or_default();
        let cred = format!("userdb.transient.user.{name}");
        machine_credential_add(credentials, &cred, formatted.into())?;

        let formatted = json_format(&group.json, FormatFlags::NEWLINE)
            .map_err(|e| log_error_errno!(e, "Failed to format JSON group record"))?;
        let name = group.group_name.as_deref().unwrap_or_default();
        let cred = format!("userdb.transient.group.{name}");
        machine_credential_add(credentials, &cred, formatted.into())?;

        mounts.push(RuntimeMount {
            read_only: false,
            source: d.host_user.home_directory().to_owned(),
            source_uid: d.host_user.uid,
            target: user.home_directory().to_owned(),
            target_uid: user.uid,
        });
    }
    Ok(())
}

fn discover_root(image: &str) -> Result<String> {
    let dissected =
        dissect_image_file_and_warn(image, None, None, None, None, DissectImageFlags::empty())?;
    for (designator, parameter) in [
        (PartitionDesignator::Root, "root"),
        (PartitionDesignator::Usr, "mount.usr"),
    ] {
        let p = &dissected.partitions[designator as usize];
        if p.found {
            return Ok(format!("{parameter}=PARTUUID={}", p.uuid.to_uuid_string()));
        }
    }
    Err(log_error_synthetic!(
        Errno::ENOENT,
        "Cannot perform a direct kernel boot without a root or usr partition, refusing"
    ))
}

/// Tells the kernel where the root file system is, which nobody in the guest finds out by himself without a boot loader.
pub fn kernel_cmdline_maybe_append_root(args: &mut Args, image: &str) -> Result {
    let extra = &mut args.kernel_cmdline_extra;
    if ["root=", "mount.usr="]
        .iter()
        .any(|p| strv_find_startswith(extra, p).is_some())
    {
        return Ok(());
    }
    let root = discover_root(image)?;
    log_debug!("Determined root file system '{root}' from dissected image");
    extra.push(root);
    Ok(())
}

/// The kernel that a boot loader would start in this tree: the default, or else any, preferably a UKI. Returns its path, and
/// those of its initrds.
pub fn discover_boot_entry(root: &str) -> Result<(String, Vec<String>)> {
    let mut config = BootConfig::default();
    let esp_path = path_join(&[root, "efi"]);
    let xbootldr_path = path_join(&[root, "boot"]);
    boot_config_load(&mut config, Some(&esp_path), Some(&xbootldr_path))?;
    boot_config_select_special_entries(&mut config, true);

    let of_type = |t| config.entries.iter().find(|e| e.kind == t);
    let boot_entry = boot_config_default_entry(&config)
        .filter(|e| matches!(e.kind, BootEntryType::Type1 | BootEntryType::Type2))
        .or_else(|| of_type(BootEntryType::Type2))
        .or_else(|| of_type(BootEntryType::Type1))
        .ok_or_else(|| {
            log_error_synthetic!(Errno::ENOENT, "Failed to discover any boot entries.")
        })?;
    log_debug!(
        "Discovered boot entry {} ({})",
        boot_entry.id,
        boot_entry.kind.description()
    );

    let entry_root = boot_entry.root.as_deref().unwrap_or_default();
    let linux = path_join(&[entry_root, boot_entry.kernel.as_deref().unwrap_or_default()]);
    let initrds = match boot_entry.kind {
        BootEntryType::Type1 => boot_entry
            .initrd
            .iter()
            .map(|i| path_join(&[entry_root, i]))
            .collect(),
        _ => Vec::new(),
    };
    Ok((linux, initrds))
}

/// Puts one behind the other, each at a multiple of four bytes, as the kernel wants it.
pub fn merge_initrds(initrds: &[String]) -> Result<RemoveOnDrop> {
    let path = tempfn_random_child(None, Some("vmspawn-initrd-"))
        .map_err(|e| log_error_errno!(e, "Failed to create temporary file"))?;
    let mut ofd = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to create regular file {path}"))?;
    let merged = RemoveOnDrop(Some(path.clone()));

    for i in initrds {
        let off = ofd
            .stream_position()
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to get file offset of {path}"))?;
        ofd.seek(SeekFrom::Start(off.next_multiple_of(4)))
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to seek {path}"))?;
        let ifd =
            File::open(i).map_err(|e| log_error_errno!(errno_of(&e), "Failed to open {i}"))?;
        copy_bytes(ifd.as_fd(), ofd.as_fd(), u64::MAX, CopyFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to copy bytes from {i} to {path}"))?;
    }
    Ok(merged)
}

pub fn generate_ssh_keypair(key_path: &str, key_type: &str) -> Result {
    let ssh_keygen = find_executable("ssh-keygen")
        .map_err(|e| log_error_errno!(e, "Failed to find ssh-keygen"))?;
    // The key is not encrypted.
    let cmdline = [&ssh_keygen, "-f", key_path, "-N", "", "-t", key_type].map(str::to_owned);
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Executing: {}",
            quote_command_line(&cmdline, ShellEscapeFlags::EMPTY)
        );
    }

    let flags = ForkFlags::WAIT
        | ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::REOPEN_LOG;
    let stdio = [-libc::EBADF, -libc::EBADF, libc::STDERR_FILENO];
    if let ForkResult::Child(_) = pidref_safe_fork_full(&ssh_keygen, Some(stdio), &mut [], flags)? {
        log_error_errno!(
            execvp_safe(&ssh_keygen, &cmdline),
            "Failed to execve {ssh_keygen}"
        );
        exit_child();
    }
    Ok(())
}

/// Images only grow, and 0 leaves them alone.
pub fn grow_image(path: &str, size: u64, quiet: bool) -> Result {
    if size == 0 {
        return Ok(());
    }
    let fd = xopenat_full(
        AT_FDCWD,
        path,
        OFlag::O_RDWR | OFlag::O_CLOEXEC,
        XOpenFlags::REGULAR,
        0,
    )
    .map_err(|e| log_error_errno!(e, "Failed to open image file '{path}'"))?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat '{path}'"))?;
    let old_size = st.st_size as u64;
    let (old, new) = (format_bytes(old_size), format_bytes(size));
    if old_size >= size {
        log_debug!("Not growing image '{path}' to {new}, size already at {old}.");
        return Ok(());
    }

    nix::unistd::ftruncate(&fd, size.cast_signed()).map_err(|e| {
        log_error_errno!(e, "Failed to grow image file '{path}' from {old} to {new}")
    })?;
    fsync_full(fd.as_fd()).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to sync image file '{path}' after growing to {new}"
        )
    })?;
    if !quiet {
        log_info!("Image file '{path}' successfully grown from {old} to {new}.");
    }
    Ok(())
}
