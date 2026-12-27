//! What is imported, exported or downloaded, each in a process of its own: the `Transfer` of `src/import/importd.c`.

use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::build_path::invoke_callout_binary;
use sd_basic::env_util::setenv_systemd_exec_pid;
use sd_basic::log::{LOG_INFO, log_get_max_level, log_max_levels_to_string};
use sd_basic::os_util::ImageClass;
use sd_basic::pidref::{
    PidRef, pidref_is_set, pidref_kill, pidref_kill_and_sigcont, pidref_wait_for_terminate,
};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::runtime_scope::{RuntimeScope, runtime_scope_cmdline_option_to_string};
use sd_basic::signal_util::signal_to_string;
use sd_basic::strv::strv_join;
use sd_basic::syslog_util::syslog_parse_priority;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_full, log_warning_errno};
use sd_bus::{Bus, ObjectPath};
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_event::{EventLoop, PRIORITY_NORMAL, SourceId};
use sd_shared::import_util::ImportVerify;
use sd_varlink::json::Builder;
use sd_varlink::varlink_util::{varlink_many_error, varlink_many_notify, varlink_many_reply};
use systemd_import::import_common::ImportFlags;

use crate::{Link, Manager};

const TRANSFERS_MAX: usize = 64;
const LINE_MAX: usize = 2048;

const SYSTEMD_IMPORT_PATH: &str = "/usr/lib/systemd/systemd-import";
const SYSTEMD_IMPORT_FS_PATH: &str = "/usr/lib/systemd/systemd-import-fs";
const SYSTEMD_EXPORT_PATH: &str = "/usr/lib/systemd/systemd-export";
const SYSTEMD_PULL_PATH: &str = "/usr/lib/systemd/systemd-pull";

sd_basic::string_table! {
    pub enum TransferType {
        ImportTar = "import-tar",
        ImportRaw = "import-raw",
        ImportFs = "import-fs",
        ExportTar = "export-tar",
        ExportRaw = "export-raw",
        PullTar = "pull-tar",
        PullRaw = "pull-raw",
        PullOci = "pull-oci",
    }
}

impl TransferType {
    /// The program, and its verb.
    fn command(self) -> [&'static str; 2] {
        match self {
            Self::ImportTar => [SYSTEMD_IMPORT_PATH, "tar"],
            Self::ImportRaw => [SYSTEMD_IMPORT_PATH, "raw"],
            Self::ImportFs => [SYSTEMD_IMPORT_FS_PATH, "run"],
            Self::ExportTar => [SYSTEMD_EXPORT_PATH, "tar"],
            Self::ExportRaw => [SYSTEMD_EXPORT_PATH, "raw"],
            Self::PullTar => [SYSTEMD_PULL_PATH, "tar"],
            Self::PullRaw => [SYSTEMD_PULL_PATH, "raw"],
            Self::PullOci => [SYSTEMD_PULL_PATH, "oci"],
        }
    }
}

pub struct Transfer {
    pub id: u32,
    pub object_path: String,

    pub kind: TransferType,
    pub verify: Option<ImportVerify>,

    pub remote: Option<String>,
    pub local: Option<String>,
    pub image_root: Option<String>,
    pub class: ImageClass,
    pub flags: ImportFlags,
    pub format: Option<String>,

    pidref: PidRef,

    log_fd: Option<OwnedFd>,
    log_message: Vec<u8>,

    pid_event_source: Option<SourceId>,
    log_event_source: Option<SourceId>,

    n_canceled: u32,
    pub progress_percent: Option<u32>,
    progress_percent_sent: Option<u32>,

    pub stdin_fd: Option<OwnedFd>,
    pub stdout_fd: Option<OwnedFd>,

    pub varlink_subscribed: Vec<Link>,
}

impl Transfer {
    /// To be filled in and passed to [`transfer_start`].
    pub fn new(kind: TransferType, class: ImageClass, flags: ImportFlags) -> Self {
        Self {
            id: 0,
            object_path: String::new(),
            kind,
            verify: None,
            remote: None,
            local: None,
            image_root: None,
            class,
            flags,
            format: None,
            pidref: PidRef::NULL,
            log_fd: None,
            log_message: Vec::new(),
            pid_event_source: None,
            log_event_source: None,
            n_canceled: 0,
            progress_percent: None,
            progress_percent_sent: None,
            stdin_fd: None,
            stdout_fd: None,
            varlink_subscribed: Vec::new(),
        }
    }

