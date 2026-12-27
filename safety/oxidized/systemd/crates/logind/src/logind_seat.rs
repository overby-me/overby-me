//! `src/login/logind-seat.c`: seats, and which of their sessions is in the foreground.

use std::collections::HashSet;
use std::os::fd::AsFd;

use nix::dir::Dir;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{Whence, lseek, read};
use sd_basic::errno::errno_is_device_absent_or_empty;
use sd_basic::fd_util::fd_get_path;
use sd_basic::id128::Id128;
use sd_basic::log::LOG_INFO;
use sd_basic::sd_messages::{SD_MESSAGE_SEAT_START, SD_MESSAGE_SEAT_STOP};
use sd_basic::stat_util::stat_verify_device_node;
use sd_basic::string_util::truncate_nl;
use sd_basic::terminal_util::{chvt, open_terminal, vtnr_from_tty};
use sd_basic::time::DualTimestamp;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_struct};
use sd_device::{
    Device as SdDevice, DeviceAction, DeviceEnumerator, log_device_debug, log_device_debug_errno,
    log_device_uevent,
};
use sd_varlink::json::{self, Builder, Value};

use crate::logind::{DeviceId, Manager, SeatId, SessionId};
use crate::logind_core::{IdleHint, manager_spawn_autovt};
use crate::logind_device::device_free;
use crate::logind_seat_dbus::{seat_send_changed, seat_send_signal};
use crate::logind_session::{
    SessionState, session_activate, session_free, session_get_idle_hint, session_get_state,
    session_save, session_stop,
};
use crate::logind_session_dbus::session_send_changed;
use crate::logind_session_device::{session_device_pause_all, session_device_resume_all};
use crate::logind_user::user_save;
use crate::state_file::{StateFile, make_state_directory};
use sd_basic::acl_util::devnode_acl;

pub struct Seat {
    pub id: String,

    pub state_file: String,

    /// The masters come first.
    pub devices: Vec<DeviceId>,

    /// Events we caused ourselves when access to devices changed, and udevd has not dealt with yet.
    pub uevents: HashSet<Id128>,

    pub active: Option<SessionId>,
    pub pending_switch: Option<SessionId>,
    /// The latest one comes first.
    pub sessions: Vec<SessionId>,

    pub positions: Vec<Option<SessionId>>,

    pub in_gc_queue: bool,
    pub started: bool,
}

pub fn seat_new(m: &mut Manager, id: &str) -> Result<SeatId> {
    if !seat_name_is_valid(id) {
        return Err(Errno::EINVAL);
    }
    m.seats.insert(Seat {
        id: id.into(),
        state_file: format!("/run/systemd/seats/{id}"),
        devices: Vec::new(),
        uevents: HashSet::new(),
        active: None,
        pending_switch: None,
        sessions: Vec::new(),
        positions: Vec::new(),
        in_gc_queue: false,
        started: false,
    })
}

pub fn seat_free(m: &mut Manager, s: SeatId) {
    while let Some(session) = m[s].sessions.first().copied() {
        session_free(m, session);
    }
    while let Some(device) = m[s].devices.first().copied() {
        device_free(m, device);
    }

    // Only now, since the loss of the last master device puts it there.
    m.seat_gc_queue.retain(|i| *i != s);
    m.seats.remove(s);
}

pub fn seat_save(m: &Manager, s: SeatId) -> Result {
    let seat = &m[s];
    if !seat.started {
        return Ok(());
    }
    make_state_directory("/run/systemd/seats")?;

    let mut f = StateFile::new(&seat.state_file)?;
    f.line(format_args!("IS_SEAT0={}", i32::from(seat_is_seat0(m, s))));
    f.line(format_args!("CAN_MULTI_SESSION=1"));
    f.line(format_args!("CAN_TTY={}", i32::from(seat_can_tty(m, s))));
    f.line(format_args!(
        "CAN_GRAPHICAL={}",
        i32::from(seat_can_graphical(m, s))
    ));

    if let Some(active) = seat.active {
        f.line(format_args!("ACTIVE={}", m[active].id));
        f.line(format_args!("ACTIVE_UID={}", m.session_uid(active)));
    }
    if !seat.sessions.is_empty() {
        f.words("SESSIONS=", seat.sessions.iter().map(|i| &m[*i].id));
        f.words("UIDS=", seat.sessions.iter().map(|i| m.session_uid(*i)));
    }
    f.finish()
}

