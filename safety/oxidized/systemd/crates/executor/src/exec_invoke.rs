//! `src/core/exec-invoke.c`: applies what a unit wants of its processes to this one, and then
//! executes the program.
//!
//! Descriptors are plain numbers here, as in the invocation: all of them belong to this process,
//! and most of the work on them is to get them out of the way of each other.

use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};
use std::ptr;

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{Gid, Uid, geteuid, getgid, getppid, getuid, setegid, seteuid};

use sd_basic::apparmor_util::{change_onexec, mac_apparmor_use};
use sd_basic::argv_util::{rename_process, rename_process_full};
use sd_basic::btrfs_util::{BtrfsSnapshotFlags, btrfs_subvol_snapshot_at};
use sd_basic::capability_util::{
    CAP_NET_ADMIN, CAP_SETGID, CAP_SETPCAP, CAP_SETUID, CAP_SYS_ADMIN, cap_test_all,
    capability_ambient_set_apply, capability_bounding_set_drop, capability_gain_cap_setpcap,
    capability_get_ambient, drop_capability, have_effective_cap, keep_capability,
};
use sd_basic::cgroup_util::{
    cg_attach, cg_create, cg_get_path, cg_set_access, cg_set_access_recursive,
};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::chattr_util::{read_fs_xattr_fd, set_proj_id_recursive};
use sd_basic::chown_recursive::path_chown_recursive;
use sd_basic::constants::{SIGNALS_CRASH_HANDLER, SIGNALS_IGNORE};
use sd_basic::copy::{CopyFlags, copy_file};
use sd_basic::coredump_util::set_coredump_filter;
use sd_basic::cpu_set_util::CpuSet;
use sd_basic::dlfcn_util::block_dlopen;
use sd_basic::env_util::{
    getenv, replace_env_argv, strv_env_assign, strv_env_clean, strv_env_delete, strv_env_get,
    strv_env_merge, strv_env_replace,
};
use sd_basic::errno::{
    errno_is_fs_write_refused, errno_is_ioctl_not_supported, errno_is_not_supported,
    errno_is_privilege, errno_is_xattr_absent, errno_of,
};
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::exec_util::fexecve_or_execve;
use sd_basic::exit_status::*;
use sd_basic::fd_util::{
    AT_FDCWD, close_all_fds, fd_cloexec, fd_is_writable, fd_nonblock, fd_reopen, move_fd, pack_fds,
    rearrange_stdio, safe_close,
};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::fs_util::{
    access_nofollow, chmod_and_chown, fchmod_and_chown, readlink_and_make_absolute,
    symlink_idempotent, touch,
};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::hexdecoct::base64mem;
use sd_basic::hostname_setup::sethostname_idempotent;
use sd_basic::id128::Id128;
use sd_basic::image_policy::{IMAGE_POLICY_SERVICE, IMAGE_POLICY_SYSEXT, ImagePolicy};
use sd_basic::io_util::{fd_wait_for_event, loop_write};
use sd_basic::lock_util::{posix_lock, unposix_lock};
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE, LOG_WARNING};
use sd_basic::log::{
    log_forget_fds, log_get_max_level, log_set_open_when_needed, log_settle_target,
};
use sd_basic::memfd_util::memfd_new_and_seal;
use sd_basic::missing_syscall::{fsconfig_cmd, fsconfig_set};
use sd_basic::mkdir::{MkdirFlags, mkdir_label, mkdir_parents_label, mkdir_safe_label};
use sd_basic::mount_util::mount_follow_verbose;
use sd_basic::mountpoint_util::mount_new_api_supported;
use sd_basic::namespace_util::{NamespaceType, is_idmapping_supported, namespace_type_supported};
use sd_basic::numa_util::{apply_numa_policy, numa_policy_get_type, numa_to_cpu_set};
use sd_basic::open_file::{OpenFile, OpenFileFlags};
use sd_basic::osc_context::{osc_context_open_service, osc_context_print};
use sd_basic::path_util::{
    empty_or_root, empty_to_root, find_executable_full, path_equal, path_equal_opt,
    path_extract_filename, path_join, path_simplify, path_startswith, skip_dev_prefix,
};
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::pidref::{KillOnDrop, PidRef};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, getpid_cached, opinionated_personality, pidref_safe_fork,
    pidref_wait_for_terminate_and_check, prctl_safe, proc_set_nnp, procfs_file,
    report_errno_and_exit, safe_personality, sched_policy_supported, sched_policy_to_string_alloc,
    set_oom_score_adjust, setpriority_closest,
};
use sd_basic::psi_util::{
    PRESSURE_DEFAULT_THRESHOLD_USEC, PRESSURE_DEFAULT_TYPE, PRESSURE_DEFAULT_WINDOW_USEC,
    PressureResource, is_pressure_supported,
};
use sd_basic::quota_util::{
    quota_dqblk_is_populated, quota_proj_id_set_recursive, quota_query_proj_id,
    quotactl_fd_with_fallback,
};
use sd_basic::random_util::random_u64_range;
use sd_basic::rlimit_util::{rlimit_to_string, setrlimit_closest_all};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::seccomp_util::*;
use sd_basic::selinux::setexeccon;
use sd_basic::selinux_util::{mac_selinux_get_child_mls_label, mac_selinux_use};
use sd_basic::signal_util::{default_signals, ignore_signals, reset_signal_mask};
use sd_basic::siphash24::siphash24_string;
use sd_basic::smack_util::{SmackAttr, mac_smack_apply_pid, mac_smack_read_fd, mac_smack_use};
use sd_basic::socket_util::{
    connect_unix_inode, connect_unix_path, fd_inc_sndbuf, receive_one_fd, send_one_fd,
    send_one_fd_iov, socketpair,
};
use sd_basic::stat_util::is_dir;
use sd_basic::string_util::{ALPHANUMERICAL, ellipsize, in_charset};
use sd_basic::strv::strv_join;
use sd_basic::syscall_list::{SCMP_ARCH_NATIVE, seccomp_syscall_resolve_num_arch};
use sd_basic::terminal_util::{
    self, AcquireTerminalFlags, FALLBACK_TERM, TTY_MODE, TerminalResetFlags, acquire_terminal,
    ask_char, isatty_safe, lock_dev_console, open_terminal, query_term_for_tty, release_terminal,
    resolve_dev_console, terminal_reset_defensive, tty_is_console,
};
use sd_basic::time::{DualTimestamp, NSEC_INFINITY, USEC_INFINITY, USEC_PER_SEC, Usec};
use sd_basic::uid_range::{UidRangeUsernsMode, uid_range_base, uid_range_load_userns_by_fd};
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::user_util::*;
use sd_basic::utmp_wtmp::utmp_put_init_process;
use sd_basic::vpick::{
    PICK_FILTER_IMAGE_DIR, PICK_FILTER_IMAGE_MSTACK, PICK_FILTER_IMAGE_RAW, PickFilter, PickFlags,
    PickResult, path_pick,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_error_errno,
    log_error_errno_field, log_full_errno, log_info, log_notice, log_notice_errno, log_struct,
    log_struct_errno, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_dissect::dissect_image::{VeritySettings, mountfsd_connect, verity_settings_load};
use sd_dissect::mstack::mstack_load;
use sd_dissect::nsresource::{NSRESOURCE_UIDS_64K, nsresource_allocate_userns, nsresource_connect};
use sd_shared::cryptsetup_util::dlopen_cryptsetup;
use sd_varlink::Varlink;
use systemd_core::cgroup::{CGroupContext, CGroupPressureWatch, cgroup_context_want_pressure};
use systemd_core::dynamic_user::dynamic_creds_realize;
use systemd_core::exec_credential::{
    exec_context_get_credential_directory, exec_setup_credentials,
};
use systemd_core::execute::*;
// Both name it.
use sd_basic::seccomp_util::SECCOMP_ERROR_NUMBER_KILL;
use systemd_core::execute_serialize::ExecInvocation;
use systemd_core::namespace::*;

use crate::bpf_restrict_fs::bpf_restrict_fs_update;
use crate::pam::PamSetup;

const IDLE_TIMEOUT_USEC: Usec = 5 * USEC_PER_SEC;
const IDLE_TIMEOUT2_USEC: Usec = USEC_PER_SEC;
const DEFAULT_CONFIRM_USEC: Usec = 30 * USEC_PER_SEC;

const SNDBUF_SIZE: usize = 8 * 1024 * 1024;

/// Project IDs that are ours to use for disk quotas.
const PROJ_ID_MIN: u32 = 0x8000_0000;
const PROJ_ID_MAX: u32 = 0xffff_fffe;
const PROJ_ID_COUNT: u64 = (PROJ_ID_MAX - PROJ_ID_MIN) as u64 + 1;

const CONFIRM_SPAWN_DISABLED: &str = "/run/systemd/confirm_spawn_disabled";
/// `_COMMON_SIGNAL_COMMAND_PRIVATE_BASE + 0`
const MANAGER_SIGNAL_COMMAND_DUMP_JOBS: i32 = 0x500;

const PATH_BSHELL: &str = "/bin/sh";

pub const STDIN: RawFd = libc::STDIN_FILENO;
const STDOUT: RawFd = libc::STDOUT_FILENO;
const STDERR: RawFd = libc::STDERR_FILENO;

/// Why there is no new process: the error, and the exit status that tells the manager at which step
/// it happened.
#[derive(Clone, Copy, Debug)]
pub struct Failure {
    pub exit_status: i32,
    pub error: Errno,
}

type Step<T = ()> = std::result::Result<T, Failure>;

/// `*exit_status = $status; return log_error_errno(...)` if the result is an error, else its value.
macro_rules! step {
    ($status:expr, $result:expr, $($message:tt)+) => {
        match $result {
            Ok(v) => v,
            Err(e) => return Err(Failure { exit_status: $status, error: log_error_errno!(e, $($message)+) }),
        }
    };
}

/// The same for an error that has no errno of its own.
macro_rules! refuse {
    // For errors that come from a call.
    (field: $status:expr, $error:expr, $($message:tt)+) => {{
        let error = log_error_errno_field!($error, $($message)+);
        return Err(Failure { exit_status: $status, error });
    }};
    ($status:expr, $error:expr, $($message:tt)+) => {{
        log_error!($($message)+);
        return Err(Failure { exit_status: $status, error: $error });
    }};
}

/// # Safety
/// The descriptor stays open for as long as the result is used.
unsafe fn fd<'a>(raw: RawFd) -> BorrowedFd<'a> {
    // SAFETY: passed on to the caller.
    unsafe { BorrowedFd::borrow_raw(raw) }
}

/// Changes our own environment, which NSS and PAM modules see. The program gets another one.
pub fn set_env(name: &str, value: Option<&str>) {
    match value {
        // SAFETY: this process has only one thread.
        Some(value) => unsafe { std::env::set_var(name, value) },
        // SAFETY: as above.
        None => unsafe { std::env::remove_var(name) },
    }
}

fn dup2(from: RawFd, to: RawFd) -> Result {
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::dup2(from, to) }).map(drop)
}

fn close_opt(raw: &mut Option<RawFd>) {
    if let Some(raw) = raw.take() {
        // SAFETY: whoever had the number has forgotten it with this.
        unsafe { safe_close(raw) };
    }
}

/// Drops `FD_CLOEXEC`, and sets or drops `O_NONBLOCK` of those that are sockets.
fn flag_fds(fds: &[RawFd], n_socket_fds: usize, nonblock: bool) -> Result {
    for (i, raw) in fds.iter().enumerate() {
        // SAFETY: nobody closes them before we execute the program.
        let fd = unsafe { fd(*raw) };
        if i < n_socket_fds {
            fd_nonblock(fd, nonblock)?;
        }
        fd_cloexec(fd, false)?;
    }
    Ok(())
}

fn install(from: OwnedFd, to: RawFd) -> Result {
    // SAFETY: it is ours, and `to` is one of the standard streams, which others only know by number.
    unsafe { move_fd(from.into_raw_fd(), to, Some(false)) }.map(drop)
}

fn open_null_as(flags: OFlag, nfd: RawFd) -> Result {
    install(
        nix::fcntl::open("/dev/null", flags | OFlag::O_NOCTTY, Mode::empty())?,
        nfd,
    )
}

fn journal_stream_path(log_namespace: Option<&str>) -> String {
    match log_namespace {
        Some(ns) => format!("/run/systemd/journal.{ns}/stdout"),
        None => "/run/systemd/journal/stdout".to_owned(),
    }
}

fn connect_journal_socket(
    sock: BorrowedFd,
    log_namespace: Option<&str>,
    uid: u32,
    gid: u32,
) -> Result {
    let path = journal_stream_path(log_namespace);

    // If going back fails, which only an LSM could cause, a later step will fail.
    let oldgid = getgid();
    if gid_is_valid(gid) {
        setegid(Gid::from_raw(gid))?;
    }
    let olduid = getuid();
    let become_user = if uid_is_valid(uid) {
        seteuid(Uid::from_raw(uid))
    } else {
        Ok(())
    };
    let r = become_user.and_then(|()| {
        let r = connect_unix_path(sock, AT_FDCWD, &path);
        if uid_is_valid(uid) {
            let _ = seteuid(olduid);
        }
        r
    });
    if gid_is_valid(gid) {
        let _ = setegid(oldgid);
    }
    r
}

fn exec_output_forward_to_console(o: ExecOutput) -> bool {
    matches!(
        o,
        ExecOutput::JournalAndConsole | ExecOutput::KmsgAndConsole
    )
}

fn exec_output_forward_to_kmsg(o: ExecOutput) -> bool {
    matches!(o, ExecOutput::Kmsg | ExecOutput::KmsgAndConsole)
}

fn connect_logger_as(
    context: &ExecContext,
    params: &ExecParameters,
    output: ExecOutput,
    ident: &str,
    nfd: RawFd,
    uid: u32,
    gid: u32,
) -> Result {
    let sock = sd_basic::socket_util::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0)?;
    connect_journal_socket(sock.as_fd(), context.log_namespace.as_deref(), uid, gid)?;
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::shutdown(sock.as_raw_fd(), libc::SHUT_RD) })?;
    let _ = fd_inc_sndbuf(sock.as_fd(), SNDBUF_SIZE);

    let unit_id = match &params.unit_id {
        Some(id) if params.flags.contains(ExecFlags::PASS_LOG_UNIT) => id,
        _ => "",
    };
    let header = format!(
        "{}\n{unit_id}\n{}\n{}\n0\n{}\n{}\n",
        context.syslog_identifier.as_deref().unwrap_or(ident),
        context.syslog_priority,
        context.syslog_level_prefix as i32,
        exec_output_forward_to_kmsg(output) as i32,
        exec_output_forward_to_console(output) as i32,
    );
    loop_write(sock.as_fd(), header)?;
    install(sock, nfd)
}

fn open_terminal_as(path: &str, flags: OFlag, nfd: RawFd) -> Result {
    install(open_terminal(path, flags | OFlag::O_NOCTTY)?, nfd)
}

/// Opens a file, or connects to it if it is a socket.
fn acquire_path(path: &str, mut flags: OFlag, mode: libc::mode_t) -> Result<OwnedFd> {
    let accmode = flags & OFlag::O_ACCMODE;
    if accmode == OFlag::O_WRONLY || accmode == OFlag::O_RDWR {
        flags |= OFlag::O_CREAT;
    }
    match nix::fcntl::open(path, flags | OFlag::O_NOCTTY, Mode::from_bits_retain(mode)) {
        Err(Errno::ENXIO) => {}
        r => return r,
    }

    let sock = sd_basic::socket_util::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0)?;
    match connect_unix_path(sock.as_fd(), AT_FDCWD, path) {
        // Not a socket after all, so that the first error was the right one.
        Err(Errno::ENOTSOCK | Errno::EINVAL) => return Err(Errno::ENXIO),
        r => r?,
    }
    let how = if accmode == OFlag::O_RDONLY {
        libc::SHUT_WR
    } else if accmode == OFlag::O_WRONLY {
        libc::SHUT_RD
    } else {
        return Ok(sock);
    };
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::shutdown(sock.as_raw_fd(), how) })?;
    Ok(sock)
}

fn fixup_input(context: &ExecContext, apply_tty_stdin: bool) -> ExecInput {
    if context.std_input.is_terminal() && !apply_tty_stdin {
        return ExecInput::Null;
    }
    if context.std_input == ExecInput::Data && context.stdin_data.is_empty() {
        return ExecInput::Null;
    }
    context.std_input
}

type NamedIoFds = [Option<RawFd>; 3];

fn stdio_file(context: &ExecContext, fileno: RawFd) -> Result<&str> {
    context.stdio_file[fileno as usize]
        .as_deref()
        .ok_or(Errno::EINVAL)
}

fn setup_input(
    context: &ExecContext,
    params: &ExecParameters,
    socket_fd: Option<RawFd>,
    named_iofds: &NamedIoFds,
) -> Result {
    if let Some(stdin) = params.stdin_fd {
        dup2(stdin, STDIN)?;
        if isatty_safe(terminal_util::STDIN) {
            let force = (context.std_input == ExecInput::TtyForce) as libc::c_int;
            // SAFETY: the ioctl takes an integer.
            if let Err(e) = Errno::result(unsafe { libc::ioctl(STDIN, libc::TIOCSCTTY, force) }) {
                log_debug_errno!(
                    e,
                    "Failed to make standard input TTY our controlling terminal"
                );
            }
        }
        return Ok(());
    }

    let i = fixup_input(context, params.flags.contains(ExecFlags::APPLY_TTY_STDIN));
    match i {
        ExecInput::Null => open_null_as(OFlag::O_RDONLY, STDIN),
        ExecInput::Tty | ExecInput::TtyForce | ExecInput::TtyFail => {
            let mut tty_path = exec_context_tty_path(context)
                .ok_or(Errno::EINVAL)?
                .to_owned();
            if tty_is_console(&tty_path) {
                match resolve_dev_console() {
                    Err(e) => {
                        log_debug_errno!(e, "Failed to resolve /dev/console, ignoring");
                    }
                    Ok(resolved) => {
                        log_debug!("Resolved /dev/console to {resolved}");
                        tty_path = resolved;
                    }
                }
            }
            let flags = match i {
                ExecInput::TtyFail => AcquireTerminalFlags::TRY,
                ExecInput::TtyForce => AcquireTerminalFlags::FORCE,
                _ => AcquireTerminalFlags::WAIT,
            };
            install(acquire_terminal(&tty_path, flags, USEC_INFINITY)?, STDIN)
        }
        ExecInput::Socket => dup2(socket_fd.ok_or(Errno::EBADF)?, STDIN),
        ExecInput::NamedFd => {
            let named = named_iofds[0].ok_or(Errno::EBADF)?;
            // SAFETY: only for this call.
            let _ = fd_nonblock(unsafe { fd(named) }, false);
            dup2(named, STDIN)
        }
        ExecInput::Data => install(
            memfd_new_and_seal(Some("exec-input"), &context.stdin_data)?,
            STDIN,
        ),
        ExecInput::File => {
            let path = stdio_file(context, STDIN)?;
            let same = |output, fileno: usize| {
                output == ExecOutput::File
                    && path_equal_opt(Some(path), context.stdio_file[fileno].as_deref())
            };
            let rw = same(context.std_output, 1) || same(context.std_error, 2);
            let flags = if rw { OFlag::O_RDWR } else { OFlag::O_RDONLY };
            install(acquire_path(path, flags, 0o666 & !context.umask)?, STDIN)
        }
    }
}

fn can_inherit_stderr_from_stdout(context: &ExecContext) -> bool {
    let (o, e) = (context.std_output, context.std_error);
    if e == ExecOutput::Inherit {
        return true;
    }
    // The names of descriptors could be compared, but opening the same one again is as good.
    if e != o || e == ExecOutput::NamedFd {
        return false;
    }
    if matches!(
        e,
        ExecOutput::File | ExecOutput::FileAppend | ExecOutput::FileTruncate
    ) {
        return path_equal_opt(
            context.stdio_file[1].as_deref(),
            context.stdio_file[2].as_deref(),
        );
    }
    true
}

/// Whether standard output is set up now.
fn maybe_inherit_stdout_from_stdin(context: &ExecContext, i: ExecInput) -> Result<bool> {
    if context.std_output != ExecOutput::Inherit {
        return Ok(false);
    }

    // The input got downgraded: inherit what was asked for.
    if i == ExecInput::Null && context.std_input.is_terminal() {
        let tty_path = exec_context_tty_path(context).ok_or(Errno::EINVAL)?;
        open_terminal_as(tty_path, OFlag::O_WRONLY, STDOUT)?;
        return Ok(true);
    }

    if i.is_inheritable() {
        match fd_is_writable(terminal_util::STDIN) {
            Ok(true) => return dup2(STDIN, STDOUT).map(|()| true),
            Ok(false) => {
                log_warning!("Inherited stdin is not writable for stdout, using fallback.")
            }
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to check if inherited stdin is writable for stdout, using fallback"
                );
            }
        }
    }

    if getppid().as_raw() != 1 {
        return Ok(true);
    }
    // Opened again, for the access mode.
    open_null_as(OFlag::O_WRONLY, STDOUT)?;
    Ok(true)
}

/// The device and inode of a stream to the journal.
type JournalStream = Option<(u64, u64)>;

