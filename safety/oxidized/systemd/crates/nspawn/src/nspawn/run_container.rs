//! The container manager: starts the container once and looks after it until it is gone.

use std::cell::{Cell, RefCell};
use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::mount::MntFlags;
use nix::sched::{CloneFlags, setns, unshare};
use nix::sys::stat::Mode;
use nix::unistd::mkdir;
use sd_basic::ansi_color::terminal_is_dumb;
use sd_basic::barrier::{Barrier, BarrierRole};
use sd_basic::common_signal::SignalInfo;
use sd_basic::daemon_util::{NOTIFY_STOPPING_MESSAGE, fdstore_detected};
use sd_basic::env_util::getenv;
use sd_basic::escape::cescape;
use sd_basic::fd_util::fdname_is_valid;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::glyph_util::Glyph;
use sd_basic::id128::Id128;
use sd_basic::lock_util::{LockFile, make_lock_file};
use sd_basic::log::{LOG_DEBUG, LOG_INFO, log_enabled};
use sd_basic::mount_util::umount_recursive;
use sd_basic::namespace_util::{NamespaceType, fd_is_namespace};
use sd_basic::notify_recv::notify_recv_with_fds_strv;
use sd_basic::osc_context::{osc_context_close, osc_context_open_container, osc_context_print};
use sd_basic::pidref::{
    PidRef, pidref_equal, pidref_is_set, pidref_kill, pidref_set_pid, pidref_wait_for_terminate,
};
use sd_basic::polkit_agent::polkit_agent_close;
use sd_basic::process_util::{WaitFlags, pidref_wait_for_terminate_and_check, raw_clone};
use sd_basic::random_util::random_bytes;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::{sd_notify, sd_pid_notify_with_fds};
use sd_basic::signal_util::{
    default_signals, reset_all_signal_handlers, reset_signal_mask, signal_to_string,
    sigprocmask_many,
};
use sd_basic::siphash24::siphash24;
use sd_basic::socket_util::{receive_one_fd, socketpair};
use sd_basic::strv::{strv_contains, strv_find_startswith};
use sd_basic::uid_classification::{CONTAINER_UID_BASE_MAX, CONTAINER_UID_BASE_MIN};
use sd_basic::user_util::{getgrgid_malloc, getpwuid_malloc, reset_uid_gid, take_etc_passwd_lock};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_full,
    log_info, log_notice, log_warning, log_warning_errno,
};
use sd_bus::Bus;
use sd_daemon_shared::bus_event::{bus_attach_event, bus_match_signal_async_floating};
use sd_daemon_shared::event_source::{add_memory_pressure, add_signal, add_sigrtmin18};
use sd_daemon_shared::{Daemon, application, daemon::event_loop};
use sd_dissect::nsresource::nsresource_add_netif_veth;
use sd_event::Fired;
use sd_machine_shared::machine_register::{
    MachineRegistration, MachineRegistrationContext, register_machine_with_fallback_and_log,
    unregister_machine_with_fallback_and_log,
};
use sd_netlink::Netlink;
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::terminal_tint_color;
use sd_shared::ptyfwd::{
    HasPtyForward, PtyForward, PtyForwardFlags, pty_forward_new, pty_forward_on_exit,
    pty_forward_set_width_height,
};

use super::options::Args;
use super::outer_child::{
    RootSource, outer_child, recv_bytes, send_bytes, setup_unix_export_dir_outside,
};
use crate::nspawn_cgroup::create_subcgroup;
use crate::nspawn_expose_ports::{
    AddressHandler, ExposePort, expose_port_execute, expose_port_flush, expose_port_watch_rtnl,
};
use crate::nspawn_mount::wipe_fully_visible_api_fs;
use crate::nspawn_network::{
    as_strs, move_back_network_interfaces, move_network_interfaces, remove_macvlan,
    remove_veth_links, setup_bridge, setup_ipvlan, setup_macvlan, setup_veth, setup_veth_extra,
};
use crate::nspawn_register::{allocate_scope, terminate_scope};
use crate::nspawn_settings::{ConsoleMode, UserNamespaceMode};

/// With this exit status the service manager restarts the service, and with it the container.
pub const EXIT_FORCE_RESTART: i32 = 133;

/// The address of the container that ports lead to.
#[derive(Default)]
pub struct ExposeArgs {
    pub address4: Option<IpAddr>,
    pub address6: Option<IpAddr>,
    pub nfnl: Option<Netlink>,
}

impl ExposeArgs {
    pub fn flush(&mut self, ports: &[ExposePort]) {
        expose_port_flush(self.nfnl.as_ref(), ports, libc::AF_INET, &mut self.address4);
        expose_port_flush(
            self.nfnl.as_ref(),
            ports,
            libc::AF_INET6,
            &mut self.address6,
        );
    }

