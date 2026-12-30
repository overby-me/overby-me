use crate::conf_files::{ConfFilesFlags, conf_files_list_strv};
use crate::env_file::load_env_file_pairs_fd;
use crate::env_util::{
    env_name_is_valid, putenv_dup, set_unset_env, setenv_systemd_exec_pid, strv_env_assign,
};
use crate::escape::{ShellEscapeFlags, quote_command_line};
use crate::fd_util::{safe_close, stdio_fds};
use crate::io_util::loop_write;
use crate::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use crate::path_util::{path_extract_filename, path_join};
use crate::pidref::PidRef;
use crate::process_util::{
    ForkFlags, ForkResult, WaitFlags, exec_path, is_main_thread, pidref_safe_fork,
    pidref_safe_fork_full, pidref_wait_for_terminate_and_check,
};
use crate::serialize::{
    deserialize_environment, finish_serialization_fd, open_serialization_fd, serialize_strv,
};
use crate::stat_util::null_or_empty_path;
use crate::terminal_util::{get_ctty_devnr, isatty_safe, open_terminal};
use crate::time::{USEC_INFINITY, USEC_PER_SEC, Usec};
use crate::{Errno, Result};
use nix::fcntl::OFlag;
use std::ffi::CString;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd, RawFd};

const EXIT_SKIP_REMAINING: i32 = 77;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ExecDirFlags: u32 {
        /// Execute the programs in parallel, unless their output is gathered.
        const PARALLEL = 1 << 0;
        /// Ignore exit statuses other than 0.
        const IGNORE_ERRORS = 1 << 1;
        const SET_SYSTEMD_EXEC_PID = 1 << 2;
        /// Exit status 77 means success, and that the remaining programs are not needed.
        const SKIP_REMAINING = 1 << 3;
        const WARN_WORLD_WRITABLE = 1 << 4;
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
    pub struct ExecCommandFlags: u32 {
        const IGNORE_FAILURE = 1 << 0;
        const FULLY_PRIVILEGED = 1 << 1;
        const NO_SETUID = 1 << 2;
        const NO_ENV_EXPAND = 1 << 3;
        const VIA_SHELL = 1 << 4;
    }
}

/// What to do with the output of the programs. The first two are called in a helper process, so
/// that what they change is lost, unless `collect` writes it to the descriptor `consume` reads.
pub trait GatherStdout {
    /// With the output of one program.
    fn generate(&mut self, fd: OwnedFd) -> Result;
    fn collect(&mut self, fd: BorrowedFd) -> Result;
    /// In the original process.
    fn consume(&mut self, fd: OwnedFd) -> Result;
}

fn exit(status: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(status) }
}

/// `execv()`, i.e. with our environment. Only returns on failure.
pub fn execv(path: &str, argv: &[String]) -> Errno {
    let list = |l: &[String]| -> Result<Vec<CString>> {
        l.iter()
            .map(|s| CString::new(s.as_str()).map_err(|_e| Errno::EINVAL))
            .collect()
    };
    let (Ok(path), Ok(argv)) = (CString::new(path), list(argv)) else {
        return Errno::EINVAL;
    };
    match nix::unistd::execv(&path, &argv) {
        Err(e) => e,
        Ok(never) => match never {},
    }
}

/// `argv[0]` is replaced by the path. Returns nothing if the program is masked.
fn do_spawn(
    path: &str,
    argv: &[String],
    stdout_fd: Option<RawFd>,
    set_exec_pid: bool,
) -> Result<Option<PidRef>> {
    if null_or_empty_path(path) == Ok(true) {
        log_debug!("{path} is masked, skipping.");
        return Ok(None);
    }
    let flags = ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::CLOSE_ALL_FDS;
    let stdio = [
        libc::STDIN_FILENO,
        stdout_fd.unwrap_or(libc::STDOUT_FILENO),
        libc::STDERR_FILENO,
    ];
    match pidref_safe_fork_full("(exec-inner)", Some(stdio), &mut [], flags)? {
        ForkResult::Parent(pidref) => Ok(Some(pidref)),
        ForkResult::Child(_) => {
            if set_exec_pid && let Err(e) = setenv_systemd_exec_pid(false) {
                log_warning_errno!(e, "Failed to set $SYSTEMD_EXEC_PID, ignoring");
            }
            let mut argv = argv.to_vec();
            if argv.is_empty() {
                argv.push(String::new());
            }
            argv[0] = path.into();
            let e = execv(path, &argv);
            log_error_errno!(e, "Failed to execute {path}");
            exit(libc::EXIT_FAILURE)
        }
    }
}