#[expect(clippy::too_many_arguments, reason = "the same as upstream's")]
fn setup_output(
    context: &ExecContext,
    params: &ExecParameters,
    fileno: RawFd,
    socket_fd: Option<RawFd>,
    named_iofds: &NamedIoFds,
    ident: &str,
    uid: u32,
    gid: u32,
    journal_stream: &mut JournalStream,
) -> Result {
    let passed = if fileno == STDOUT {
        params.stdout_fd
    } else {
        params.stderr_fd
    };
    if let Some(passed) = passed {
        return dup2(passed, fileno);
    }

    let i = fixup_input(context, params.flags.contains(ExecFlags::APPLY_TTY_STDIN));
    let o = if fileno == STDERR {
        // Leave it alone if everything is inherited and there is no terminal.
        if context.std_error == ExecOutput::Inherit
            && context.std_output == ExecOutput::Inherit
            && i == ExecInput::Null
            && !context.std_input.is_terminal()
            && getppid().as_raw() != 1
        {
            return Ok(());
        }
        if can_inherit_stderr_from_stdout(context) {
            return dup2(STDOUT, fileno);
        }
        context.std_error
    } else {
        if maybe_inherit_stdout_from_stdin(context, i)? {
            return Ok(());
        }
        context.std_output
    };
    let name = if fileno == STDOUT { "stdout" } else { "stderr" };

    match o {
        ExecOutput::Inherit => Err(Errno::EINVAL),
        ExecOutput::Null => open_null_as(OFlag::O_WRONLY, fileno),
        ExecOutput::Tty => {
            if i.is_terminal() {
                match fd_is_writable(terminal_util::STDIN) {
                    Ok(true) => return dup2(STDIN, fileno),
                    Ok(false) => log_warning!(
                        "Inherited stdin is not writable for TTY's {name}, falling back to opening terminal."
                    ),
                    Err(e) => {
                        log_warning_errno_field!(
                            e,
                            "Failed to check if inherited stdin is writable for TTY's {name}, falling back to opening terminal."
                        );
                    }
                }
            }
            open_terminal_as(
                exec_context_tty_path(context).ok_or(Errno::EINVAL)?,
                OFlag::O_WRONLY,
                fileno,
            )
        }
        ExecOutput::Kmsg
        | ExecOutput::KmsgAndConsole
        | ExecOutput::Journal
        | ExecOutput::JournalAndConsole => {
            if let Err(e) = connect_logger_as(context, params, o, ident, fileno, uid, gid) {
                log_warning_errno!(
                    e,
                    "Failed to connect {name} to the journal socket, ignoring"
                );
                return open_null_as(OFlag::O_WRONLY, fileno);
            }
            // For $JOURNAL_STREAM, where standard error is the better one to know about.
            if (journal_stream.is_none() || fileno == STDERR)
                // SAFETY: only for this call.
                && let Ok(st) = fstat(unsafe { fd(fileno) })
            {
                *journal_stream = Some((st.st_dev, st.st_ino));
            }
            Ok(())
        }
        ExecOutput::Socket => dup2(socket_fd.ok_or(Errno::EBADF)?, fileno),
        ExecOutput::NamedFd => {
            let named = named_iofds[fileno as usize].ok_or(Errno::EBADF)?;
            // SAFETY: only for this call.
            let _ = fd_nonblock(unsafe { fd(named) }, false);
            dup2(named, fileno)
        }
        ExecOutput::File | ExecOutput::FileAppend | ExecOutput::FileTruncate => {
            let path = stdio_file(context, fileno)?;
            // setup_input() opened it for reading and writing.
            if context.std_input == ExecInput::File
                && path_equal_opt(Some(path), context.stdio_file[0].as_deref())
            {
                return dup2(STDIN, fileno);
            }
            let flags = OFlag::O_WRONLY
                | match o {
                    ExecOutput::FileAppend => OFlag::O_APPEND,
                    ExecOutput::FileTruncate => OFlag::O_TRUNC,
                    _ => OFlag::empty(),
                };
            install(acquire_path(path, flags, 0o666 & !context.umask)?, fileno)
        }
    }
}

fn chown_terminal(tty: BorrowedFd, uid: u32) -> Result {
    if !isatty_safe(tty) {
        return Ok(());
    }
    fchmod_and_chown(tty, TTY_MODE, uid, GID_INVALID).map(drop)
}

/// Standard input and output from before the question was asked.
struct SavedStdio([OwnedFd; 2]);

fn setup_confirm_stdio(context: &ExecContext, vc: &str) -> Result<SavedStdio> {
    let saved = [terminal_util::STDIN, terminal_util::STDOUT].map(sd_basic::fd_util::fd_dup);
    let [stdin, stdout] = saved;
    let saved = SavedStdio([stdin?, stdout?]);

    let tty = acquire_terminal(vc, AcquireTerminalFlags::WAIT, DEFAULT_CONFIRM_USEC)?;
    let _lock = lock_dev_console()
        .map_err(|e| log_debug_errno!(e, "Failed to lock /dev/console, ignoring"));

    chown_terminal(tty.as_fd(), getuid().as_raw())?;
    terminal_reset_defensive(tty.as_fd(), TerminalResetFlags::SWITCH_TO_TEXT)?;
    exec_context_apply_tty_size(context, tty.as_fd(), tty.as_fd(), Some(vc))?;

    let raw = tty.into_raw_fd();
    // SAFETY: it is ours.
    unsafe { rearrange_stdio(raw, raw, STDERR)? };
    Ok(saved)
}

fn write_confirm_error_fd(e: Errno, out: BorrowedFd, unit_id: &str) {
    let message = if e == Errno::ETIMEDOUT {
        format!("Confirmation question timed out for {unit_id}, assuming positive response.\n")
    } else {
        format!(
            "Couldn't ask confirmation for {unit_id}, assuming positive response: {}\n",
            sd_basic::errno::strerror(e)
        )
    };
    let _ = loop_write(out, message);
}

fn write_confirm_error(e: Errno, vc: &str, unit_id: &str) {
    if let Ok(tty) = open_terminal(vc, OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC) {
        write_confirm_error_fd(e, tty.as_fd(), unit_id);
    }
}

fn restore_confirm_stdio(saved: SavedStdio) {
    let _ = release_terminal();
    let [stdin, stdout] = saved.0;
    let _ = dup2(stdin.as_raw_fd(), STDIN);
    let _ = dup2(stdout.as_raw_fd(), STDOUT);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirm {
    PretendFailure,
    PretendSuccess,
    Execute,
}

fn confirm_spawn_disabled() -> bool {
    sd_basic::fs_util::access_nofollow(CONFIRM_SPAWN_DISABLED, libc::F_OK).is_ok()
}

fn say(text: &str) {
    let mut out = sd_basic::stdio::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

const CONFIRM_HELP: &str = "  c - continue, proceed without asking anymore
  D - dump, show the state of the unit
  f - fail, don't execute the command and pretend it failed
  h - help
  i - info, show a short summary of the unit
  j - jobs, show jobs that are in progress
  s - skip, don't execute the command and pretend it succeeded
  y - yes, execute the command
";

/// Internal errors count as a yes.
fn ask_for_confirmation(context: &ExecContext, params: &ExecParameters, cmdline: &str) -> Confirm {
    let unit_id = params.unit_id.as_deref().unwrap_or_default();
    let Some(vc) = params.confirm_spawn.as_deref() else {
        return Confirm::Execute;
    };

    let saved = match setup_confirm_stdio(context, vc) {
        Ok(saved) => saved,
        Err(e) => {
            write_confirm_error(e, vc, unit_id);
            return Confirm::Execute;
        }
    };
    // It might have been turned off while we were waiting for the terminal.
    let answer = if confirm_spawn_disabled() {
        Confirm::Execute
    } else {
        let e = ellipsize(cmdline, 60, 100).unwrap_or_else(|| cmdline.to_owned());
        loop {
            let c = match ask_char(
                "yfshiDjcn",
                &format!("Execute {e}? [y, f, s \u{2013} h for help] "),
            ) {
                Ok(c) => c,
                Err(e) => {
                    write_confirm_error_fd(e, terminal_util::STDOUT, unit_id);
                    break Confirm::Execute;
                }
            };
            match c {
                b'c' => {
                    say("Resuming normal execution.\n");
                    let _ = touch(CONFIRM_SPAWN_DISABLED);
                    break Confirm::Execute;
                }
                b'D' => {
                    let mut out = format!("  Unit: {unit_id}\n");
                    exec_context_dump(context, &mut out, "  ");
                    exec_params_dump(params, &mut out, "  ");
                    say(&out);
                }
                b'f' => {
                    say("Failing execution.\n");
                    break Confirm::PretendFailure;
                }
                b'h' => say(CONFIRM_HELP),
                b'i' => say(&format!(
                    "  Unit:        {unit_id}\n  Command:     {cmdline}\n"
                )),
                b'j' => {
                    let value = libc::sigval {
                        sival_ptr: ptr::without_provenance_mut(
                            MANAGER_SIGNAL_COMMAND_DUMP_JOBS as usize,
                        ),
                    };
                    let signal = libc::SIGRTMIN() + 18;
                    // SAFETY: the pointer is an integer, and the receiver knows that.
                    if unsafe { libc::sigqueue(getppid().as_raw(), signal, value) } < 0 {
                        // Upstream returns this without restoring the descriptors, which is a
                        // failure in the eyes of its caller.
                        return Confirm::PretendFailure;
                    }
                }
                b'n' => say("Didn't understand 'n', did you mean 'f'?\n"),
                b's' => {
                    say("Skipping execution.\n");
                    break Confirm::PretendSuccess;
                }
                _ => break Confirm::Execute,
            }
        }
    };
    restore_confirm_stdio(saved);
    answer
}

/// Also initializes the supplementary groups, as early as possible.
fn get_supplementary_groups(c: &ExecContext, user: Option<&str>, gid: u32) -> Result<Vec<u32>> {
    // The database is not asked about root.
    let user = user.filter(|_| gid_is_valid(gid) && gid != 0);
    if let Some(user) = user
        && let Err(e) = initgroups_wrapper(user, gid)
    {
        // In a user manager the groups are fine as they are, except for changes since the login.
        if !errno_is_privilege(e) || gid != getgid().as_raw() {
            return Err(e);
        }
    }

    if c.supplementary_groups.is_empty() {
        return Ok(Vec::new());
    }
    let mut gids = match user {
        Some(user) => getgrouplist_malloc(user, gid)?,
        None => Vec::new(),
    };
    let ngroups_max = sysconf_ngroups_max()?;
    for group in &c.supplementary_groups {
        if gids.len() >= ngroups_max {
            return Err(Errno::E2BIG);
        }
        gids.push(get_group_creds(group, UserCredsFlags::empty())?.1);
    }
    Ok(gids)
}

fn enforce_groups(gid: u32, supplementary_gids: &[u32]) -> Result {
    if !supplementary_gids.is_empty() {
        maybe_setgroups(supplementary_gids)?;
    }
    if gid_is_valid(gid) {
        // SAFETY: plain system call.
        Errno::result(unsafe { libc::setresgid(gid, gid, gid) })?;
    }
    Ok(())
}

const SECURE_KEEP_CAPS: u32 = 4;

fn set_securebits(bits: u32, mask: u32) -> Result {
    let current = prctl_safe(libc::PR_GET_SECUREBITS, 0, 0, 0, 0)? as u32;
    let applied = current & !mask | bits;
    if current != applied {
        prctl_safe(libc::PR_SET_SECUREBITS, applied.into(), 0, 0, 0)?;
    }
    Ok(())
}

/// Changes the user, keeping the capabilities if they are still needed: setting the secure bits
/// takes `CAP_SETPCAP`.
fn enforce_user(context: &ExecContext, uid: u32, capability_ambient_set: u64) -> Result {
    if !uid_is_valid(uid) {
        return Ok(());
    }
    if (capability_ambient_set != 0 || context.secure_bits != 0) && uid != 0 {
        set_securebits(1 << SECURE_KEEP_CAPS, 0)?;
    }
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::setresuid(uid, uid, uid) }).map(drop)
}

/// The prefix is empty if the path is relative to our cgroup namespace.
pub fn attach_to_subcgroup(
    cgroup_context: &CGroupContext,
    params: &ExecParameters,
    prefix: &str,
) -> Result {
    // Then we were spawned into it, as there must not be any processes in the cgroup above.
    if exec_params_needs_control_subcgroup(params) {
        return Ok(());
    }
    let (subgroup, true) = exec_params_get_cgroup_path(params, cgroup_context, prefix) else {
        return Ok(());
    };
    cg_attach(&subgroup, 0).map_err(|e| {
        let pid = getpid_cached();
        if e == Errno::EUCLEAN {
            log_error_errno_field!( Errno::EUCLEAN, "Failed to attach process {pid} to cgroup '{subgroup}', because the cgroup or one of its parents or siblings is in the threaded mode."
            );
            return e;
        }
        log_error_errno!(e, "Failed to attach process {pid} to cgroup {subgroup}")
    })
}

pub fn closelog() {
    // SAFETY: always succeeds.
    unsafe { libc::closelog() };
}

/// From here on ps shows the name of the program in parentheses.
fn rename_process_from_path(path: &str) {
    const TASK_COMM_LEN: usize = 16;
    let name = match path_extract_filename(path) {
        Ok(name) => name,
        Err(e) => {
            log_debug_errno!(e, "Failed to extract file name from '{path}', ignoring");
            let _ = rename_process("(...)");
            return;
        }
    };
    let comm = format!("({})", &name[..name.floor_char_boundary(TASK_COMM_LEN - 3)]);
    // The end of the name is what tells most, so keep that if there is not enough room.
    let room = std::env::args_os()
        .next()
        .map_or(0, |a| a.len())
        .saturating_sub(2);
    let tail = &name[name.ceil_char_boundary(name.len().saturating_sub(room))..];
    let _ = rename_process_full(&comm, Some(&format!("({tail})")));
}

fn context_has_address_families(c: &ExecContext) -> bool {
    c.address_families_allow_list || !c.address_families.is_empty()
}

fn context_has_syscall_filters(c: &ExecContext) -> bool {
    c.syscall_allow_list || !c.syscall_filter.is_empty()
}

fn context_has_syscall_logs(c: &ExecContext) -> bool {
    c.syscall_log_allow_list || !c.syscall_log.is_empty()
}

fn context_has_seccomp(c: &ExecContext) -> bool {
    c.lock_personality
        || c.memory_deny_write_execute
        || c.private_devices
        || c.protect_clock
        || c.protect_hostname == ProtectHostname::Yes
        || c.protect_kernel_tunables
        || c.protect_kernel_modules
        || c.protect_kernel_logs
        || context_has_address_families(c)
        || exec_context_restrict_namespaces_set(c)
        || c.restrict_realtime
        || c.restrict_suid_sgid
        || !c.syscall_archs.is_empty()
        || context_has_syscall_filters(c)
        || context_has_syscall_logs(c)
}

/// Filters without privileges need this.
fn context_has_no_new_privileges(c: &ExecContext) -> bool {
    c.no_new_privileges
        || (!have_effective_cap(CAP_SYS_ADMIN).unwrap_or(false) && context_has_seccomp(c))
}

fn seccomp_allows_drop_privileges(c: &ExecContext) -> bool {
    if c.syscall_filter.is_empty() {
        return true;
    }
    let has = |name| {
        c.syscall_filter
            .keys()
            .any(|id| seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, *id) == Some(name))
    };
    let (capget, capset, prctl) = (has("capget"), has("capset"), has("prctl"));
    if c.syscall_allow_list {
        capget && capset && prctl
    } else {
        !(capget || capset || prctl)
    }
}

fn skip_seccomp_unavailable(msg: &str) -> bool {
    if is_seccomp_available() {
        return false;
    }
    log_debug!("SECCOMP features not detected in the kernel, skipping {msg}");
    true
}

fn apply_syscall_filter(c: &ExecContext, p: &ExecParameters) -> Result {
    if !context_has_syscall_filters(c) || skip_seccomp_unavailable("SystemCallFilter=") {
        return Ok(());
    }
    let negative_action = if c.syscall_errno == SECCOMP_ERROR_NUMBER_KILL {
        SCMP_ACT_KILL_PROCESS
    } else {
        scmp_act_errno(c.syscall_errno)
    };
    let (default_action, action) = if c.syscall_allow_list {
        (negative_action, SCMP_ACT_ALLOW)
    } else {
        (SCMP_ACT_ALLOW, negative_action)
    };

    let mut filter = c.syscall_filter.clone();
    // What happens after this has to be reported to the manager.
    if p.exec_fd.is_some() || p.handoff_timestamp_fd.is_some() {
        if c.syscall_allow_list {
            log_debug!(
                "SystemCallFilter= allow-list in effect; adding 'write' syscall required for exec handoff."
            );
        }
        seccomp_filter_set_add_by_name(&mut filter, c.syscall_allow_list, "write")?;
    }
    seccomp_load_syscall_filter_set_raw(default_action, &filter, action, false)
}

fn apply_syscall_log(c: &ExecContext) -> Result {
    if !context_has_syscall_logs(c) || skip_seccomp_unavailable("SystemCallLog=") {
        return Ok(());
    }
    let (default_action, action) = if c.syscall_log_allow_list {
        (SCMP_ACT_ALLOW, SCMP_ACT_LOG)
    } else {
        (SCMP_ACT_LOG, SCMP_ACT_ALLOW)
    };
    seccomp_load_syscall_filter_set_raw(default_action, &c.syscall_log, action, false)
}

fn apply_syscall_archs(c: &ExecContext) -> Result {
    if c.syscall_archs.is_empty() || skip_seccomp_unavailable("SystemCallArchitectures=") {
        return Ok(());
    }
    seccomp_restrict_archs(&c.syscall_archs)
}

fn apply_address_families(c: &ExecContext) -> Result {
    if !context_has_address_families(c) || skip_seccomp_unavailable("RestrictAddressFamilies=") {
        return Ok(());
    }
    seccomp_restrict_address_families(&c.address_families, c.address_families_allow_list)
}

fn apply_memory_deny_write_execute(c: &ExecContext) -> Result {
    if !c.memory_deny_write_execute {
        return Ok(());
    }
    match prctl_safe(
        libc::PR_SET_MDWE,
        libc::PR_MDWE_REFUSE_EXEC_GAIN.into(),
        0,
        0,
        0,
    ) {
        Ok(_) => {
            log_debug!("Enabled MemoryDenyWriteExecute= with PR_SET_MDWE");
            return Ok(());
        }
        Err(Errno::EINVAL) => {
            log_debug!("Kernel doesn't support PR_SET_MDWE: falling back to seccomp")
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to enable MemoryDenyWriteExecute= with PR_SET_MDWE"
            ));
        }
    }
    if skip_seccomp_unavailable("MemoryDenyWriteExecute=") {
        return Ok(());
    }
    seccomp_memory_deny_write_execute().map(drop)
}

fn apply_restrict_realtime(c: &ExecContext) -> Result {
    if !c.restrict_realtime || skip_seccomp_unavailable("RestrictRealtime=") {
        return Ok(());
    }
    seccomp_restrict_realtime()
}

fn apply_restrict_suid_sgid(c: &ExecContext) -> Result {
    if !c.restrict_suid_sgid || skip_seccomp_unavailable("RestrictSUIDSGID=") {
        return Ok(());
    }
    seccomp_restrict_suid_sgid()
}

fn apply_protect_sysctl(c: &ExecContext) -> Result {
    if !c.protect_kernel_tunables || skip_seccomp_unavailable("ProtectKernelTunables=") {
        return Ok(());
    }
    seccomp_protect_sysctl()
}

/// Everything is allowed but the system calls of the group.
fn deny_filter_set(name: &str) -> Result {
    let set = syscall_filter_set_find(name).ok_or(Errno::EINVAL)?;
    seccomp_load_syscall_filter_set(SCMP_ACT_ALLOW, set, scmp_act_errno(libc::EPERM), false)
}

fn apply_protect_kernel_modules(c: &ExecContext) -> Result {
    if !c.protect_kernel_modules || skip_seccomp_unavailable("ProtectKernelModules=") {
        return Ok(());
    }
    deny_filter_set("@module")
}

fn apply_protect_kernel_logs(c: &ExecContext) -> Result {
    if !c.protect_kernel_logs || skip_seccomp_unavailable("ProtectKernelLogs=") {
        return Ok(());
    }
    seccomp_protect_syslog()
}

fn apply_protect_clock(c: &ExecContext) -> Result {
    if !c.protect_clock || skip_seccomp_unavailable("ProtectClock=") {
        return Ok(());
    }
    deny_filter_set("@clock")
}

/// The device nodes are the business of the mount namespace, this is about iopl() and the like.
fn apply_private_devices(c: &ExecContext) -> Result {
    if !c.private_devices || skip_seccomp_unavailable("PrivateDevices=") {
        return Ok(());
    }
    deny_filter_set("@raw-io")
}

fn apply_restrict_namespaces(c: &ExecContext) -> Result {
    if !exec_context_restrict_namespaces_set(c) || skip_seccomp_unavailable("RestrictNamespaces=") {
        return Ok(());
    }
    seccomp_restrict_namespaces(c.restrict_namespaces)
}

fn apply_lock_personality(c: &ExecContext) -> Result {
    if !c.lock_personality || skip_seccomp_unavailable("LockPersonality=") {
        return Ok(());
    }
    // Without a setting, what is in effect now stays.
    let personality = if c.personality == PERSONALITY_INVALID {
        opinionated_personality()?
    } else {
        c.personality
    };
    seccomp_lock_personality(personality)
}

fn apply_restrict_filesystems(c: &ExecContext, p: &ExecParameters) -> Result {
    if !exec_context_restrict_filesystems_set(c) {
        return Ok(());
    }
    let Some(map_fd) = p.bpf_restrict_fs_map_fd else {
        log_debug!("LSM BPF not supported, skipping RestrictFileSystems=");
        return Ok(());
    };
    // SAFETY: the manager gave it to us, and it is not closed before we execute the program.
    let map_fd = unsafe { fd(map_fd) };
    bpf_restrict_fs_update(
        &c.restrict_filesystems,
        p.cgroup_id,
        map_fd,
        c.restrict_filesystems_allow_list,
    )
}

/// Whether anything was done.
fn apply_protect_hostname(c: &ExecContext) -> Step<bool> {
    if c.protect_hostname == ProtectHostname::No {
        return Ok(false);
    }

    let setting = c.protect_hostname;
    if namespace_type_supported(NamespaceType::Uts) {
        match unshare(libc::CLONE_NEWUTS) {
            Err(e) if !errno_is_not_supported(e) && !errno_is_privilege(e) => {
                step!(EXIT_NAMESPACE, Err(e), "Failed to set up UTS namespacing");
            }
            Err(_) => log_warning!(
                "ProtectHostname={setting} is configured, but UTS namespace setup is prohibited (container manager?), ignoring namespace setup."
            ),
            Ok(()) => {
                if let Some(hostname) = &c.private_hostname {
                    step!(
                        EXIT_NAMESPACE,
                        sethostname_idempotent(hostname),
                        "Failed to set private hostname '{hostname}'"
                    );
                }
            }
        }
    } else {
        log_warning!(
            "ProtectHostname={setting} is configured, but the kernel does not support UTS namespaces, ignoring namespace setup."
        );
    }

    if setting == ProtectHostname::Yes {
        if skip_seccomp_unavailable("ProtectHostname=") {
            return Ok(false);
        }
        step!(
            EXIT_SECCOMP,
            seccomp_protect_hostname(),
            "Failed to apply hostname restrictions"
        );
    }
    Ok(true)
}

