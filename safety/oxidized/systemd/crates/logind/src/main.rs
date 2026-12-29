//! `src/login/logind.c`: the daemon that keeps track of who is logged in.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod logind;
mod logind_action;
mod logind_brightness;
mod logind_button;
mod logind_core;
mod logind_dbus;
mod logind_dbus_boot;
mod logind_device;
mod logind_inhibit;
mod logind_polkit;
mod logind_seat;
mod logind_seat_dbus;
mod logind_session;
mod logind_session_dbus;
mod logind_session_device;
mod logind_shutdown;
mod logind_user;
mod logind_user_dbus;
mod logind_utmp;
mod logind_varlink;
mod logind_wall;
mod state_file;
mod table;
#[cfg(test)]
mod tests;
mod timer;

use std::ffi::OsString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat, umask};
use nix::unistd::{AccessFlags, access};
use sd_basic::daemon_util::{
    NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_reloading, notify_remove_fd_warn,
    notify_start,
};
use sd_basic::devnum_util::format_devnum;
use sd_basic::errno::errno_of;
use sd_basic::escape::{UnescapeFlags, cunescape};
use sd_basic::fs_util::unlink_or_warn;
use sd_basic::label_util::mac_init;
use sd_basic::log::log_set_facility;
use sd_basic::mkdir::mkdir_label;
use sd_basic::parse_util::safe_atou;
use sd_basic::pidref::{pidref_is_set, pidref_set_pidfd_consume};
use sd_basic::process_util::pid_is_valid;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds_with_names, sd_notify};
use sd_basic::signal_util::ignore_signals;
use sd_basic::stat_util::fd_inode_same;
use sd_basic::terminal_util::{open_terminal, vt_release};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, now};
use sd_basic::user_util::parse_uid;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_warning,
    log_warning_errno,
};
use sd_bus::{Bus, Message};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_daemon_shared::bus_event::{
    BusReplyHandler, bus_attach_event, bus_call_async_floating, bus_match_signal_async_floating,
    bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::bus_add_implementation;
use sd_daemon_shared::daemon::run as event_run;
use sd_daemon_shared::event_source::add_signal;
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_device::{
    Device as SdDevice, DeviceAction, DeviceEnumerator, DeviceMonitor, log_device_warning_errno,
};
use sd_event::{Enabled, PRIORITY_IDLE};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};

use crate::logind::{Manager, SessionId};
use crate::logind_action::{HandleAction, manager_handle_action};
use crate::logind_button::{button_check_switches, button_free};
use crate::logind_core::*;
use crate::logind_dbus::*;
use crate::logind_device::device_free;
use crate::logind_inhibit::{
    InhibitWhat, inhibitor_free, inhibitor_is_orphan, inhibitor_load, inhibitor_start,
    inhibitor_stop,
};
use crate::logind_seat::{
    manager_process_device_triggered_by_seat, seat_free, seat_may_gc, seat_preallocate_vts,
    seat_read_active_vt, seat_start, seat_stop,
};
use crate::logind_session::{
    SessionState, session_add_to_gc_queue, session_finalize, session_free, session_get_state,
    session_leave_vt, session_load, session_may_gc, session_set_leader, session_start,
    session_stop,
};
use crate::logind_session_device::session_device_attach_fd;
use crate::logind_user::{
    user_add_to_gc_queue, user_finalize, user_free, user_load, user_may_gc, user_start, user_stop,
};
use crate::logind_utmp::{manager_connect_utmp, manager_read_utmp};
use crate::logind_varlink::{manager_varlink_done, manager_varlink_init};

/// Everything goes in the order in which its owner would let go of it, as sessions and devices still have things to do
/// then.
fn manager_free(mut m: Manager) {
    while let Some(d) = m.devices.first() {
        device_free(&mut m, d);
    }
    while let Some(s) = m.seats.first() {
        seat_free(&mut m, s);
    }
    while let Some(s) = m.sessions.first() {
        session_free(&mut m, s);
    }
    while let Some(u) = m.users.first() {
        user_free(&mut m, u);
    }
    while let Some(i) = m.inhibitors.first() {
        inhibitor_free(&mut m, i);
    }
    while let Some(b) = m.buttons.first() {
        button_free(&mut m, b);
    }
    if m.unlink_nologin {
        let _ = unlink_or_warn("/run/nologin");
    }
    manager_varlink_done(&mut m);
}

