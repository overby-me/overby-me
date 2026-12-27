//! `src/login/logind-seat-dbus.c`: the objects `/org/freedesktop/login1/seat/*`.

use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::{Errno, Result};
use sd_bus::bus_creds::{SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_OWNER_UID, SD_BUS_CREDS_SESSION};
use sd_bus::bus_objects::*;
use sd_bus::names::{BUS_ERROR_NO_SUCH_SESSION, BUS_ERROR_SESSION_NOT_ON_SEAT};
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;

use crate::logind::{Manager, SeatId, SessionId};
use crate::logind_dbus::{
    BusObject, CONST, EMITS_CHANGE, LoginObject, LoginVtable, UNPRIVILEGED, invalid_args,
    manager_get_seat_from_creds, reply,
};
use crate::logind_polkit::check_polkit_chvt;
use crate::logind_seat::*;
use crate::logind_session::session_activate;
use crate::logind_session_dbus::session_bus_path;
use crate::property;

/// The ID and the path of a session, or what stands for none.
pub fn session_and_path(m: &Manager, s: Option<SessionId>) -> (&str, ObjectPath<'static>) {
    match s {
        Some(s) => (&m[s].id, ObjectPath::new(session_bus_path(&m[s]))),
        None => ("", ObjectPath::new("/")),
    }
}

pub fn sessions_and_paths<'a>(
    m: &'a Manager,
    sessions: &[SessionId],
) -> Vec<(&'a str, ObjectPath<'static>)> {
    sessions
        .iter()
        .map(|s| session_and_path(m, Some(*s)))
        .collect()
}

pub fn bus_seat_method_terminate(m: &mut Manager, s: SeatId, message: &Message) -> BusResult {
    if !bus_verify_polkit_async(m, message, "org.freedesktop.login1.manage", &[])? {
        return Ok(());
    }
    seat_stop_sessions(m, s, true)?;
    reply(message, &())
}

fn method_activate_session(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    let session = m.sessions.find(name).ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_SESSION,
            format!("No session '{name}' known"),
        )
    })?;
    if m[session].seat != Some(o.seat()) {
        let message = format!("Session {name} not on seat {}", m[o.seat()].id);
        return Err(Error::new(BUS_ERROR_SESSION_NOT_ON_SEAT, message));
    }
    if !check_polkit_chvt(m, message)? {
        return Ok(());
    }
    session_activate(m, session)?;
    reply(message, &())
}

fn method_switch_to(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    let to: u32 = message.read()?;
    if to == 0 {
        return invalid_args("Invalid virtual terminal");
    }
    if !check_polkit_chvt(m, message)? {
        return Ok(());
    }
    seat_switch_to(m, o.seat(), to)?;
    reply(message, &())
}

fn method_switch_to_next(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    if !check_polkit_chvt(m, message)? {
        return Ok(());
    }
    seat_switch_to_next(m, o.seat())?;
    reply(message, &())
}

fn method_switch_to_previous(m: &mut Manager, o: &BusObject, message: &Message) -> BusResult {
    if !check_polkit_chvt(m, message)? {
        return Ok(());
    }
    seat_switch_to_previous(m, o.seat())?;
    reply(message, &())
}