fn unshare(flags: libc::c_int) -> Result {
    // SAFETY: plain system call.
    Errno::result(unsafe { libc::unshare(flags) }).map(drop)
}

/// Waits until the manager has nothing else to do, for Type=idle.
fn do_idle_pipe_dance(idle_pipe: &mut [Option<RawFd>; 4]) {
    close_opt(&mut idle_pipe[1]);
    close_opt(&mut idle_pipe[2]);

    if let Some(wait) = idle_pipe[0] {
        // SAFETY: closed below, when it is of no use any more.
        let wait = unsafe { fd(wait) };
        let r = fd_wait_for_event(wait, libc::POLLHUP, IDLE_TIMEOUT_USEC);
        // After the timeout we tell it that we are bored.
        if let (Some(signal), Ok(0)) = (idle_pipe[3], r)
            // SAFETY: likewise.
            && nix::unistd::write(unsafe { fd(signal) }, b"x").is_ok_and(|n| n > 0)
        {
            let _ = fd_wait_for_event(wait, libc::POLLHUP, IDLE_TIMEOUT2_USEC);
        }
        close_opt(&mut idle_pipe[0]);
    }
    close_opt(&mut idle_pipe[3]);
}

fn exec_directory_env_name(t: ExecDirectoryType) -> &'static str {
    match t {
        ExecDirectoryType::Runtime => "RUNTIME_DIRECTORY",
        ExecDirectoryType::State => "STATE_DIRECTORY",
        ExecDirectoryType::Cache => "CACHE_DIRECTORY",
        ExecDirectoryType::Logs => "LOGS_DIRECTORY",
        ExecDirectoryType::Configuration => "CONFIGURATION_DIRECTORY",
    }
}

/// Per resource the file to watch, `/dev/null` standing for none.
type PressurePaths = [Option<String>; PressureResource::COUNT];

const NO_PRESSURE: &str = "/dev/null";

/// Who the program will run as, as far as known.
#[derive(Default)]
struct User {
    name: Option<String>,
    home: Option<String>,
    shell: Option<String>,
}

fn build_environment(
    c: &ExecContext,
    p: &ExecParameters,
    cgroup_context: &CGroupContext,
    user: &User,
    journal_stream: JournalStream,
    pressure_path: &PressurePaths,
    needs_sandboxing: bool,
) -> Result<Vec<String>> {
    let mut e = Vec::new();
    let exec_pid = if needs_sandboxing && exec_needs_pid_namespace(c, Some(p)) {
        1
    } else {
        getpid_cached()
    };

    if !p.fds.is_empty() {
        e.push(format!("LISTEN_PID={exec_pid}"));
        if let Ok(id) = pidfd_get_inode_id_self_cached() {
            e.push(format!("LISTEN_PIDFDID={id}"));
        }
        e.push(format!("LISTEN_FDS={}", p.fds.len()));
        e.push(format!("LISTEN_FDNAMES={}", strv_join(&p.fd_names, ":")));
    }

    if p.flags.contains(ExecFlags::SET_WATCHDOG) && p.watchdog_usec > 0 {
        e.push(format!("WATCHDOG_PID={exec_pid}"));
        e.push(format!("WATCHDOG_USEC={}", p.watchdog_usec));
    }

    // For dbus itself: nss-systemd would ask the manager, which may be waiting for dbus.
    if p.flags.contains(ExecFlags::NSS_DYNAMIC_BYPASS) {
        e.push("SYSTEMD_NSS_DYNAMIC_BYPASS=1".into());
    }

    // $USER is always set. $HOME is a problem for getty, since login keeps it, and the others do not
    // make sense without a login, hence SetLoginEnvironment=.
    let root;
    let mut user = user;
    if user.name.is_none() && !c.dynamic_user && p.runtime_scope == Some(RuntimeScope::System) {
        let creds = get_user_creds("root", UserCredsFlags::CLEAN).map_err(|e| {
            log_debug_errno_field!(
                e,
                "Failed to determine credentials for user root: {}",
                strerror_user(e)
            );
            if errno_is_bad_account(e) {
                Errno::EINVAL
            } else {
                e
            }
        })?;
        root = User {
            name: creds.username,
            home: creds.home,
            shell: creds.shell,
        };
        user = &root;
    }
    let set_user_login_env = exec_context_get_set_login_environment(c);
    if let Some(name) = &user.name {
        e.push(format!("USER={name}"));
        if set_user_login_env {
            e.push(format!("LOGNAME={name}"));
        }
    }
    if set_user_login_env {
        // Not if they do not tell anything.
        if let Some(home) = user.home.as_deref().filter(|h| !empty_or_root(Some(h))) {
            e.push(format!("HOME={}", path_simplify(home)));
        }
        if let Some(shell) = user
            .shell
            .as_deref()
            .filter(|s| !shell_is_placeholder(Some(s)))
        {
            e.push(format!("SHELL={}", path_simplify(shell)));
        }
    }

    if !p.invocation_id.is_null() {
        e.push(format!("INVOCATION_ID={}", p.invocation_id));
    }
    if let Some((dev, ino)) = journal_stream {
        e.push(format!("JOURNAL_STREAM={dev}:{ino}"));
    }
    if let Some(ns) = &c.log_namespace {
        e.push(format!("LOG_NAMESPACE={ns}"));
    }

    for t in ExecDirectoryType::ALL {
        let Some(prefix) = &p.prefix[*t as usize] else {
            continue;
        };
        let items = &c.directories[*t as usize].items;
        if !items.is_empty() {
            let paths: Vec<String> = items
                .iter()
                .map(|i| path_join(&[prefix, &i.path]))
                .collect();
            e.push(format!(
                "{}={}",
                exec_directory_env_name(*t),
                paths.join(":")
            ));
        }
    }

    let unit_id = p.unit_id.as_deref().unwrap_or_default();
    if let Some(creds_dir) = exec_context_get_credential_directory(c, p, unit_id)? {
        e.push(format!("CREDENTIALS_DIRECTORY={creds_dir}"));
    }
    e.push(format!("SYSTEMD_EXEC_PID={exec_pid}"));

    for t in PressureResource::ALL {
        let Some(path) = &pressure_path[*t as usize] else {
            continue;
        };
        e.push(format!("{}={path}", t.env_watch()));
        if !path_equal(path, NO_PRESSURE) {
            let threshold = match cgroup_context.pressure[*t as usize].threshold_usec {
                USEC_INFINITY => PRESSURE_DEFAULT_THRESHOLD_USEC,
                t => t.clamp(1, PRESSURE_DEFAULT_WINDOW_USEC),
            };
            // The kernel wants the NUL byte.
            let b = format!("{PRESSURE_DEFAULT_TYPE} {threshold} {PRESSURE_DEFAULT_WINDOW_USEC}\0");
            e.push(format!("{}={}", t.env_write(), base64mem(b)));
        }
    }

    if let Some(notify_socket) = &p.notify_socket {
        let private = exec_get_private_notify_socket_path(c, p, needs_sandboxing);
        e.push(format!(
            "NOTIFY_SOCKET={}",
            private.unwrap_or(notify_socket)
        ));
    }

    // Only /tmp/ is private: suggest to use that.
    if needs_sandboxing
        && c.private_var_tmp.is_none_or(|t| t == PrivateTmp::No)
        && c.private_tmp != PrivateTmp::No
    {
        e.push("TMPDIR=/tmp".into());
    }
    Ok(e)
}

fn build_pass_environment(c: &ExecContext) -> Vec<String> {
    c.pass_environment
        .iter()
        .filter_map(|i| getenv(i).map(|v| format!("{i}={v}")))
        .collect()
}

/// Runs with all privileges, and completes a file system that was created in the user namespace of
/// the service.
fn bpffs_helper(c: &ExecContext, socket_fd: BorrowedFd) -> Result {
    let fs_fd = receive_one_fd(socket_fd, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to receive file descriptor from parent"))?;
    for (key, value) in [
        ("delegate_cmds", c.bpf_delegate_commands),
        ("delegate_maps", c.bpf_delegate_maps),
        ("delegate_progs", c.bpf_delegate_programs),
        ("delegate_attachs", c.bpf_delegate_attachments),
    ] {
        fsconfig_set(fs_fd.as_fd(), key, Some(&format!("{value:#x}")))
            .map_err(|e| log_debug_errno!(e, "Failed to FSCONFIG_SET_STRING"))?;
    }
    const FSCONFIG_CMD_CREATE: u32 = 6;
    fsconfig_cmd(fs_fd.as_fd(), FSCONFIG_CMD_CREATE)
        .map_err(|e| log_debug_errno!(e, "Failed to create bpffs superblock"))
}

/// The privileged half of mounting a bpffs, which waits for the descriptor from the other one.
struct Bpffs {
    socket_fd: OwnedFd,
    errno_pipe: OwnedFd,
    helper: KillOnDrop,
}

fn bpffs_prepare(c: &ExecContext) -> Result<Bpffs> {
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_debug_errno!(e, "Failed to create pipe"))?;
    let (ours, theirs) = socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_debug_errno!(e, "Failed to create socket pair"))?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    match pidref_safe_fork("(sd-bpffs)", flags)
        .map_err(|e| log_debug_errno!(e, "Failed to fork bpffs privileged helper"))?
    {
        ForkResult::Child(_) => {
            drop((errno_read, ours));
            let r = bpffs_helper(c, theirs.as_fd());
            report_errno_and_exit(errno_write.as_fd(), r)
        }
        ForkResult::Parent(pidref) => Ok(Bpffs {
            socket_fd: ours,
            errno_pipe: errno_read,
            helper: KillOnDrop {
                pidref,
                signal: libc::SIGKILL,
            },
        }),
    }
}

fn setup_private_users_child(
    unshare_ready_fd: BorrowedFd,
    uid_map: &str,
    gid_map: &str,
    allow_setgroups: bool,
) -> Result {
    let ppid = getppid().as_raw();

    let mut c = [0; 8];
    let n = nix::unistd::read(unshare_ready_fd, &mut c)
        .map_err(|e| log_debug_errno!(e, "Failed to read from signaling eventfd"))?;
    if n != c.len() {
        log_debug!("Short read from signaling eventfd.");
        return Err(Errno::EIO);
    }

    let write = |file: &str, contents: &str| {
        let path = procfs_file(ppid, file);
        write_string_file(&path, contents, WriteStringFileFlags::DISABLE_BUFFER)
            .map_err(|e| (e, path))
    };
    let setgroups = if allow_setgroups { "allow" } else { "deny" };
    write("setgroups", setgroups)
        .map_err(|(e, path)| log_debug_errno!(e, "Failed to write '{setgroups}' to {path}"))?;
    write("gid_map", gid_map)
        .map_err(|(e, path)| log_debug_errno!(e, "Failed to write GID map to {path}"))?;
    write("uid_map", uid_map)
        .map_err(|(e, path)| log_debug_errno!(e, "Failed to write UID map to {path}"))
}

/// The user of the unit, as seen in its user namespace, and from the outside.
#[derive(Clone, Copy)]
struct Ids {
    uid: u32,
    gid: u32,
    outside_uid: u32,
    outside_gid: u32,
}

/// For PrivateUsers=managed: a range of UIDs from nsresourced, of which we are root.
fn setup_managed_users(nsresource_link: Option<&mut Varlink>, ids: &mut Ids) -> Result {
    if uid_is_valid(ids.uid) || gid_is_valid(ids.gid) {
        log_debug!(
            "When allocating dynamic user namespace range, target UID/GID must be root, refusing."
        );
        return Err(Errno::EPERM);
    }
    let userns_fd = nsresource_allocate_userns(nsresource_link, None, NSRESOURCE_UIDS_64K)?;
    let range = |mode, what| {
        uid_range_load_userns_by_fd(userns_fd.as_fd(), mode)
            .map_err(|e| log_debug_errno!(e, "Failed to read outside userns {what} range"))
    };
    let uid_range = range(UidRangeUsernsMode::UidOutside, "UID")?;
    let gid_range = range(UidRangeUsernsMode::GidOutside, "GID")?;

    // SAFETY: plain system call.
    Errno::result(unsafe { libc::setns(userns_fd.as_raw_fd(), libc::CLONE_NEWUSER) })
        .map_err(|e| log_debug_errno!(e, "Failed to join freshly allocated user namespace"))?;
    // The user we were is not mapped.
    reset_uid_gid().map_err(|e| log_debug_errno!(e, "Failed to reset UID/GID to root"))?;

    *ids = Ids {
        uid: 0,
        gid: 0,
        outside_uid: uid_range_base(&uid_range),
        outside_gid: uid_range_base(&gid_range),
    };
    Ok(())
}

/// Enters a new user namespace, in which the manager's user and the unit's are the same as before,
/// and all others nobody. Writing such a map takes `CAP_SETUID` outside, which we lose at that
/// moment, hence a child does that. Whether there is a new namespace is returned.
fn setup_private_users(
    nsresource_link: Option<&mut Varlink>,
    private_users: PrivateUsers,
    (saved_uid, saved_gid): (u32, u32),
    ids: &mut Ids,
    allow_setgroups: bool,
) -> Result<bool> {
    // Several lines need the capability.
    let map_self = |saved: u32, id: u32, valid: bool, cap: u32| {
        let mut map = format!("{saved} {saved} 1\n");
        if valid && id != saved && have_effective_cap(cap).unwrap_or(false) {
            map += &format!("{id} {id} 1\n");
        }
        map
    };
    let (uid_map, gid_map) = match private_users {
        PrivateUsers::No => return Ok(false),
        PrivateUsers::Managed => {
            setup_managed_users(nsresource_link, ids)?;
            return Ok(true);
        }
        PrivateUsers::Identity => ("0 0 65536\n".to_owned(), "0 0 65536\n".to_owned()),
        PrivateUsers::Full => {
            // The upper half does not fit the signed type that some interfaces use, but is valid.
            let map = format!("0 0 {}\n", u32::MAX);
            (map.clone(), map)
        }
        PrivateUsers::OnlySelf => (
            map_self(saved_uid, ids.uid, uid_is_valid(ids.uid), CAP_SETUID),
            map_self(saved_gid, ids.gid, gid_is_valid(ids.gid), CAP_SETGID),
        ),
    };

    let unshare_ready_fd =
        nix::sys::eventfd::EventFd::from_flags(nix::sys::eventfd::EfdFlags::EFD_CLOEXEC)?;
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;

    let flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL;
    let mut child = match pidref_safe_fork("(sd-userns)", flags)? {
        ForkResult::Child(_) => {
            drop(errno_read);
            let r = setup_private_users_child(
                unshare_ready_fd.as_fd(),
                &uid_map,
                &gid_map,
                allow_setgroups,
            );
            if r.is_err() {
                report_errno_and_exit(errno_write.as_fd(), r);
            }
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(EXIT_SUCCESS) }
        }
        ForkResult::Parent(pidref) => KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        },
    };
    drop(errno_write);

    unshare(libc::CLONE_NEWUSER)
        .map_err(|e| log_debug_errno!(e, "Failed to unshare user namespace"))?;
    unshare_ready_fd.write(1)?;
    read_child_errno(errno_read.as_fd())?;
    wait_for_success(&mut child, "(sd-userns)")?;
    Ok(true)
}

/// An error that a child reports, nothing being a success.
fn read_child_errno(errno_read: BorrowedFd) -> Result {
    let mut buf = [0; 4];
    match nix::unistd::read(errno_read, &mut buf)? {
        0 => Ok(()),
        4 => {
            let r = i32::from_ne_bytes(buf);
            Err(if r < 0 {
                Errno::from_raw(-r)
            } else {
                Errno::EIO
            })
        }
        _ => Err(Errno::EIO),
    }
}

fn wait_for_success(child: &mut KillOnDrop, name: &str) -> Result {
    let status =
        pidref_wait_for_terminate_and_check(Some(name), &child.pidref, WaitFlags::empty())?;
    child.pidref = PidRef::NULL;
    if status == EXIT_SUCCESS {
        Ok(())
    } else {
        Err(Errno::EIO)
    }
}

/// In an unprivileged user namespace the kernel does not permit a /proc/ that shows more than the
/// one there is, which container managers put mounts on. So try it.
fn can_mount_proc() -> Result<bool> {
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to create pipe for communicating with child process (sd-proc-check)"
        )
    })?;

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGKILL
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE
        | ForkFlags::NEW_PIDNS;
    let mut child = match pidref_safe_fork("(sd-proc-check)", flags)
        .map_err(|e| log_debug_errno!(e, "Failed to fork child process (sd-proc-check)"))?
    {
        ForkResult::Child(_) => {
            drop(errno_read);
            use nix::mount::MsFlags;
            let flags = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
            let r = mount_follow_verbose(
                LOG_DEBUG,
                Some("proc"),
                "/dev/shm/",
                Some("proc"),
                flags,
                None,
            );
            if let Err(e) = r {
                let _ = nix::unistd::write(&errno_write, &(-(e as i32)).to_ne_bytes());
            }
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe {
                libc::_exit(if r.is_ok() {
                    EXIT_SUCCESS
                } else {
                    EXIT_FAILURE
                })
            }
        }
        ForkResult::Parent(pidref) => KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        },
    };
    drop(errno_write);

    match read_child_errno(errno_read.as_fd()) {
        Ok(()) => {}
        // Expected where it is not permitted.
        Err(e) if errno_is_privilege(e) => return Ok(false),
        Err(e) => return Err(e),
    }
    wait_for_success(&mut child, "(sd-proc-check)").map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to wait for (sd-proc-check) child process to terminate"
        )
    })?;
    Ok(true)
}

/// The first process in a new PID namespace is its init, so it has to be a new one: the caller goes
/// on as a child, whose reference is sent to the manager.
///
/// With `keep_parent`, for connections that mountfsd and nsresourced attribute to the parent, that
/// one stays around until the returned descriptor is closed.
fn setup_private_pids(p: &mut ExecParameters, keep_parent: bool) -> Result<Option<OwnedFd>> {
    let transport_fd = p.pidref_transport_fd.ok_or(Errno::EBADF)?;
    let (errno_read, errno_write) = nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to create pipe for communicating with parent process"
        )
    })?;
    let keep_parent_pipe = if keep_parent {
        let pipe = nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(|e| {
            log_debug_errno!(e, "Failed to create pipe for waiting for child process")
        })?;
        Some(pipe)
    } else {
        None
    };

    // Detached, so that it is a child of the manager.
    let flags = ForkFlags::NEW_PIDNS | ForkFlags::DETACH;
    match pidref_safe_fork("(sd-pidns-child)", flags)
        .map_err(|e| log_debug_errno!(e, "Failed to fork child into new pid namespace"))?
    {
        ForkResult::Parent(pidref) => {
            drop(errno_read);
            let pid = pidref.pid.to_ne_bytes();
            // SAFETY: only for this call.
            let transport_fd = unsafe { fd(transport_fd) };
            let r = send_one_fd_iov(transport_fd, pidref.pidfd(), &pid, 0);
            let q = r.map_or_else(|e| -(e as i32), |()| 0);
            // Closed right after, so that the child does not wait if this failed.
            let _ = nix::unistd::write(&errno_write, &q.to_ne_bytes());
            drop(errno_write);

            if let Some((read, write)) = keep_parent_pipe {
                drop(write);
                while fd_wait_for_event(read.as_fd(), libc::POLLHUP, USEC_INFINITY)
                    == Err(Errno::EINTR)
                {}
            }
            // SAFETY: destructors with effects outside of the process are the child's to run.
            unsafe { libc::_exit(if q < 0 { EXIT_FAILURE } else { EXIT_SUCCESS }) }
        }
        ForkResult::Child(_) => {}
    }
    drop(errno_write);
    let keep_parent_fd = keep_parent_pipe.map(|(_, write)| write);
    close_opt(&mut p.pidref_transport_fd);

    let mut buf = [0; 4];
    let n = nix::unistd::read(&errno_read, &mut buf)
        .map_err(|e| log_debug_errno!(e, "Failed to read errno from pipe with parent process"))?;
    if n != buf.len() {
        log_debug!("Failed to read enough bytes from pipe with parent process");
        return Err(Errno::EIO);
    }
    let r = i32::from_ne_bytes(buf);
    if r < 0 {
        return Err(log_debug_errno!(
            Errno::from_raw(-r),
            "Failed to send child pidref to manager"
        ));
    }
    Ok(keep_parent_fd)
}

fn create_many_symlinks(root: &str, source: &str, symlinks: &[String]) -> Result {
    let src_abs = path_join(&[root, source]);
    for dst in symlinks {
        let dst_abs = path_join(&[root, dst]);
        mkdir_parents_label(&dst_abs, 0o755)?;
        symlink_idempotent(&src_abs, &dst_abs, true)?;
    }
    Ok(())
}

const Q_GETQUOTA_QIF_DQBLKSIZE: u64 = 1024;
const QIF_BLIMITS: u32 = 1;
const QIF_ILIMITS: u32 = 4;
const PRJQUOTA: libc::c_int = 2;

const fn qcmd(cmd: libc::c_int, kind: libc::c_int) -> libc::c_int {
    cmd << 8 | kind & 0xff
}