/// All of them, and the first error.
fn gather(r: &mut Result, k: Result) {
    if r.is_ok() {
        *r = k;
    }
}

/// Finds the devices that make a seat.
fn manager_enumerate_devices(m: &mut Manager) -> Result {
    let mut e = DeviceEnumerator::new();
    e.add_match_tag("master-of-seat");
    let mut r = Ok(());
    for d in e.devices() {
        if d.is_processed() == Ok(true) {
            gather(&mut r, manager_process_seat_device(m, &d));
        }
    }
    r
}

fn manager_enumerate_buttons(m: &mut Manager) -> Result {
    if manager_all_buttons_ignored(m) {
        return Ok(());
    }
    let mut e = DeviceEnumerator::new();
    e.add_match_subsystem("input", true);
    e.add_match_tag("power-switch");
    let mut r = Ok(());
    for d in e.devices() {
        if d.is_processed() == Ok(true) {
            gather(&mut r, manager_process_button_device(m, &d).map(drop));
        }
    }
    r
}

/// The names of the regular files in a directory that need not exist.
fn list_files(path: &str) -> Result<Vec<String>> {
    let d = match std::fs::read_dir(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(log_error_errno!(errno_of(&e), "Failed to open {path}/")),
    };
    let mut l = Vec::new();
    for de in d {
        let de = de.map_err(|e| errno_of(&e))?;
        let name = de.file_name().to_string_lossy().into_owned();
        if de.file_type().is_ok_and(|t| t.is_file())
            && !name.starts_with('.')
            && !name.ends_with('~')
        {
            l.push(name);
        }
    }
    Ok(l)
}

/// Seats are not read back, there is nothing of interest in their files. Those of seats that are gone are deleted.
fn manager_enumerate_seats(m: &Manager) -> Result {
    for name in list_files("/run/systemd/seats")? {
        if m.seats.find(&name).is_none()
            && let Err(e) = std::fs::remove_file(format!("/run/systemd/seats/{name}"))
        {
            log_warning_errno!(
                errno_of(&e),
                "Failed to remove /run/systemd/seats/{name}, ignoring"
            );
        }
    }
    Ok(())
}

fn manager_enumerate_linger_users(m: &mut Manager) -> Result {
    let mut r = Ok(());
    for name in list_files("/var/lib/systemd/linger")? {
        let k = match cunescape(&name, UnescapeFlags::empty()) {
            Err(e) => Err(log_warning_errno!(
                e,
                "Failed to unescape username '{name}', ignoring"
            )),
            Ok(n) => manager_add_user_by_name(m, &n)
                .map(drop)
                .map_err(|e| log_warning_errno!(e, "Couldn't add lingering user {name}, ignoring")),
        };
        gather(&mut r, k);
    }
    r
}

fn manager_enumerate_users(m: &mut Manager) -> Result {
    let mut r = manager_enumerate_linger_users(m);
    for name in list_files("/run/systemd/users")? {
        let u = parse_uid(&name)
            .map_err(|e| {
                log_warning_errno!(
                    e,
                    "Failed to parse filename /run/systemd/users/{name} as UID, ignoring"
                )
            })
            .and_then(|uid| {
                manager_add_user_by_uid(m, uid).map_err(|e| {
                    log_warning_errno!(e, "Failed to add user by filename {name}, ignoring")
                })
            });
        match u {
            Ok(u) => {
                user_add_to_gc_queue(m, u);
                gather(&mut r, user_load(m, u));
            }
            Err(e) => gather(&mut r, Err(e)),
        }
    }
    r
}

/// What a descriptor is that the service manager kept: the pidfd of the leader of a session, or one of its devices.
fn parse_fdname(fdname: &str) -> Result<(&str, Option<libc::dev_t>)> {
    let parts: Vec<&str> = fdname.split('-').collect();
    match parts[..] {
        ["session", id, "leader", ..] => Ok((id, None)),
        ["session", id, "device", major, minor, ..] => Ok((
            id,
            Some(libc::makedev(safe_atou(major)?, safe_atou(minor)?)),
        )),
        _ => Err(Errno::EINVAL),
    }
}