    pub fn pidref(&self) -> &PidRef {
        &self.pidref
    }

    pub fn percent_as_double(&self) -> f64 {
        self.progress_percent
            .map_or(-f64::MAX, |p| f64::from(p) / 100.0)
    }

    fn send_log_line(&self, api_bus: &Bus, line: &[u8]) {
        let (priority, line) = match syslog_parse_priority(line, LOG_INFO, true) {
            Some((priority, n)) => (priority, &line[n..]),
            None => (LOG_INFO, line),
        };
        log_full!(
            priority,
            "(transfer{}) {}",
            self.id,
            String::from_utf8_lossy(line)
        );

        // Neither can transport anything else.
        let text = std::str::from_utf8(line).map_err(|_e| Errno::EINVAL);
        let r = text.and_then(|line| {
            api_bus.emit_signal(
                &self.object_path,
                "org.freedesktop.import1.Transfer",
                "LogMessage",
                &(priority as u32, line),
            )
        });
        if let Err(e) = r {
            log_warning_errno!(e, "Cannot emit log message bus signal, ignoring");
        }

        if self.varlink_subscribed.is_empty() {
            return;
        }
        let r = text.and_then(|line| {
            let log = Builder::new()
                .unsigned("priority", priority as u32)
                .string("message", line);
            varlink_many_notify(&self.varlink_subscribed, Builder::new().pair("log", log))
        });
        if let Err(e) = r {
            log_warning_errno!(e, "Cannot emit log message varlink message, ignoring");
        }
    }

    pub fn send_progress_update(&mut self, api_bus: &Bus) {
        if self.progress_percent_sent == self.progress_percent {
            return;
        }
        let progress = self.percent_as_double();
        if let Err(e) = api_bus.emit_signal(
            &self.object_path,
            "org.freedesktop.import1.Transfer",
            "ProgressUpdate",
            &(progress,),
        ) {
            log_warning_errno!(e, "Cannot emit progress update bus signal, ignoring");
        }
        if let Err(e) = varlink_many_notify(
            &self.varlink_subscribed,
            Builder::new().real("progress", progress),
        ) {
            log_warning_errno!(e, "Cannot emit progress update varlink message, ignoring");
        }
        self.progress_percent_sent = self.progress_percent;
    }

    /// Sends the complete lines, or with `flush` everything.
    fn send_logs(&mut self, api_bus: &Bus, flush: bool) {
        let is_end = |c: &u8| matches!(*c, 0 | b'\n');
        while !self.log_message.is_empty() {
            let len = self.log_message.len();
            let e = if len >= LINE_MAX {
                len
            } else {
                match self.log_message.iter().position(is_end) {
                    Some(e) => e,
                    None if flush => len,
                    None => return,
                }
            };
            let line = &self.log_message[..e];
            let line = line.split(|c| *c == 0).next().unwrap_or_default();
            if !line.is_empty() {
                self.send_log_line(api_bus, line);
            }
            let ends = self.log_message[e..].iter().take_while(|c| is_end(c));
            let n = e + ends.count();
            self.log_message.drain(..n);
        }
    }

    pub fn cancel(&mut self) -> Result {
        let signal = if self.n_canceled < 3 {
            libc::SIGTERM
        } else {
            libc::SIGKILL
        };
        pidref_kill_and_sigcont(&self.pidref, signal)?;
        self.n_canceled += 1;
        Ok(())
    }

