//! `src/coredump/coredump-context.c`: what is known about a crashed process, and its form as fields of a
//! journal entry.

use std::fmt::{Display, Write as _};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use nix::dir::Dir;
use nix::fcntl::{OFlag, openat, readlinkat};
use nix::sys::stat::Mode;
use sd_basic::cgroup_util::{
    cg_pid_get_slice, cg_pidref_get_owner_uid, cg_pidref_get_path_shifted, cg_pidref_get_session,
    cg_pidref_get_unit, cg_pidref_get_user_unit,
};
use sd_basic::errno::{errno_is_not_supported, errno_of};
use sd_basic::fileio::read_full_file;
use sd_basic::hostname_setup::{GetHostnameFlags, pidref_gethostname_full};
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::namespace_util::{NamespaceType, namespace_get_leader, pidref_in_same_namespace};
use sd_basic::parse_util::{parse_fd, parse_pid, safe_atoi, safe_atou, safe_atou64};
use sd_basic::pidfd_util::{
    PIDFD_INFO_COREDUMP, PIDFD_INFO_COREDUMP_CODE, PIDFD_INFO_COREDUMP_SIGNAL, PIDFD_THREAD,
    pidfd_get_info,
};
use sd_basic::pidref::{
    PidRef, pidref_acquire_pidfd_id, pidref_equal, pidref_is_set, pidref_set_pid_full,
    pidref_set_pidfd_consume, pidref_set_pidstr, pidref_verify,
};
use sd_basic::process_util::{
    ProcessCmdlineFlags, get_process_cwd, get_process_environ, get_process_exe, get_process_root,
    pidref_from_same_root_fs, pidref_get_cmdline, pidref_get_comm, procfs_file,
    procfs_get_stat_flags,
};
use sd_basic::rlimit_util::pid_getrlimit;
use sd_basic::sd_messages::SD_MESSAGE_COREDUMP;
use sd_basic::signal_util::{parse_signo, signal_to_string, signal_valid};
use sd_basic::socket_util::getpeerpidref;
use sd_basic::special::{SPECIAL_INIT_SCOPE, SPECIAL_JOURNALD_SERVICE};
use sd_basic::time::{USEC_PER_SEC, Usec, parse_time};
use sd_basic::user_util::{parse_gid, parse_uid};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_notice, log_warning, log_warning_errno,
    string_table,
};
use sd_shared::log_error_synthetic;

pub const SUID_DUMP_USER: u32 = 1;
const SUID_DUMP_SAFE: u32 = 2;

pub const PIDFD_COREDUMPED: u32 = 1 << 0;
const PIDFD_COREDUMP_SKIP: u32 = 1 << 1;
const PIDFD_COREDUMP_USER: u32 = 1 << 2;

const PF_DUMPCORE: u64 = 0x200;

const UID_INVALID: libc::uid_t = libc::uid_t::MAX;
const GID_INVALID: libc::gid_t = libc::gid_t::MAX;

string_table! {
    /// The first ones are what the kernel passes as arguments, in the order of our pattern in
    /// `/proc/sys/kernel/core_pattern`, see core(5). The others are read from `/proc/`.
    enum MetadataField {
        /// `%P`: as seen in the initial PID namespace
        ArgvPid = "COREDUMP_PID=",
        /// `%u`
        ArgvUid = "COREDUMP_UID=",
        /// `%g`
        ArgvGid = "COREDUMP_GID=",
        /// `%s`
        ArgvSignal = "COREDUMP_SIGNAL=",
        /// `%t`: in seconds, while it is passed on in microseconds
        ArgvTimestamp = "COREDUMP_TIMESTAMP=",
        /// `%c`: soft limit for the size of the core file
        ArgvRlimit = "COREDUMP_RLIMIT=",
        /// `%h`. This and the following were added later and may be missing.
        ArgvHostname = "COREDUMP_HOSTNAME=",
        /// `%d`
        ArgvDumpable = "COREDUMP_DUMPABLE=",
        /// `%F`, since Linux 6.16
        ArgvPidfd = "COREDUMP_BY_PIDFD=",
        /// `%I`: the thread that crashed, as seen in the initial PID namespace
        ArgvTid = "COREDUMP_TID=",
        Comm = "COREDUMP_COMM=",
        Exe = "COREDUMP_EXE=",
        Unit = "COREDUMP_UNIT=",
        ProcAuxv = "COREDUMP_PROC_AUXV=",
        ThreadName = "COREDUMP_THREAD_NAME=",
        /// `si_code`, since Linux 7.1
        Code = "COREDUMP_CODE=",
    }
}