/// Runs in a process of its own, so that SIGALRM can be used to limit the time. Returns the exit
/// status.
#[expect(clippy::too_many_arguments, reason = "the parameters are those of C")]
fn do_execute(
    paths: &[String],
    root: Option<&str>,
    timeout: Usec,
    mut callbacks: Option<&mut dyn GatherStdout>,
    output_fd: Option<&OwnedFd>,
    argv: &[String],
    envp: &[String],
    flags: ExecDirFlags,
) -> Result<i32> {
    let mut pids: Vec<(String, PidRef)> = Vec::new();
    let parallel_execution = flags.contains(ExecDirFlags::PARALLEL) && callbacks.is_none();

    if timeout != USEC_INFINITY {
        // SAFETY: takes a number only, and nobody else in this process uses the timer.
        unsafe { libc::alarm(timeout.div_ceil(USEC_PER_SEC).min(u32::MAX.into()) as u32) };
    }
    for e in envp {
        putenv_dup(e, true)
            .map_err(|e| log_error_errno!(e, "Failed to set environment variable"))?;
    }

    for path in paths {
        let t = path_join(&[root.unwrap_or(""), path]);
        let mut fd = None;
        if callbacks.is_some() {
            let bn = path_extract_filename(path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from path '{path}'")
            })?;
            fd = Some(
                open_serialization_fd(&bn)
                    .map_err(|e| log_error_errno!(e, "Failed to open serialization file"))?,
            );
        }
        if log_enabled(LOG_DEBUG) {
            let args = argv.get(1..).unwrap_or_default();
            let s = quote_command_line(args, ShellEscapeFlags::EMPTY);
            log_debug!(
                "About to execute {t}{}{s}",
                if args.is_empty() { "" } else { " " }
            );
        }
        if flags.contains(ExecDirFlags::WARN_WORLD_WRITABLE) {
            match nix::sys::stat::stat(t.as_str()) {
                Err(e) => {
                    log_warning_errno!(e, "Failed to stat '{t}', ignoring");
                }
                Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_mode & 0o002 != 0 => {
                    log_warning!(
                        "'{t}' is marked world-writable, which is a security risk as it is executed with privileges. Please remove world writability permission bits. Proceeding anyway."
                    )
                }
                Ok(_) => {}
            }
        }

        let set_exec_pid = flags.contains(ExecDirFlags::SET_SYSTEMD_EXEC_PID);
        // The child gets the descriptor by number, and the original stays open here.
        let Ok(Some(pidref)) =
            do_spawn(&t, argv, fd.as_ref().map(AsRawFd::as_raw_fd), set_exec_pid)
        else {
            continue;
        };
        if parallel_execution {
            pids.push((t, pidref));
            continue;
        }

        let mut skip_remaining = false;
        let r = pidref_wait_for_terminate_and_check(Some(&t), &pidref, WaitFlags::LOG_ABNORMAL)?;
        if r > 0 {
            if flags.contains(ExecDirFlags::SKIP_REMAINING) && r == EXIT_SKIP_REMAINING {
                log_info!(
                    "{path} succeeded with exit status {r}, not executing remaining executables."
                );
                skip_remaining = true;
            } else if flags.contains(ExecDirFlags::IGNORE_ERRORS) {
                log_warning!("{path} failed with exit status {r}, ignoring.");
            } else {
                log_error!("{path} failed with exit status {r}.");
                return Ok(r);
            }
        }
        if let (Some(callbacks), Some(fd)) = (&mut callbacks, fd) {
            finish_serialization_fd(fd.as_fd())
                .map_err(|e| log_error_errno!(e, "Failed to finish serialization fd"))?;
            callbacks
                .generate(fd)
                .map_err(|e| log_error_errno!(e, "Failed to process output from {path}"))?;
        }
        if skip_remaining {
            break;
        }
    }

    if let (Some(callbacks), Some(output_fd)) = (callbacks, output_fd) {
        callbacks
            .collect(output_fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Callback two failed"))?;
    }

    for (t, pidref) in pids {
        let r = pidref_wait_for_terminate_and_check(Some(&t), &pidref, WaitFlags::LOG)?;
        if !flags.contains(ExecDirFlags::IGNORE_ERRORS) && r > 0 {
            return Ok(r);
        }
    }
    Ok(0)
}