    fn execute(&mut self, rtnl: &Netlink, ports: &[ExposePort]) {
        let Some(nfnl) = &self.nfnl else { return };
        let _ = expose_port_execute(rtnl, nfnl, ports, libc::AF_INET, &mut self.address4);
        let _ = expose_port_execute(rtnl, nfnl, ports, libc::AF_INET6, &mut self.address6);
    }
}

/// What outlives a single run of the container, and has to be cleaned up at the end.
#[derive(Default)]
pub struct ContainerState {
    pub root: RootSource,
    pub userns_fd: Option<OwnedFd>,
    pub fds: FdSet,
    pub fdnames: Vec<String>,
    pub veth_name: Option<String>,
    pub veth_created: bool,
    pub expose_args: Rc<RefCell<ExposeArgs>>,
    /// Our side of the terminal of the container.
    pub master: Option<OwnedFd>,
    /// Process 1 of the container, or the outer child.
    pub pid: PidRef,
}

/// The state of the event loop.
struct Container {
    // The forwarder goes first, so that it restores the terminal.
    forward: Option<PtyForward>,
    daemon: Daemon<Container>,
    pid: PidRef,
    kill_signal: i32,
}

application!(Container, daemon);

impl HasPtyForward for Container {
    fn pty_forward(&mut self) -> &mut Option<PtyForward> {
        &mut self.forward
    }

    fn pty_forward_hangup(&mut self, r: Result) -> Result {
        self.daemon.exit(if r.is_err() {
            libc::EXIT_FAILURE
        } else {
            libc::EXIT_SUCCESS
        });
        Ok(())
    }

    fn pty_forward_hotkey(&mut self, key: u8) -> Result {
        let (sig, word) = match key {
            b'p' => (libc::SIGRTMIN() + 4, "power off"),
            b'r' => (libc::SIGRTMIN() + 5, "reboot"),
            c => {
                log_info!("Unknown hotkey sequence ^]^]{}, ignoring.", char::from(c));
                return Ok(());
            }
        };
        let name = signal_to_string(sig);
        match pidref_kill(&self.pid, sig) {
            Ok(()) => log_info!("Sent {name} ({word} request) to PID 1 of container."),
            Err(e) => {
                log_error_errno!(
                    e,
                    "Failed to send {name} ({word} request) to PID 1 of container"
                );
            }
        }
        Ok(())
    }
}

/// Runs a function when it goes out of scope.
struct Defer<F: FnMut()>(F);

impl<F: FnMut()> Drop for Defer<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Finds a range of 65536 users that nobody has, starting with `shift`. The lock keeps other instances
/// from taking it.
fn uid_shift_pick(shift: libc::uid_t, machine: Option<&str>) -> Result<(libc::uid_t, LockFile)> {
    const HASH_KEY: [u8; 16] = [
        0xe1, 0x56, 0xe0, 0xf0, 0x4a, 0xf0, 0x41, 0xaf, 0x96, 0x41, 0xcf, 0x41, 0x33, 0x94, 0xff,
        0x72,
    ];

    let mut candidate = shift;
    let mut machine = machine;
    let _ = mkdir("/run/systemd/nspawn-uid", Mode::from_bits_retain(0o755));

    for _ in 1..100 {
        if (CONTAINER_UID_BASE_MIN..=CONTAINER_UID_BASE_MAX).contains(&candidate)
            && candidate & 0xffff == 0
        {
            let lock_path = format!("/run/systemd/nspawn-uid/{candidate}");
            match make_lock_file(&lock_path, libc::LOCK_EX | libc::LOCK_NB) {
                Ok(lf) => {
                    // Superficial checks whether the user database knows somebody in there.
                    let last = candidate + 0xfffe;
                    if getpwuid_malloc(candidate).is_err()
                        && getpwuid_malloc(last).is_err()
                        && getgrgid_malloc(candidate).is_err()
                        && getgrgid_malloc(last).is_err()
                    {
                        return Ok((candidate, lf));
                    }
                }
                Err(Errno::EBUSY) => {}
                Err(e) => return Err(e),
            }
        }

        candidate = match machine.take() {
            // The same container shall get the same range if possible.
            Some(machine) => siphash24(machine, &HASH_KEY) as u32,
            None => {
                let mut bytes = [0; 4];
                random_bytes(&mut bytes);
                u32::from_ne_bytes(bytes)
            }
        };
        candidate =
            candidate % (CONTAINER_UID_BASE_MAX - CONTAINER_UID_BASE_MIN) + CONTAINER_UID_BASE_MIN;
        candidate &= 0xffff_0000;
    }
    Err(Errno::EBUSY)
}