const ARGV_REQUIRED: usize = MetadataField::ArgvHostname as usize;
const ARGV_MAX: usize = MetadataField::Comm as usize;

/// Fields as `NAME=value`.
pub type Iovw = Vec<Vec<u8>>;

pub fn iovw_put_string_field(iovw: &mut Iovw, field: &str, value: impl AsRef<[u8]>) {
    iovw.push([field.as_bytes(), value.as_ref()].concat());
}

fn put(iovw: &mut Iovw, field: MetadataField, value: impl Display) {
    iovw_put_string_field(iovw, field.as_str(), value.to_string());
}

pub fn iovw_replace_string_field(iovw: &mut Iovw, field: &str, value: &str) {
    let new = format!("{field}{value}").into_bytes();
    match iovw.iter_mut().find(|v| v.starts_with(field.as_bytes())) {
        Some(v) => *v = new,
        None => iovw.push(new),
    }
}

#[derive(Default)]
pub struct CoredumpContext {
    pub pidref: PidRef,
    pub uid: libc::uid_t,
    pub gid: libc::gid_t,
    pub signo: i32,
    code: i32,
    pub timestamp: Usec,
    pub rlimit: u64,
    pub hostname: Option<String>,
    /// The contents of `/proc/sys/fs/suid_dumpable` for a process that is marked as not dumpable, see
    /// PR_SET_DUMPABLE(2const).
    pub dumpable: u32,
    pub tidref: PidRef,
    pub comm: String,
    pub exe: Option<String>,
    unit: Option<String>,
    pub auxv: Option<Vec<u8>>,
    pub thread_name: Option<String>,
    pub got_pidfd: bool,
    /// `None` before the kernel was asked.
    got_code: Option<bool>,
    pub same_pidns: bool,
    pub input_fd: Option<OwnedFd>,
    pub mount_tree_fd: Option<OwnedFd>,
    pub iovw: Iovw,
}

pub fn coredump_context_new() -> CoredumpContext {
    CoredumpContext {
        uid: UID_INVALID,
        gid: GID_INVALID,
        ..Default::default()
    }
}

pub fn coredump_context_is_pid1(context: &CoredumpContext) -> bool {
    context.pidref.pid == 1 || context.unit.as_deref() == Some(SPECIAL_INIT_SCOPE)
}

pub fn coredump_context_is_journald(context: &CoredumpContext) -> bool {
    context.unit.as_deref() == Some(SPECIAL_JOURNALD_SERVICE)
}