    fn command_line(&self, scope: RuntimeScope) -> Vec<String> {
        let mut cmd: Vec<&str> = self.kind.command().into();
        cmd.push(runtime_scope_cmdline_option_to_string(scope));
        if let Some(verify) = self.verify {
            cmd.extend(["--verify", verify.as_str()]);
        }
        if self.class != ImageClass::Machine {
            cmd.extend(["--class", self.class.as_str()]);
        }
        if matches!(self.kind, TransferType::PullTar | TransferType::PullRaw) {
            cmd.push(if self.flags.contains(ImportFlags::PULL_KEEP_DOWNLOAD) {
                "--keep-download=yes"
            } else {
                "--keep-download=no"
            });
        }
        if self.flags.contains(ImportFlags::FORCE) {
            cmd.push("--force");
        }
        if self.flags.contains(ImportFlags::READ_ONLY) {
            cmd.push("--read-only");
        }
        if let Some(format) = &self.format {
            cmd.extend(["--format", format]);
        }
        if let Some(image_root) = &self.image_root {
            cmd.extend(["--image-root", image_root]);
        }
        if !matches!(self.kind, TransferType::ExportTar | TransferType::ExportRaw) {
            cmd.push(self.remote.as_deref().unwrap_or("-"));
        }
        cmd.extend(self.local.as_deref());
        cmd.into_iter().map(str::to_owned).collect()
    }
}

/// To be used in a forked child only.
fn setenv(name: &str, value: &str) {
    // SAFETY: a forked child has only this thread, so nobody reads the environment at the same time.
    unsafe { std::env::set_var(name, value) };
}