fn setup_uid_map(args: &Args, pid: &PidRef) -> Result {
    let s = format!("0 {} {}\n", args.uid_shift, args.uid_range);
    for (file, what) in [("uid_map", "UID"), ("gid_map", "GID")] {
        write_string_file(
            &format!("/proc/{}/{file}", pid.pid),
            &s,
            WriteStringFileFlags::DISABLE_BUFFER,
        )
        .map_err(|e| log_error_errno!(e, "Failed to write {what} map"))?;
    }
    Ok(())
}

/// Whether our own service manager stores descriptors.
pub fn fd_store_forwarding_enabled() -> bool {
    getenv("NOTIFY_SOCKET").is_some() && fdstore_detected()
}

/// Passes what the payload wants to have stored on to our service manager, so that it survives a
/// restart. The names get a prefix, so that they are never those of our own descriptors.
fn forward_fd_store(tags: &[String], fds: &FdSet) {
    if !fd_store_forwarding_enabled() {
        return;
    }
    let fdname = strv_find_startswith(tags, "FDNAME=");

    if strv_contains(tags, "FDSTOREREMOVE=1") {
        match fdname {
            None => log_warning!(
                "Got FDSTOREREMOVE=1 from container payload without FDNAME=, ignoring."
            ),
            Some(fdname) if !fdname_is_valid(fdname) => log_warning!(
                "Got FDSTOREREMOVE=1 from container payload with invalid FDNAME='{fdname}', ignoring."
            ),
            Some(fdname) => {
                if let Err(e) =
                    sd_notify(false, &format!("FDSTOREREMOVE=1\nFDNAME=payload-{fdname}"))
                {
                    log_warning_errno!(e, "Failed to forward FDSTOREREMOVE upstream, ignoring");
                }
            }
        }
    } else if strv_contains(tags, "FDSTORE=1") {
        if fds.is_empty() {
            log_debug!(
                "Got FDSTORE=1 from container payload without any attached file descriptors, ignoring."
            );
            return;
        }
        let fdname = fdname.filter(|n| {
            let valid = fdname_is_valid(n);
            if !valid {
                log_warning!(
                    "Got FDSTORE=1 from container payload with invalid FDNAME='{n}', ignoring name."
                );
            }
            valid
        });
        let fdpoll = if strv_contains(tags, "FDPOLL=0") {
            "\nFDPOLL=0"
        } else {
            ""
        };
        let msg = format!(
            "FDSTORE=1\nFDNAME=payload-{}{fdpoll}",
            fdname.unwrap_or("stored")
        );
        let array: Vec<_> = fds.iter().filter_map(|fd| fds.get(fd)).collect();
        if let Err(e) = sd_pid_notify_with_fds(0, false, &msg, &array) {
            log_warning_errno!(e, "Failed to forward FDSTORE upstream, ignoring");
        }
    }
}

fn dispatch_notify(m: &mut Container, fd: std::os::fd::RawFd) -> Result {
    // SAFETY: the source owns the descriptor, and exists while its handler runs.
    let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    let message = match notify_recv_with_fds_strv(fd) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };
    if !pidref_equal(&message.pidref, &m.pid) {
        log_debug!(
            "Received notify message from process that is not the payload's PID 1. Ignoring."
        );
        return Ok(());
    }
    let tags = &message.tags;
    if log_enabled(LOG_DEBUG) {
        log_debug!("Got sd_notify() message: {}", cescape(tags.join(" ")));
    }

    let status = strv_find_startswith(tags, "STATUS=");
    if let Some(status) = status {
        let _ = sd_notify(false, &format!("STATUS=Container running: {status}"));
    }
    if strv_contains(tags, "READY=1") {
        if let Err(e) = sd_notify(false, "READY=1\n") {
            log_warning_errno!(e, "Failed to send readiness notification, ignoring");
        }
        if status.is_none() {
            let _ = sd_notify(false, "STATUS=Container running.");
        }
    }

    forward_fd_store(tags, &message.fds);
    Ok(())
}

/// The first signal is passed on to the container, so that it shuts down, the second one ends us.
fn on_orderly_shutdown(m: &mut Container, si: &SignalInfo, asked: &Cell<bool>) {
    let name = signal_to_string(si.signo);
    if !asked.get() && pidref_is_set(&m.pid) && pidref_kill(&m.pid, m.kill_signal).is_ok() {
        log_info!(
            "Trying to halt container by sending SIG{} to container PID 1. Send SIG{name} again to trigger \
             immediate termination.",
            signal_to_string(m.kill_signal)
        );
        asked.set(true);
        let _ = sd_notify(false, NOTIFY_STOPPING_MESSAGE);
        return;
    }
    log_debug!("Got {name}, exiting.");
    m.daemon.exit(0);
}

fn waitid(idtype: libc::idtype_t, id: libc::id_t, options: i32) -> Result<libc::pid_t> {
    // SAFETY: plain old data, for which zeroes are valid.
    let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: the pointer is to a siginfo_t that outlives the call.
    Errno::result(unsafe { libc::waitid(idtype, id, &raw mut si, options) })?;
    // SAFETY: waitid() fills in the fields of SIGCHLD, or leaves the zeroes.
    Ok(unsafe { si.si_pid() })
}