/// Joins `/proc/PID/fd/` and `/proc/PID/fdinfo/`:
///
/// ```text
/// 0:/dev/pts/23
/// pos:    0
/// flags:  0100002
///
/// 1:/dev/pts/23
/// ```
fn compose_open_fds(pid: libc::pid_t) -> Result<String> {
    let mut dir = Dir::open(
        procfs_file(pid, "fd").as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let entries: Vec<_> = dir.iter().collect::<std::result::Result<_, _>>()?;
    let fdinfo_fd = openat(
        &dir,
        "../fdinfo",
        OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_PATH,
        Mode::empty(),
    )?;

    let mut stream = String::new();
    let mut fddelim = "";
    for entry in entries {
        let name = entry.file_name();
        if name.to_bytes().starts_with(b".") {
            continue;
        }
        let fdname = readlinkat(&dir, name)?;
        let _ = writeln!(
            stream,
            "{fddelim}{}:{}",
            name.to_string_lossy(),
            fdname.to_string_lossy()
        );
        fddelim = "\n";

        let flags = OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_RDONLY;
        let Ok(fd) = openat(&fdinfo_fd, name, flags, Mode::empty()) else {
            continue;
        };
        let fdinfo = std::io::read_to_string(std::fs::File::from(fd)).map_err(|e| errno_of(&e))?;
        for line in fdinfo.lines() {
            let _ = writeln!(stream, "{line}");
        }
    }
    Ok(stream)
}

/// The command line of the process that made the mount namespace, usually the container manager. `None` if the
/// process is not in a container.
fn get_process_container_parent_cmdline(pid: &PidRef) -> Result<Option<String>> {
    if pidref_from_same_root_fs(Some(pid), Some(&PidRef::from_pid(1)))? {
        return Ok(None);
    }
    let container_pid = namespace_get_leader(pid, NamespaceType::Mount)?;
    pidref_get_cmdline(&container_pid, None, ProcessCmdlineFlags::QUOTE_POSIX).map(Some)
}

/// The kernel passes `si_signo` through the core pattern, but `si_code` can only be asked for.
fn coredump_context_read_code(context: &mut CoredumpContext) {
    if !context.got_pidfd || context.got_code.is_some() {
        return;
    }
    let Some(fd) = context.pidref.pidfd() else {
        return;
    };

    match pidfd_get_info(fd, PIDFD_INFO_COREDUMP) {
        Err(e) => {
            context.got_code = Some(false);
            if errno_is_not_supported(e) {
                log_debug_errno!(e, "PIDFD_INFO_COREDUMP not supported, ignoring");
            } else {
                log_debug_errno!(e, "Failed to get pidfd coredump info, ignoring");
            }
        }
        Ok(info) => {
            let got_code = info.mask & PIDFD_INFO_COREDUMP_CODE != 0;
            if got_code {
                context.code = info.coredump_code as i32;
            }
            context.got_code = Some(got_code);
        }
    }
}

/// Collects the fields to send, which is only done once.
pub fn coredump_context_build_iovw(context: &mut CoredumpContext) -> Result {
    if !context.iovw.is_empty() {
        return Ok(());
    }

    let mut iovw = Iovw::new();
    let pidref = &context.pidref;
    let pid = pidref.pid;

    put(&mut iovw, MetadataField::ArgvPid, pid);
    if context.got_pidfd {
        // The number of the descriptor would mean nothing to others.
        put(&mut iovw, MetadataField::ArgvPidfd, 1);
        if pidref_acquire_pidfd_id(pidref).is_ok() {
            iovw_put_string_field(
                &mut iovw,
                "COREDUMP_PIDFDID=",
                pidref.fd_id.get().to_string(),
            );
        }
    }
    put(&mut iovw, MetadataField::ArgvUid, context.uid);
    put(&mut iovw, MetadataField::ArgvGid, context.gid);
    if signal_valid(context.signo) {
        put(&mut iovw, MetadataField::ArgvSignal, context.signo);
        iovw_put_string_field(
            &mut iovw,
            "COREDUMP_SIGNAL_NAME=SIG",
            signal_to_string(context.signo),
        );
        if context.got_code == Some(true) {
            put(&mut iovw, MetadataField::Code, context.code);
        }
    }
    put(&mut iovw, MetadataField::ArgvTimestamp, context.timestamp);
    put(&mut iovw, MetadataField::ArgvRlimit, context.rlimit);
    if let Some(hostname) = &context.hostname {
        put(&mut iovw, MetadataField::ArgvHostname, hostname);
    }
    put(&mut iovw, MetadataField::ArgvDumpable, context.dumpable);
    put(&mut iovw, MetadataField::Comm, &context.comm);
    if pidref_is_set(&context.tidref) {
        put(&mut iovw, MetadataField::ArgvTid, context.tidref.pid);
    }
    if let Some(thread_name) = &context.thread_name {
        put(&mut iovw, MetadataField::ThreadName, thread_name);
    }
    if let Some(exe) = &context.exe {
        put(&mut iovw, MetadataField::Exe, exe);
    }
    put(
        &mut iovw,
        MetadataField::Unit,
        context.unit.as_deref().unwrap_or_default(),
    );

    let mut optional = |field: &str, value: Result<Vec<u8>>| {
        if let Ok(value) = value {
            iovw_put_string_field(&mut iovw, field, value);
        }
    };
    optional(
        "COREDUMP_USER_UNIT=",
        cg_pidref_get_user_unit(pidref).map(String::into_bytes),
    );
    optional(
        "COREDUMP_SESSION=",
        cg_pidref_get_session(pidref).map(String::into_bytes),
    );
    optional(
        "COREDUMP_OWNER_UID=",
        cg_pidref_get_owner_uid(pidref).map(|uid| uid.to_string().into_bytes()),
    );
    optional(
        "COREDUMP_SLICE=",
        cg_pid_get_slice(pid).map(String::into_bytes),
    );
    optional(
        "COREDUMP_CMDLINE=",
        pidref_get_cmdline(pidref, None, ProcessCmdlineFlags::QUOTE_POSIX).map(String::into_bytes),
    );
    optional(
        "COREDUMP_CGROUP=",
        cg_pidref_get_path_shifted(pidref, None).map(String::into_bytes),
    );
    optional(
        "COREDUMP_OPEN_FDS=",
        compose_open_fds(pid).map(String::into_bytes),
    );
    for (field, name) in [
        ("COREDUMP_PROC_STATUS=", "status"),
        ("COREDUMP_PROC_MAPS=", "maps"),
        ("COREDUMP_PROC_LIMITS=", "limits"),
        ("COREDUMP_PROC_CGROUP=", "cgroup"),
        ("COREDUMP_PROC_MOUNTINFO=", "mountinfo"),
    ] {
        optional(field, read_full_file(&procfs_file(pid, name)));
    }
    // The core file has this as well, in a note, see elf(5).
    if let Some(auxv) = &context.auxv {
        optional(MetadataField::ProcAuxv.as_str(), Ok(auxv.clone()));
    }
    optional(
        "COREDUMP_CWD=",
        get_process_cwd(pid).map(String::into_bytes),
    );
    if let Ok(root) = get_process_root(pid) {
        // Then it may be in a container with a root file system of its own.
        let proc_self_root_is_slash = root == "/";
        optional("COREDUMP_ROOT=", Ok(root.into_bytes()));
        if proc_self_root_is_slash
            && let Ok(Some(cmdline)) = get_process_container_parent_cmdline(pidref)
        {
            optional("COREDUMP_CONTAINER_CMDLINE=", Ok(cmdline.into_bytes()));
        }
    }
    optional(
        "COREDUMP_ENVIRON=",
        get_process_environ(pid).map(String::into_bytes),
    );

    iovw_put_string_field(&mut iovw, "PRIORITY=", libc::LOG_CRIT.to_string());
    iovw_put_string_field(&mut iovw, "MESSAGE_ID=", SD_MESSAGE_COREDUMP);

    // What was read from /proc/ is only about this process if it still exists.
    pidref_verify(pidref).map_err(|e| log_error_errno!(e, "PIDFD validation failed"))?;
    context.iovw = iovw;
    Ok(())
}

fn coredump_context_check_pidns(context: &mut CoredumpContext) {
    context.same_pidns = pidref_in_same_namespace(None, Some(&context.pidref), NamespaceType::Pid)
        .unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to check pidns of crashing process, ignoring");
            true
        });
}