fn set_exec_storage_quota(dir: BorrowedFd, proj_id: u32, ql: &ExecQuotaLimit) -> Result {
    let blocks = |bytes: u64| bytes.div_ceil(Q_GETQUOTA_QIF_DQBLKSIZE);
    let (block_limit, inode_limit) = if ql.quota_absolute == 0 || ql.quota_scale == 0 {
        // 0 would mean that there is no limit.
        (1, 1)
    } else if ql.quota_absolute == u64::MAX {
        // Relative to the file system, whose size the kernel does not report for a directory that
        // has a quota already. So ask about the one above.
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
        let parent = nix::fcntl::openat(dir, "..", flags, Mode::empty())?;
        const FS_XFLAG_PROJINHERIT: u32 = 0x200;
        if read_fs_xattr_fd(parent.as_fd())?.0 & FS_XFLAG_PROJINHERIT != 0 {
            return Err(Errno::ENOMEDIUM);
        }
        let st = nix::sys::statvfs::fstatvfs(&parent)?;
        #[expect(
            clippy::cast_precision_loss,
            reason = "upstream computes the limit like this"
        )]
        let scale = |n: u64| (n as f64 / f64::from(u32::MAX) * f64::from(ql.quota_scale)) as u64;
        (
            blocks(scale(st.fragment_size() * st.blocks())),
            scale(st.files()),
        )
    } else {
        (blocks(ql.quota_absolute), 0)
    };

    // SAFETY: plain integers, for which 0 is valid.
    let mut req: libc::dqblk = unsafe { std::mem::zeroed() };
    req.dqb_bhardlimit = block_limit;
    req.dqb_ihardlimit = inode_limit;
    req.dqb_valid = QIF_BLIMITS | QIF_ILIMITS;
    quotactl_fd_with_fallback(dir, qcmd(libc::Q_SETQUOTA, PRJQUOTA), proj_id, &mut req)?;

    log_debug!(
        "Storage quotas set for project id {proj_id}. Block limit = {block_limit}, inode limit = {inode_limit}"
    );
    Ok(())
}

fn unset_exec_storage_quota(dir: BorrowedFd, proj_id: u32, quota_accounting: bool) -> Result {
    let req = quota_query_proj_id(dir, proj_id)
        .map_err(|e| log_debug_errno!(e, "Failed to query disk quota for project ID {proj_id}"))?;
    if let Some(mut req) = req
        && req.dqb_valid & QIF_BLIMITS != 0
        && (req.dqb_bhardlimit > 0 || req.dqb_ihardlimit > 0)
    {
        req.dqb_bhardlimit = 0;
        req.dqb_ihardlimit = 0;
        quotactl_fd_with_fallback(dir, qcmd(libc::Q_SETQUOTA, PRJQUOTA), proj_id, &mut req)
            .map_err(|e| {
                log_debug_errno!(
                    e,
                    "Failed to disable project quotas for project ID {proj_id}"
                )
            })?;
        log_debug!("Storage quotas for project ID {proj_id} were disabled");
    }
    if !quota_accounting && let Err(e) = set_proj_id_recursive(dir, 0) {
        log_warning_errno!(e, "Failed to release project ID {proj_id}, ignoring");
    }
    Ok(())
}

/// What the directories of one type have in common: they share the ID, and with it the quota.
#[derive(Default)]
struct QuotaState {
    proj_id: u32,
    already_enforced: bool,
}

fn quotas_unsupported(target_dir: &str) {
    log_debug!("Not applying storage quotas. Project quotas are not supported for {target_dir}");
}

fn apply_exec_quotas(
    target_dir: &str,
    cgroup_path: Option<&str>,
    t: ExecDirectoryType,
    ql: &ExecQuotaLimit,
    state: &mut QuotaState,
) -> Result {
    // tmpfs has no project IDs, so runtime directories are left out.
    if !matches!(
        t,
        ExecDirectoryType::State | ExecDirectoryType::Cache | ExecDirectoryType::Logs
    ) {
        return Ok(());
    }

    let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY;
    let dir = nix::fcntl::open(target_dir, flags, Mode::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to open {target_dir}"))?;
    let dir = dir.as_fd();

    let mut proj_id = match read_fs_xattr_fd(dir) {
        Ok((_, proj_id)) => proj_id,
        Err(e) if errno_is_ioctl_not_supported(e) => {
            log_debug_errno!(
                e,
                "Not applying storage quotas. FS_IOC_FSGETXATTR not supported for {target_dir}"
            );
            return Ok(());
        }
        Err(e) => {
            return Err(log_debug_errno!(
                e,
                "Failed to retrieve project ID for {target_dir}"
            ));
        }
    };

    // The first directory that has an ID determines that of the others.
    let proj_id_exists = (PROJ_ID_MIN..=PROJ_ID_MAX).contains(&proj_id);
    if proj_id_exists && state.proj_id == 0 {
        state.proj_id = proj_id;
    }

    if !ql.quota_enforce {
        if proj_id_exists {
            unset_exec_storage_quota(dir, proj_id, ql.quota_accounting).map_err(|e| {
                log_debug_errno!(e, "Failed to unset project quotas for {target_dir}")
            })?;
        }
        if !ql.quota_accounting {
            return Ok(());
        }
    }

    let query = |proj_id| {
        quota_query_proj_id(dir, proj_id)
            .map_err(|e| log_debug_errno!(e, "Failed to query disk quota for project ID {proj_id}"))
    };
    let mut quota_supported = false;
    if state.proj_id > 0 && state.proj_id != proj_id {
        proj_id = state.proj_id;
        quota_proj_id_set_recursive(dir, proj_id, false)
            .map_err(|e| log_debug_errno!(e, "Failed to set project ID for {target_dir}"))?;
    } else if state.proj_id == 0 {
        const KEY: [u8; 16] = [
            0xe1, 0x4a, 0x79, 0x9b, 0x64, 0x40, 0x41, 0x4a, 0xa8, 0x46, 0xc2, 0xf3, 0xf9, 0x19,
            0x4f, 0x01,
        ];
        const MAX_PROJ_ID_RETRIES: u32 = 10;
        let plain = format!("{}|{t}", cgroup_path.unwrap_or_default());
        proj_id = (siphash24_string(&plain, &KEY) % PROJ_ID_COUNT) as u32 + PROJ_ID_MIN;

        let mut attempt = 0;
        loop {
            if attempt >= MAX_PROJ_ID_RETRIES {
                log_debug!("Failed to generate unique project ID for '{target_dir}'.");
                return Err(Errno::EBUSY);
            }
            let Some(req) = query(proj_id)? else {
                quotas_unsupported(target_dir);
                return Ok(());
            };
            quota_supported = true;
            if !quota_dqblk_is_populated(&req)
                && quota_proj_id_set_recursive(dir, proj_id, true)
                    .map_err(|e| log_debug_errno!(e, "Failed to set project ID for {target_dir}"))?
            {
                state.proj_id = proj_id;
                log_debug!("Project ID {proj_id} generated for {target_dir}");
                break;
            }
            proj_id = random_u64_range(PROJ_ID_COUNT) as u32 + PROJ_ID_MIN;
            attempt += 1;
        }
    }

    if ql.quota_enforce && !state.already_enforced {
        if !quota_supported && query(proj_id)?.is_none() {
            quotas_unsupported(target_dir);
            return Ok(());
        }
        set_exec_storage_quota(dir, proj_id, ql)
            .map_err(|e| log_debug_errno!(e, "Failed to set storage quotas for {target_dir}"))?;
        state.already_enforced = true;
    }
    Ok(())
}

fn exec_directory_exit_status(t: ExecDirectoryType) -> i32 {
    match t {
        ExecDirectoryType::Runtime => EXIT_RUNTIME_DIRECTORY,
        ExecDirectoryType::State => EXIT_STATE_DIRECTORY,
        ExecDirectoryType::Cache => EXIT_CACHE_DIRECTORY,
        ExecDirectoryType::Logs => EXIT_LOGS_DIRECTORY,
        ExecDirectoryType::Configuration => EXIT_CONFIGURATION_DIRECTORY,
    }
}

/// $XDG_STATE_HOME is a late addition to the specification, before which state and logs were in the
/// configuration directory. If a directory is there, and only there, a symlink is made to it, and
/// that is all to be done.
fn link_configuration_directory(
    params: &ExecParameters,
    t: ExecDirectoryType,
    p: &str,
    path: &str,
) -> Result<bool> {
    match access_nofollow(p, libc::F_OK) {
        Ok(()) => return Ok(false),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            log_warning_errno!(
                e,
                "Unable to detect whether unit state directory '{p}' is missing, assuming it is"
            );
            return Ok(false);
        }
    }
    let configuration = params.prefix[ExecDirectoryType::Configuration as usize]
        .as_deref()
        .unwrap_or_default();
    let q = match t {
        ExecDirectoryType::State => path_join(&[configuration, path]),
        _ => path_join(&[configuration, "log", path]),
    };
    match access_nofollow(&q, libc::F_OK) {
        Ok(()) => {
            symlink_idempotent(&q, p, true)?;
            log_notice!(
                "Unit state directory {p} missing but matching configuration directory {q} exists, assuming update from systemd 253 or older, creating compatibility symlink."
            );
            Ok(true)
        }
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => {
            log_warning_errno!(
                e,
                "Unable to detect whether unit configuration directory '{q}' exists, assuming not"
            );
            Ok(false)
        }
    }
}

/// With DynamicUser= the directory must not be accessible to whoever gets the UID later. So it goes
/// to `private/`, which only root can enter, with a symlink in its place. The mount namespace of
/// the service has a `private/` that anybody can enter, and just this directory in it.
///
/// Not done for the configuration, which does not belong to the service, and for runtime
/// directories, which are there to share things.
fn setup_private_directory(
    prefix: &str,
    t: ExecDirectoryType,
    item: &ExecDirectoryItem,
    mode: u32,
    p: &str,
) -> Result<String> {
    let private_root = path_join(&[prefix, "private"]);
    mkdir_safe_label(&private_root, 0o700, 0, 0, MkdirFlags::WARN_MODE)?;
    let pp = path_join(&[&private_root, &item.path]);
    mkdir_parents_label(&pp, 0o755)?;

    if is_dir(p, false) == Ok(true) && access_nofollow(&pp, libc::F_OK) == Err(Errno::ENOENT) {
        log_info!(
            "Found pre-existing public {t}= directory {p}, migrating to {pp}.\n\
             Apparently, service previously had DynamicUser= turned off, and has now turned it on."
        );
        std::fs::rename(p, &pp).map_err(|e| errno_of(&e))?;
    } else {
        match mkdir_label(&pp, mode) {
            Err(Errno::EEXIST) => {}
            r => r?,
        }
    }

    // A directory above may be in the list as well. Then that one is a symlink already, and p and pp
    // are the same.
    if !item.flags.contains(ExecDirectoryFlags::ONLY_CREATE) {
        symlink_idempotent(&pp, p, true)?;
    }
    Ok(pp)
}

/// If this was a private directory up to now, moves it back.
fn unprivatize_directory(prefix: &str, t: ExecDirectoryType, path: &str, p: &str) -> Result {
    let Ok(target) = readlink_and_make_absolute(p) else {
        return Ok(());
    };
    let target_resolved = chase(&target, None, ChaseFlags::empty())?.path;
    let q = path_join(&[prefix, "private", path]);
    let q_resolved = chase(&q, None, ChaseFlags::NONEXISTENT)?.path;
    if path_equal(&q_resolved, &target_resolved) {
        log_info!(
            "Found pre-existing private {t}= directory {q}, migrating to {p}.\n\
             Apparently, service previously had DynamicUser= turned on, and has now turned it off."
        );
        nix::unistd::unlink(p)?;
        std::fs::rename(&q, p).map_err(|e| errno_of(&e))?;
    }
    Ok(())
}

fn setup_exec_directory_items(
    context: &mut ExecContext,
    params: &ExecParameters,
    (uid, gid): (u32, u32),
    t: ExecDirectoryType,
    prefix: &str,
) -> Result {
    let is_private = exec_directory_is_private(context, t);
    let mask = if context.dynamic_user { 0o1777 } else { 0o7777 };
    let user_mode = params.runtime_scope == Some(RuntimeScope::User);
    let mode = context.directories[t as usize].mode;
    let quota = context.directories[t as usize].exec_quota;
    let mut quota_state = QuotaState::default();

    for item in &mut context.directories[t as usize].items {
        let p = path_join(&[prefix, &item.path]);
        mkdir_parents_label(&p, 0o755)?;

        if user_mode
            && matches!(t, ExecDirectoryType::State | ExecDirectoryType::Logs)
            && link_configuration_directory(params, t, &p, &item.path)?
        {
            continue;
        }

        let target_dir = if is_private {
            setup_private_directory(prefix, t, item, mode, &p)?
        } else {
            if exec_directory_type_shall_chown(t) {
                unprivatize_directory(prefix, t, &item.path, &p)?;
            }
            match mkdir_label(&p, mode) {
                // The configuration is not written by the service usually, and stays as it is.
                Err(Errno::EEXIST) if !exec_directory_type_shall_chown(t) => {
                    let st = nix::sys::stat::stat(p.as_str())?;
                    if (st.st_mode ^ mode) & 0o7777 != 0 {
                        log_warning!(
                            "{t} '{}' already exists but the mode is different. (File system: {:o} {t}Mode: {:o})",
                            item.path,
                            st.st_mode & 0o7777,
                            mode & 0o7777
                        );
                    }
                    continue;
                }
                Err(Errno::EEXIST) => {}
                r => r?,
            }
            p
        };

        // No owner yet, so that path_chown_recursive() can tell from it whether there is work to do.
        chmod_and_chown(&target_dir, mode, UID_INVALID, GID_INVALID)?;

        // Users cannot change ownership.
        if params.runtime_scope != Some(RuntimeScope::System) {
            continue;
        }

        let idmapping_supported = is_idmapping_supported(&target_dir).map_err(|e| {
            log_debug_errno!(
                e,
                "Unable to determine if ID mapping is supported on mount '{target_dir}'"
            )
        })?;
        log_debug!(
            "ID-mapping is{}supported for exec directory {target_dir}",
            if idmapping_supported { " " } else { " not " }
        );

        // With ID mapping the files belong to nobody, and no chown() is needed when the UID changes.
        // Directories that belong to somebody else already are not converted.
        let mut chown_ids = Some((uid, gid));
        item.idmapped = false;
        if uid != 0 && gid != 0 && idmapping_supported {
            let st = nix::sys::stat::stat(target_dir.as_str())?;
            if st.st_uid == UID_NOBODY && st.st_gid == GID_NOBODY {
                chown_ids = None;
                item.idmapped = true;
            } else if is_private && st.st_uid == 0 && st.st_gid == 0 {
                chown_ids = Some((UID_NOBODY, GID_NOBODY));
                item.idmapped = true;
            }
        }
        if let Some((uid, gid)) = chown_ids {
            path_chown_recursive(&target_dir, uid, gid, mask, true)?;
        }

        apply_exec_quotas(
            &target_dir,
            params.cgroup_path.as_deref(),
            t,
            &quota,
            &mut quota_state,
        )?;
    }
    Ok(())
}

fn setup_exec_directory(
    context: &mut ExecContext,
    params: &ExecParameters,
    (mut uid, mut gid): (u32, u32),
    t: ExecDirectoryType,
    needs_mount_namespace: bool,
) -> Result {
    let Some(prefix) = &params.prefix[t as usize] else {
        return Ok(());
    };
    if params.flags.contains(ExecFlags::CHOWN_DIRECTORIES) {
        if !uid_is_valid(uid) {
            uid = 0;
        }
        if !gid_is_valid(gid) {
            gid = 0;
        }
    }
    setup_exec_directory_items(context, params, (uid, gid), t, prefix)?;

    // In a namespace this happens later, so that /var/ and the like can be empty there.
    if !needs_mount_namespace {
        for item in &context.directories[t as usize].items {
            create_many_symlinks(prefix, &item.path, &item.symlinks)?;
        }
    }
    Ok(())
}

/// The label for `SELinuxContextFromNet=`, after the peer of the socket that the service was started for.
fn exec_context_from_net(
    context: &ExecContext,
    params: &ExecParameters,
    socket_fd: Option<RawFd>,
    executable: &str,
) -> Step<Option<String>> {
    // Without a socket as standard input it may be the only one that was passed.
    let only_one = params
        .fds
        .first()
        .copied()
        .filter(|_| params.n_socket_fds == 1);
    let Some(socket) = socket_fd.or(only_one) else {
        return Ok(None);
    };
    let exec_label = context.selinux_context.as_deref();
    // SAFETY: only for this call.
    match mac_selinux_get_child_mls_label(unsafe { fd(socket) }, executable, exec_label) {
        Ok(label) => Ok(Some(label)),
        Err(e) if context.selinux_context_ignore => {
            log_debug_errno!(e, "Failed to determine SELinux context, ignoring");
            Ok(None)
        }
        Err(e) => {
            step!(
                EXIT_SELINUX_CONTEXT,
                Err(e),
                "Failed to determine SELinux context"
            );
            Ok(None)
        }
    }
}

/// The label that the program gets when it is executed.
fn apply_selinux_context(context: &ExecContext, label: &str) -> Step<()> {
    // Upstream takes the -1 of the library for the errno, so this is what the message has.
    let r = setexeccon(label).map_err(|_e| Errno::EPERM);
    match r {
        Err(e) if context.selinux_context_ignore => {
            log_debug_errno!(e, "Failed to change SELinux context to {label}, ignoring");
        }
        r => {
            step!(
                EXIT_SELINUX_CONTEXT,
                r,
                "Failed to change SELinux context to {label}"
            );
        }
    }
    Ok(())
}

fn setup_smack(
    context: &ExecContext,
    params: &ExecParameters,
    executable_fd: BorrowedFd,
) -> Result {
    if let Some(label) = &context.smack_process_label {
        return mac_smack_apply_pid(0, label);
    }
    let Some(fallback) = &params.fallback_smack_process_label else {
        return Ok(());
    };
    let exec_label = match mac_smack_read_fd(executable_fd, SmackAttr::Exec) {
        Err(e) if errno_is_xattr_absent(e) => None,
        r => r?,
    };
    mac_smack_apply_pid(0, exec_label.as_ref().unwrap_or(fallback))
}

/// The bind mounts of the unit and those for its directories, and the directories that shall be
/// empty.
fn compile_bind_mounts(
    context: &ExecContext,
    params: &ExecParameters,
    (uid, gid): (u32, u32),
) -> (Vec<BindMount>, Vec<String>) {
    let mut bind_mounts = context.bind_mounts.clone();
    let mut empty_directories = Vec::new();
    let with_rootfs = exec_context_with_rootfs(context);

    for t in ExecDirectoryType::ALL {
        let Some(prefix) = &params.prefix[*t as usize] else {
            continue;
        };
        let items = &context.directories[*t as usize].items;
        if items.is_empty() {
            continue;
        }
        let is_private = exec_directory_is_private(context, *t);

        // The service has to get past the directory that keeps everybody else out.
        if is_private && !with_rootfs {
            empty_directories.push(path_join(&[prefix, "private"]));
        }

        for i in items {
            let read_only = i.flags.contains(ExecDirectoryFlags::READ_ONLY);
            // Something in a directory that is mounted anyway, see setup_private_directory().
            if i.flags.contains(ExecDirectoryFlags::ONLY_CREATE) && !read_only {
                continue;
            }
            let public = path_join(&[prefix, &i.path]);
            let source = if is_private {
                path_join(&[prefix, "private", &i.path])
            } else {
                public.clone()
            };
            // There is no symlink to the private directory in the root directory of the service.
            let destination = if is_private && with_rootfs {
                public
            } else {
                source.clone()
            };
            bind_mounts.push(BindMount {
                source,
                destination,
                nosuid: context.dynamic_user,
                recursive: true,
                read_only,
                idmapped: i.idmapped,
                uid,
                gid,
                ..Default::default()
            });
        }
    }
    (bind_mounts, empty_directories)
}

/// Pairs of a target and a symlink to it.
fn compile_symlinks(
    context: &ExecContext,
    params: &ExecParameters,
    setup_os_release_symlink: bool,
) -> Vec<String> {
    let mut symlinks = Vec::new();
    for dt in ExecDirectoryType::ALL {
        let prefix = params.prefix[*dt as usize].as_deref().unwrap_or_default();
        for i in &context.directories[*dt as usize].items {
            for symlink in &i.symlinks {
                symlinks.push(path_join(&[prefix, &i.path]));
                symlinks.push(path_join(&[prefix, symlink]));
            }
            if !exec_directory_is_private(context, *dt)
                || exec_context_with_rootfs(context)
                || i.flags.contains(ExecDirectoryFlags::ONLY_CREATE)
            {
                continue;
            }
            symlinks.push(path_join(&[prefix, "private", &i.path]));
            symlinks.push(path_join(&[prefix, &i.path]));
        }
    }
    // The file is replaced as a whole on the host, and with a symlink the service sees that.
    if setup_os_release_symlink {
        symlinks.push("/run/host/.os-release-stage/os-release".into());
        symlinks.push("/run/host/os-release".into());
    }
    symlinks
}

/// Whether the settings are about more than taking things away, so that the service would not find
/// what it expects without a namespace.
fn insist_on_sandboxing(
    context: &ExecContext,
    rootfs: &PinnedResource,
    bind_mounts: &[BindMount],
) -> bool {
    !context.temporary_filesystems.is_empty()
        || pinned_resource_is_set(Some(rootfs))
        || !context.mount_images.is_empty()
        || context.dynamic_user
        || !context.extension_images.is_empty()
        || !context.extension_directories.is_empty()
        || bind_mounts
            .iter()
            .any(|i| !path_equal(&i.source, &i.destination))
        || context.log_namespace.is_some()
}

/// An error, and the path it is about if that is known.
type PathResult<T = ()> = std::result::Result<T, (Errno, Option<String>)>;