fn vt_allocate(vtnr: u32) -> Result {
    open_terminal(
        &format!("/dev/tty{vtnr}"),
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    )
    .map(drop)
}

pub fn seat_preallocate_vts(m: &Manager, s: SeatId) -> Result {
    if m.n_autovts == 0 || !seat_has_vts(m, s) {
        return Ok(());
    }
    log_debug!("Preallocating VTs...");

    let mut r = Ok(());
    for i in 1..=m.n_autovts {
        if let Err(e) = vt_allocate(i) {
            r = Err(log_error_errno!(e, "Failed to preallocate VT {i}"));
        }
    }
    r
}

fn seat_triggered_uevents_done(m: &mut Manager, s: SeatId) {
    let seat = &m[s];
    if !seat.uevents.is_empty() {
        log_debug!(
            "{}: waiting for {} events being processed by udevd.",
            seat.id,
            seat.uevents.len()
        );
        return;
    }

    let session = seat.active;
    if let Some(session) = session {
        let _ = session_save(m, session);
        if let Some(user) = m[session].user {
            let _ = user_save(m, user);
        }
        if m[session].started {
            session_send_changed(m, session, &["Active"]);
            session_device_resume_all(m, session);
        }
    }
    if session.is_none_or(|session| m[session].started) {
        seat_send_changed(m, s, &["ActiveSession"]);
    }
}

/// Returns whether the event was caused by the seat of the device.
pub fn manager_process_device_triggered_by_seat(m: &mut Manager, dev: &SdDevice) -> Result<bool> {
    let uuid = match dev.trigger_uuid() {
        Ok(uuid) => uuid,
        Err(Errno::ENOENT | Errno::ENODATA) => return Ok(false),
        Err(e) => return Err(e),
    };
    let Some(s) = m
        .seats
        .iter()
        .find(|(_, seat)| seat.uevents.contains(&uuid))
        .map(|(s, _)| s)
    else {
        return Ok(false);
    };

    log_device_uevent(dev, "Received event processed by udevd");
    m[s].uevents.remove(&uuid);
    seat_triggered_uevents_done(m, s);

    let id = dev.seat()?;
    if id != m[s].id {
        log_device_debug!(
            dev,
            "ID_SEAT is changed in the triggered uevent: \"{}\" -> \"{id}\"",
            m[s].id
        );
        return Ok(false);
    }
    Ok(true)
}

/// Has udevd set the access of the devices anew, for whoever is active now.
fn seat_trigger_devices(m: &mut Manager, s: SeatId) -> Result {
    m[s].uevents.clear();

    let mut e = DeviceEnumerator::new();
    e.add_match_tag("uaccess");
    for d in e.devices() {
        if !d.has_current_tag("uaccess") {
            continue;
        }
        // Not everything that has the tag has a device node.
        match d.devname() {
            Ok(_) => (),
            Err(Errno::ENOENT) => continue,
            Err(e) => return Err(e),
        }
        if d.seat()? != m[s].id {
            continue;
        }
        match trigger_change(&d) {
            Some(uuid) => m[s].uevents.insert(uuid),
            None => continue,
        };
    }
    Ok(())
}

pub fn trigger_change(d: &SdDevice) -> Option<Id128> {
    match d.trigger_with_uuid(DeviceAction::Change) {
        Ok(uuid) => {
            log_device_debug!(
                d,
                "Triggered synthetic event (ACTION=change, UUID={}).",
                uuid.to_uuid_string()
            );
            Some(uuid)
        }
        Err(e) => {
            log_device_debug_errno!(d, e, "Failed to trigger 'change' event, ignoring");
            None
        }
    }
}

const STATIC_NODES: &str = "/run/udev/static_node-tags/uaccess/";