/// Exits when the container is gone, but leaves it to be waited for, and reaps all others.
fn on_sigchld(m: &mut Container) {
    loop {
        match waitid(
            libc::P_ALL,
            0,
            libc::WNOHANG | libc::WNOWAIT | libc::WEXITED,
        ) {
            Ok(0) => return,
            Ok(pid) if pid == m.pid.pid => {
                m.daemon.exit(0);
                return;
            }
            Ok(pid) => {
                let _ = waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    libc::WNOHANG | libc::WEXITED,
                );
            }
            Err(e) => {
                log_error_errno!(e, "Failed to waitid()");
                return;
            }
        }
    }
}

fn on_request_stop(m: &mut Container) {
    if m.kill_signal > 0 {
        log_info!("Container termination requested. Attempting to halt container.");
        let _ = pidref_kill(&m.pid, m.kill_signal);
    } else {
        log_info!("Container termination requested. Exiting.");
        m.daemon.exit(0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerStatus {
    /// With the exit status of the payload.
    Terminated(i32),
    Rebooted,
}

fn wait_for_container(args: &Args, pid: &mut PidRef) -> Result<ContainerStatus> {
    let machine = args.machine.as_deref().unwrap_or_default();
    let level = if args.quiet { LOG_DEBUG } else { LOG_INFO };

    let status = pidref_wait_for_terminate(pid)
        .map_err(|e| log_warning_errno!(e, "Failed to wait for container"))?;
    *pid = PidRef::default();

    match (status.code, status.status) {
        (libc::CLD_EXITED, 0) => log_full!(level, "Container {machine} exited successfully."),
        (libc::CLD_EXITED, code) => {
            log_full!(level, "Container {machine} failed with error code {code}.")
        }
        (libc::CLD_KILLED, libc::SIGINT) => {
            log_full!(level, "Container {machine} has been shut down.");
            return Ok(ContainerStatus::Terminated(0));
        }
        (libc::CLD_KILLED, libc::SIGHUP) => {
            log_full!(level, "Container {machine} is being rebooted.");
            return Ok(ContainerStatus::Rebooted);
        }
        (libc::CLD_KILLED | libc::CLD_DUMPED, signal) => {
            let signal = signal_to_string(signal);
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Container {machine} terminated by signal {signal}."
            ));
        }
        _ => {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Container {machine} failed due to unknown reason."
            ));
        }
    }
    Ok(ContainerStatus::Terminated(status.status))
}

extern "C" fn nop_signal_handler(_sig: libc::c_int) {}

/// A child that dies before it executes the payload interrupts what we are waiting for.
fn catch_sigchld() -> Result {
    sigprocmask_many(libc::SIG_UNBLOCK, &[libc::SIGCHLD])
        .map_err(|e| log_error_errno!(e, "Failed to change the signal mask"))?;
    // SAFETY: plain old data, for which zeroes are valid.
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = nop_signal_handler as *const () as libc::sighandler_t;
    sa.sa_flags = libc::SA_NOCLDSTOP | libc::SA_RESTART;
    // SAFETY: the handler has the right type and does nothing, so it can run at any time.
    Errno::result(unsafe { libc::sigaction(libc::SIGCHLD, &raw const sa, std::ptr::null_mut()) })
        .map_err(|e| log_error_errno!(e, "Failed to install SIGCHLD handler"))?;
    Ok(())
}

fn child_died() -> Errno {
    log_error_synthetic!(Errno::ESRCH, "Child died too early.")
}

/// Joins the user namespace we were given, and only then gets a mount namespace, which so belongs to it.
fn enter_managed_userns(userns_fd: &OwnedFd) -> Result {
    setns(userns_fd, CloneFlags::CLONE_NEWUSER)
        .map_err(|e| log_error_errno!(e, "Failed to join allocate user namespace"))?;
    reset_uid_gid().map_err(|e| log_error_errno!(e, "Failed to reset UID/GID to root"))?;
    unshare(CloneFlags::CLONE_NEWNS)
        .map_err(|e| log_error_errno!(e, "Failed to unshare file system namespace"))
}