/// Replaces the root file system by its copy, which the first process of the unit makes.
fn setup_ephemeral(runtime: &ExecRuntime, rootfs: &mut PinnedResource) -> PathResult {
    if rootfs.image.is_none() && rootfs.directory.is_none() {
        return Ok(());
    }
    let (Some(new_root), Some(storage)) =
        (&runtime.ephemeral_copy, &runtime.ephemeral_storage_socket)
    else {
        return Ok(());
    };
    let plain = |e| (e, None);

    posix_lock(storage[0].as_fd(), libc::LOCK_EX).map_err(|e| {
        plain(log_debug_errno!(
            e,
            "Failed to lock ephemeral storage socket"
        ))
    })?;
    struct Unlock<'a>(BorrowedFd<'a>);
    impl Drop for Unlock<'_> {
        fn drop(&mut self) {
            let _ = unposix_lock(self.0, libc::LOCK_UN);
        }
    }
    let _unlock = Unlock(storage[0].as_fd());

    match receive_one_fd(storage[0].as_fd(), libc::MSG_PEEK | libc::MSG_DONTWAIT) {
        // Somebody was here before.
        Ok(_) => return Ok(()),
        Err(Errno::EAGAIN) => {}
        Err(e) => {
            let message = "Failed to receive file descriptor queued on ephemeral storage socket";
            return Err(plain(log_debug_errno!(e, "{message}")));
        }
    }

    let copy = if let Some(image) = &rootfs.image {
        log_debug!("Making ephemeral copy of {image} to {new_root}");
        let flags = CopyFlags::LOCK_BSD | CopyFlags::CRTIME | CopyFlags::NOCOW_AFTER;
        copy_file(image, new_root, OFlag::O_EXCL, 0o600, flags).map_err(|e| {
            (
                log_debug_errno!(e, "Failed to copy image {image} to {new_root}"),
                Some(image.clone()),
            )
        })?
    } else {
        let directory = rootfs.directory.as_deref().unwrap_or_default();
        log_debug!("Making ephemeral snapshot of {directory} to {new_root}");
        let flags = BtrfsSnapshotFlags::FALLBACK_COPY
            | BtrfsSnapshotFlags::FALLBACK_DIRECTORY
            | BtrfsSnapshotFlags::RECURSIVE
            | BtrfsSnapshotFlags::LOCK_BSD;
        btrfs_subvol_snapshot_at(AT_FDCWD, directory, AT_FDCWD, new_root, flags).map_err(|e| {
            (
                log_debug_errno!(e, "Failed to snapshot directory {directory} to {new_root}"),
                Some(directory.to_owned()),
            )
        })?
    };
    // Always there with LOCK_BSD.
    let copy = copy.ok_or((Errno::EBADF, None))?;

    send_one_fd(storage[1].as_fd(), copy.as_fd(), libc::MSG_DONTWAIT).map_err(|e| {
        plain(log_debug_errno!(
            e,
            "Failed to queue file descriptor on ephemeral storage socket"
        ))
    })?;

    if rootfs.image.is_some() {
        rootfs.image = Some(new_root.clone());
        rootfs.image_fd = Some(copy);
    } else {
        rootfs.directory = Some(new_root.clone());
        rootfs.directory_fd = Some(copy);
    }
    Ok(())
}

fn verity_settings_prepare(context: &ExecContext, root_image: &str) -> Result<VeritySettings> {
    let mut verity = VeritySettings {
        root_hash: context.root_hash.clone(),
        root_hash_sig: context.root_hash_sig.clone(),
        data_path: context.root_verity.clone(),
        designator: Some(PartitionDesignator::Root),
    };
    verity_settings_load(
        &mut verity,
        root_image,
        context.root_hash_path.as_deref(),
        context.root_hash_sig_path.as_deref(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to load root hash"))?;
    Ok(verity)
}

fn pick_root(path: &str, filters: &[PickFilter]) -> PathResult<PickResult> {
    let flags = PickFlags::ARCHITECTURE | PickFlags::TRIES | PickFlags::RESOLVE;
    match path_pick(None, AT_FDCWD, AT_FDCWD, path, filters, flags) {
        Err(e) => Err((e, Some(path.to_owned()))),
        Ok(None) => {
            log_debug!("No matching entry in .v/ directory {path} found.");
            Err((Errno::ENOENT, Some(path.to_owned())))
        }
        Ok(Some(result)) => Ok(result),
    }
}

/// Opens the root file system of the service, whatever happens to the path from now on.
fn pin_rootfs(context: &ExecContext, params: &ExecParameters) -> PathResult<PinnedResource> {
    if !params.flags.contains(ExecFlags::APPLY_CHROOT) {
        return Ok(PinnedResource::default());
    }

    if context.root_directory_as_fd {
        let root = params
            .root_directory_fd
            .ok_or(Errno::EBADF)
            // SAFETY: only for this call.
            .and_then(|raw| sd_basic::fd_util::fd_dup(unsafe { fd(raw) }));
        let root = root.map_err(|e| {
            (
                log_debug_errno!(e, "Failed to duplicate root directory fd"),
                None,
            )
        })?;
        return Ok(PinnedResource {
            directory_fd: Some(root),
            ..Default::default()
        });
    }

    if let Some(root_image) = &context.root_image {
        let result = pick_root(root_image, &[PICK_FILTER_IMAGE_RAW])?;
        // Opened for real, since mountfsd takes that as the proof that we have access.
        let flags = OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
        let reopened = match fd_reopen(result.fd.as_fd(), flags | OFlag::O_RDWR) {
            Err(e) if errno_is_fs_write_refused(e) => {
                fd_reopen(result.fd.as_fd(), flags | OFlag::O_RDONLY)
            }
            r => r,
        };
        let image_fd = reopened.map_err(|e| {
            (
                log_debug_errno!(e, "Failed to open image '{root_image}'"),
                Some(root_image.clone()),
            )
        })?;
        return Ok(PinnedResource {
            image: Some(result.path),
            image_fd: Some(image_fd),
            ..Default::default()
        });
    }

    if let Some(root_directory) = &context.root_directory {
        let result = pick_root(root_directory, &[PICK_FILTER_IMAGE_DIR])?;
        return Ok(PinnedResource {
            directory: Some(result.path),
            directory_fd: Some(result.fd),
            ..Default::default()
        });
    }

    if let Some(root_mstack) = &context.root_mstack {
        let result = pick_root(root_mstack, &[PICK_FILTER_IMAGE_MSTACK])?;
        let mstack = mstack_load(Some(&result.path), result.fd.as_fd())
            .map_err(|e| (e, Some(result.path.clone())))?;
        return Ok(PinnedResource {
            mstack: Some(result.path),
            mstack_loaded: Some(mstack),
            ..Default::default()
        });
    }

    Ok(PinnedResource::default())
}

/// The directory for `/tmp/` or `/var/tmp/`. What is shared between units has another one in it
/// that everybody can write to, the fallback is empty and stays so.
fn shared_tmp_dir(kind: Option<PrivateTmp>, dir: Option<&String>) -> Option<String> {
    let dir = dir.filter(|_| kind == Some(PrivateTmp::Connected))?;
    Some(if dir == RUN_SYSTEMD_EMPTY {
        dir.clone()
    } else {
        format!("{dir}/tmp")
    })
}

/// What the steps after the pinning of the root file system have in common.
struct Sandbox<'a> {
    context: &'a ExecContext,
    runtime: &'a ExecRuntime,
    rootfs: PinnedResource,
    pressure_path: &'a PressurePaths,
    needs_sandboxing: bool,
    have_cap_sys_admin: bool,
    bpffs: Option<Bpffs>,
    mountfsd_link: Option<Varlink>,
    /// Keeps the parent process that opened the connections, with PrivatePIDs=.
    keep_parent_fd: Option<OwnedFd>,
}

#[expect(
    clippy::too_many_lines,
    reason = "mostly one structure with a field per setting"
)]
fn apply_mount_namespace(s: &mut Sandbox, params: &ExecParameters, ids: (u32, u32)) -> PathResult {
    let context = s.context;
    let needs_sandboxing = s.needs_sandboxing;
    let has_rootfs = pinned_resource_is_set(Some(&s.rootfs));
    let plain = |e| (e, None);

    let (bind_mounts, empty_directories) = compile_bind_mounts(context, params, ids);

    // The service has to write to these to be notified, even if the cgroups are read-only.
    let mut read_write_paths = context.read_write_paths.clone();
    if exec_is_cgroup_mount_read_only(context) {
        read_write_paths.extend(
            s.pressure_path
                .iter()
                .flatten()
                .filter(|p| *p != NO_PRESSURE)
                .cloned(),
        );
    }

    let shared = s.runtime.shared.as_ref().filter(|_| needs_sandboxing);
    let tmp_dir = shared_tmp_dir(
        Some(context.private_tmp),
        shared.and_then(|s| s.tmp_dir.as_ref()),
    );
    let var_tmp_dir = shared_tmp_dir(
        context.private_var_tmp,
        shared.and_then(|s| s.var_tmp_dir.as_ref()),
    );

    // Made after everything else is mounted, and before that becomes read-only.
    let setup_os_release_symlink =
        needs_sandboxing && exec_context_get_effective_mount_apivfs(context) && has_rootfs;
    let symlinks = compile_symlinks(context, params, setup_os_release_symlink);

    if context.mount_propagation_flag == libc::MS_SHARED {
        log_debug!(
            "shared mount propagation hidden by other fs namespacing unit settings: ignoring"
        );
    }

    let unit_id = params.unit_id.as_deref().unwrap_or_default();
    let creds_path =
        exec_context_get_credential_directory(context, params, unit_id).map_err(plain)?;

    let runtime_scope = params.runtime_scope.ok_or((Errno::EINVAL, None))?;
    let (mut propagate_dir, mut incoming_dir) = (None, None);
    let private_namespace_dir = if runtime_scope == RuntimeScope::System {
        if !mount_new_api_supported() {
            propagate_dir = Some(path_join(&["/run/systemd/propagate/", unit_id]));
            incoming_dir = Some("/run/systemd/incoming");
        }
        "/run/systemd".to_owned()
    } else {
        format!("/run/user/{}/systemd", geteuid().as_raw())
    };
    // A copy, so that a soft-reboot can update it.
    let host_os_release_stage = setup_os_release_symlink
        .then(|| format!("{private_namespace_dir}/propagate/.os-release-stage"));

    let mut verity = match &s.rootfs.image {
        Some(image) => verity_settings_prepare(context, image).map_err(plain)?,
        None => VeritySettings::default(),
    };

    fn only<T>(cond: bool, list: &[T]) -> &[T] {
        if cond { list } else { &[] }
    }

    let (bpffs_pidref, bpffs_socket_fd, bpffs_errno_pipe) = match &mut s.bpffs {
        Some(b) => (
            Some(&mut b.helper.pidref),
            Some(b.socket_fd.as_fd()),
            Some(b.errno_pipe.as_fd()),
        ),
        None => (None, None, None),
    };
    static SERVICE: ImagePolicy = IMAGE_POLICY_SERVICE;
    static SYSEXT: ImagePolicy = IMAGE_POLICY_SYSEXT;
    let mut parameters = NamespaceParameters {
        runtime_scope,

        rootfs: Some(&mut s.rootfs),
        root_image_options: context.root_image_options.as_deref(),
        root_image_policy: context.root_image_policy.as_ref().or(Some(&SERVICE)),

        read_write_paths: &read_write_paths,
        read_only_paths: only(needs_sandboxing, &context.read_only_paths),
        inaccessible_paths: only(needs_sandboxing, &context.inaccessible_paths),

        exec_paths: only(needs_sandboxing, &context.exec_paths),
        no_exec_paths: only(needs_sandboxing, &context.no_exec_paths),

        empty_directories: &empty_directories,
        symlinks: &symlinks,

        bind_mounts: &bind_mounts,
        temporary_filesystems: &context.temporary_filesystems,

        mount_images: &context.mount_images,
        mount_image_policy: context.mount_image_policy.as_ref().or(Some(&SERVICE)),

        tmp_dir: tmp_dir.as_deref(),
        var_tmp_dir: var_tmp_dir.as_deref(),

        creds_path: creds_path.as_deref(),
        log_namespace: context.log_namespace.as_deref(),
        mount_propagation_flag: context.mount_propagation_flag,

        verity: Some(&mut verity),

        extension_images: &context.extension_images,
        extension_image_policy: context.extension_image_policy.as_ref().or(Some(&SYSEXT)),
        extension_directories: &context.extension_directories,

        propagate_dir: propagate_dir.as_deref(),
        incoming_dir,
        private_namespace_dir: Some(&private_namespace_dir),
        host_notify_socket: params.notify_socket.as_deref(),
        notify_socket_path: exec_get_private_notify_socket_path(context, params, needs_sandboxing),
        host_os_release_stage: host_os_release_stage.as_deref(),

        // With just a root directory the protected paths may be missing there.
        ignore_protect_paths: !needs_sandboxing && !context.dynamic_user && has_rootfs,

        protect_control_groups: if needs_sandboxing {
            exec_get_protect_control_groups(context)
        } else {
            ProtectControlGroups::No
        },
        protect_kernel_tunables: needs_sandboxing && context.protect_kernel_tunables,
        protect_kernel_modules: needs_sandboxing && context.protect_kernel_modules,
        protect_kernel_logs: needs_sandboxing && context.protect_kernel_logs,

        private_dev: needs_sandboxing && context.private_devices,
        private_network: needs_sandboxing && exec_needs_network_namespace(context),
        private_ipc: needs_sandboxing && exec_needs_ipc_namespace(context),
        private_pids: if needs_sandboxing && exec_needs_pid_namespace(context, Some(params)) {
            context.private_pids
        } else {
            PrivatePIDs::No
        },
        private_tmp: if needs_sandboxing {
            context.private_tmp
        } else {
            PrivateTmp::No
        },
        private_var_tmp: if needs_sandboxing {
            context.private_var_tmp.unwrap_or(PrivateTmp::No)
        } else {
            PrivateTmp::No
        },

        mount_apivfs: needs_sandboxing && exec_context_get_effective_mount_apivfs(context),
        bind_log_sockets: needs_sandboxing && exec_context_get_effective_bind_log_sockets(context),

        // It makes no difference then, unless SELinux wants to change the context.
        mount_nosuid: needs_sandboxing && context.no_new_privileges && !mac_selinux_use(),

        protect_home: if needs_sandboxing {
            context.protect_home
        } else {
            ProtectHome::No
        },
        protect_hostname: if needs_sandboxing {
            context.protect_hostname
        } else {
            ProtectHostname::No
        },
        protect_system: if needs_sandboxing {
            context.protect_system
        } else {
            ProtectSystem::No
        },
        protect_proc: if needs_sandboxing {
            context.protect_proc
        } else {
            ProtectProc::Default
        },
        proc_subset: if needs_sandboxing {
            context.proc_subset
        } else {
            ProcSubset::All
        },
        private_bpf: if needs_sandboxing {
            context.private_bpf
        } else {
            PrivateBPF::No
        },
        private_users: if needs_sandboxing {
            context.private_users
        } else {
            PrivateUsers::No
        },

        bpffs_pidref,
        bpffs_socket_fd,
        bpffs_errno_pipe,

        mountfsd_link: s.mountfsd_link.as_mut(),
    };

    match setup_namespace(&mut parameters) {
        // That is a missing capability, and fine if the settings are only about security.
        Err(NamespaceError {
            errno: Errno::ENOANO,
            ..
        }) => {
            let rootfs = &s.rootfs;
            if insist_on_sandboxing(context, rootfs, &bind_mounts) {
                let yes_no = |b| if b { "yes" } else { "no" };
                log_debug!(
                    "Failed to set up namespace, and refusing to continue since the selected namespacing options alter mount environment non-trivially.\n\
                     Bind mounts: {}, temporary filesystems: {}, root directory: {}, root image: {}, root mstack: {}, dynamic user: {}",
                    bind_mounts.len(),
                    context.temporary_filesystems.len(),
                    yes_no(rootfs.directory_fd.is_some()),
                    yes_no(rootfs.image_fd.is_some()),
                    yes_no(rootfs.mstack_loaded.is_some()),
                    yes_no(context.dynamic_user)
                );
                return Err(plain(Errno::EOPNOTSUPP));
            }
            log_debug!(
                "Failed to set up namespace, assuming containerized execution and ignoring."
            );
            Ok(())
        }
        Err(e) => Err((e.errno, e.path)),
        Ok(()) => Ok(()),
    }
}

fn apply_working_directory(
    context: &ExecContext,
    params: &ExecParameters,
    runtime: &ExecRuntime,
    pwent_home: Option<&str>,
    env: &[String],
) -> Result {
    let wd = if context.working_directory_home {
        // A PAM module may have changed it.
        strv_env_get(env, "HOME")
            .or(pwent_home)
            .ok_or(Errno::ENXIO)?
    } else {
        empty_to_root(context.working_directory.as_deref())
    };

    let r = if params.flags.contains(ExecFlags::APPLY_CHROOT) {
        nix::unistd::chdir(wd)
    } else {
        let root = runtime
            .ephemeral_copy
            .as_deref()
            .or(context.root_directory.as_deref());
        chase(
            wd,
            root,
            ChaseFlags::PREFIX_ROOT | ChaseFlags::TRIGGER_AUTOFS,
        )
        .and_then(|c| nix::unistd::fchdir(c.fd.ok_or(Errno::ENOENT)?))
    };
    if context.working_directory_missing_ok {
        Ok(())
    } else {
        r
    }
}

fn apply_root_directory(
    context: &ExecContext,
    params: &ExecParameters,
    runtime: &ExecRuntime,
    needs_mount_ns: bool,
) -> Result {
    if params.flags.contains(ExecFlags::APPLY_CHROOT)
        && !needs_mount_ns
        && let Some(root) = &context.root_directory
    {
        nix::unistd::chroot(runtime.ephemeral_copy.as_deref().unwrap_or(root))?;
        // Else we would keep a directory outside if the working directory is missing, and may be.
        nix::unistd::chdir("/")?;
    }
    Ok(())
}

const KEYCTL_JOIN_SESSION_KEYRING: libc::c_long = 1;
const KEYCTL_SETPERM: libc::c_long = 5;
const KEYCTL_LINK: libc::c_long = 8;
const KEY_SPEC_SESSION_KEYRING: libc::c_long = -3;
const KEY_SPEC_USER_KEYRING: libc::c_long = -4;
/// View, read and search, for the possessor and the user.
const KEY_PERMISSIONS: libc::c_long = 0x0b0b_0000;

fn keyctl(cmd: libc::c_long, arg2: libc::c_long, arg3: libc::c_long) -> Result<libc::c_long> {
    // SAFETY: the commands we use only take integers.
    Errno::result(unsafe { libc::syscall(libc::SYS_keyctl, cmd, arg2, arg3, 0, 0) })
}

/// Gives the service a session keyring of its own. Otherwise the kernel would make one when it is
/// needed, linked to that of the user, which suits logins but not services.
fn setup_keyring(context: &ExecContext, p: &ExecParameters, uid: u32, gid: u32) -> Result {
    if context.keyring_mode == ExecKeyringMode::Inherit {
        return Ok(());
    }
    let (saved_uid, saved_gid) = (getuid().as_raw(), getgid().as_raw());
    // The kernel looks at the real IDs.
    // SAFETY: plain system calls.
    let setreuid = |uid: u32| Errno::result(unsafe { libc::setreuid(uid, u32::MAX) }).map(drop);
    // SAFETY: as above.
    let setregid = |gid: u32| Errno::result(unsafe { libc::setregid(gid, u32::MAX) }).map(drop);
    let change_uid = uid_is_valid(uid) && uid != saved_uid;
    let change_gid = gid_is_valid(gid) && gid != saved_gid;

    let setup = || {
        if change_gid {
            setregid(gid)
                .map_err(|e| log_error_errno!(e, "Failed to change GID for user keyring"))?;
        }
        if change_uid {
            setreuid(uid)
                .map_err(|e| log_error_errno!(e, "Failed to change UID for user keyring"))?;
        }

        match keyctl(KEYCTL_JOIN_SESSION_KEYRING, 0, 0) {
            Ok(_) => {}
            Err(Errno::ENOSYS) => {
                log_debug_errno_field!(Errno::ENOSYS, "Kernel keyring not supported, ignoring.");
                return Ok(());
            }
            Err(e) if errno_is_privilege(e) => {
                log_debug_errno_field!(e, "Kernel keyring access prohibited, ignoring.");
                return Ok(());
            }
            Err(Errno::EDQUOT) => {
                log_debug_errno_field!(
                    Errno::EDQUOT,
                    "Out of kernel keyrings to allocate, ignoring."
                );
                return Ok(());
            }
            Err(e) => return Err(log_error_errno!(e, "Setting up kernel keyring failed")),
        }

        if context.keyring_mode == ExecKeyringMode::Shared {
            keyctl(KEYCTL_LINK, KEY_SPEC_USER_KEYRING, KEY_SPEC_SESSION_KEYRING).map_err(|e| {
                log_error_errno!(e, "Failed to link user keyring into session keyring")
            })?;
        }

        if change_uid {
            setreuid(saved_uid)
                .map_err(|e| log_error_errno!(e, "Failed to change UID back for user keyring"))?;
        }
        if change_gid {
            setregid(saved_gid)
                .map_err(|e| log_error_errno!(e, "Failed to change GID back for user keyring"))?;
        }

        if !p.invocation_id.is_null() {
            let id = p.invocation_id.bytes;
            // SAFETY: strings, and a buffer whose length is passed along.
            let key = Errno::result(unsafe {
                libc::syscall(
                    libc::SYS_add_key,
                    c"user".as_ptr(),
                    c"invocation_id".as_ptr(),
                    id.as_ptr(),
                    id.len(),
                    KEY_SPEC_SESSION_KEYRING,
                )
            });
            match key {
                Err(e) => {
                    log_debug_errno!(e, "Failed to add invocation ID to keyring, ignoring");
                }
                Ok(key) => {
                    keyctl(KEYCTL_SETPERM, key, KEY_PERMISSIONS).map_err(|e| {
                        log_error_errno!(e, "Failed to restrict invocation ID permission")
                    })?;
                }
            }
        }
        Ok(())
    };
    let r = setup();

    // Only the first error matters.
    if getuid().as_raw() != saved_uid {
        let _ = setreuid(saved_uid);
    }
    if getgid().as_raw() != saved_gid {
        let _ = setregid(saved_gid);
    }
    r
}