fn coredump_context_parse_from_procfs(context: &mut CoredumpContext) -> Result {
    let pid = context.pidref.pid;
    context.comm =
        pidref_get_comm(&context.pidref).map_err(|e| log_error_errno!(e, "Failed to get COMM"))?;

    if pidref_is_set(&context.tidref) {
        match pidref_get_comm(&context.tidref) {
            Ok(comm) => context.thread_name = Some(comm),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to get comm for thread {}, ignoring",
                    context.tidref.pid
                );
            }
        }
    }
    match get_process_exe(pid) {
        Ok(exe) => context.exe = Some(exe),
        Err(e) => drop(log_warning_errno!(e, "Failed to get EXE, ignoring")),
    }
    match cg_pidref_get_unit(&context.pidref) {
        Ok(unit) => context.unit = Some(unit),
        Err(e) => drop(log_warning_errno!(e, "Failed to get unit, ignoring")),
    }
    match read_full_file(&procfs_file(pid, "auxv")) {
        Ok(auxv) => context.auxv = Some(auxv),
        Err(e) => drop(log_warning_errno!(e, "Failed to get auxv, ignoring")),
    }

    coredump_context_read_code(context);

    pidref_verify(&context.pidref).map_err(|e| log_error_errno!(e, "PIDFD validation failed"))?;
    Ok(())
}