/// Nodes that systemd-tmpfiles made for modules that are not loaded yet, there are no events for those.
fn static_node_acl(m: &Manager, s: SeatId) -> Result {
    let uids: Vec<u32> = m[s].active.map(|a| m.session_uid(a)).into_iter().collect();

    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut dir = match Dir::open(STATIC_NODES, flags, Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::ENOENT) => return Ok(()),
        Err(e) => return Err(log_debug_errno!(e, "Failed to open {STATIC_NODES}")),
    };
    let names = dir
        .iter()
        .map(|de| de.map(|de| de.file_name().to_owned()))
        .collect::<Result<Vec<_>>>()?;

    let mut ret = Ok(());
    let mut gather = |e: Errno| {
        if ret.is_ok() {
            ret = Err(e);
        }
    };
    for name in names {
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let path = format!("{STATIC_NODES}{}", name.to_string_lossy());
        let fd = match openat(
            &dir,
            name.as_c_str(),
            OFlag::O_CLOEXEC | OFlag::O_PATH,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(e) if errno_is_device_absent_or_empty(e) => continue,
            Err(e) => {
                gather(log_debug_errno!(e, "Failed to open '{path}'"));
                continue;
            }
        };
        let st = match fstat(&fd) {
            Ok(st) => st,
            Err(e) => {
                gather(log_debug_errno!(e, "Failed to stat '{path}'"));
                continue;
            }
        };
        if let Err(e) = stat_verify_device_node(&st) {
            gather(log_debug_errno!(e, "'{path}' points to a non-device node"));
            continue;
        }
        match SdDevice::new_from_stat_rdev(&st) {
            Ok(dev) => {
                log_device_debug!(
                    &dev,
                    "'{path}' points to a non-static device node, ignoring."
                );
                continue;
            }
            Err(e) if errno_is_device_absent_or_empty(e) => (),
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to check if '{path}' points to a static device node, ignoring"
                );
            }
        }

        let mut r = devnode_acl(fd.as_fd(), &uids);
        // The name is escaped, the node says more.
        let node =
            || fd_get_path(fd.as_fd()).unwrap_or_else(|_| name.to_string_lossy().into_owned());
        if let Err(e) = r
            && e != Errno::ENOENT
            && !uids.is_empty()
        {
            gather(log_debug_errno!(e, "Failed to apply ACL on '{}'", node()));
            // Better nobody than whoever had access before.
            r = devnode_acl(fd.as_fd(), &[]);
        }
        if let Err(e) = r
            && e != Errno::ENOENT
        {
            gather(log_debug_errno!(e, "Failed to flush ACL on '{}'", node()));
        }
    }
    ret
}

pub fn seat_set_active(m: &mut Manager, s: SeatId, session: Option<SessionId>) -> Result {
    let old_active = m[s].active;

    // A VT switch that was announced takes the devices away at once, and can be called off afterwards. Without this the
    // session would stay in the foreground and get nothing on its screen anymore.
    if session == old_active {
        if let Some(session) = session
            && m[s].uevents.is_empty()
        {
            log_debug!("Active session remains unchanged, resuming session devices.");
            session_device_resume_all(m, session);
        }
        return Ok(());
    }

    m[s].active = session;
    let _ = seat_save(m, s);

    if let Some(old_active) = old_active {
        if let Some(user) = m[old_active].user {
            let _ = user_save(m, user);
        }
        let _ = session_save(m, old_active);
        session_device_pause_all(m, old_active);
        session_send_changed(m, old_active, &["Active"]);
    }

    seat_trigger_devices(m, s)?;
    static_node_acl(m, s)?;
    seat_triggered_uevents_done(m, s);
    Ok(())
}

fn seat_get_position(m: &Manager, s: SeatId, pos: usize) -> Option<SessionId> {
    m[s].positions.get(pos).copied().flatten()
}

pub fn seat_switch_to(m: &mut Manager, s: SeatId, num: u32) -> Result {
    // There is no F0.
    if num == 0 {
        return Err(Errno::EINVAL);
    }
    match seat_get_position(m, s, num as usize) {
        Some(session) => session_activate(m, session),
        // An unused terminal is switched to all the same, that has a getty started there.
        None if seat_has_vts(m, s) && num < 64 => chvt(num as i32),
        None => Err(Errno::EINVAL),
    }
}

fn seat_start_position(m: &Manager, s: SeatId) -> usize {
    m[s].active
        .map(|a| m[a].position as usize)
        .filter(|p| *p > 0)
        .unwrap_or(1)
}

fn seat_activate_first(
    m: &mut Manager,
    s: SeatId,
    positions: impl Iterator<Item = usize>,
) -> Result {
    let session = positions
        .into_iter()
        .find_map(|i| seat_get_position(m, s, i));
    session_activate(m, session.ok_or(Errno::EINVAL)?)
}