fn close_remaining_fds(
    params: &ExecParameters,
    runtime: &ExecRuntime,
    socket_fd: Option<RawFd>,
    fds: &[RawFd],
) -> Result {
    let mut except: Vec<RawFd> = fds.to_vec();
    except.extend(
        [
            params.stdin_fd,
            params.stdout_fd,
            params.stderr_fd,
            socket_fd,
        ]
        .iter()
        .flatten(),
    );
    except.extend(
        [params.user_lookup_fd, params.pidref_transport_fd]
            .iter()
            .flatten(),
    );

    let mut pair =
        |p: Option<&[OwnedFd; 2]>| except.extend(p.into_iter().flatten().map(AsRawFd::as_raw_fd));
    pair(runtime.ephemeral_storage_socket.as_ref());
    if let Some(shared) = &runtime.shared {
        pair(shared.userns_storage_socket.as_ref());
        pair(shared.netns_storage_socket.as_ref());
        pair(shared.ipcns_storage_socket.as_ref());
    }
    if let Some(creds) = &runtime.dynamic_creds {
        pair(creds.user.as_ref().map(|u| &u.storage_socket));
        pair(creds.group.as_ref().map(|u| &u.storage_socket));
    }
    // SAFETY: what has an owner here is in the list. The others came with us from the manager.
    unsafe { close_all_fds(&except) }
}

/// Tells the manager whom the unit runs as, in a datagram with both IDs and the name of the unit.
fn send_user_lookup(unit_id: &str, user_lookup_fd: Option<RawFd>, uid: u32, gid: u32) -> Result {
    let Some(user_lookup_fd) = user_lookup_fd else {
        return Ok(());
    };
    if !uid_is_valid(uid) && !gid_is_valid(gid) {
        return Ok(());
    }
    let mut message = Vec::new();
    message.extend(uid.to_ne_bytes());
    message.extend(gid.to_ne_bytes());
    message.extend(unit_id.as_bytes());
    // SAFETY: only for this call.
    nix::unistd::write(unsafe { fd(user_lookup_fd) }, &message).map(drop)
}

/// For WorkingDirectory=~, unless it is known from the user database.
fn acquire_home(c: &ExecContext, home: &mut Option<String>) -> Result {
    if home.is_some() || !c.working_directory_home {
        return Ok(());
    }
    if c.dynamic_user
        || c.user
            .as_deref()
            .is_some_and(|u| !is_this_me(u).unwrap_or(false))
    {
        return Err(Errno::EADDRNOTAVAIL);
    }
    *home = Some(get_home_dir()?);
    Ok(())
}

/// Directories whose owner is a good choice for the UID of a dynamic user, as they need no chown()
/// then.
fn compile_suggested_paths(c: &ExecContext, p: &ExecParameters) -> Vec<String> {
    let mut list = Vec::new();
    for t in ExecDirectoryType::ALL {
        if !exec_directory_type_shall_chown(*t) {
            continue;
        }
        let Some(prefix) = &p.prefix[*t as usize] else {
            continue;
        };
        let private = exec_directory_is_private(c, *t);
        for i in &c.directories[*t as usize].items {
            list.push(path_join(&[
                prefix,
                if private { "private" } else { "" },
                &i.path,
            ]));
        }
    }
    list
}

fn exec_context_cpu_affinity_from_numa(c: &ExecContext) -> Result<CpuSet> {
    if !c.numa_policy.nodes.is_set() {
        log_debug!(
            "Can't derive CPU affinity mask from NUMA mask because NUMA mask is not set, ignoring"
        );
        return Ok(CpuSet::default());
    }
    numa_to_cpu_set(&c.numa_policy)
}

/// Adds the descriptor to the list, after moving it out of the range where those for the program
/// will be.
fn add_shifted_fd(fds: &mut Vec<RawFd>, raw: &mut Option<RawFd>) -> Result {
    let Some(mut current) = *raw else {
        return Ok(());
    };
    if current < 3 + fds.len() as RawFd {
        // SAFETY: plain system call.
        let r = unsafe { libc::fcntl(current, libc::F_DUPFD_CLOEXEC, 3 + fds.len() as RawFd) };
        let shifted = Errno::result(r)?;
        // SAFETY: `raw` was the only one that knew it, and gets the new number.
        unsafe { safe_close(current) };
        current = shifted;
        *raw = Some(shifted);
    }
    fds.push(current);
    Ok(())
}

fn connect_unix_harder(of: &OpenFile, ofd: BorrowedFd) -> Result<OwnedFd> {
    for t in [libc::SOCK_DGRAM, libc::SOCK_STREAM, libc::SOCK_SEQPACKET] {
        let sock = sd_basic::socket_util::socket(libc::AF_UNIX, t | libc::SOCK_CLOEXEC, 0)
            .map_err(|e| log_debug_errno!(e, "Failed to create socket for '{}'", of.path))?;
        match connect_unix_inode(sock.as_fd(), ofd) {
            Ok(()) => return Ok(sock),
            Err(Errno::EPROTOTYPE) => {}
            Err(e) => {
                return Err(log_debug_errno!(
                    e,
                    "Failed to connect to socket for '{}'",
                    of.path
                ));
            }
        }
    }
    log_debug!(
        "No suitable socket type to connect to socket '{}'.",
        of.path
    );
    Err(Errno::EPROTOTYPE)
}

fn get_open_file_fd(of: &OpenFile) -> Result<OwnedFd> {
    let path = &of.path;
    let ofd = nix::fcntl::open(
        path.as_str(),
        OFlag::O_PATH | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open '{path}' as O_PATH"))?;
    let st = fstat(&ofd).map_err(|e| log_debug_errno!(e, "Failed to stat '{path}'"))?;

    if st.st_mode & libc::S_IFMT == libc::S_IFSOCK {
        let sock = connect_unix_harder(of, ofd.as_fd())?;
        if of.flags.contains(OpenFileFlags::READ_ONLY) {
            // SAFETY: plain system call.
            Errno::result(unsafe { libc::shutdown(sock.as_raw_fd(), libc::SHUT_WR) })
                .map_err(|e| log_debug_errno!(e, "Failed to shutdown send for socket '{path}'"))?;
        }
        log_debug!("Opened socket '{path}' as fd {}.", sock.as_raw_fd());
        return Ok(sock);
    }

    let mut flags = if of.flags.contains(OpenFileFlags::READ_ONLY) {
        OFlag::O_RDONLY
    } else {
        OFlag::O_RDWR
    };
    if of.flags.contains(OpenFileFlags::APPEND) {
        flags |= OFlag::O_APPEND;
    } else if of.flags.contains(OpenFileFlags::TRUNCATE) {
        flags |= OFlag::O_TRUNC;
    }
    let file = fd_reopen(ofd.as_fd(), flags | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to reopen file '{path}'"))?;
    log_debug!("Opened file '{path}' as fd {}.", file.as_raw_fd());
    Ok(file)
}

fn collect_open_file_fds(p: &mut ExecParameters) -> Result {
    for of in &p.open_files {
        match get_open_file_fd(of) {
            Ok(file) => {
                p.fds.push(file.into_raw_fd());
                p.fd_names.push(of.fdname.clone());
                p.n_stashed_fds += 1;
            }
            Err(e) if of.flags.contains(OpenFileFlags::GRACEFUL) => {
                let level = if e == Errno::ENOENT || errno_is_privilege(e) {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_full_errno!(
                    level,
                    e,
                    "Failed to get OpenFile= file descriptor for '{}', ignoring",
                    of.path
                );
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to get OpenFile= file descriptor for '{}'",
                    of.path
                ));
            }
        }
    }
    Ok(())
}

fn invocation_id_field(params: &ExecParameters) -> &'static str {
    if params.runtime_scope == Some(RuntimeScope::User) {
        "USER_INVOCATION_ID"
    } else {
        "INVOCATION_ID"
    }
}

fn log_command_line(params: &ExecParameters, msg: &str, executable: &str, argv: &[String]) {
    if log_get_max_level() < LOG_DEBUG {
        return;
    }
    let cmdline = quote_command_line(argv, ShellEscapeFlags::EMPTY);
    log_struct!(
        LOG_DEBUG,
        ["EXECUTABLE" => executable, invocation_id_field(params) => params.invocation_id],
        "{msg}: {cmdline}"
    );
}

/// A user manager gets this capability in a user namespace of its own only, so that these settings
/// imply one. The system manager needs all users to be there.
fn exec_needs_cap_sys_admin(context: &ExecContext, params: &ExecParameters) -> bool {
    params.runtime_scope == Some(RuntimeScope::User)
        && (context.private_users != PrivateUsers::No
            || context.private_tmp != PrivateTmp::No
            || context.private_devices
            || context.private_network
            || context.user_namespace_path.is_some()
            || context.network_namespace_path.is_some()
            || context.private_ipc
            || context.ipc_namespace_path.is_some()
            || context.private_mounts == Some(true)
            || context.mount_apivfs == Some(true)
            || context.bind_log_sockets == Some(true)
            || !context.bind_mounts.is_empty()
            || !context.temporary_filesystems.is_empty()
            || exec_context_with_rootfs_strict(context)
            || !context.extension_directories.is_empty()
            || !context.mount_images.is_empty()
            || !context.extension_images.is_empty()
            || context.protect_system != ProtectSystem::No
            || context.protect_home != ProtectHome::No
            || exec_needs_pid_namespace(context, Some(params))
            || context.protect_kernel_tunables
            || context.protect_kernel_modules
            || context.protect_kernel_logs
            || exec_needs_cgroup_mount(context)
            || context.protect_clock
            || context.protect_hostname != ProtectHostname::No
            || !context.read_write_paths.is_empty()
            || !context.read_only_paths.is_empty()
            || !context.inaccessible_paths.is_empty()
            || !context.exec_paths.is_empty()
            || !context.no_exec_paths.is_empty()
            || context.delegate_namespaces != NAMESPACE_FLAGS_INITIAL)
}

fn exec_context_get_effective_private_users(context: &ExecContext) -> PrivateUsers {
    if context.private_users == PrivateUsers::No
        && context.delegate_namespaces != NAMESPACE_FLAGS_INITIAL
    {
        // Delegated namespaces belong to a user namespace.
        return PrivateUsers::OnlySelf;
    }
    context.private_users
}

/// Whether the namespace is made after the user namespace, so that it belongs to that.
fn exec_namespace_is_delegated(
    context: &ExecContext,
    params: &ExecParameters,
    have_cap_sys_admin: bool,
    namespace: libc::c_int,
) -> bool {
    // Then the user namespace is there from the start, and everything can be done in the first round.
    if !have_cap_sys_admin && exec_needs_cap_sys_admin(context, params) {
        return false;
    }
    if context.delegate_namespaces == NAMESPACE_FLAGS_INITIAL {
        return params.runtime_scope == Some(RuntimeScope::User);
    }
    if context.delegate_namespaces & namespace as u64 == namespace as u64 {
        return true;
    }
    // These come with private instances of /proc/, /sys/ and cgroupfs, for which the mount namespace
    // has to wait. In sync with exec_needs_mount_namespace().
    const IMPLIED: u64 = (libc::CLONE_NEWPID | libc::CLONE_NEWCGROUP | libc::CLONE_NEWNET) as u64;
    namespace == libc::CLONE_NEWNS && context.delegate_namespaces & IMPLIED != 0
}

/// Called twice, before and after the user namespace is entered: the second time, with `delegate`,
/// for the namespaces that shall belong to it.
fn setup_delegated_namespaces(
    s: &mut Sandbox,
    params: &mut ExecParameters,
    delegate: bool,
    ids: &Ids,
) -> Step {
    let context = s.context;
    let have_cap_sys_admin = s.have_cap_sys_admin;
    let is_due = |params: &ExecParameters, namespace| {
        exec_namespace_is_delegated(context, params, have_cap_sys_admin, namespace) == delegate
    };
    let delegated = if delegate { "delegated " } else { "" };

    if exec_needs_network_namespace(context)
        && is_due(params, libc::CLONE_NEWNET)
        && let Some(storage) = s
            .runtime
            .shared
            .as_ref()
            .and_then(|s| s.netns_storage_socket.as_ref())
    {
        // Without the capability the loopback device could not be configured, and such a namespace
        // would be of no use.
        if namespace_type_supported(NamespaceType::Net)
            && have_effective_cap(CAP_NET_ADMIN).unwrap_or(false)
        {
            match setup_shareable_ns(storage, libc::CLONE_NEWNET) {
                Ok(_) => log_debug!("Set up {delegated}network namespace"),
                Err(e) if errno_is_privilege(e) => {
                    log_notice_errno!(
                        e,
                        "PrivateNetwork=yes is configured, but network namespace setup not permitted, proceeding without"
                    );
                }
                Err(e) => step!(EXIT_NETWORK, Err(e), "Failed to set up network namespacing"),
            }
        } else if context.network_namespace_path.is_some() {
            refuse!(
                EXIT_NETWORK,
                Errno::EOPNOTSUPP,
                "NetworkNamespacePath= is not supported, refusing."
            );
        } else {
            log_notice!(
                "PrivateNetwork=yes is configured, but the kernel does not support or we lack privileges for network namespace, proceeding without."
            );
        }
    }

    if exec_needs_ipc_namespace(context)
        && is_due(params, libc::CLONE_NEWIPC)
        && let Some(storage) = s
            .runtime
            .shared
            .as_ref()
            .and_then(|s| s.ipcns_storage_socket.as_ref())
    {
        if namespace_type_supported(NamespaceType::Ipc) {
            match setup_shareable_ns(storage, libc::CLONE_NEWIPC) {
                Ok(_) => log_debug!("Set up {delegated}IPC namespace"),
                Err(e) if errno_is_privilege(e) => {
                    log_warning_errno!(
                        e,
                        "PrivateIPC=yes is configured, but IPC namespace setup failed, ignoring"
                    );
                }
                Err(e) => step!(EXIT_NAMESPACE, Err(e), "Failed to set up IPC namespacing"),
            }
        } else if context.ipc_namespace_path.is_some() {
            refuse!(
                EXIT_NAMESPACE,
                Errno::EOPNOTSUPP,
                "IPCNamespacePath= is not supported, refusing."
            );
        } else {
            log_warning!(
                "PrivateIPC=yes is configured, but the kernel does not support IPC namespaces, ignoring."
            );
        }
    }

    if s.needs_sandboxing
        && exec_needs_cgroup_namespace(context)
        && is_due(params, libc::CLONE_NEWCGROUP)
    {
        step!(
            EXIT_NAMESPACE,
            unshare(libc::CLONE_NEWCGROUP),
            "Failed to set up cgroup namespacing"
        );
        log_debug!("Set up {delegated}cgroup namespace");
    }

    // Before the mounts, so that /proc/ shows the processes of this namespace.
    if s.needs_sandboxing
        && exec_needs_pid_namespace(context, Some(params))
        && is_due(params, libc::CLONE_NEWPID)
    {
        if params.pidref_transport_fd.is_none() {
            refuse!(
                EXIT_NAMESPACE,
                Errno::ENOTCONN,
                "PidRef socket is not set up."
            );
        }
        // Known to work if we had the capability before the user namespace. What we have in that one
        // does not tell anything.
        if !have_cap_sys_admin || delegate {
            let can = step!(
                EXIT_NAMESPACE,
                can_mount_proc(),
                "Failed to detect if /proc/ can be remounted"
            );
            if !can {
                refuse!(
                    EXIT_NAMESPACE,
                    Errno::EPERM,
                    "PrivatePIDs=yes is configured, but /proc/ cannot be re-mounted due to lack of privileges, refusing."
                );
            }
        }
        let keep = setup_private_pids(params, s.mountfsd_link.is_some());
        s.keep_parent_fd = step!(EXIT_NAMESPACE, keep, "Failed to set up pid namespace");
        log_debug!("Set up {delegated}pid namespace");
    }

    if exec_needs_mount_namespace(context, Some(params)) && is_due(params, libc::CLONE_NEWNS) {
        if let Err((e, path)) = apply_mount_namespace(s, params, (ids.uid, ids.gid)) {
            let path = path.map(|p| format!(": {p}")).unwrap_or_default();
            step!(
                EXIT_NAMESPACE,
                Err(e),
                "Failed to set up mount namespacing{path}"
            );
        }
        log_debug!("Set up {delegated}mount namespace");
    }

    if s.needs_sandboxing && is_due(params, libc::CLONE_NEWUTS) && apply_protect_hostname(context)?
    {
        log_debug!("Set up {delegated}UTS namespace");
    }
    Ok(())
}

fn set_memory_thp(thp: ExecMemoryThp) -> Result {
    const PR_THP_DISABLE_EXCEPT_ADVISED: u64 = 1 << 1;
    let (disable, flags) = match thp {
        ExecMemoryThp::Inherit => return Ok(()),
        ExecMemoryThp::Disable => (1, 0),
        ExecMemoryThp::Madvise => (1, PR_THP_DISABLE_EXCEPT_ADVISED),
        ExecMemoryThp::System => (0, 0),
    };
    match prctl_safe(libc::PR_SET_THP_DISABLE, disable, flags, 0, 0) {
        Err(Errno::EINVAL) => Err(Errno::EOPNOTSUPP),
        r => r.map(drop),
    }
}

/// Units that stay in the process group of the manager do not get the console, for whatever reason.
fn exec_context_shall_confirm_spawn(context: &ExecContext) -> bool {
    !confirm_spawn_disabled() && !context.same_pgrp
}

fn exec_context_named_iofds(c: &ExecContext, p: &ExecParameters) -> Result<NamedIoFds> {
    let wanted = [
        c.std_input == ExecInput::NamedFd,
        c.std_output == ExecOutput::NamedFd,
        c.std_error == ExecOutput::NamedFd,
    ];
    let mut named = [None; 3];
    // The sockets come first in the list.
    for (raw, name) in p.fds.iter().zip(&p.fd_names).take(p.n_socket_fds) {
        for i in 0..3 {
            if wanted[i] && named[i].is_none() && exec_context_fdname(c, i) == Some(name) {
                named[i] = Some(*raw);
                // Only the outputs can share one.
                if i == 0 {
                    break;
                }
            }
        }
    }
    let complete = (0..3).all(|i| !wanted[i] || named[i].is_some());
    if complete {
        Ok(named)
    } else {
        Err(Errno::ENOENT)
    }
}

/// What is written to the descriptor tells the manager what it means if it is closed next: a
/// successful execve(), or an exit.
fn exec_fd_mark_hot(p: &ExecParameters, hot: bool) -> Result {
    let Some(exec_fd) = p.exec_fd else {
        return Ok(());
    };
    // SAFETY: only for this call.
    nix::unistd::write(unsafe { fd(exec_fd) }, &[hot as u8])
        .map(drop)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to mark exec_fd as {}",
                if hot { "hot" } else { "cold" }
            )
        })
}

fn send_handoff_timestamp(p: &ExecParameters) -> Result {
    let Some(handoff_timestamp_fd) = p.handoff_timestamp_fd else {
        return Ok(());
    };
    let dt = DualTimestamp::now();
    let mut message = [0; 16];
    message[..8].copy_from_slice(&dt.realtime.to_ne_bytes());
    message[8..].copy_from_slice(&dt.monotonic.to_ne_bytes());
    // SAFETY: only for this call.
    nix::unistd::write(unsafe { fd(handoff_timestamp_fd) }, &message)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Failed to send handoff timestamp"))
}

/// Prepares the terminal for us, as opposed to exec_context_tty_reset(), which cleans up after
/// others.
fn prepare_terminal(context: &ExecContext, p: &ExecParameters) {
    let may_be_tty = context.std_output == ExecOutput::Tty
        || (context.std_output == ExecOutput::Inherit && context.std_input.is_terminal())
        || context.std_output == ExecOutput::NamedFd
        || p.stdout_fd.is_some();
    if !may_be_tty {
        return;
    }

    // Decided by the environment of the unit, not by ours.
    let use_ansi = exec_context_shall_ansi_seq_reset(context);

    // Held until the size is known, since a reset by somebody else could disturb that.
    let _lock;
    if context.tty_reset {
        _lock = lock_dev_console()
            .map_err(|e| log_debug_errno!(e, "Failed to lock /dev/console, ignoring"));
        let flags = if use_ansi {
            TerminalResetFlags::FORCE_ANSI_SEQ
        } else {
            TerminalResetFlags::AVOID_ANSI_SEQ
        };
        let _ = terminal_reset_defensive(terminal_util::STDOUT, flags);
    }
    let _ = exec_context_apply_tty_size(context, terminal_util::STDIN, terminal_util::STDOUT, None);

    if use_ansi && let Ok(seq) = osc_context_open_service(p.unit_id.as_deref(), p.invocation_id) {
        osc_context_print(&seq);
    }
}

fn setup_term_environment(context: &ExecContext, env: &mut Vec<String>) -> Result {
    if strv_env_get(env, "TERM").is_some() || !context.has_tty() {
        return Ok(());
    }

    if let Some(tty_path) = exec_context_tty_path(context) {
        if tty_is_console(tty_path) && getppid().as_raw() == 1 {
            // PID 1 has it from the container manager, the kernel command line or the terminal, and
            // if not there is no use in trying again.
            if let Some(term) = getenv("TERM") {
                strv_env_assign(env, "TERM", Some(&term))?;
                for i in ["COLORTERM", "NO_COLOR"] {
                    if let Some(s) = getenv(i) {
                        strv_env_assign(env, i, Some(&s))?;
                    }
                }
                return Ok(());
            }
        } else {
            let name = skip_dev_prefix(tty_path);
            if in_charset(name, ALPHANUMERICAL) {
                let key = format!("systemd.tty.term.{name}");
                match proc_cmdline_get_key(&key, ProcCmdlineFlags::empty()) {
                    Ok(Some(term)) => return strv_env_assign(env, "TERM", Some(&term)).map(drop),
                    Ok(None) => {}
                    Err(e) => {
                        log_debug_errno!(e, "Failed to read '{key}' from kernel cmdline, ignoring");
                    }
                }
            }
            if let Ok(term) = query_term_for_tty(tty_path) {
                return strv_env_assign(env, "TERM", Some(&term)).map(drop);
            }
        }
    }

    // The fallback is known everywhere. The real thing had no colors, but what is there in its place
    // today has, and some programs need to be told.
    strv_env_replace(env, "COLORTERM=truecolor")?;
    strv_env_replace(env, &format!("TERM={FALLBACK_TERM}")).map(drop)
}