fn context_parse_one(
    context: &mut CoredumpContext,
    meta: MetadataField,
    from_argv: bool,
    value: &[u8],
) -> Result {
    let s = &*String::from_utf8_lossy(value);
    match meta {
        MetadataField::ArgvPid => {
            // Kept even without a pidfd, to know whether the core is to be forwarded to a container.
            let pidref = pidref_set_pidstr(s)
                .map_err(|e| log_error_errno!(e, "Failed to initialize pidref from pid {s}"))?;
            if !pidref_is_set(&context.pidref) {
                context.pidref = pidref;
            } else if !pidref_equal(&context.pidref, &pidref) {
                return Err(log_error_synthetic!(
                    Errno::ESTALE,
                    "Received conflicting pid: {s}"
                ));
            }
        }
        MetadataField::ArgvUid => {
            context.uid =
                parse_uid(s).map_err(|e| log_error_errno!(e, "Failed to parse UID \"{s}\""))?;
        }
        MetadataField::ArgvGid => {
            context.gid =
                parse_gid(s).map_err(|e| log_error_errno!(e, "Failed to parse GID \"{s}\""))?;
        }
        MetadataField::ArgvSignal => match parse_signo(s) {
            Ok(signo) => context.signo = signo,
            Err(e) => drop(log_warning_errno!(
                e,
                "Failed to parse signal number \"{s}\", ignoring"
            )),
        },
        MetadataField::ArgvTimestamp => {
            match parse_time(s, if from_argv { USEC_PER_SEC } else { 1 }) {
                Ok(timestamp) => context.timestamp = timestamp,
                Err(e) => drop(log_warning_errno!(
                    e,
                    "Failed to parse timestamp \"{s}\", ignoring"
                )),
            }
        }
        MetadataField::ArgvRlimit => match safe_atou64(s) {
            Ok(rlimit) => context.rlimit = rlimit,
            Err(e) => drop(log_warning_errno!(
                e,
                "Failed to parse resource limit \"{s}\", ignoring"
            )),
        },
        MetadataField::ArgvHostname => {
            if hostname_is_valid(s, ValidHostnameFlags::empty()) {
                context.hostname = Some(s.to_owned());
            } else {
                log_warning!("Received coredump with an invalid hostname, ignoring: {s}");
            }
        }
        MetadataField::ArgvDumpable => {
            context.dumpable = safe_atou(s)
                .map_err(|e| log_error_errno!(e, "Failed to parse dumpable field \"{s}\""))?;
            if context.dumpable > SUID_DUMP_SAFE {
                log_notice!("Got unexpected %d/dumpable value {}.", context.dumpable);
            }
        }
        MetadataField::ArgvPidfd if !from_argv => {
            if s != "1" {
                return Err(log_error_synthetic!(
                    Errno::EBADMSG,
                    "Received unexpected pidfd field: {s}"
                ));
            }
            if !pidref_is_set(&context.pidref) || !context.got_pidfd {
                return Err(log_error_synthetic!(
                    Errno::EBADMSG,
                    "Received unexpected pidfd field without pidfd."
                ));
            }
        }
        // Empty if the kernel does not know %F.
        MetadataField::ArgvPidfd if s.is_empty() => {}
        MetadataField::ArgvPidfd => {
            let fd =
                parse_fd(s).map_err(|e| log_error_errno!(e, "Failed to parse pidfd \"{s}\""))?;
            // SAFETY: the kernel opened the descriptor for us.
            let pidref =
                pidref_set_pidfd_consume(unsafe { OwnedFd::from_raw_fd(fd) }).map_err(|e| {
                    log_error_errno!(e, "Failed to initialize pidref from pidfd \"{s}\"")
                })?;
            if pidref_is_set(&context.pidref) && !pidref_equal(&context.pidref, &pidref) {
                return Err(log_error_synthetic!(
                    Errno::ESTALE,
                    "Received conflicting pidfd: {s}"
                ));
            }
            context.pidref = pidref;
            context.got_pidfd = true;
        }
        MetadataField::ArgvTid => {
            match parse_pid(s).and_then(|tid| pidref_set_pid_full(tid, PIDFD_THREAD)) {
                Ok(tidref) => context.tidref = tidref,
                Err(e) => drop(log_warning_errno!(
                    e,
                    "Failed to parse TID \"{s}\", ignoring"
                )),
            }
        }
        MetadataField::Comm => context.comm = s.to_owned(),
        MetadataField::Exe => context.exe = Some(s.to_owned()),
        MetadataField::Unit => context.unit = Some(s.to_owned()),
        MetadataField::ThreadName => context.thread_name = Some(s.to_owned()),
        // Negative ones are for signals that a process sent, see bits/siginfo-consts.h.
        MetadataField::Code => match safe_atoi(s) {
            Ok(code) => {
                context.code = code;
                context.got_code = Some(true);
            }
            Err(e) => drop(log_warning_errno!(
                e,
                "Failed to parse code \"{s}\", ignoring"
            )),
        },
        MetadataField::ProcAuxv => context.auxv = Some(value.to_vec()),
    }
    Ok(())
}