fn deliver_session_device_fd(
    m: &mut Manager,
    s: SessionId,
    fdname: &str,
    fd: &mut Option<OwnedFd>,
    devno: libc::dev_t,
) -> Result {
    let session = &mut m[s];
    let id = &session.id;
    // Devices can go away at any time.
    let st = fstat(fd.as_ref().ok_or(Errno::EBADF)?).map_err(|e| {
        log_debug_errno!(e, "Failed to stat device fd '{fdname}' for session '{id}'")
    })?;
    if st.st_mode & libc::S_IFMT != libc::S_IFCHR || st.st_rdev != devno {
        log_debug!("Device fd '{fdname}' doesn't point to the expected character device node.");
        return Err(Errno::ENODEV);
    }
    let Some(sd) = session.devices.get_mut(&devno) else {
        log_warning!(
            "Got session device fd '{fdname}' [{}], but not present in session state.",
            format_devnum(devno)
        );
        return Err(Errno::ENODEV);
    };
    log_debug!(
        "Attaching session device fd '{fdname}' [{}] to session '{id}'.",
        format_devnum(devno)
    );
    if let Some(fd) = fd.take() {
        session_device_attach_fd(sd, fd, session.was_active);
    }
    Ok(())
}

fn deliver_session_leader_fd(m: &mut Manager, s: SessionId, fd: &mut Option<OwnedFd>) -> Result {
    let session = &m[s];
    let id = &session.id;
    let pidfd = fd.as_ref().ok_or(Errno::EBADF)?;

    if let Some(leader) = &session.leader.fd
        && pidref_is_set(&session.leader)
    {
        // The state file has the ID of the pidfd, and that was enough.
        let same = fd_inode_same(pidfd.as_fd(), leader.as_fd()).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to compare pidfd with deserialized leader for session '{id}'"
            )
        });
        if same? {
            return Ok(());
        }
        log_warning!(
            "Got leader pidfd for session '{id}' which mismatches with the deserialized process, resetting with pidfd."
        );
    } else if !pid_is_valid(session.deserialized_pid) {
        log_warning!("Got leader pidfd for session '{id}', but LEADER= is not set, refusing.");
        return Err(Errno::EOWNERDEAD);
    }

    let leader = pidref_set_pidfd_consume(pidfd.try_clone().map_err(|e| errno_of(&e))?).map_err(
        |e| match e {
            Errno::ESRCH => sd_basic::log_full_errno_field!(
                sd_basic::log::LOG_WARNING,
                e,
                "Leader of session '{id}' is gone while deserializing."
            ),
            e => log_warning_errno!(e, "Failed to create reference to leader of session '{id}'"),
        },
    )?;
    *fd = None;

    if leader.pid != session.deserialized_pid {
        log_warning!(
            "Leader from pidfd ({}) doesn't match with LEADER={} for session '{id}', proceeding anyway.",
            leader.pid,
            session.deserialized_pid
        );
    }
    session_set_leader(m, s, leader).map(drop).map_err(|e| {
        log_warning_errno!(e, "Failed to attach leader pidfd for session '{}'", m[s].id)
    })
}

fn manager_attach_session_fd_one(m: &mut Manager, fdname: &str, fd: OwnedFd) -> Result {
    let mut fd = Some(fd);
    let r = parse_fdname(fdname)
        .map_err(|e| log_warning_errno!(e, "Failed to parse stored fd name '{fdname}'"))
        .and_then(|(id, devno)| {
            let Some(s) = m.sessions.find(id) else {
                log_debug!("Cannot attach fd '{fdname}' to unknown session '{id}', ignoring.");
                return Err(Errno::ENXIO);
            };
            match devno {
                Some(devno) => deliver_session_device_fd(m, s, fdname, &mut fd, devno),
                None => deliver_session_leader_fd(m, s, &mut fd),
            }
        });
    // Nobody has a use for it, so the service manager does not have to keep it any longer.
    if r.is_err() && fd.is_some() {
        let _ = notify_remove_fd_warn(fdname);
    }
    r
}