pub fn seat_switch_to_next(m: &mut Manager, s: SeatId) -> Result {
    let start = seat_start_position(m, s);
    let n = m[s].positions.len();
    seat_activate_first(m, s, (start + 1..n).chain(1..start))
}

pub fn seat_switch_to_previous(m: &mut Manager, s: SeatId) -> Result {
    let start = seat_start_position(m, s);
    let n = m[s].positions.len();
    seat_activate_first(m, s, (1..start).rev().chain((start + 1..n).rev()))
}

pub fn seat_active_vt_changed(m: &mut Manager, s: SeatId, vtnr: u32) -> Result {
    if !seat_has_vts(m, s) {
        return Err(Errno::EINVAL);
    }
    log_debug!("VT changed to {vtnr}");

    // There can be sessions on the same terminal that are about to end.
    let on_vt = |stopping: bool| {
        m[s].sessions
            .iter()
            .copied()
            .find(|i| m[*i].vtnr == vtnr && (stopping || !m[*i].stopping))
    };
    let new_active = on_vt(false).or_else(|| on_vt(true));

    let r = seat_set_active(m, s, new_active);
    let _ = manager_spawn_autovt(m, vtnr);
    r
}

pub fn seat_read_active_vt(m: &mut Manager, s: SeatId) -> Result {
    if !seat_has_vts(m, s) {
        return Ok(());
    }
    let Some(fd) = &m.console_active_fd else {
        return Ok(());
    };

    lseek(fd, 0, Whence::SeekSet)
        .map_err(|e| log_error_errno!(e, "lseek() on console_active_fd failed"))?;
    let mut t = [0; 63];
    let k = match read(fd, &mut t) {
        Ok(0) => {
            sd_basic::log_error!("Failed to read current console: Unexpected EOF");
            return Err(Errno::EIO);
        }
        Ok(k) => k,
        Err(e) => return Err(log_error_errno!(e, "Failed to read current console")),
    };
    let t = String::from_utf8_lossy(&t[..k]);
    let vtnr = vtnr_from_tty(truncate_nl(&t)).map_err(|e| {
        log_error_errno!(e, "Hm, /sys/class/tty/tty0/active is badly formatted");
        Errno::EIO
    })?;
    seat_active_vt_changed(m, s, vtnr)
}

pub fn seat_start(m: &mut Manager, s: SeatId) -> Result {
    if m[s].started {
        return Ok(());
    }

    let id = &m[s].id;
    log_struct!(LOG_INFO, ["MESSAGE_ID" => SD_MESSAGE_SEAT_START, "SEAT_ID" => id], "New seat {id}.");

    let _ = seat_preallocate_vts(m, s);
    let _ = seat_read_active_vt(m, s);

    m[s].started = true;
    let _ = seat_save(m, s);
    let _ = seat_send_signal(m, s, true);
    Ok(())
}

pub fn seat_stop(m: &mut Manager, s: SeatId, force: bool) -> Result {
    if m[s].started {
        let id = &m[s].id;
        log_struct!(LOG_INFO, ["MESSAGE_ID" => SD_MESSAGE_SEAT_STOP, "SEAT_ID" => id], "Removed seat {id}.");
    }

    let r = seat_stop_sessions(m, s, force);

    let _ = nix::unistd::unlink(m[s].state_file.as_str());
    seat_add_to_gc_queue(m, s);

    if m[s].started {
        let _ = seat_send_signal(m, s, false);
    }
    m[s].started = false;
    r
}

pub fn seat_stop_sessions(m: &mut Manager, s: SeatId, force: bool) -> Result {
    let mut r = Ok(());
    for session in m[s].sessions.clone() {
        if let Err(e) = session_stop(m, session, force) {
            r = Err(e);
        }
    }
    r
}

pub fn seat_evict_position(m: &mut Manager, s: SeatId, session: SessionId) {
    let pos = std::mem::take(&mut m[session].position);
    if pos == 0 || seat_get_position(m, s, pos as usize) != Some(session) {
        return;
    }

    // Another session may have been waiting for the place, for example while a greeter ends.
    let sessions = &m[s].sessions;
    let next = sessions
        .iter()
        .copied()
        .find(|i| m[*i].position == pos && session_get_state(m, *i) != SessionState::Closing);
    m[s].positions[pos as usize] = next;
}