/// Executes the programs in this order, or in parallel. `argv[0]` is a placeholder for the path of
/// the program; an empty list means no arguments. Returns the exit status of the first program
/// that failed, or 0.
#[expect(clippy::too_many_arguments, reason = "the parameters are those of C")]
pub fn execute_strv(
    name: &str,
    paths: &[String],
    root: Option<&str>,
    timeout: Usec,
    mut callbacks: Option<&mut dyn GatherStdout>,
    argv: &[String],
    envp: &[String],
    flags: ExecDirFlags,
) -> Result<i32> {
    if paths.is_empty() {
        return Ok(0);
    }
    let mut fd = None;
    if callbacks.is_some() {
        fd =
            Some(open_serialization_fd(name).map_err(|e| {
                log_error_errno!(e, "Failed to open serialization file for {name}")
            })?);
    }

    let process_name = format!("({name})");
    let fork_flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGTERM | ForkFlags::LOG;
    let executor_pidref = match pidref_safe_fork(&process_name, fork_flags)? {
        ForkResult::Parent(pidref) => pidref,
        ForkResult::Child(_) => {
            let callbacks = callbacks
                .as_mut()
                .map(|c| &mut **c as &mut dyn GatherStdout);
            let r = do_execute(
                paths,
                root,
                timeout,
                callbacks,
                fd.as_ref(),
                argv,
                envp,
                flags,
            );
            exit(r.unwrap_or(libc::EXIT_FAILURE))
        }
    };
    let r = pidref_wait_for_terminate_and_check(
        Some(&process_name),
        &executor_pidref,
        WaitFlags::empty(),
    )?;
    if !flags.contains(ExecDirFlags::IGNORE_ERRORS) && r > 0 {
        return Ok(r);
    }

    if let (Some(callbacks), Some(fd)) = (callbacks, fd) {
        finish_serialization_fd(fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to finish serialization fd for {name}"))?;
        callbacks
            .consume(fd)
            .map_err(|e| log_error_errno!(e, "Failed to parse returned data for {name}"))?;
    }
    Ok(0)
}

/// Executes all programs in the directories, see [`execute_strv`]. If there are several of the same
/// name, the one in the first directory is used.
pub fn execute_directories<T: AsRef<str>>(
    name: &str,
    directories: &[T],
    timeout: Usec,
    callbacks: Option<&mut dyn GatherStdout>,
    argv: &[String],
    envp: &[String],
    flags: ExecDirFlags,
) -> Result<i32> {
    let list_flags = ConfFilesFlags::EXECUTABLE
        | ConfFilesFlags::REGULAR
        | ConfFilesFlags::FILTER_MASKED
        | ConfFilesFlags::WARN;
    let paths = conf_files_list_strv(None, None, list_flags, directories)
        .map_err(|e| log_error_errno!(e, "{name}: failed to enumerate executables"))?;
    if paths.is_empty() {
        log_debug!("{name}: no executables found.");
        return Ok(0);
    }
    execute_strv(name, &paths, None, timeout, callbacks, argv, envp, flags)
}

/// Upstream's `gather_environment`: the programs print variable assignments, which later ones
/// already see.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GatherEnvironment(pub Vec<String>);

impl GatherStdout for GatherEnvironment {
    fn generate(&mut self, fd: OwnedFd) -> Result {
        for [x, y] in load_env_file_pairs_fd(fd.as_fd(), "")?.as_chunks().0 {
            if !env_name_is_valid(x) {
                log_warning!("Invalid variable assignment \"{x}=...\", ignoring.");
                continue;
            }
            strv_env_assign(&mut self.0, x, Some(y))?;
            set_unset_env(x, Some(y), true)?;
        }
        Ok(())
    }

    fn collect(&mut self, fd: BorrowedFd) -> Result {
        let mut f = String::new();
        serialize_strv(&mut f, "env", &self.0)?;
        loop_write(fd, f)
    }

    fn consume(&mut self, fd: OwnedFd) -> Result {
        let mut f = String::new();
        std::fs::File::from(fd)
            .read_to_string(&mut f)
            .map_err(|e| crate::errno::errno_of(&e))?;
        let mut ret = Ok(());
        for line in f.lines() {
            let Some(v) = line.strip_prefix("env=") else {
                log_debug!(
                    "Serialization line unexpectedly didn't start with \"env=\", ignoring: {line}"
                );
                ret = ret.and(Err(Errno::EINVAL));
                continue;
            };
            if let Err(e) = deserialize_environment(v, &mut self.0) {
                ret = ret.and(Err(log_debug_errno!(
                    e,
                    "Failed to deserialize line \"{line}\""
                )));
            }
        }
        ret
    }
}

const EXEC_COMMAND_STRINGS: [&str; 5] = [
    "ignore-failure",
    "privileged",
    "no-setuid",
    "no-env-expand",
    "via-shell",
];

/// `None` unless exactly one flag is set.
pub fn exec_command_flags_to_string(i: ExecCommandFlags) -> Option<&'static str> {
    if i.bits().count_ones() != 1 {
        return None;
    }
    EXEC_COMMAND_STRINGS
        .get(i.bits().trailing_zeros() as usize)
        .copied()
}