/// The interfaces between host and container. Returns the number of the one to tell machined about.
fn setup_network(args: &Args, s: &mut ContainerState, child_netns_fd: &OwnedFd) -> Result<i32> {
    let machine = args.machine.as_deref().unwrap_or_default();
    let mut ifi = 0;

    move_network_interfaces(child_netns_fd.as_fd(), as_strs(&args.network_interfaces))?;

    if args.network_veth {
        let veth_name = if args.userns_mode != UserNamespaceMode::Managed {
            let bridge = args.network_bridge.is_some() || args.network_zone.is_some();
            let (i, name) = setup_veth(machine, &s.pid, bridge, &args.network_provided_mac)?;
            ifi = i;
            name
        } else {
            let userns_fd = s.userns_fd.as_ref().map(|f| f.as_fd());
            let (host_ifname, _) =
                nsresource_add_netif_veth(None, userns_fd, Some(child_netns_fd.as_fd()), None)
                    .map_err(|e| {
                        log_error_errno!(e, "Failed to add network interface to container")
                    })?
                    .unwrap_or_default();
            ifi = nix::net::if_::if_nametoindex(host_ifname.as_str())
                .map_err(|e| log_error_errno!(e, "Failed to resolve interface '{host_ifname}'"))?
                as i32;
            host_ifname
        };
        let bridge = match (&args.network_bridge, &args.network_zone) {
            (Some(bridge), _) => Some((bridge, false)),
            (None, Some(zone)) => Some((zone, true)),
            (None, None) => None,
        };
        s.veth_name = Some(veth_name.clone());
        if let Some((bridge, create)) = bridge {
            ifi = setup_bridge(&veth_name, bridge, create)?;
        }
    }

    setup_veth_extra(machine, &s.pid, &args.network_veth_extra)?;

    // They have to be removed later. If the setup failed half-way the kernel does that, since nothing
    // refers to them yet.
    s.veth_created = true;

    setup_macvlan(machine, &s.pid, &args.network_macvlan)?;
    setup_ipvlan(machine, &s.pid, &args.network_ipvlan)?;
    Ok(ifi)
}

/// The connections to the system bus and to the one where our scope is, as far as they are needed.
fn connect_buses(args: &Args) -> Result<(Option<Bus>, Option<Bus>)> {
    let system = args.runtime_scope == RuntimeScope::System;
    let register = args.register != Some(false);

    let mut system_bus = None;
    if register || (system && !args.keep_unit) {
        let bus =
            Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to open system bus"))?;
        bus.set_allow_interactive_authorization(args.ask_password);
        system_bus = Some(bus);
    }
    let runtime_bus = if !register && args.keep_unit {
        None
    } else if system {
        system_bus.clone()
    } else {
        Some(Bus::open_user().map_err(|e| log_error_errno!(e, "Failed to open user bus"))?)
    };
    Ok((system_bus, runtime_bus))
}