/// In the child: turns into the program that does the work.
fn exec_transfer(t: &Transfer, scope: RuntimeScope, notify_socket_path: &str) -> ! {
    setenv("SYSTEMD_LOG_TARGET", "console-prefixed");
    setenv("NOTIFY_SOCKET", notify_socket_path);
    setenv(
        "SYSTEMD_LOG_LEVEL",
        &log_max_levels_to_string(log_get_max_level()),
    );
    if let Err(e) = setenv_systemd_exec_pid(true) {
        log_warning_errno!(e, "Failed to update $SYSTEMD_EXEC_PID, ignoring");
    }

    let cmd = t.command_line(scope);
    log_debug!("Calling: {}", strv_join(&cmd, " "));
    let e = invoke_callout_binary(&cmd[0], &cmd);
    log_error_errno!(e, "Failed to execute {} tool", cmd[0]);
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

fn transfer_fork(t: &mut Transfer, scope: RuntimeScope, notify_socket_path: &str) -> Result {
    let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
    let raw = |fd: &Option<OwnedFd>| fd.as_ref().map(AsRawFd::as_raw_fd);
    let stdio: [RawFd; 3] = [
        raw(&t.stdin_fd).unwrap_or(-1),
        raw(&t.stdout_fd).unwrap_or(write.as_raw_fd()),
        write.as_raw_fd(),
    ];
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::REOPEN_LOG;
    match pidref_safe_fork_full("(sd-transfer)", Some(stdio), &mut [], flags)? {
        ForkResult::Parent(pidref) => t.pidref = pidref,
        ForkResult::Child(_) => exec_transfer(t, scope, notify_socket_path),
    }
    t.log_fd = Some(read);
    t.stdin_fd = None;
    Ok(())
}

/// Takes the transfer over and starts it. `E2BIG` if there are too many already.
pub fn transfer_start(m: &mut Manager, mut t: Transfer) -> Result<u32> {
    if m.transfers.len() >= TRANSFERS_MAX {
        return Err(Errno::E2BIG);
    }
    let id = m.current_transfer_id.wrapping_add(1);
    m.current_transfer_id = id;
    t.id = id;
    t.object_path = format!("/org/freedesktop/import1/transfer/_{id}");
    m.transfers.insert(id, t);

    transfer_run(m, id).inspect_err(|_| transfer_free(m, id))?;
    Ok(id)
}

fn transfer_run(m: &mut Manager, id: u32) -> Result {
    let t = &mut m.transfers[&id];
    transfer_fork(t, m.runtime_scope, &m.notify_socket_path)?;

    let child = t.pidref.clone();
    let log_fd = t.log_fd.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let on_pid = Rc::new(move |m: &mut Manager, _: &PidRef, si| transfer_on_pid(m, id, si));
    let pid_event_source = add_child(m, child, on_pid)?;
    m.transfers[&id].pid_event_source = Some(pid_event_source);

    let event: &mut EventLoop<Manager> = &mut m.daemon.event;
    let on_log = Rc::new(move |m: &mut Manager, _, _| {
        transfer_on_log(m, id);
        Ok(())
    });
    let log_event_source = event.add_io(log_fd, libc::EPOLLIN as u32, on_log)?;
    m.transfers[&id].log_event_source = Some(log_event_source);
    // What the child has said comes before its end.
    event.set_priority(log_event_source, PRIORITY_NORMAL - 5)?;

    m.api_bus()?.emit_signal(
        "/org/freedesktop/import1",
        "org.freedesktop.import1.Manager",
        "TransferNew",
        &(id, ObjectPath::new(m.transfers[&id].object_path.clone())),
    )
}

/// `transfer_unref()`: kills the process if it is still there. Nobody is told.
pub fn transfer_free(m: &mut Manager, id: u32) {
    let Some(mut t) = m.transfers.shift_remove(&id) else {
        return;
    };
    m.daemon.event.drop_source(&mut t.pid_event_source);
    m.daemon.event.drop_source(&mut t.log_event_source);
    if pidref_is_set(&t.pidref) {
        let _ = pidref_kill(&t.pidref, libc::SIGKILL);
        let _ = pidref_wait_for_terminate(&t.pidref);
    }
}

fn transfer_finalize(m: &mut Manager, id: u32, success: bool) -> Result {
    let api_bus = m.api_bus()?;
    let Some(t) = m.transfers.get_mut(&id) else {
        return Ok(());
    };
    t.send_logs(&api_bus, true);

    let result = if success {
        "done"
    } else if t.n_canceled > 0 {
        "canceled"
    } else {
        "failed"
    };
    if let Err(e) = api_bus.emit_signal(
        "/org/freedesktop/import1",
        "org.freedesktop.import1.Manager",
        "TransferRemoved",
        &(id, ObjectPath::new(t.object_path.clone()), result),
    ) {
        log_error_errno!(e, "Cannot emit message");
    }

    let links = &t.varlink_subscribed;
    let r = match result {
        "done" => varlink_many_reply(links, ()),
        "canceled" => varlink_many_error(links, "io.systemd.Import.TransferCancelled", ()),
        _ => varlink_many_error(links, "io.systemd.Import.TransferFailed", ()),
    };
    if let Err(e) = r {
        log_warning_errno!(e, "Cannot emit varlink reply, ignoring");
    }

    transfer_free(m, id);
    Ok(())
}

fn transfer_on_pid(m: &mut Manager, id: u32, si: ChildStatus) {
    let mut success = false;
    match si.code {
        libc::CLD_EXITED if si.status != 0 => {
            log_error!("Transfer process failed with exit code {}.", si.status);
        }
        libc::CLD_EXITED => {
            log_debug!("Transfer process succeeded.");
            success = true;
        }
        libc::CLD_KILLED | libc::CLD_DUMPED => log_error!(
            "Transfer process terminated by signal {}.",
            signal_to_string(si.status)
        ),
        _ => log_error!("Transfer process failed due to unknown reason."),
    }

    if let Some(t) = m.transfers.get_mut(&id) {
        t.pidref = PidRef::NULL;
    }
    let _ = transfer_finalize(m, id, success);
}

fn transfer_on_log(m: &mut Manager, id: u32) {
    let (Ok(api_bus), Some(t)) = (m.api_bus(), m.transfers.get_mut(&id)) else {
        return;
    };
    let Some(fd) = &t.log_fd else {
        return;
    };
    let mut buf = [0; LINE_MAX];
    let free = LINE_MAX.saturating_sub(t.log_message.len());
    let l = nix::unistd::read(fd, &mut buf[..free]).unwrap_or_else(|e| {
        log_error_errno!(e, "Failed to read log message");
        0
    });
    if l == 0 {
        // The end of the process, which is waited for, has everything else.
        m.daemon.event.drop_source(&mut t.log_event_source);
        return;
    }
    t.log_message.extend_from_slice(&buf[..l]);
    t.send_logs(&api_bus, false);
}