fn manager_enumerate_sessions(m: &mut Manager) -> Result {
    let mut r = Ok(());
    for name in list_files("/run/systemd/sessions")? {
        let k = manager_add_session(m, &name)
            .map_err(|e| {
                log_warning_errno!(e, "Failed to add session by filename {name}, ignoring")
            })
            .and_then(|s| {
                session_add_to_gc_queue(m, s);
                match session_load(m, s) {
                    Err(e) if e != Errno::ESRCH => Err(log_warning_errno!(
                        e,
                        "Failed to deserialize session '{name}', ignoring"
                    )),
                    _ => Ok(()),
                }
            });
        gather(&mut r, k);
    }
    r
}

/// Returns the socket for Varlink, if there is one among them.
fn manager_enumerate_fds(m: &mut Manager) -> (Result, Option<OwnedFd>) {
    let fdnames = match sd_listen_fds_with_names(true) {
        Ok(fdnames) => fdnames,
        Err(e) => {
            return (
                Err(log_error_errno!(e, "Failed to acquire passed fd list")),
                None,
            );
        }
    };
    let (mut r, mut varlink_fd) = (Ok(()), None);
    for (i, fdname) in fdnames.iter().enumerate() {
        // SAFETY: the service manager passed this descriptor to us, and nobody else looks at them.
        let fd = unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START + i as i32) };
        if fdname == "varlink" {
            varlink_fd = Some(fd);
        } else {
            gather(&mut r, manager_attach_session_fd_one(m, fdname, fd));
        }
    }
    (r, varlink_fd)
}

fn manager_enumerate_inhibitors(m: &mut Manager) -> Result {
    let mut r = Ok(());
    for name in list_files("/run/systemd/inhibit")? {
        let k = manager_add_inhibitor(m, &name)
            .map_err(|e| log_warning_errno!(e, "Couldn't add inhibitor {name}, ignoring"))
            .and_then(|i| inhibitor_load(m, i));
        gather(&mut r, k);
    }
    r
}

/// Whether the device has a seat of its own, for which there is another monitor.
fn is_master_of_seat(device: &SdDevice) -> bool {
    device.has_current_tag("master-of-seat")
}

/// Whether we made udevd process the device, in which case starting the seat once more would do so again and again.
fn is_triggered_by_us(m: &mut Manager, device: &SdDevice) -> bool {
    manager_process_device_triggered_by_seat(m, device).unwrap_or_else(|e| {
        log_device_warning_errno!(
            device,
            e,
            "Failed to process seat device event triggered by us, ignoring"
        );
        true
    })
}

fn manager_dispatch_seat_udev(m: &mut Manager, device: &SdDevice) {
    if is_triggered_by_us(m, device) {
        return;
    }
    if let Err(e) = manager_process_seat_device(m, device) {
        log_device_warning_errno!(device, e, "Failed to process seat device, ignoring");
    }
}

fn manager_dispatch_device_udev(m: &mut Manager, device: &SdDevice) {
    if !is_master_of_seat(device) {
        manager_dispatch_seat_udev(m, device);
    }
}

fn manager_dispatch_uaccess_udev(m: &mut Manager, device: &SdDevice) {
    if is_master_of_seat(device) {
        return;
    }
    match device.in_subsystem(&["input", "graphics", "drm"]) {
        // The other monitor deals with these.
        Ok(true) => return,
        Ok(false) => (),
        Err(e) => {
            log_device_warning_errno!(device, e, "Failed to check device subsystem, ignoring");
            return;
        }
    }
    is_triggered_by_us(m, device);
}

fn manager_dispatch_vcsa_udev(m: &mut Manager, device: &SdDevice) {
    // The device of a terminal goes away when it is deallocated, but ours have to stay.
    if matches!(device.sysname_startswith(&["vcsa"]), Ok(Some(_)))
        && device.is_for_action(DeviceAction::Remove)
        && let Some(seat0) = m.seat0
    {
        let _ = seat_preallocate_vts(m, seat0);
    }
}

