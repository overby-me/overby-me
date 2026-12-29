//! Starting the process at the other end of a connection.

use nix::fcntl::FcntlArg;
use sd_basic::{Errno, Result, log_debug_errno};
use std::ffi::{CString, OsString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;

const LISTEN_FD: RawFd = 3;
const PID_FS_MAGIC: i64 = 0x5049_4446;

/// How the process gets at its end of the connection.
#[derive(Clone, Copy)]
pub enum Fds<'a> {
    /// As the one descriptor of socket activation, called "varlink".
    Listen(&'a OwnedFd),
    /// As standard input and output.
    Stdio(&'a OwnedFd, &'a OwnedFd),
}

/// A process that is terminated and waited for when this is dropped.
pub struct Child(libc::pid_t);

impl Drop for Child {
    fn drop(&mut self) {
        // SIGCONT in case it is stopped, and would only see the first signal once it continues.
        for signal in [libc::SIGTERM, libc::SIGCONT] {
            // SAFETY: the process is a child nobody has waited for, so the PID is still its own.
            unsafe { libc::kill(self.0, signal) };
        }
        // SAFETY: the status is not asked for.
        while unsafe { libc::waitpid(self.0, std::ptr::null_mut(), 0) } < 0
            && Errno::last() == Errno::EINTR
        {}
    }
}

/// `NAME=` and room for a number that is only known in the child, where there is no allocator.
struct Slot(Vec<u8>);

impl Slot {
    fn new(name: &str) -> Self {
        let mut v = name.as_bytes().to_vec();
        v.push(b'=');
        v.resize(v.len() + 24, 0);
        Slot(v)
    }

    fn set(&mut self, mut value: u64) {
        let start = self.0.len() - 24;
        let mut digits = [0; 20];
        let mut i = digits.len();
        loop {
            i -= 1;
            digits[i] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        let n = digits.len() - i;
        self.0[start..start + n].copy_from_slice(&digits[i..]);
        self.0[start + n] = 0;
    }
}

/// What the child does before it becomes the new program. Everything it uses was allocated
/// before the fork.
struct Setup {
    /// Where each descriptor goes, and from where. The sources are above all targets.
    fds: Vec<(RawFd, RawFd)>,
    listen_pid: Option<(Slot, Slot)>,
    file: CString,
    argv: Vec<*const libc::c_char>,
    envp: Vec<*const libc::c_char>,
}

impl Setup {
    /// # Safety
    ///
    /// Only for the child of a fork: it takes over the process, and returns only if that failed.
    unsafe fn run(&mut self) {
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "a sequence of calls between fork() and exec(), allowed for the same reason"
        )]
        // SAFETY: only async-signal-safe functions, on memory that is part of `self`.
        unsafe {
            for signal in 1..=libc::SIGRTMAX() {
                if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                    libc::signal(signal, libc::SIG_DFL);
                }
            }
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);

            // Programs may use select(), so do not hand them descriptors it cannot deal with.
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) >= 0
                && limit.rlim_cur > libc::FD_SETSIZE as libc::rlim_t
            {
                limit.rlim_cur = libc::FD_SETSIZE as libc::rlim_t;
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }

            let mut last = libc::STDERR_FILENO;
            for (to, from) in &self.fds {
                if libc::dup2(*from, *to) < 0 {
                    return;
                }
                last = last.max(*to);
            }
            libc::syscall(
                libc::SYS_close_range,
                last as libc::c_uint + 1,
                libc::c_uint::MAX,
                0,
            );

            if let Some((pid, pidfdid)) = &mut self.listen_pid {
                let me = libc::getpid();
                pid.set(me as u64);

                // The inode number tells a process from others that had the same PID. It is
                // unique only on pidfs, which not all kernels have.
                let pidfd = libc::syscall(libc::SYS_pidfd_open, me, 0) as RawFd;
                let mut fs: libc::statfs = std::mem::zeroed();
                let mut st: libc::stat = std::mem::zeroed();
                if pidfd >= 0
                    && libc::fstatfs(pidfd, &mut fs) >= 0
                    && fs.f_type as i64 == PID_FS_MAGIC
                    && libc::fstat(pidfd, &mut st) >= 0
                {
                    pidfdid.set(st.st_ino);
                } else {
                    // Last in the environment, before the end marker.
                    let n = self.envp.len();
                    self.envp[n - 2] = std::ptr::null();
                }
                if pidfd >= 0 {
                    libc::close(pidfd);
                }
            }
            libc::execvpe(self.file.as_ptr(), self.argv.as_ptr(), self.envp.as_ptr());
        }
    }
}

fn c_string(s: impl Into<Vec<u8>>) -> Result<CString> {
    CString::new(s).ok().ok_or(Errno::EINVAL)
}

/// Starts a program, looked up in `$PATH` unless its name has a slash.
pub fn spawn<S: AsRef<[u8]>>(command: impl AsRef<[u8]>, argv: &[S], fds: Fds<'_>) -> Result<Child> {
    let listen = matches!(fds, Fds::Listen(_));
    let argv: Vec<CString> = argv
        .iter()
        .map(|a| c_string(a.as_ref()))
        .collect::<Result<_>>()?;

    let mut environment: Vec<CString> = std::env::vars_os()
        .filter(|(k, _)| {
            !listen
                || !matches!(
                    k.to_str(),
                    Some("LISTEN_PID" | "LISTEN_FDS" | "LISTEN_FDNAMES" | "LISTEN_PIDFDID")
                )
        })
        .map(|(k, v)| {
            let mut kv: OsString = k;
            kv.push("=");
            kv.push(v);
            c_string(kv.into_vec())
        })
        .collect::<Result<_>>()?;
    if listen {
        environment.push(c_string("LISTEN_FDS=1")?);
        environment.push(c_string("LISTEN_FDNAMES=varlink")?);
    }
    let listen_pid = listen.then(|| (Slot::new("LISTEN_PID"), Slot::new("LISTEN_PIDFDID")));

    // Copies above the targets, so that installing one descriptor cannot overwrite another.
    let copy = |fd: &OwnedFd| -> Result<OwnedFd> {
        let copy = nix::fcntl::fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(LISTEN_FD + 1))?;
        // SAFETY: the descriptor is new.
        Ok(unsafe { OwnedFd::from_raw_fd(copy) })
    };
    let (sources, targets) = match fds {
        Fds::Listen(fd) => (vec![copy(fd)?], vec![LISTEN_FD]),
        Fds::Stdio(input, output) => (vec![copy(input)?, copy(output)?], vec![0, 1]),
    };

    let mut setup = Setup {
        fds: targets
            .into_iter()
            .zip(sources.iter().map(AsRawFd::as_raw_fd))
            .collect(),
        file: c_string(command.as_ref())?,
        argv: argv
            .iter()
            .map(|a| a.as_ptr())
            .chain([std::ptr::null()])
            .collect(),
        envp: environment
            .iter()
            .map(|e| e.as_ptr())
            .chain(
                listen_pid
                    .iter()
                    .flat_map(|(a, b)| [a.0.as_ptr().cast(), b.0.as_ptr().cast()]),
            )
            .chain([std::ptr::null()])
            .collect(),
        listen_pid,
    };

    // SAFETY: the child calls nothing but async-signal-safe functions until it is another
    // program or gone.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(log_debug_errno!(Errno::last(), "Failed to spawn process"));
    }
    if pid == 0 {
        // SAFETY: this is the child.
        unsafe { setup.run() };
        // SAFETY: still the child, which must not run the exit handlers of its parent.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
    Ok(Child(pid))
}