fn seat_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let Some(p) = c.path.strip_prefix("/org/freedesktop/login1/seat/") else {
        return Ok(None);
    };
    match manager_get_seat_from_creds(m, c.message, &bus_label_unescape(p)) {
        Ok(seat) => Ok(Some(BusObject::Seat(seat))),
        Err(e) if e.errno() == Errno::ENXIO => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn seat_bus_path(s: &Seat) -> String {
    format!("/org/freedesktop/login1/seat/{}", bus_label_escape(&s.id))
}

fn seat_node_enumerator(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    let mut l: Vec<String> = m
        .seats
        .iter()
        .map(|(_, seat)| seat_bus_path(seat))
        .collect();

    let mask = SD_BUS_CREDS_SESSION | SD_BUS_CREDS_OWNER_UID | SD_BUS_CREDS_AUGMENT;
    if let Some(message) = c.message
        && let Ok(creds) = message.query_sender_creds(mask)
    {
        let session = creds.session().ok().and_then(|name| m.sessions.find(&name));
        let has_self = session.is_some_and(|s| m[s].seat.is_some());
        if has_self {
            l.push("/org/freedesktop/login1/seat/self".into());
        }
        let display = || {
            let user = creds.owner_uid().ok().and_then(|uid| m.users.find(&uid))?;
            m[m[user].display?].seat
        };
        if has_self || display().is_some() {
            l.push("/org/freedesktop/login1/seat/auto".into());
        }
    }
    Ok(l)
}

pub fn seat_send_signal(m: &Manager, s: SeatId, new_seat: bool) -> Result {
    let seat = &m[s];
    m.bus()?.emit_signal(
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        if new_seat { "SeatNew" } else { "SeatRemoved" },
        &(seat.id.as_str(), ObjectPath::new(seat_bus_path(seat))),
    )
}

pub fn seat_send_changed(m: &mut Manager, s: SeatId, properties: &[&str]) {
    if let Ok(bus) = m.bus()
        && m[s].started
    {
        let path = seat_bus_path(&m[s]);
        bus_emit_properties_changed(m, &bus, &path, "org.freedesktop.login1.Seat", properties);
    }
}

static SEAT_VTABLE: LoginVtable = Vtable::new(
    0,
    &[
        property!("Id", "s", CONST, |m, o| m[o.seat()].id),
        property!("ActiveSession", "(so)", EMITS_CHANGE, |m, o| {
            session_and_path(m, m[o.seat()].active)
        }),
        property!(
            "CanMultiSession",
            "b",
            CONST | SD_BUS_VTABLE_HIDDEN,
            |_m, _o| true
        ),
        property!("CanTTY", "b", CONST, |m, o| seat_can_tty(m, o.seat())),
        property!(
            "CanGraphical",
            "b",
            EMITS_CHANGE,
            |m, o| seat_can_graphical(m, o.seat())
        ),
        property!("Sessions", "a(so)", 0, |m, o| sessions_and_paths(
            m,
            &m[o.seat()].sessions
        )),
        property!("IdleHint", "b", EMITS_CHANGE, |m, o| seat_get_idle_hint(
            m,
            o.seat()
        )
        .0),
        property!("IdleSinceHint", "t", EMITS_CHANGE, |m, o| {
            seat_get_idle_hint(m, o.seat()).1.realtime
        }),
        property!("IdleSinceHintMonotonic", "t", EMITS_CHANGE, |m, o| {
            seat_get_idle_hint(m, o.seat()).1.monotonic
        }),
        LoginVtable::method(
            "Terminate",
            &[],
            &[],
            |m, o, message| bus_seat_method_terminate(m, o.seat(), message),
            UNPRIVILEGED,
        ),
        LoginVtable::method(
            "ActivateSession",
            &[("s", "session_id")],
            &[],
            method_activate_session,
            UNPRIVILEGED,
        ),
        LoginVtable::method(
            "SwitchTo",
            &[("u", "vtnr")],
            &[],
            method_switch_to,
            UNPRIVILEGED,
        ),
        LoginVtable::method(
            "SwitchToNext",
            &[],
            &[],
            method_switch_to_next,
            UNPRIVILEGED,
        ),
        LoginVtable::method(
            "SwitchToPrevious",
            &[],
            &[],
            method_switch_to_previous,
            UNPRIVILEGED,
        ),
    ],
);

pub const SEAT_OBJECT: LoginObject = LoginObject {
    fallback_vtables: &[(&SEAT_VTABLE, seat_object_find)],
    node_enumerator: Some(seat_node_enumerator),
    ..LoginObject::new(
        "/org/freedesktop/login1/seat",
        "org.freedesktop.login1.Seat",
    )
};