fn manager_dispatch_button_udev(m: &mut Manager, device: &SdDevice) {
    if let Ok(Some((b, true))) = manager_process_button_device(m, device) {
        let _ = button_check_switches(m, b);
    }
}

fn manager_reserve_vt(m: &mut Manager) {
    if m.reserve_vt == 0 {
        return;
    }
    let p = format!("/dev/tty{}", m.reserve_vt);
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    match open(p.as_str(), flags, Mode::empty()) {
        Ok(fd) => m.reserve_vt_fd = Some(fd),
        // There are systems without terminals.
        Err(Errno::ENOENT) => (),
        Err(e) => drop(log_warning_errno!(e, "Failed to pin reserved VT")),
    }
}

fn manager_connect_bus(m: &mut Manager) -> Result {
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
    m.bus = Some(bus.clone());

    let objects = m.daemon.bus_event.objects.clone();
    bus_add_implementation(&objects, &MANAGER_OBJECT, &BusObject::Manager)?;
    bus_add_implementation(&objects, &log_control_object(), &BusObject::Manager)?;

    bus_attach_event(m, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;

    let systemd = BUS_SYSTEMD_MGR;
    type Handler = fn(&mut Manager, &Message) -> bool;
    let matches: [(Option<&str>, &str, &str, Handler); 4] = [
        (
            Some(systemd.path),
            systemd.interface,
            "JobRemoved",
            match_job_removed,
        ),
        (
            Some(systemd.path),
            systemd.interface,
            "UnitRemoved",
            match_unit_removed,
        ),
        (
            None,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            match_properties_changed,
        ),
        (
            Some(systemd.path),
            systemd.interface,
            "Reloading",
            match_reloading,
        ),
    ];
    for (path, interface, member, handler) in matches {
        bus_match_signal_async_floating(
            m,
            &bus,
            Some(systemd.destination),
            path,
            Some(interface),
            Some(member),
            Rc::new(handler),
        )
        .map_err(|e| log_error_errno!(e, "Failed to request match for {member}"))?;
    }

    // As sd-bus does for calls whose reply nobody looks at.
    let ignore: BusReplyHandler<Manager> = Rc::new(|_, reply| {
        if let Some(e) = reply.error() {
            log_debug!("Failed to subscribe to signals of the service manager, ignoring: {e}");
        }
    });
    bus_message_new_method_call(&bus, &systemd, "Subscribe")
        .and_then(|message| bus_call_async_floating(m, &bus, message, 0, ignore))
        .map_err(|e| log_error_errno!(e, "Failed to enable subscription"))?;

    bus_request_name_async(m, &bus, "org.freedesktop.login1", 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))
}

/// The kernel asks to be allowed to switch to another terminal, which has to be answered at once.
fn manager_vt_switch(m: &mut Manager) {
    let Some(seat0) = m.seat0 else { return };
    let _ = seat_read_active_vt(m, seat0);

    // It is asked for the terminal that is in the foreground, and nothing else can happen until there is an answer.
    let active = m[seat0].active.filter(|s| m[*s].vtnr > 0);
    let Some(active) = active else {
        log_warning!("Received VT_PROCESS signal without a registered session, restoring VT.");
        // Releasing the terminal went wrong before. Without another attempt nobody could switch away from it anymore.
        let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
        match open_terminal("/dev/tty0", flags) {
            Err(e) => drop(log_warning_errno!(e, "Failed to open current VT, ignoring")),
            Ok(fd) => {
                if let Err(e) = vt_release(fd.as_fd(), true) {
                    log_warning_errno!(e, "Failed to release current VT, ignoring");
                }
            }
        }
        return;
    };

    // There can be several sessions on one terminal, and it is the one with a controller that was meant.
    let vtnr = m[active].vtnr;
    let on_vt = m[seat0]
        .sessions
        .iter()
        .copied()
        .filter(|s| m[*s].vtnr == vtnr);
    if let Some(s) = std::iter::once(active)
        .chain(on_vt)
        .find(|s| m[*s].vtfd.is_some())
    {
        session_leave_vt(m, s);
    }
}