fn add_signals(m: &mut Container) {
    let event = &mut m.daemon.event;
    for signo in [libc::SIGINT, libc::SIGTERM] {
        if m.kill_signal > 0 {
            let asked = Cell::new(false);
            let _ = add_signal(
                event,
                signo,
                Rc::new(move |m: &mut Container, si| on_orderly_shutdown(m, si, &asked)),
            );
        } else {
            let _ = add_signal(
                event,
                signo,
                Rc::new(|m: &mut Container, _| m.daemon.exit(0)),
            );
        }
    }
    let _ = add_sigrtmin18(event);
    if let Err(e) = add_memory_pressure(event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
    let _ = add_signal(
        event,
        libc::SIGCHLD,
        Rc::new(|m: &mut Container, _| on_sigchld(m)),
    );
}

/// # Safety
/// `master` stays open until `m` is gone.
unsafe fn setup_forwarder(args: &Args, m: &mut Container, master: &OwnedFd) -> Result {
    let mut flags = PtyForwardFlags::IGNORE_VHANGUP;
    match args.console_mode {
        Some(ConsoleMode::ReadOnly) => flags |= PtyForwardFlags::READ_ONLY,
        Some(ConsoleMode::Interactive) => {}
        // The terminal exists, but nobody looks at it.
        _ => return Ok(()),
    }
    // SAFETY: passed on to the caller.
    unsafe { pty_forward_new(m, master.as_raw_fd(), flags) }
        .map_err(|e| log_error_errno!(e, "Failed to create PTY forwarder"))?;

    let dimension = |d: u32| (d != u32::MAX).then_some(d);
    let (width, height) = (
        dimension(args.console_width),
        dimension(args.console_height),
    );
    if width.is_some() || height.is_some() {
        let _ = pty_forward_set_width_height(m, width, height);
    }

    let Some(forward) = &mut m.forward else {
        return Ok(());
    };
    match args.background.as_deref() {
        None => match terminal_tint_color(220.0) {
            Ok(bg) => forward.set_background_color(Some(&bg)),
            Err(e) => {
                log_debug_errno_field!(
                    e,
                    "Failed to determine terminal background color, not tinting."
                );
            }
        },
        Some("") => {}
        Some(bg) => forward.set_background_color(Some(bg)),
    }
    let title = [
        "Container".to_string(),
        args.machine.clone().unwrap_or_default(),
    ];
    let _ = forward.set_window_title(Some(Glyph::BlueCircle), None, &title);
    Ok(())
}

/// Starts the container and waits for its end. `None` if it is to be started again, otherwise our exit
/// status.
#[expect(
    clippy::too_many_lines,
    reason = "one function in nspawn.c as well, and the order of the steps matters"
)]
pub fn run_container(
    args: &mut Args,
    s: &mut ContainerState,
    runtime_dir: &str,
    directory: &str,
) -> Result<Option<i32>> {
    let managed = args.userns_mode == UserNamespaceMode::Managed;
    let machine = args.machine.clone().unwrap_or_default();

    // Dropped after everything else, just before the container is killed. Otherwise that has the time to
    // complain that we are gone.
    let mut barrier;

    let unix_export_host_dir = setup_unix_export_dir_outside(args, runtime_dir)?;
    let _unix_export_cleanup = Defer(|| {
        if let Some(d) = &unix_export_host_dir {
            let _ = umount_recursive(d, MntFlags::empty());
            let _ = std::fs::remove_dir(d);
        }
    });

    // So that nobody adds users while we check whether a range is free. This is a mere safety net, the
    // ranges we take from are ours. If /etc is read-only nobody can do that anyway.
    let mut etc_passwd_lock = None;
    if args.userns_mode == UserNamespaceMode::Pick {
        match take_etc_passwd_lock(None) {
            Ok(lock) => etc_passwd_lock = Some(lock),
            Err(Errno::EROFS) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to take /etc/passwd lock")),
        }
    }

    barrier = Barrier::new().map_err(|e| log_error_errno!(e, "Cannot initialize IPC barrier"))?;
    let new_pair = || socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0);
    let (inner_socket, inner_socket_child) =
        new_pair().map_err(|e| log_error_errno!(e, "Failed to create inner socket pair"))?;
    let (outer_socket, outer_socket_child) =
        new_pair().map_err(|e| log_error_errno!(e, "Failed to create outer socket pair"))?;

    catch_sigchld()?;

    let mut child_netns_fd = None;
    if let Some(path) = &args.network_namespace_path {
        let flags = OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let fd = open(path.as_str(), flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Cannot open file {path}"))?;
        if !fd_is_namespace(fd.as_fd(), Some(NamespaceType::Net))
            .map_err(|e| log_error_errno!(e, "Failed to check {path} fs type"))?
        {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Path {path} doesn't refer to a network namespace, refusing."
            ));
        }
        child_netns_fd = Some(fd);
    }

    let pid = raw_clone(libc::SIGCHLD | if managed { 0 } else { libc::CLONE_NEWNS }).map_err(|e| {
        let hint = if e == Errno::EINVAL && !managed {
            ", do you have namespace support enabled in your kernel? (You need UTS, IPC, PID and NET namespacing \
             built in)"
        } else {
            ""
        };
        log_error_errno!(e, "clone() failed{hint}")
    })?;
    if pid == 0 {
        drop((inner_socket, outer_socket));
        let entered = match &s.userns_fd {
            Some(userns_fd) if managed => enter_managed_userns(userns_fd),
            _ => Ok(()),
        };
        barrier.set_role(BarrierRole::Child);
        let _ = reset_all_signal_handlers();
        let _ = reset_signal_mask();
        let r = entered.and_then(|()| {
            outer_child(
                args,
                &mut barrier,
                directory,
                &mut s.root,
                outer_socket_child,
                inner_socket_child.as_fd(),
                &s.fds,
                &s.fdnames,
                child_netns_fd.as_ref(),
                unix_export_host_dir.as_deref(),
            )
        });
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe {
            libc::_exit(if r.is_err() {
                libc::EXIT_FAILURE
            } else {
                libc::EXIT_SUCCESS
            })
        }
    }
    s.pid = pidref_set_pid(pid).map_err(|e| log_error_errno!(e, "Failed to allocate pidfd"))?;

    barrier.set_role(BarrierRole::Parent);
    s.fds.close(false);
    drop((inner_socket_child, outer_socket_child));
    let (inner, outer) = (inner_socket.as_fd(), outer_socket.as_fd());

    let mut mntns_fd = None;
    let mut _uid_shift_lock = None;
    if args.userns_mode != UserNamespaceMode::No {
        mntns_fd = Some(receive_one_fd(outer, 0).map_err(|e| {
            log_error_errno!(e, "Failed to receive mount namespace fd from outer child")
        })?);

        // Possibly read from the image.
        args.uid_shift = u32::from_ne_bytes(recv_bytes(outer, "read", "UID shift")?);

        if args.userns_mode == UserNamespaceMode::Pick {
            let (shift, lock) = uid_shift_pick(args.uid_shift, args.machine.as_deref())
                .map_err(|e| log_error_errno!(e, "Failed to pick suitable UID/GID range"))?;
            (args.uid_shift, _uid_shift_lock) = (shift, Some(lock));
            send_bytes(outer, &args.uid_shift.to_ne_bytes(), "UID shift")?;
        }
    }

    let r = pidref_wait_for_terminate_and_check(
        Some("(sd-namespace)"),
        &s.pid,
        WaitFlags::LOG_ABNORMAL,
    )?;
    s.pid = PidRef::default();
    if r != libc::EXIT_SUCCESS {
        return Err(Errno::EIO);
    }

    let pid = i32::from_ne_bytes(recv_bytes(outer, "read", "inner child PID")?);
    s.pid = pidref_set_pid(pid).map_err(|e| log_error_errno!(e, "Failed to allocate pidfd"))?;
    // The outer child may have generated it.
    args.uuid = Id128::from_bytes(recv_bytes(outer, "read", "container machine ID")?);
    let notify_socket = receive_one_fd(outer, 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to receive notification socket from the outer child"
        )
    })?;

    log_debug!("Init process invoked as PID {pid}");

    if args.userns_mode != UserNamespaceMode::No {
        if !barrier.place_and_sync() {
            // #1
            return Err(child_died());
        }
        if !managed {
            setup_uid_map(args, &s.pid)?;
        }
        barrier.place(); // #2
    }

    let mut ifi = 0;
    if args.private_network {
        if args.network_namespace_path.is_none() {
            if !barrier.place_and_sync() {
                // #3
                return Err(child_died());
            }
            // With a descriptor the network namespace stays even if the child exits.
            child_netns_fd =
                Some(receive_one_fd(inner, 0).map_err(|e| {
                    log_error_errno!(e, "Failed to receive child network namespace")
                })?);
        }
        if let Some(fd) = &child_netns_fd {
            ifi = setup_network(args, s, fd)?;
        }
    }

    let (system_bus, runtime_bus) = connect_buses(args)?;

    let mut m = Container {
        forward: None,
        daemon: Daemon::new()
            .map_err(|e| log_error_errno!(e, "Failed to get default event source"))?,
        pid: pidref_set_pid(s.pid.pid)
            .map_err(|e| log_error_errno!(e, "Failed to allocate pidfd"))?,
        kill_signal: args.kill_signal,
    };
    m.daemon.set_watchdog();
    if let Some(bus) = &system_bus {
        bus_attach_event(&mut m, bus, 0)
            .map_err(|e| log_error_errno!(e, "Failed to attach system bus to event loop"))?;
    }
    if args.runtime_scope != RuntimeScope::System
        && let Some(bus) = &runtime_bus
    {
        bus_attach_event(&mut m, bus, 0)
            .map_err(|e| log_error_errno!(e, "Failed to attach user bus to event loop"))?;
    }

    // Without a scope of its own the container goes to its control group now, so that it is there when
    // it is registered. Otherwise later, when there is a unit.
    let mut scope_allocated = false;
    if args.keep_unit {
        create_subcgroup(
            &s.pid,
            true,
            args.uid_shift,
            s.userns_fd.as_ref().map(|f| f.as_fd()),
        )?;
    } else if let Some(bus) = &runtime_bus {
        // As the controller of the scope we are asked by the service manager to stop it.
        bus_match_signal_async_floating(
            &mut m,
            bus,
            Some("org.freedesktop.systemd1"),
            None,
            Some("org.freedesktop.systemd1.Scope"),
            Some("RequestStop"),
            Rc::new(|m: &mut Container, _| {
                on_request_stop(m);
                false
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to request RequestStop match"))?;

        allocate_scope(bus, args, &s.pid)?;
        scope_allocated = true;
    }

    let scope = (args.runtime_scope == RuntimeScope::System).then_some(RuntimeScope::System);
    let mut machine_ctx = MachineRegistrationContext::new(scope, system_bus, runtime_bus.clone());
    if args.register != Some(false) {
        let reg = MachineRegistration {
            name: &machine,
            id: args.uuid,
            service: &args.container_service_name,
            class: "container",
            pidref: Some(&s.pid),
            root_directory: args.directory.as_deref(),
            local_ifindex: ifi,
            ..Default::default()
        };
        register_machine_with_fallback_and_log(&mut machine_ctx, &reg, args.register.is_none())?;
    }

    if args.keep_unit && (args.slice.is_some() || !args.property.is_empty()) {
        log_notice!(
            "Machine and scope registration turned off, --slice= and --property= settings will have no effect."
        );
    }

    if !args.keep_unit {
        create_subcgroup(
            &s.pid,
            false,
            args.uid_shift,
            s.userns_fd.as_ref().map(|f| f.as_fd()),
        )?;
    }

    // Everything is set up on our side, including the control group.
    barrier.place(); // #4

    // From now on it is an event.
    sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGCHLD])
        .map_err(|e| log_error_errno!(e, "Failed to change the signal mask"))?;
    default_signals(&[libc::SIGCHLD])
        .map_err(|e| log_error_errno!(e, "Failed to reset SIGCHLD"))?;

    m.daemon
        .event
        .add_io_owned(
            notify_socket,
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Container, _, fired| match fired {
                Fired::Io { fd, .. } => dispatch_notify(m, fd),
                _ => Ok(()),
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate notify event source"))?;

    // The child has mounted its own procfs and sysfs now, so ours can go.
    if !barrier.sync() {
        // #5.1
        return Err(child_died());
    }
    if args.userns_mode != UserNamespaceMode::No
        && !managed
        && let Some(mntns_fd) = mntns_fd.take()
    {
        wipe_fully_visible_api_fs(mntns_fd.as_fd())?;
    }
    if !barrier.place() {
        // #5.2
        return Err(child_died());
    }

    // The range is in use, so machined makes it known to getpwuid().
    drop(etc_passwd_lock.take());

    let _ = sd_notify(
        false,
        &format!("STATUS=Container started.\nX_NSPAWN_LEADER_PID={pid}"),
    );
    if !args.notify_ready
        && let Err(e) = sd_notify(false, "READY=1\n")
    {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }

    // Nothing needs an authorization anymore, and the terminal is for the container alone.
    polkit_agent_close();

    add_signals(&mut m);

    // This only has to stay open.
    let fd_kmsg_fifo = receive_one_fd(inner, 0)
        .map_err(|e| log_error_errno!(e, "Failed to receive kmsg fifo from inner child"))?;

    if !args.expose_ports.is_empty() {
        let (ports, expose_args) = (args.expose_ports.clone(), s.expose_args.clone());
        let on_address_change: AddressHandler<Container> = Rc::new(move |_, rtnl| {
            expose_args.borrow_mut().execute(rtnl, &ports);
        });
        let rtnl = expose_port_watch_rtnl(&mut m, inner, &on_address_change)?;
        on_address_change(&mut m, &rtnl);
    }

    let _osc_context = (matches!(
        args.console_mode,
        Some(ConsoleMode::Interactive | ConsoleMode::ReadOnly)
    ) && !terminal_is_dumb())
    .then(|| {
        let (seq, id) = osc_context_open_container(Some(&machine));
        osc_context_print(&seq);
        Defer(move || {
            if let Some(seq) = osc_context_close(id) {
                osc_context_print(&seq);
            }
        })
    });

    if args.console_mode != Some(ConsoleMode::Pipe) {
        let fd = receive_one_fd(inner, 0).map_err(|e| {
            log_error_errno!(e, "Failed to receive master pty from the inner child")
        })?;
        let fd = s.master.insert(fd);
        // SAFETY: `s` outlives `m`, and nobody takes it out of there before.
        unsafe { setup_forwarder(args, &mut m, fd)? };
    }
    drop(inner_socket);

    // The scope is terminated after the main loop.
    m.daemon.close_on_exit = false;
    let r = event_loop(&mut m);
    pty_forward_on_exit(&mut m);
    r.map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;

    if scope_allocated && let Some(bus) = &runtime_bus {
        let _ = terminate_scope(bus, &machine);
    }
    let _ = pidref_kill(&s.pid, libc::SIGKILL);
    drop(fd_kmsg_fifo);

    if args.private_network
        && !managed
        && let Some(fd) = &child_netns_fd
    {
        move_back_network_interfaces(fd.as_fd(), &args.network_interfaces)?;
        remove_macvlan(fd.as_fd(), &args.network_macvlan)?;
    }

    let r = wait_for_container(args, &mut s.pid);
    unregister_machine_with_fallback_and_log(&machine_ctx, &machine);

    match r? {
        // That one is special only if it comes from us.
        ContainerStatus::Terminated(EXIT_FORCE_RESTART) => return Ok(Some(libc::EXIT_FAILURE)),
        ContainerStatus::Terminated(status) => return Ok(Some(status)),
        ContainerStatus::Rebooted => {}
    }

    // As a service we have the service manager restart all of it, since the attributes of our control
    // group may be meant to start afresh, too. See RestartForceExitStatus= in the unit file.
    if args.keep_unit {
        return Ok(Some(EXIT_FORCE_RESTART));
    }

    s.expose_args.borrow_mut().flush(&args.expose_ports);
    let _ = remove_veth_links(s.veth_name.as_deref(), &args.network_veth_extra);
    s.veth_created = false;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs /run/systemd"]
    fn picked_ranges_are_aligned() {
        let (shift, _lock) = uid_shift_pick(0, Some("foo")).unwrap();
        assert_eq!(shift & 0xffff, 0);
        assert!((CONTAINER_UID_BASE_MIN..=CONTAINER_UID_BASE_MAX).contains(&shift));
    }
}