/// Parses the fields that came in through the socket.
pub fn coredump_context_parse_iovw(context: &mut CoredumpContext) -> Result {
    let mut have = [false; MetadataField::COUNT];
    let iovw = std::mem::take(&mut context.iovw);
    let r = iovw.iter().try_for_each(|iovec| {
        let Some((i, p)) = MetadataField::ALL
            .iter()
            .find_map(|i| Some((*i, iovec.strip_prefix(i.as_str().as_bytes())?)))
        else {
            return Ok(());
        };
        let s = i.as_str();
        if i != MetadataField::ProcAuxv && p.contains(&0) {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "{s}= field contains NUL character."
            ));
        }
        if std::mem::replace(&mut have[i as usize], true) {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Message contains duplicated field: {s}"
            ));
        }
        context_parse_one(context, i, false, p)
    });
    context.iovw = iovw;
    r?;

    // Not more than what the first version that could send cores to containers passed: we may be called by an
    // older one from the outside.
    use MetadataField::{
        ArgvGid, ArgvHostname, ArgvPid, ArgvRlimit, ArgvSignal, ArgvTimestamp, ArgvUid, Comm,
    };
    for i in [
        ArgvPid,
        ArgvUid,
        ArgvGid,
        ArgvSignal,
        ArgvTimestamp,
        ArgvRlimit,
        ArgvHostname,
        Comm,
    ] {
        if !have[i as usize] {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Mandatory argument {} not received on socket.",
                i.as_str()
            ));
        }
    }

    coredump_context_check_pidns(context);
    Ok(())
}

/// Further arguments than those that are known are ignored.
pub fn coredump_context_parse_from_argv(context: &mut CoredumpContext, argv: &[String]) -> Result {
    if argv.len() < ARGV_REQUIRED {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not enough arguments passed by the kernel ({}, expected between {ARGV_REQUIRED} and {ARGV_MAX}).",
            argv.len()
        ));
    }
    for (i, arg) in MetadataField::ALL[..ARGV_MAX].iter().zip(argv) {
        context_parse_one(context, *i, true, arg.as_bytes())?;
    }
    coredump_context_check_pidns(context);
    coredump_context_parse_from_procfs(context)
}