fn manager_connect_console(m: &mut Manager) -> Result {
    // Containers and some machines have none.
    if access("/dev/tty0", AccessFlags::F_OK).is_err() {
        return Ok(());
    }
    const ACTIVE: &str = "/sys/class/tty/tty0/active";
    let fd = match open(
        ACTIVE,
        OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e @ Errno::ENOENT) => {
            log_warning_errno!(
                e,
                "System has /dev/tty0 but not {ACTIVE} which is broken, ignoring"
            );
            return Ok(());
        }
        Err(e) => return Err(log_error_errno!(e, "Failed to open {ACTIVE}")),
    };

    let handler = Rc::new(|m: &mut Manager, _, _| {
        if let Some(seat0) = m.seat0 {
            let _ = seat_read_active_vt(m, seat0);
        }
        Ok(())
    });
    m.daemon
        .event
        .add_io(fd.as_raw_fd(), 0, handler)
        .map_err(|e| log_error_errno!(e, "Failed to watch foreground console"))?;
    m.console_active_fd = Some(fd);

    // The first signal is sent when a terminal is to be left, the second one when it is entered, which we do not care
    // about but have to name one for.
    ignore_signals(&[libc::SIGRTMIN() + 1])?;
    add_signal(
        &mut m.daemon.event,
        libc::SIGRTMIN(),
        Rc::new(|m: &mut Manager, _| manager_vt_switch(m)),
    )
    .map(drop)
    .map_err(|e| log_error_errno!(e, "Failed to subscribe to SIGRTMIN+0 signal"))
}

type GetMonitor = fn(&mut Manager) -> &mut Option<DeviceMonitor>;

fn manager_start_monitor(
    m: &mut Manager,
    get: GetMonitor,
    description: &'static str,
    filter: impl FnOnce(&mut DeviceMonitor),
    dispatch: fn(&mut Manager, &SdDevice),
) -> Result {
    let mut monitor = DeviceMonitor::new()?;
    filter(&mut monitor);
    monitor.start()?;
    monitor.set_description(Some(description));

    let handler = Rc::new(move |m: &mut Manager, _, _| {
        if let Some(monitor) = get(m)
            && let Some(device) = monitor.receive()?
        {
            dispatch(m, &device);
        }
        Ok(())
    });
    let source = m
        .daemon
        .event
        .add_io(monitor.fd().as_raw_fd(), libc::EPOLLIN as u32, handler)?;
    m.daemon.event.set_description(source, description);
    *get(m) = Some(monitor);
    Ok(())
}

fn manager_connect_udev(m: &mut Manager) -> Result {
    manager_start_monitor(
        m,
        |m| &mut m.device_seat_monitor,
        "seat",
        |monitor| {
            monitor.filter_add_match_tag("master-of-seat");
        },
        manager_dispatch_seat_udev,
    )?;
    manager_start_monitor(
        m,
        |m| &mut m.device_monitor,
        "input,graphics,drm",
        |monitor| {
            for s in ["input", "graphics", "drm"] {
                monitor.filter_add_match_subsystem_devtype(s, None);
            }
        },
        manager_dispatch_device_udev,
    )?;
    manager_start_monitor(
        m,
        |m| &mut m.device_uaccess_monitor,
        "uaccess",
        |monitor| {
            monitor.filter_add_match_tag("uaccess");
        },
        manager_dispatch_uaccess_udev,
    )?;

    if !manager_all_buttons_ignored(m) {
        manager_start_monitor(
            m,
            |m| &mut m.device_button_monitor,
            "button",
            |monitor| {
                monitor.filter_add_match_tag("power-switch");
                monitor.filter_add_match_subsystem_devtype("input", None);
            },
            manager_dispatch_button_udev,
        )?;
    }
    if m.n_autovts > 0 && m.console_active_fd.is_some() {
        manager_start_monitor(
            m,
            |m| &mut m.device_vcsa_monitor,
            "vcsa",
            |monitor| {
                monitor.filter_add_match_subsystem_devtype("vc", None);
            },
            manager_dispatch_vcsa_udev,
        )?;
    }
    Ok(())
}