pub fn exec_command_flags_from_string(s: &str) -> Result<ExecCommandFlags> {
    // Until version 258 this was one.
    if s == "ambient" {
        return Ok(ExecCommandFlags::empty());
    }
    let idx = EXEC_COMMAND_STRINGS
        .iter()
        .position(|x| *x == s)
        .ok_or(Errno::EINVAL)?;
    Ok(ExecCommandFlags::from_bits_truncate(1 << idx))
}

pub fn exec_command_flags_from_strv<T: AsRef<str>>(ex_opts: &[T]) -> Result<ExecCommandFlags> {
    ex_opts
        .iter()
        .try_fold(ExecCommandFlags::empty(), |flags, opt| {
            Ok(flags | exec_command_flags_from_string(opt.as_ref())?)
        })
}

pub fn exec_command_flags_to_strv(flags: ExecCommandFlags) -> Result<Vec<String>> {
    (0..32)
        .filter(|i| flags.bits() & (1 << i) != 0)
        .map(|i| {
            EXEC_COMMAND_STRINGS
                .get(i)
                .map(|s| (*s).to_owned())
                .ok_or(Errno::EINVAL)
        })
        .collect()
}

/// Upstream is configured without fexecve(), so the descriptor is only checked. Only returns on
/// failure.
pub fn fexecve_or_execve(
    executable_fd: Option<BorrowedFd>,
    executable: &str,
    argv: &[String],
    envp: &[String],
) -> Errno {
    if executable_fd.is_none() {
        return Errno::EBADF;
    }
    // Programs crash, or worse, without argv[0].
    if executable.is_empty() || argv.is_empty() {
        return Errno::EINVAL;
    }
    exec_path(executable, argv, envp)
}

/// Whether we have a controlling terminal. `EPERM` outside of the main thread.
pub fn shall_fork_agent() -> Result<bool> {
    match get_ctty_devnr(0) {
        Err(Errno::ENXIO) => return Ok(false),
        r => r?,
    };
    if is_main_thread() {
        Ok(true)
    } else {
        Err(Errno::EPERM)
    }
}

/// Starts an agent on the terminal, which goes away along with us. If the program is missing it
/// exits quietly.
pub fn fork_agent(name: &str, argv: &[String], except: &[RawFd]) -> Result<PidRef> {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::REOPEN_LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE;
    match pidref_safe_fork_full(name, None, &mut except.to_vec(), flags)? {
        ForkResult::Parent(pidref) => return Ok(pidref),
        ForkResult::Child(_) => {}
    }

    // Whoever reads our output waits for the end of it, so the agent must not keep it open.
    let is_tty = stdio_fds().map(isatty_safe);
    if is_tty.contains(&false) {
        let mode = match is_tty {
            [true, ..] => OFlag::O_WRONLY,
            [false, true, true] => OFlag::O_RDONLY,
            _ => OFlag::O_RDWR,
        };
        let fd = open_terminal("/dev/tty", mode).unwrap_or_else(|e| {
            log_error_errno!(e, "Failed to open /dev/tty");
            exit(libc::EXIT_FAILURE)
        });
        let fd = fd.into_raw_fd();
        for (i, name) in ["STDIN", "STDOUT", "STDERR"].iter().enumerate() {
            // SAFETY: replacing standard input and output is the purpose of this.
            if !is_tty[i] && unsafe { libc::dup2(fd, i as RawFd) } < 0 {
                log_error_errno!(Errno::last(), "Failed to dup2 /dev/tty to {name}");
                exit(libc::EXIT_FAILURE);
            }
        }
        if fd > 2 {
            // SAFETY: ours, and there are copies now.
            unsafe { safe_close(fd) };
        }
    }

    let e = argv.first().map_or(Errno::EINVAL, |path| execv(path, argv));
    let level = if e == Errno::ENOENT {
        LOG_DEBUG
    } else {
        LOG_ERR
    };
    log_full_errno!(
        level,
        e,
        "Failed to execute {}",
        argv.first().map_or("", |s| s)
    );
    exit(libc::EXIT_FAILURE)
}

#[cfg(test)]
#[path = "tests/exec_util.rs"]
mod tests;