pub fn seat_claim_position(m: &mut Manager, s: SeatId, session: SessionId, pos: u32) {
    // With terminals the position is always the number of the terminal.
    let pos = if seat_has_vts(m, s) {
        m[session].vtnr
    } else {
        pos
    };

    let positions = &mut m[s].positions;
    if positions.len() <= pos as usize {
        positions.resize(pos as usize + 1, None);
    }
    seat_evict_position(m, s, session);

    m[session].position = pos;
    if pos > 0 {
        m[s].positions[pos as usize] = Some(session);
    }
}

fn seat_assign_position(m: &mut Manager, s: SeatId, session: SessionId) {
    if m[session].position > 0 {
        return;
    }
    let positions = &m[s].positions;
    let free = positions
        .iter()
        .skip(1)
        .position(Option::is_none)
        .map(|i| i + 1);
    let pos = free.unwrap_or(positions.len().max(1));
    seat_claim_position(m, s, session, pos as u32);
}

pub fn seat_attach_session(m: &mut Manager, s: SeatId, session: SessionId) -> Result {
    debug_assert!(m[session].seat.is_none(), "a session has one seat");
    if seat_has_vts(m, s) != (m[session].vtnr != 0) {
        return Err(Errno::EINVAL);
    }

    m[session].seat = Some(s);
    m[s].sessions.insert(0, session);
    seat_assign_position(m, s, session);

    // Where there are terminals they say which session is in the foreground, elsewhere it is the new one.
    if !seat_has_vts(m, s) {
        let _ = seat_set_active(m, s, Some(session));
    }
    Ok(())
}

pub fn seat_complete_switch(m: &mut Manager, s: SeatId) {
    if let Some(session) = m[s].pending_switch.take() {
        let _ = seat_set_active(m, s, Some(session));
    }
}

pub fn seat_has_vts(m: &Manager, s: SeatId) -> bool {
    seat_is_seat0(m, s) && m.console_active_fd.is_some()
}

pub fn seat_is_seat0(m: &Manager, s: SeatId) -> bool {
    m.seat0 == Some(s)
}

pub fn seat_can_tty(m: &Manager, s: SeatId) -> bool {
    seat_has_vts(m, s)
}

pub fn seat_has_master_device(m: &Manager, s: SeatId) -> bool {
    m[s].devices.first().is_some_and(|d| m[*d].master)
}

pub fn seat_can_graphical(m: &Manager, s: SeatId) -> bool {
    seat_has_master_device(m, s)
}

pub fn seat_get_idle_hint(m: &Manager, s: SeatId) -> (bool, DualTimestamp) {
    let mut hint = IdleHint::new(true, DualTimestamp::NULL, false);
    for session in &m[s].sessions {
        hint.add(session_get_idle_hint(m, *session));
    }
    hint.get()
}

pub fn seat_may_gc(m: &Manager, s: SeatId, drop_not_started: bool) -> bool {
    if drop_not_started && !m[s].started {
        return true;
    }
    !seat_is_seat0(m, s) && !seat_has_master_device(m, s)
}

pub fn seat_add_to_gc_queue(m: &mut Manager, s: SeatId) {
    if !m[s].in_gc_queue {
        m.seat_gc_queue.push(s);
        m[s].in_gc_queue = true;
    }
}

pub fn seat_build_json(m: &Manager, s: SeatId) -> Value {
    let seat = &m[s];
    let (idle, idle_ts) = seat_get_idle_hint(m, s);
    let context = Builder::new().string("Id", seat.id.as_str());
    let runtime = Builder::new()
        .string_non_empty("ActiveSession", seat.active.map(|a| m[a].id.as_str()))
        .strv_non_empty("Sessions", seat.sessions.iter().map(|i| &m[*i].id))
        .boolean("CanTTY", seat_can_tty(m, s))
        .boolean("CanGraphical", seat_can_graphical(m, s))
        .boolean("IdleHint", idle)
        .pair_condition(idle, "IdleSinceHint", json::dual_timestamp(&idle_ts));
    Builder::new()
        .pair("context", context)
        .pair("runtime", runtime)
        .build()
}

pub fn seat_name_is_valid(name: &str) -> bool {
    name.strip_prefix("seat")
        .is_some_and(|rest| !rest.is_empty())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        && name.len() <= 255
}

pub fn seat_is_self(name: &str) -> bool {
    matches!(name, "" | "self")
}

pub fn seat_is_auto(name: &str) -> bool {
    name == "auto"
}