fn manager_gc(m: &mut Manager, drop_not_started: bool) {
    while let Some(seat) = m.seat_gc_queue.pop() {
        m[seat].in_gc_queue = false;
        if seat_may_gc(m, seat, drop_not_started) {
            let _ = seat_stop(m, seat, false);
            seat_free(m, seat);
        }
    }

    while let Some(session) = m.session_gc_queue.pop() {
        m[session].in_gc_queue = false;
        if session_may_gc(m, session, drop_not_started)
            && session_get_state(m, session) != SessionState::Closing
        {
            let _ = session_stop(m, session, false);
        }
        // Stopping it normally means that there is a job to wait for.
        if session_may_gc(m, session, drop_not_started) {
            let _ = session_finalize(m, session);
            session_free(m, session);
        }
    }

    while let Some(user) = m.user_gc_queue.pop() {
        m[user].in_gc_queue = false;
        if user_may_gc(m, user, drop_not_started) {
            let _ = user_stop(m, user, false);
        }
        if user_may_gc(m, user, drop_not_started) {
            let _ = user_finalize(m, user);
            user_free(m, user);
        }
    }
}

fn manager_dispatch_idle_action(m: &mut Manager) -> Result {
    if m.idle_action == HandleAction::Ignore || m.idle_action_usec == 0 {
        return Ok(());
    }

    let n = now(libc::CLOCK_MONOTONIC);
    let (idle, since) = manager_get_idle_hint(m);
    let since = since.monotonic;
    let elapse = if !idle {
        m.was_idle = false;
        n + m.idle_action_usec
    } else {
        let not_before = m.idle_action_not_before_usec;
        if n >= since + m.idle_action_usec
            && (not_before == 0 || n >= not_before + m.idle_action_usec)
        {
            // New if somebody was there in the meantime, whether we noticed then or not.
            let is_edge = !m.was_idle || since >= not_before;
            m.was_idle |= is_edge;

            // The sessions are locked already.
            if m.idle_action == HandleAction::Lock && !is_edge {
                log_debug!("System idle.");
            } else {
                log_info!("System idle. Will {} now.", m.idle_action.verb());
            }
            let action = m.idle_action;
            let _ = manager_handle_action(m, InhibitWhat::empty(), action, false, is_edge, None);
            m.idle_action_not_before_usec = n;
        }
        since.max(m.idle_action_not_before_usec) + m.idle_action_usec
    };

    if let Some(source) = m.idle_action_event_source {
        let event = &mut m.daemon.event;
        event
            .set_time(source, elapse)
            .map_err(|e| log_error_errno!(e, "Failed to set idle event timer"))?;
        return event
            .set_enabled(source, Enabled::OneShot)
            .map_err(|e| log_error_errno!(e, "Failed to enable idle event timer"));
    }
    let accuracy = m.idle_action_usec.min(30 * USEC_PER_SEC);
    let handler = Rc::new(|m: &mut Manager, _, _| manager_dispatch_idle_action(m));
    let event = &mut m.daemon.event;
    let source = event
        .add_time(libc::CLOCK_MONOTONIC, elapse, accuracy, handler)
        .map_err(|e| log_error_errno!(e, "Failed to add idle event source"))?;
    event
        .set_priority(source, PRIORITY_IDLE + 10)
        .map_err(|e| log_error_errno!(e, "Failed to set idle event source priority"))?;
    m.idle_action_event_source = Some(source);
    Ok(())
}

fn manager_dispatch_reload_signal(m: &mut Manager) {
    let _ = notify_reloading();

    manager_reset_config(m);
    match manager_parse_config_file(m) {
        Ok(()) => log_info!("Config file reloaded."),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to parse config file, using defaults"
        )),
    }
    let _ = sd_notify(false, NOTIFY_READY_MESSAGE);
}