/// struct sched_attr
#[repr(C)]
#[derive(Default)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
    sched_util_min: u32,
    sched_util_max: u32,
}

fn setup_cpu_scheduling(context: &ExecContext) -> Result {
    let attr = SchedAttr {
        size: size_of::<SchedAttr>() as u32,
        sched_policy: context.cpu_sched_policy as u32,
        sched_priority: context.cpu_sched_priority as u32,
        sched_flags: if context.cpu_sched_reset_on_fork {
            libc::SCHED_FLAG_RESET_ON_FORK as u64
        } else {
            0
        },
        ..Default::default()
    };
    // SAFETY: the structure carries its size.
    let mut r =
        Errno::result(unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw const attr, 0) })
            .map(drop);
    if r == Err(Errno::EPERM) && !context.cpu_sched_reset_on_fork {
        // RestrictRealtime= of an outer manager refuses this call altogether, but the older one only
        // for real-time policies.
        // SAFETY: plain integers, for which 0 is valid.
        let mut param: libc::sched_param = unsafe { std::mem::zeroed() };
        param.sched_priority = context.cpu_sched_priority;
        // SAFETY: the pointer refers to a live object.
        r = Errno::result(unsafe { libc::sched_setscheduler(0, context.cpu_sched_policy, &param) })
            .map(drop);
    }
    if r == Err(Errno::EINVAL) && !sched_policy_supported(context.cpu_sched_policy) {
        let policy =
            sched_policy_to_string_alloc(context.cpu_sched_policy).unwrap_or_else(|_| "n/a".into());
        log_warning_errno_field!(
            Errno::EINVAL,
            "CPU scheduling policy {policy} is not supported, proceeding without."
        );
        return Ok(());
    }
    r
}

fn set_cpu_affinity(context: &ExecContext) -> Step {
    let converted;
    let cpu_set = if context.cpu_affinity_from_numa {
        converted = step!(
            EXIT_CPUAFFINITY,
            exec_context_cpu_affinity_from_numa(context),
            "Failed to derive CPU affinity mask from NUMA mask"
        );
        &converted
    } else {
        &context.cpu_set
    };
    // SAFETY: the length is that of the mask, which the kernel accepts in any size.
    let r = Errno::result(unsafe {
        libc::sched_setaffinity(0, cpu_set.allocated(), cpu_set.words().as_ptr().cast())
    });
    step!(EXIT_CPUAFFINITY, r, "Failed to set up CPU affinity");
    Ok(())
}

/// What the kernel knows about this process, and that is not about security.
fn apply_process_settings(context: &ExecContext) -> Step {
    if context.oom_score_adjust_set {
        match set_oom_score_adjust(context.oom_score_adjust) {
            Err(e) if errno_is_privilege(e) => {
                log_debug_errno!(
                    e,
                    "Failed to adjust OOM setting, assuming containerized execution, ignoring"
                );
            }
            r => step!(EXIT_OOM_ADJUST, r, "Failed to adjust OOM setting"),
        }
    }
    if context.coredump_filter_set {
        match set_coredump_filter(context.coredump_filter) {
            Err(e) if errno_is_privilege(e) => {
                log_debug_errno!(e, "Failed to adjust coredump_filter, ignoring");
            }
            r => step!(EXIT_LIMITS, r, "Failed to adjust coredump_filter"),
        }
    }
    if context.cpu_sched_set {
        step!(
            EXIT_SETSCHEDULER,
            setup_cpu_scheduling(context),
            "Failed to set up CPU scheduling"
        );
    }
    // After sched_setattr(), which resets it.
    if context.nice_set {
        step!(
            EXIT_NICE,
            setpriority_closest(context.nice),
            "Failed to set up process scheduling priority (nice level)"
        );
    }
    if context.cpu_affinity_from_numa || context.cpu_set.is_set() {
        set_cpu_affinity(context)?;
    }
    if numa_policy_get_type(&context.numa_policy).is_some() {
        match apply_numa_policy(&context.numa_policy) {
            Err(Errno::ENOSYS) => {
                log_debug_errno_field!(Errno::ENOSYS, "NUMA support not available, ignoring.");
            }
            Err(e) if errno_is_not_supported(e) => {
                log_warning_errno_field!(e, "NUMA policy not supported by kernel, ignoring.");
            }
            r => step!(EXIT_NUMA_POLICY, r, "Failed to set NUMA memory policy"),
        }
    }
    if context.ioprio_is_set {
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        // SAFETY: plain system call.
        let r =
            unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, context.ioprio) };
        step!(
            EXIT_IOPRIO,
            Errno::result(r),
            "Failed to set up IO scheduling priority"
        );
    }
    if context.timer_slack_nsec != NSEC_INFINITY {
        let r = prctl_safe(libc::PR_SET_TIMERSLACK, context.timer_slack_nsec, 0, 0, 0);
        step!(EXIT_TIMERSLACK, r, "Failed to set up timer slack");
    }
    if context.personality != PERSONALITY_INVALID {
        step!(
            EXIT_PERSONALITY,
            safe_personality(context.personality),
            "Failed to set up execution domain (personality)"
        );
    }
    if let Some(ksm) = context.memory_ksm {
        const PR_SET_MEMORY_MERGE: libc::c_int = 67;
        match prctl_safe(PR_SET_MEMORY_MERGE, ksm as u64, 0, 0, 0) {
            Err(e) if errno_is_not_supported(e) => {
                log_debug_errno_field!(e, "KSM support not available, ignoring.");
            }
            r => {
                step!(EXIT_KSM, r, "Failed to set KSM");
            }
        }
    }
    match set_memory_thp(context.memory_thp) {
        Err(Errno::EOPNOTSUPP) => {
            log_debug_errno_field!(
                Errno::EOPNOTSUPP,
                "Setting MemoryTHP={} is not supported, ignoring.",
                context.memory_thp
            );
        }
        r => step!(
            EXIT_MEMORY_THP,
            r,
            "Failed to set MemoryTHP={}",
            context.memory_thp
        ),
    }
    Ok(())
}

/// Finds out who the program shall run as. The names are only looked up if there is one, since the
/// user database may depend on a service that waits for us.
fn acquire_user(
    command: &ExecCommand,
    context: &ExecContext,
    params: &ExecParameters,
    runtime: &ExecRuntime,
) -> Step<(User, u32, u32)> {
    let mut user = User::default();
    let (mut uid, mut gid) = (UID_INVALID, GID_INVALID);

    if exec_context_get_effective_private_users(context) == PrivateUsers::Managed {
        log_debug!("Running with a managed user namespace, not initializing UIDs/GIDs.");
        return Ok((user, uid, gid));
    }

    if let Some(creds) = runtime
        .dynamic_creds
        .as_ref()
        .filter(|_| context.dynamic_user)
    {
        // Our NSS module would ask the manager about users we are about to make.
        set_env("SYSTEMD_NSS_DYNAMIC_BYPASS", Some("1"));

        (uid, gid) = match dynamic_creds_realize(creds, &compile_suggested_paths(context, params)) {
            Err(Errno::EILSEQ) => refuse!(
                EXIT_USER,
                Errno::EOPNOTSUPP,
                "Failed to update dynamic user credentials: User or group with specified name already exists."
            ),
            r => step!(EXIT_USER, r, "Failed to update dynamic user credentials"),
        };
        if !uid_is_valid(uid) {
            refuse!(
                EXIT_USER,
                Errno::ESRCH,
                "UID validation failed for \"{uid}\"."
            );
        }
        if !gid_is_valid(gid) {
            refuse!(
                EXIT_USER,
                Errno::ESRCH,
                "GID validation failed for \"{gid}\"."
            );
        }
        user.name = creds.user.as_ref().map(|u| u.name.clone());
        return Ok((user, uid, gid));
    }

    user.name = context.user.clone();
    if user.name.is_none()
        && (context.pam_name.is_some() || command.flags.contains(ExecCommandFlags::VIA_SHELL))
    {
        user.name = Some(getusername_malloc());
    }

    // Unless the errno would be confusing.
    let tame = |e| {
        if errno_is_bad_account(e) {
            Errno::EINVAL
        } else {
            e
        }
    };
    if let Some(name) = &user.name {
        // A session shall have the shell that the database says even for root.
        let mut flags = UserCredsFlags::CLEAN;
        if context.set_login_environment == Some(true) || context.pam_name.is_some() {
            flags |= UserCredsFlags::PREFER_NSS;
        }
        let creds = get_user_creds(name, flags).map_err(|e| {
            log_error_errno_field!(
                e,
                "Failed to determine credentials for user '{name}': {}",
                strerror_user(e)
            );
            Failure {
                exit_status: EXIT_USER,
                error: tame(e),
            }
        })?;
        (uid, gid) = (creds.uid, creds.gid);
        user = User {
            name: creds.username,
            home: creds.home,
            shell: creds.shell,
        };
    }
    if let Some(group) = &context.group {
        let (_, id) = get_group_creds(group, UserCredsFlags::empty()).map_err(|e| {
            log_error_errno_field!(
                e,
                "Failed to determine credentials for group '{group}': {}",
                strerror_group(e)
            );
            Failure {
                exit_status: EXIT_GROUP,
                error: tame(e),
            }
        })?;
        gid = id;
    }
    Ok((user, uid, gid))
}

/// The journal looks up our cgroup to know which unit we are, so this comes before connecting to
/// it.
fn enter_cgroup(
    context: &ExecContext,
    params: &ExecParameters,
    cgroup_context: &CGroupContext,
    needs_sandboxing: bool,
) -> Step {
    let Some(cgroup_path) = &params.cgroup_path else {
        return Ok(());
    };
    let (subcgroup, has_subgroup) =
        exec_params_get_cgroup_path(params, cgroup_context, cgroup_path);
    if has_subgroup {
        step!(
            EXIT_SUCCESS,
            cg_create(&subcgroup),
            "Failed to create subcgroup '{subcgroup}'"
        );
    }

    // The root of a cgroup namespace is the cgroup we are in when it is made, and that shall not be
    // the subgroup, except for control processes, which must not be in the main one.
    let stay_above = needs_sandboxing
        && exec_needs_cgroup_namespace(context)
        && !exec_params_needs_control_subcgroup(params);
    let target = if stay_above { cgroup_path } else { &subcgroup };
    match cg_attach(target, 0) {
        Err(Errno::EUCLEAN) => refuse!(
            field: EXIT_CGROUP,
            Errno::EUCLEAN,
            "Failed to attach process to cgroup '{target}', because the cgroup or one of its parents or siblings is in the threaded mode."
        ),
        r => step!(EXIT_CGROUP, r, "Failed to attach to cgroup {target}"),
    }
    Ok(())
}

/// Delegation makes the user of the service the owner of the cgroup, and the pressure files have to
/// be writable for him to be notified.
fn delegate_cgroup(
    context: &ExecContext,
    params: &ExecParameters,
    cgroup_context: &CGroupContext,
    (uid, gid): (u32, u32),
    needs_sandboxing: bool,
) -> Step<PressurePaths> {
    let mut pressure_path = PressurePaths::default();
    let Some(cgroup_path) = &params.cgroup_path else {
        return Ok(pressure_path);
    };

    if params.flags.contains(ExecFlags::CGROUP_DELEGATE) {
        step!(
            EXIT_CGROUP,
            cg_set_access(cgroup_path, uid, gid),
            "Failed to adjust control group access"
        );
        if let (p, true) = exec_params_get_cgroup_path(params, cgroup_context, cgroup_path) {
            step!(
                EXIT_CGROUP,
                cg_set_access_recursive(&p, uid, gid),
                "Failed to adjust control subgroup access"
            );
        }
    }

    if !is_pressure_supported().unwrap_or(false) {
        return Ok(pressure_path);
    }
    for t in PressureResource::ALL {
        let slot = &mut pressure_path[*t as usize];
        if cgroup_context_want_pressure(cgroup_context, *t) {
            let file = format!("{t}.pressure");
            let path = cg_get_path(cgroup_path, Some(&file));
            if let Err(e) = chmod_and_chown(&path, 0o644, uid, gid) {
                let level = if e == Errno::ENOENT || errno_is_privilege(e) {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_full_errno!(level, e, "Failed to adjust ownership of '{path}', ignoring");
                continue;
            }
            // From here on the path is needed as the service sees it.
            *slot = Some(
                if needs_sandboxing && exec_needs_cgroup_namespace(context) {
                    cg_get_path("/", Some(&file))
                } else {
                    path
                },
            );
        } else if cgroup_context.pressure[*t as usize].watch == Some(CGroupPressureWatch::No) {
            *slot = Some(NO_PRESSURE.to_owned());
        }
    }
    Ok(pressure_path)
}

/// Sets securebits, no_new_privs and everything that restricts system calls, in the order in which
/// each step can still do what it has to.
fn apply_late_restrictions(
    context: &ExecContext,
    params: &ExecParameters,
    saved_bset: Option<u64>,
) -> Step {
    // Reading them needs no privileges, so do not write them without need. The effective set, which
    // the capability is added to, is computed anew by execve().
    if prctl_safe(libc::PR_GET_SECUREBITS, 0, 0, 0, 0) != Ok(context.secure_bits) {
        if let Err(e) = capability_gain_cap_setpcap() {
            refuse!(
                field: EXIT_CAPABILITIES,
                e,
                "Failed to gain CAP_SETPCAP for setting secure bits"
            );
        }
        step!(
            EXIT_SECUREBITS,
            prctl_safe(libc::PR_SET_SECUREBITS, context.secure_bits as u64, 0, 0, 0),
            "Failed to set process secure bits"
        );
    }

    if context_has_no_new_privileges(context) {
        step!(
            EXIT_NO_NEW_PRIVILEGES,
            proc_set_nnp(),
            "Failed to disable new privileges"
        );
    }

    let c = context;
    step!(
        EXIT_ADDRESS_FAMILIES,
        apply_address_families(c),
        "Failed to restrict address families"
    );
    step!(
        EXIT_SECCOMP,
        apply_memory_deny_write_execute(c),
        "Failed to disable writing to executable memory"
    );
    step!(
        EXIT_SECCOMP,
        apply_restrict_realtime(c),
        "Failed to apply realtime restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_restrict_suid_sgid(c),
        "Failed to apply SUID/SGID restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_restrict_namespaces(c),
        "Failed to apply namespace restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_protect_sysctl(c),
        "Failed to apply sysctl restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_protect_kernel_modules(c),
        "Failed to apply module loading restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_protect_kernel_logs(c),
        "Failed to apply kernel log restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_protect_clock(c),
        "Failed to apply clock restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_private_devices(c),
        "Failed to set up private devices"
    );
    step!(
        EXIT_SECCOMP,
        apply_syscall_archs(c),
        "Failed to apply syscall architecture restrictions"
    );
    step!(
        EXIT_SECCOMP,
        apply_lock_personality(c),
        "Failed to lock personalities"
    );
    step!(
        EXIT_SECCOMP,
        apply_syscall_log(c),
        "Failed to apply system call log filters"
    );
    step!(
        EXIT_BPF,
        apply_restrict_filesystems(c, params),
        "Failed to restrict filesystems"
    );
    // As close to execve() as possible, since it applies to our own calls, too.
    step!(
        EXIT_SECCOMP,
        apply_syscall_filter(c, params),
        "Failed to apply system call filters"
    );

    // Give up what was only kept to load the filters.
    let Some(saved_bset) = saved_bset else {
        return Ok(());
    };
    if !cap_test_all(saved_bset) {
        step!(
            EXIT_CAPABILITIES,
            capability_bounding_set_drop(saved_bset, false),
            "Failed to drop bset capabilities"
        );
    }
    for (cap, name) in [
        (CAP_SYS_ADMIN, "CAP_SYS_ADMIN"),
        (CAP_SETPCAP, "CAP_SETPCAP"),
    ] {
        if saved_bset & (1 << cap) == 0 {
            step!(EXIT_USER, drop_capability(cap), "Failed to drop {name}");
        }
    }
    step!(
        EXIT_USER,
        prctl_safe(libc::PR_SET_KEEPCAPS, 0, 0, 0, 0),
        "Failed to drop keep capabilities flag"
    );
    Ok(())
}

/// Replaces the variables, and wraps everything in a call of the shell if there is one.
fn build_command_line(
    command: &ExecCommand,
    env: &[String],
    shell: Option<&str>,
) -> Step<Vec<String>> {
    let mut argv = command.argv[shell.is_some() as usize..].to_vec();

    if !argv.is_empty() && !command.flags.contains(ExecCommandFlags::NO_ENV_EXPAND) {
        let replaced = step!(
            EXIT_MEMORY,
            replace_env_argv(&argv, env),
            "Failed to replace environment variables"
        );
        argv = replaced.value;
        if !replaced.unset.is_empty() {
            log_warning!(
                "Referenced but unset environment variable evaluates to an empty string: {}",
                replaced.unset.join(", ")
            );
        }
        if !replaced.bad.is_empty() {
            log_warning!(
                "Invalid environment variable name evaluates to an empty string: {}",
                replaced.bad.join(", ")
            );
        }
    }

    let Some(shell) = shell else { return Ok(argv) };
    let login = if command.argv[0].starts_with('-') {
        "-"
    } else {
        ""
    };
    let mut via_shell = vec![format!("{login}{shell}")];
    if !argv.is_empty() {
        via_shell.push("-c".into());
        via_shell.push(argv.join(" "));
    }
    Ok(via_shell)
}

/// What exec_invoke() returns if it returns without an error to report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Somebody at the console said so.
    Skipped,
    /// The manager will ignore this.
    IgnoredFailure(i32),
}