/// The thread that has `PF_DUMPCORE` set.
fn get_crashing_tid(pid: libc::pid_t) -> Result<PidRef> {
    let p = procfs_file(pid, "task");
    let dir = std::fs::read_dir(&p).map_err(|e| match errno_of(&e) {
        Errno::ENOENT => Errno::ESRCH,
        e => e,
    })?;
    for entry in dir {
        let name = entry
            .map_err(|e| errno_of(&e))?
            .file_name()
            .to_string_lossy()
            .into_owned();
        let Ok(tid) = parse_pid(&name) else { continue };
        let q = format!("{p}/{name}/stat");
        match procfs_get_stat_flags(&q) {
            Err(e) => drop(log_debug_errno!(e, "Failed to read '{q}', ignoring")),
            Ok(flags) if flags & PF_DUMPCORE != 0 => return pidref_set_pid_full(tid, PIDFD_THREAD),
            Ok(_) => {}
        }
    }
    Err(Errno::ESRCH)
}

/// Asks the kernel about the process at the other end of the coredump socket.
pub fn coredump_context_parse_from_peer(context: &mut CoredumpContext) -> Result {
    let input_fd = context.input_fd.as_ref().ok_or(Errno::EBADF)?;
    context.pidref = getpeerpidref(input_fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to get peer pidref"))?;
    let pid = context.pidref.pid;
    let Some(pidfd) = context.pidref.pidfd() else {
        return Err(log_error_synthetic!(
            Errno::ENOMEDIUM,
            "We do not have pidfd of the crashed process."
        ));
    };

    let info = pidfd_get_info(pidfd, PIDFD_INFO_COREDUMP)
        .map_err(|e| log_error_errno!(e, "ioctl(PIDFD_GET_INFO) failed"))?;
    let mask = PIDFD_INFO_COREDUMP | PIDFD_INFO_COREDUMP_SIGNAL;
    if info.mask & mask != mask {
        return Err(log_error_synthetic!(
            Errno::ENODATA,
            "Failed to get coredump information by ioctl(PIDFD_GET_INFO)."
        ));
    }
    if info.coredump_mask & PIDFD_COREDUMPED == 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The process [{pid}] did not crash."
        ));
    }
    if info.coredump_mask & PIDFD_COREDUMP_SKIP != 0 {
        return Err(log_error_synthetic!(
            Errno::ENODATA,
            "Coredump generation for process [{pid}] is skipped."
        ));
    }

    context.got_pidfd = true;
    context.uid = info.ruid;
    context.gid = info.rgid;
    context.dumpable = if info.coredump_mask & PIDFD_COREDUMP_USER != 0 {
        SUID_DUMP_USER
    } else {
        SUID_DUMP_SAFE
    };
    context.signo = info.coredump_signal as i32;
    let got_code = info.mask & PIDFD_INFO_COREDUMP_CODE != 0;
    if got_code {
        context.code = info.coredump_code as i32;
    }
    context.got_code = Some(got_code);

    match get_crashing_tid(pid) {
        Ok(tidref) => context.tidref = tidref,
        Err(e) => {
            log_warning_errno!(e, "Failed to get crashing TID of process [{pid}], ignoring");
        }
    }
    match pid_getrlimit(pid, libc::RLIMIT_CORE) {
        Ok(rl) => context.rlimit = rl.rlim_cur,
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to get coredump size limit of process [{pid}], ignoring"
            );
        }
    }
    let flags = GetHostnameFlags::ALLOW_LOCALHOST | GetHostnameFlags::FALLBACK_DEFAULT;
    match pidref_gethostname_full(&context.pidref, flags) {
        Err(e) => drop(log_warning_errno!(e, "Failed to get hostname, ignoring")),
        Ok(h) if !hostname_is_valid(&h, ValidHostnameFlags::empty()) => {
            log_warning!("Obtained an invalid hostname, ignoring: {h}");
        }
        Ok(h) => context.hostname = Some(h),
    }

    coredump_context_check_pidns(context);
    coredump_context_parse_from_procfs(context)
}