fn manager_startup(m: &mut Manager) -> Result {
    add_signal(
        &mut m.daemon.event,
        libc::SIGHUP,
        Rc::new(|m: &mut Manager, _| manager_dispatch_reload_signal(m)),
    )
    .map_err(|e| log_error_errno!(e, "Failed to register SIGHUP handler"))?;

    manager_connect_utmp(m);
    manager_connect_console(m)?;
    manager_connect_udev(m).map_err(|e| log_error_errno!(e, "Failed to create udev watchers"))?;
    manager_connect_bus(m)?;

    let seat0 =
        manager_add_seat(m, "seat0").map_err(|e| log_error_errno!(e, "Failed to add seat0"))?;
    m.seat0 = Some(seat0);

    let holdoff = m.holdoff_timeout_usec;
    if let Err(e) = manager_set_lid_switch_ignore(m, holdoff) {
        log_warning_errno!(e, "Failed to set up lid switch ignore event source");
    }

    if let Err(e) = manager_enumerate_devices(m) {
        log_warning_errno!(e, "Device enumeration failed");
    }
    if let Err(e) = manager_enumerate_seats(m) {
        log_warning_errno!(e, "Seat enumeration failed");
    }
    if let Err(e) = manager_enumerate_users(m) {
        log_warning_errno!(e, "User enumeration failed");
    }
    if let Err(e) = manager_enumerate_sessions(m) {
        log_warning_errno!(e, "Session enumeration failed");
    }
    let (r, varlink_fd) = manager_enumerate_fds(m);
    if let Err(e) = r {
        log_warning_errno!(e, "File descriptor enumeration failed");
    }
    if let Err(e) = manager_enumerate_inhibitors(m) {
        log_warning_errno!(e, "Inhibitor enumeration failed");
    }
    if let Err(e) = manager_enumerate_buttons(m) {
        log_warning_errno!(e, "Button enumeration failed");
    }
    manager_varlink_init(m, varlink_fd)?;
    manager_load_scheduled_shutdown(m);

    // Before anything is started for what is not there anymore.
    manager_gc(m, false);

    manager_reserve_vt(m);
    let _ = manager_read_utmp(m);

    for seat in m.seats.ids() {
        let _ = seat_start(m, seat);
    }
    for user in m.users.ids() {
        let _ = user_start(m, user);
    }
    for session in m.sessions.ids() {
        let _ = session_start(m, session, None);
    }
    for inhibitor in m.inhibitors.ids() {
        inhibitor_start(m, inhibitor);
        if inhibitor_is_orphan(&m[inhibitor]) {
            inhibitor_stop(m, inhibitor);
            inhibitor_free(m, inhibitor);
        }
    }
    for button in m.buttons.ids() {
        let _ = button_check_switches(m, button);
    }
    let _ = manager_dispatch_idle_action(m);
    Ok(())
}

fn manager_run(m: &mut Manager) -> Result {
    while !m.is_exiting() {
        manager_gc(m, true);
        if !manager_dispatch_delayed(m, false) {
            event_run(m, USEC_INFINITY)?;
        }
    }
    // As `sd_bus_attach_event()` does at the end of the loop. The controllers of sessions must not hear about what happens
    // from here on: a restart is no reason for them to let go of their devices.
    if let Ok(bus) = m.bus() {
        bus.flush_close();
    }
    Ok(())
}

static CLI: Cli<()> = service_cli(&[LOGIND_COMMAND]);
const LOGIND_COMMAND: Item<()> = service_command(
    &["systemd-logind"],
    "Manage user logins and devices and privileged operations.",
    &["systemd-logind.service(8)"],
    OPTION_GROUPS_BUS,
);

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_set_facility(libc::LOG_AUTH);
    log_setup();

    static OBJECTS: &[LoginObject] = &[MANAGER_OBJECT, log_control_object()];
    if !service_parse_argv(&CLI, OBJECTS, None, argv)? {
        return Ok(0);
    }

    umask(Mode::from_bits_truncate(0o022));
    mac_init()?;

    // Programs take the first one for a sign that we are there, and watch all of them.
    for path in [
        "/run/systemd/seats",
        "/run/systemd/users",
        "/run/systemd/sessions",
    ] {
        let _ = mkdir_label(path, 0o755);
    }

    let mut m =
        Manager::new().map_err(|e| log_error_errno!(e, "Failed to allocate manager object"))?;
    let _ = manager_parse_config_file(&mut m);

    let r = manager_startup(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to fully start up daemon"))
        .and_then(|()| {
            let _notify = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
            manager_run(&mut m)
        });
    manager_free(m);
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