/// Only returns if the program is not executed.
#[expect(
    clippy::too_many_lines,
    reason = "the order of the steps is what matters here, and is easier to compare with upstream's in one function"
)]
pub fn exec_invoke(invocation: ExecInvocation) -> Step<Outcome> {
    let ExecInvocation {
        mut context,
        command,
        mut params,
        mut runtime,
        cgroup_context,
    } = invocation;
    let params = &mut params;

    // An empty argv[] is trouble for many programs.
    if command.path.is_empty() || command.argv.is_empty() {
        refuse!(EXIT_EXEC, Errno::EINVAL, "Invalid command line arguments.");
    }
    rename_process_from_path(&command.path);

    let saved = (getuid().as_raw(), getgid().as_raw());
    let unit_id = params.unit_id.clone().unwrap_or_default();

    let mut socket_fd = None;
    if context.std_input == ExecInput::Socket
        || context.std_output == ExecOutput::Socket
        || context.std_error == ExecOutput::Socket
    {
        if params.n_socket_fds != 1 {
            refuse!(
                EXIT_SUCCESS,
                Errno::EINVAL,
                "Expected exactly one socket, got {}.",
                params.n_socket_fds
            );
        }
        socket_fd = Some(params.fds.remove(0));
        params.fd_names.remove(0);
        params.n_socket_fds = 0;
    }

    let named_iofds = step!(
        EXIT_FDS,
        exec_context_named_iofds(&context, params),
        "Failed to load a named file descriptor"
    );

    // Those the manager ignores or handles, execve() resets the rest.
    let _ = default_signals(&SIGNALS_CRASH_HANDLER);
    let _ = default_signals(&SIGNALS_IGNORE);
    if context.ignore_sigpipe {
        let _ = ignore_signals(&[libc::SIGPIPE]);
    }
    step!(
        EXIT_SIGNAL_MASK,
        reset_signal_mask(),
        "Failed to set process signal mask"
    );

    if let Some(idle_pipe) = &mut params.idle_pipe {
        do_idle_pipe_dance(idle_pipe);
    }

    // Early, so that a manager that executes itself again meanwhile can bind its sockets. This
    // includes those of the log, which opens them for each message from now on.
    log_forget_fds();
    log_set_open_when_needed(true);
    log_settle_target();
    closelog();

    step!(
        EXIT_FDS,
        collect_open_file_fds(params),
        "Failed to get OpenFile= file descriptors"
    );

    let mut keep_fds = params.fds.clone();
    let shifted = [
        add_shifted_fd(&mut keep_fds, &mut params.exec_fd),
        add_shifted_fd(&mut keep_fds, &mut params.handoff_timestamp_fd),
        add_shifted_fd(&mut keep_fds, &mut params.bpf_restrict_fs_map_fd),
        add_shifted_fd(&mut keep_fds, &mut params.root_directory_fd),
    ];
    for r in shifted {
        step!(EXIT_FDS, r, "Failed to collect shifted fd");
    }
    step!(
        EXIT_FDS,
        close_remaining_fds(params, &runtime, socket_fd, &keep_fds),
        "Failed to close unwanted file descriptors"
    );

    if !context.same_pgrp {
        step!(
            EXIT_SETSID,
            nix::unistd::setsid(),
            "Failed to create new process session"
        );
    }

    // Gets rid of whatever used the terminal before. No ID, since there is no context to be closed.
    exec_context_tty_reset(&context, Some(params), Id128::NULL);

    if params.shall_confirm_spawn && exec_context_shall_confirm_spawn(&context) {
        let cmdline = quote_command_line(&command.argv, ShellEscapeFlags::EMPTY);
        match ask_for_confirmation(&context, params, &cmdline) {
            Confirm::Execute => {}
            Confirm::PretendSuccess => return Ok(Outcome::Skipped),
            Confirm::PretendFailure => {
                refuse!(
                    EXIT_CONFIRM,
                    Errno::ECANCELED,
                    "Execution cancelled by the user."
                )
            }
        }
    }

    // For the modules of NSS and PAM: nss-resolve does nothing when it is resolved that is started.
    set_env("SYSTEMD_ACTIVATION_UNIT", Some(&unit_id));
    let scope = params.runtime_scope.unwrap_or(RuntimeScope::System);
    set_env("SYSTEMD_ACTIVATION_SCOPE", Some(scope.as_str()));

    let (mut user, uid, gid) = acquire_user(&command, &context, params, &runtime)?;
    let mut ids = Ids {
        uid,
        gid,
        outside_uid: UID_INVALID,
        outside_gid: GID_INVALID,
    };

    let private_users = exec_context_get_effective_private_users(&context);
    let mut gids = Vec::new();
    if private_users != PrivateUsers::Managed {
        gids = step!(
            EXIT_GROUP,
            get_supplementary_groups(&context, user.name.as_deref(), gid),
            "Failed to determine supplementary groups"
        );
        step!(
            EXIT_USER,
            send_user_lookup(&unit_id, params.user_lookup_fd, uid, gid),
            "Failed to send user credentials to PID1"
        );
        close_opt(&mut params.user_lookup_fd);
    }

    step!(
        EXIT_CHDIR,
        acquire_home(&context, &mut user.home),
        "Failed to determine $HOME for the invoking user"
    );

    // Programs do not expect it of their standard input and output.
    if let Some(socket_fd) = socket_fd {
        // SAFETY: only for this call.
        let _ = fd_nonblock(unsafe { fd(socket_fd) }, false);
    }

    let needs_sandboxing = params.flags.contains(ExecFlags::APPLY_SANDBOXING)
        && !command.flags.contains(ExecCommandFlags::FULLY_PRIVILEGED);

    enter_cgroup(&context, params, &cgroup_context, needs_sandboxing)?;

    if let Some(shared) = &runtime.shared {
        if let (Some(path), Some(storage)) =
            (&context.user_namespace_path, &shared.userns_storage_socket)
        {
            let r = open_shareable_ns_path(storage, path, libc::CLONE_NEWUSER);
            step!(
                EXIT_NAMESPACE,
                r,
                "Failed to open user namespace path {path}"
            );
        }
        if let (Some(path), Some(storage)) = (
            &context.network_namespace_path,
            &shared.netns_storage_socket,
        ) {
            let r = open_shareable_ns_path(storage, path, libc::CLONE_NEWNET);
            step!(
                EXIT_NETWORK,
                r,
                "Failed to open network namespace path {path}"
            );
        }
        if let (Some(path), Some(storage)) =
            (&context.ipc_namespace_path, &shared.ipcns_storage_socket)
        {
            let r = open_shareable_ns_path(storage, path, libc::CLONE_NEWIPC);
            step!(
                EXIT_NAMESPACE,
                r,
                "Failed to open IPC namespace path {path}"
            );
        }
    }

    step!(
        EXIT_STDIN,
        setup_input(&context, params, socket_fd, &named_iofds),
        "Failed to set up standard input"
    );
    let fname = step!(
        EXIT_STDOUT,
        path_extract_filename(&command.path),
        "Failed to extract filename from path {}",
        command.path
    );
    let mut journal_stream = None;
    let mut output = |fileno| {
        setup_output(
            &context,
            params,
            fileno,
            socket_fd,
            &named_iofds,
            &fname,
            uid,
            gid,
            &mut journal_stream,
        )
    };
    step!(
        EXIT_STDOUT,
        output(STDOUT),
        "Failed to set up standard output"
    );
    step!(
        EXIT_STDERR,
        output(STDERR),
        "Failed to set up standard error output"
    );

    prepare_terminal(&context, params);

    apply_process_settings(&context)?;

    if let Some(utmp_id) = &context.utmp_id {
        let own_name;
        let mut utmp_user = user.name.as_deref();
        if utmp_user.is_none() && context.utmp_mode == ExecUtmpMode::User {
            own_name = uid_to_name(if uid_is_valid(uid) { uid } else { saved.0 });
            utmp_user = Some(&own_name);
        }
        let line = context
            .tty_path
            .as_deref()
            .map(|p| path_startswith(p, "/dev/").unwrap_or(p));
        let ut_type = match context.utmp_mode {
            ExecUtmpMode::Init => libc::INIT_PROCESS,
            ExecUtmpMode::Login => libc::LOGIN_PROCESS,
            ExecUtmpMode::User => libc::USER_PROCESS,
        };
        // SAFETY: always succeeds.
        let sid = unsafe { libc::getsid(0) };
        let _ = utmp_put_init_process(utmp_id, getpid_cached(), sid, line, ut_type, utmp_user);
    }

    // A terminal that was passed in stays with whoever it belongs to.
    if uid_is_valid(uid)
        && params.stdin_fd.is_none()
        && context.std_input.is_terminal()
        && exec_context_tty_path(&context).is_some()
    {
        step!(
            EXIT_STDIN,
            chown_terminal(terminal_util::STDIN, uid),
            "Failed to change ownership of terminal"
        );
    }

    let pressure_path = delegate_cgroup(
        &context,
        params,
        &cgroup_context,
        (uid, gid),
        needs_sandboxing,
    )?;

    // In the user namespace that nsresourced will give us we may lack the privileges to talk to
    // these, so connect now.
    let (mut mountfsd_link, mut nsresource_link) = (None, None);
    if needs_sandboxing && private_users == PrivateUsers::Managed {
        mountfsd_link = Some(step!(
            EXIT_SUCCESS,
            mountfsd_connect(),
            "Failed to connect to mountfsd"
        ));
        nsresource_link = Some(step!(
            EXIT_SUCCESS,
            nsresource_connect(),
            "Failed to connect to nsresourced"
        ));
    }

    let needs_mount_namespace = exec_needs_mount_namespace(&context, Some(params));

    for dt in ExecDirectoryType::ALL {
        let r = setup_exec_directory(&mut context, params, (uid, gid), *dt, needs_mount_namespace);
        step!(
            exec_directory_exit_status(*dt),
            r,
            "Failed to set up special execution directory in {}",
            params.prefix[*dt as usize].as_deref().unwrap_or_default()
        );
    }

    step!(
        EXIT_CREDENTIALS,
        exec_setup_credentials(&context, Some(&cgroup_context), params, uid, gid),
        "Failed to set up credentials"
    );

    let our_env = match build_environment(
        &context,
        params,
        &cgroup_context,
        &user,
        journal_stream,
        &pressure_path,
        needs_sandboxing,
    ) {
        Ok(env) => env,
        Err(_) => refuse!(field: EXIT_MEMORY, Errno::ENOMEM, "Out of memory."),
    };
    let pass_env = build_pass_environment(&context);
    // Between the default, which is in the parameters, and what the unit sets itself.
    let search_path = if context.exec_search_path.is_empty() {
        Vec::new()
    } else {
        vec![format!("PATH={}", context.exec_search_path.join(":"))]
    };
    let mut accum_env = strv_env_merge(&[
        &params.environment,
        &our_env,
        &search_path,
        &pass_env,
        &context.environment,
        &params.files_env,
    ]);
    strv_env_clean(&mut accum_env);

    // SAFETY: always succeeds.
    unsafe { libc::umask(context.umask) };

    step!(
        EXIT_MEMORY,
        setup_term_environment(&context, &mut accum_env),
        "Failed to construct $TERM"
    );
    step!(
        EXIT_KEYRING,
        setup_keyring(&context, params, uid, gid),
        "Failed to set up kernel keyring"
    );

    let needs_setuid = needs_sandboxing && !command.flags.contains(ExecCommandFlags::NO_SETUID);
    let mut capability_ambient_set = context.capability_ambient_set;

    // Asked before there is a user namespace.
    let have_cap_sys_admin = have_effective_cap(CAP_SYS_ADMIN).unwrap_or(false);
    // While /sys/ is still that of the host.
    let use_selinux = needs_sandboxing && mac_selinux_use();
    let use_smack = needs_sandboxing && mac_smack_use();
    let use_apparmor = needs_sandboxing && mac_apparmor_use();

    // The limits come before PAM, so that pam_limits has the last word.
    if needs_sandboxing && let Err((e, resource)) = setrlimit_closest_all(&context.rlimit) {
        let name = rlimit_to_string(resource).unwrap_or_default();
        step!(
            EXIT_LIMITS,
            Err(e),
            "Failed to adjust resource limit RLIMIT_{name}"
        );
    }

    let mut gids_after_pam = Vec::new();
    if let Some(name) = user
        .name
        .as_deref()
        .filter(|_| needs_setuid && context.pam_name.is_some())
    {
        let setup = PamSetup {
            context: &context,
            cgroup_context: &cgroup_context,
            params,
            user: name,
            uid,
            gid,
            needs_sandboxing,
        };
        step!(
            EXIT_PAM,
            setup.run(&mut accum_env),
            "Failed to set up PAM session"
        );

        // Modules may have added to these.
        capability_ambient_set |= step!(
            EXIT_CAPABILITIES,
            capability_get_ambient(),
            "Failed to query ambient caps"
        );
        gids_after_pam = step!(
            EXIT_GROUP,
            getgroups_alloc(),
            "Failed to obtain groups after setting up PAM"
        );
    }

    // A bpffs for tokens has to be opened in the user namespace, configured outside, and mounted
    // inside again.
    let bpffs = if context.private_bpf != PrivateBPF::No {
        Some(step!(
            EXIT_BPF,
            bpffs_prepare(&context),
            "Failed to mount bpffs in bpffs_prepare()"
        ))
    } else {
        None
    };

    let with_path = |path: Option<String>| path.map(|p| format!(": {p}")).unwrap_or_default();
    let mut rootfs = match pin_rootfs(&context, params) {
        Ok(rootfs) => rootfs,
        Err((e, path)) => {
            step!(
                EXIT_NAMESPACE,
                Err(e),
                "Failed to open service's root fs{}",
                with_path(path)
            )
        }
    };
    if let Err((e, path)) = setup_ephemeral(&runtime, &mut rootfs) {
        step!(
            EXIT_NAMESPACE,
            Err(e),
            "Failed to make ephemeral copy of service's root fs{}",
            with_path(path)
        );
    }

    // From here on nothing is loaded anymore, since we are going to see other files. So what images
    // and their signatures need has to be there before, but only then: loading takes time.
    if context.root_image.is_some()
        || context.root_mstack.is_some()
        || !context.mount_images.is_empty()
        || !context.extension_images.is_empty()
    {
        let _ = dlopen_cryptsetup(LOG_DEBUG);
    }
    let _ = sd_dissect::crypto_util::dlopen_libcrypto(LOG_DEBUG);
    block_dlopen();

    let mut userns_set_up = false;
    if needs_sandboxing && !have_cap_sys_admin && exec_needs_cap_sys_admin(&context, params) {
        // Without privileges the user namespace has to be the first, since the others need it.
        let has_userns = runtime
            .shared
            .as_ref()
            .is_some_and(|s| s.userns_storage_socket.is_some());
        if context.user_namespace_path.is_some() && has_userns {
            refuse!(
                EXIT_USER,
                Errno::EPERM,
                "UserNamespacePath= is configured, but user namespace setup not permitted"
            );
        }
        let pu = if private_users == PrivateUsers::No {
            PrivateUsers::OnlySelf
        } else {
            private_users
        };
        // The kernel does not permit setgroups() then.
        match setup_private_users(nsresource_link.as_mut(), pu, saved, &mut ids, false) {
            Ok(_) => {
                userns_set_up = true;
                log_debug!("Set up unprivileged user namespace");
            }
            Err(e) if context.private_users != PrivateUsers::No => {
                step!(
                    EXIT_USER,
                    Err(e),
                    "Failed to set up user namespacing for unprivileged user"
                );
            }
            // Let what was asked for fail by itself.
            Err(e) => {
                log_notice_errno!(
                    e,
                    "Failed to set up user namespacing for unprivileged user, ignoring"
                );
            }
        }
    }

    let mut sandbox = Sandbox {
        context: &context,
        runtime: &runtime,
        rootfs,
        pressure_path: &pressure_path,
        needs_sandboxing,
        have_cap_sys_admin,
        bpffs,
        mountfsd_link,
        keep_parent_fd: None,
    };
    setup_delegated_namespaces(&mut sandbox, params, false, &ids)?;

    // After the device nodes were made, which shall belong to root.
    if needs_setuid {
        let gids_to_enforce = merge_gid_lists(&gids, &gids_after_pam);
        step!(
            EXIT_GROUP,
            enforce_groups(ids.gid, &gids_to_enforce),
            "Changing group credentials failed"
        );
    }

    // With privileges the user namespace comes after the others, since mounts that are copied into
    // another one are locked there.
    let userns_storage = runtime
        .shared
        .as_ref()
        .and_then(|s| s.userns_storage_socket.as_ref());
    if let (true, true, Some(storage)) = (
        needs_sandboxing,
        context.user_namespace_path.is_some(),
        userns_storage,
    ) {
        if !namespace_type_supported(NamespaceType::User) {
            refuse!(
                EXIT_USER,
                Errno::EOPNOTSUPP,
                "UserNamespacePath= is not supported, refusing."
            );
        }
        match setup_shareable_ns(storage, libc::CLONE_NEWUSER) {
            Err(e) if errno_is_privilege(e) => refuse!(
                field: EXIT_USER,
                e,
                "UserNamespacePath= is configured, but user namespace setup not permitted, refusing."
            ),
            r => step!(EXIT_USER, r, "Failed to set up user namespacing"),
        };
        log_debug!("Set up existing user namespace");
    } else if needs_sandboxing && !userns_set_up {
        let allow_setgroups = private_users == PrivateUsers::Full;
        let r = setup_private_users(
            nsresource_link.as_mut(),
            private_users,
            saved,
            &mut ids,
            allow_setgroups,
        );
        if step!(EXIT_USER, r, "Failed to set up user namespacing") {
            log_debug!("Set up privileged user namespace");
        }
    }

    // Only known now if nsresourced chose them.
    if params.user_lookup_fd.is_some() {
        step!(
            EXIT_USER,
            send_user_lookup(
                &unit_id,
                params.user_lookup_fd,
                ids.outside_uid,
                ids.outside_gid
            ),
            "Failed to send user credentials to PID1"
        );
        close_opt(&mut params.user_lookup_fd);
    }

    setup_delegated_namespaces(&mut sandbox, params, true, &ids)?;

    // Lets go of the root file system, the bpffs helper, and the parent that keeps the connections.
    drop(nsresource_link);
    drop(sandbox);

    if needs_sandboxing && exec_needs_cgroup_namespace(&context) && params.cgroup_path.is_some() {
        // Now the namespace has the right root, and the path is relative to that.
        attach_to_subcgroup(&cgroup_context, params, "").map_err(|error| Failure {
            exit_status: EXIT_CGROUP,
            error,
        })?;
    }

    let mut path = command.path.as_str();
    let via_shell = command.flags.contains(ExecCommandFlags::VIA_SHELL);
    if via_shell {
        match user
            .shell
            .as_deref()
            .filter(|s| !shell_is_placeholder(Some(s)))
        {
            Some(shell) => path = shell,
            None => {
                log_debug!(
                    "Shell prefixing requested for user without default shell, using /bin/sh: {}",
                    user.name.as_deref().unwrap_or("n/a")
                );
                debug_assert_eq!(path, PATH_BSHELL, "what the manager sets for @");
            }
        }
    }

    let search_path =
        (!context.exec_search_path.is_empty()).then_some(context.exec_search_path.as_slice());
    let (executable, executable_fd) = match find_executable_full(path, None, search_path, false) {
        Ok(found) => found,
        Err(e) => {
            log_struct_errno!(
                LOG_NOTICE,
                e,
                ["MESSAGE_ID" => sd_basic::sd_messages::SD_MESSAGE_SPAWN_FAILED, "EXECUTABLE" => path],
                "Unable to locate executable '{path}'"
            );
            if e != Errno::ENOMEM && command.flags.contains(ExecCommandFlags::IGNORE_FAILURE) {
                return Ok(Outcome::IgnoredFailure(EXIT_EXEC));
            }
            return Err(Failure {
                exit_status: EXIT_EXEC,
                error: e,
            });
        }
    };
    let mut executable_raw = Some(executable_fd.into_raw_fd());
    step!(
        EXIT_FDS,
        add_shifted_fd(&mut keep_fds, &mut executable_raw),
        "Failed to collect shifted fd"
    );
    // SAFETY: it is not closed before we execute it.
    let executable_fd = executable_raw.map(|raw| unsafe { fd(raw) });

    let selinux_context_net = if use_selinux && params.selinux_context_net {
        exec_context_from_net(&context, params, socket_fd, &executable)?
    } else {
        None
    };

    // The second round of closing, for what PAM modules left behind. What stays open is exec_fd and
    // the like, which execve() closes.
    close_opt(&mut socket_fd);
    runtime.ephemeral_storage_socket = None;
    runtime.shared = None;
    runtime.dynamic_creds = None;
    close_opt(&mut params.stdin_fd);
    close_opt(&mut params.stdout_fd);
    close_opt(&mut params.stderr_fd);

    // SAFETY: what is still used is in the list. The others were left behind.
    let r = unsafe { close_all_fds(&keep_fds) }
        // SAFETY: they are for the program, and nobody here knows their numbers from elsewhere.
        .and_then(|()| unsafe { pack_fds(&mut params.fds) })
        .and_then(|()| flag_fds(&params.fds, params.n_socket_fds, context.non_blocking));
    step!(EXIT_FDS, r, "Failed to adjust passed file descriptors");

    // The bounding set to go back to after the filters are loaded.
    let mut saved_bset = None;
    if needs_sandboxing {
        if context.restrict_realtime && context.rlimit[libc::RLIMIT_RTPRIO as usize].is_none() {
            let zero = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            step!(
                EXIT_LIMITS,
                sd_basic::rlimit_util::setrlimit(libc::RLIMIT_RTPRIO, &zero),
                "Failed to adjust RLIMIT_RTPRIO resource limit"
            );
        }

        // While we still have CAP_MAC_ADMIN.
        if let (true, Some(executable_fd)) = (use_smack, executable_fd)
            && let Err(e) = setup_smack(&context, params, executable_fd)
            && !context.smack_process_label_ignore
        {
            step!(
                EXIT_SMACK_PROCESS_LABEL,
                Err(e),
                "Failed to set SMACK process label"
            );
        }

        let mut bset = context.capability_bounding_set;

        // Keep what is needed to load the filters after changing the user, if they permit to give it
        // up then.
        if needs_setuid
            && uid_is_valid(ids.uid)
            && context_has_seccomp(&context)
            && seccomp_allows_drop_privileges(&context)
        {
            step!(
                EXIT_USER,
                prctl_safe(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0),
                "Failed to enable keep capabilities flag"
            );
            saved_bset = Some(bset);
            bset |= 1 << CAP_SYS_ADMIN | 1 << CAP_SETPCAP;
        }

        if !cap_test_all(bset) {
            step!(
                EXIT_CAPABILITIES,
                capability_bounding_set_drop(bset, false),
                "Failed to drop capabilities"
            );
        }

        // setresuid() clears these. They can be raised again after that if they are in the
        // inheritable set, which is what this does. But the user might not change at all.
        if capability_ambient_set != 0 {
            step!(
                EXIT_CAPABILITIES,
                capability_ambient_set_apply(capability_ambient_set, true),
                "Failed to apply ambient capabilities (before UID change)"
            );
        }
    }

    step!(
        EXIT_CHROOT,
        apply_root_directory(&context, params, &runtime, needs_mount_namespace),
        "Chrooting to the requested root directory failed"
    );

    if needs_setuid && uid_is_valid(ids.uid) {
        step!(
            EXIT_USER,
            enforce_user(&context, ids.uid, capability_ambient_set),
            "Failed to change UID to {}",
            ids.uid
        );
        if saved_bset.is_some() {
            if capability_ambient_set & (1 << CAP_SETUID) == 0 {
                step!(
                    EXIT_USER,
                    drop_capability(CAP_SETUID),
                    "Failed to drop CAP_SETUID"
                );
            }
            step!(
                EXIT_USER,
                keep_capability(CAP_SYS_ADMIN),
                "Failed to keep CAP_SYS_ADMIN"
            );
            step!(
                EXIT_USER,
                keep_capability(CAP_SETPCAP),
                "Failed to keep CAP_SETPCAP"
            );
        }
        if capability_ambient_set != 0 {
            step!(
                EXIT_CAPABILITIES,
                capability_ambient_set_apply(capability_ambient_set, false),
                "Failed to apply ambient capabilities (after UID change)"
            );
        }
    }

    // As the user, who may be the only one with access. And not before the namespaces are complete,
    // since the directory could be a way out of them.
    step!(
        EXIT_CHDIR,
        apply_working_directory(&context, params, &runtime, user.home.as_deref(), &accum_env),
        "Changing to the requested working directory failed"
    );

    if needs_sandboxing {
        // Before the filters for system calls, which may forbid this.
        if let Some(label) = selinux_context_net
            .as_deref()
            .or(context.selinux_context.as_deref())
            .filter(|_| use_selinux)
        {
            apply_selinux_context(&context, label)?;
        }
        if let Some(profile) = context.apparmor_profile.as_deref().filter(|_| use_apparmor) {
            let r = change_onexec(profile);
            if r.is_err() && !context.apparmor_profile_ignore {
                step!(
                    EXIT_APPARMOR_PROFILE,
                    r,
                    "Failed to prepare AppArmor profile change to {profile}"
                );
            }
        }
        apply_late_restrictions(&context, params, saved_bset)?;
    }

    let final_argv = build_command_line(&command, &accum_env, via_shell.then_some(path))?;
    // Not before, since the command line may use them.
    if !context.unset_environment.is_empty() {
        accum_env = strv_env_delete(&accum_env, &[&context.unset_environment]);
    }

    log_command_line(params, "Executing", &executable, &final_argv);

    let exec_failure = |error| Failure {
        exit_status: EXIT_EXEC,
        error,
    };
    exec_fd_mark_hot(params, true).map_err(exec_failure)?;
    if let Err(e) = send_handoff_timestamp(params) {
        let _ = exec_fd_mark_hot(params, false);
        return Err(exec_failure(e));
    }

    let e = fexecve_or_execve(executable_fd, &executable, &final_argv, &accum_env);

    let _ = exec_fd_mark_hot(params, false);
    Err(exec_failure(log_error_errno!(
        e,
        "Failed to execute {executable}"
    )))
}

#[cfg(test)]
#[path = "tests/exec_invoke.rs"]
mod tests;
