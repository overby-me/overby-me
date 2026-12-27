//! `src/login/logind-user-dbus.c`: the objects `/org/freedesktop/login1/user/*`.

use sd_basic::signal_util::signal_valid;
use sd_basic::user_util::{UID_INVALID, parse_uid};
use sd_basic::{Errno, Result};
use sd_bus::bus_creds::{SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_OWNER_UID};
use sd_bus::bus_objects::*;
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::{BusResult, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;

use crate::logind::{Manager, UserId};
use crate::logind_dbus::{
    BusObject, CONST, EMITS_CHANGE, LoginObject, LoginVtable, UNPRIVILEGED, invalid_args,
    manager_get_user_from_creds, reply,
};
use crate::logind_seat_dbus::{session_and_path, sessions_and_paths};
use crate::logind_user::{
    User, user_check_linger_file, user_get_idle_hint, user_get_state, user_kill, user_stop,
};
use crate::property;

fn verify_polkit(m: &mut Manager, u: UserId, message: &Message) -> BusResult<bool> {
    let (action, good_user) = ("org.freedesktop.login1.manage", m[u].uid);
    Ok(bus_verify_polkit_async_full(
        m,
        message,
        action,
        &[],
        Some(good_user),
        PolkitFlags::empty(),
    )?
    .is_some())
}

pub fn bus_user_method_terminate(m: &mut Manager, u: UserId, message: &Message) -> BusResult {
    if !verify_polkit(m, u, message)? {
        return Ok(());
    }
    user_stop(m, u, true)?;
    reply(message, &())
}

pub fn bus_user_method_kill(m: &mut Manager, u: UserId, message: &Message) -> BusResult {
    if !verify_polkit(m, u, message)? {
        return Ok(());
    }
    let signo: i32 = message.read()?;
    if !signal_valid(signo) {
        return invalid_args(format!("Invalid signal {signo}"));
    }
    user_kill(m, u, signo)?;
    reply(message, &())
}

fn user_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<BusObject>> {
    let user = if c.path == "/org/freedesktop/login1/user/self" {
        match manager_get_user_from_creds(m, c.message, UID_INVALID) {
            Ok(user) => Some(user),
            Err(e) if e.errno() == Errno::ENXIO => None,
            Err(e) => return Err(e),
        }
    } else {
        let uid = c
            .path
            .strip_prefix("/org/freedesktop/login1/user/_")
            .and_then(|p| parse_uid(p).ok());
        uid.and_then(|uid| m.users.find(&uid))
    };
    Ok(user.map(BusObject::User))
}

pub fn user_bus_path(u: &User) -> String {
    format!("/org/freedesktop/login1/user/_{}", u.uid)
}

fn user_node_enumerator(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    let mut l: Vec<String> = m
        .users
        .iter()
        .map(|(_, user)| user_bus_path(user))
        .collect();
    if let Some(message) = c.message
        && let Ok(creds) = message.query_sender_creds(SD_BUS_CREDS_OWNER_UID | SD_BUS_CREDS_AUGMENT)
        && creds
            .owner_uid()
            .is_ok_and(|uid| m.users.find(&uid).is_some())
    {
        l.push("/org/freedesktop/login1/user/self".into());
    }
    Ok(l)
}

static USER_VTABLE: LoginVtable = Vtable::new(
    0,
    &[
        property!("UID", "u", CONST, |m, o| m[o.user()].uid),
        property!("GID", "u", CONST, |m, o| m[o.user()].user_record.gid),
        property!("Name", "s", CONST, |m, o| m[o.user()].user_name()),
        property!("Timestamp", "t", CONST, |m, o| m[o.user()]
            .timestamp
            .realtime),
        property!("TimestampMonotonic", "t", CONST, |m, o| m[o.user()]
            .timestamp
            .monotonic),
        property!("RuntimePath", "s", CONST, |m, o| m[o.user()].runtime_path),
        property!("Service", "s", CONST, |m, o| m[o.user()]
            .service_manager_unit),
        property!("Slice", "s", CONST, |m, o| m[o.user()].slice),
        property!("Display", "(so)", EMITS_CHANGE, |m, o| session_and_path(
            m,
            m[o.user()].display
        )),
        property!("State", "s", 0, |m, o| user_get_state(m, o.user()).as_str()),
        property!("Sessions", "a(so)", 0, |m, o| sessions_and_paths(
            m,
            &m[o.user()].sessions
        )),
        property!("IdleHint", "b", EMITS_CHANGE, |m, o| user_get_idle_hint(
            m,
            o.user()
        )
        .0),
        property!("IdleSinceHint", "t", EMITS_CHANGE, |m, o| {
            user_get_idle_hint(m, o.user()).1.realtime
        }),
        property!("IdleSinceHintMonotonic", "t", EMITS_CHANGE, |m, o| {
            user_get_idle_hint(m, o.user()).1.monotonic
        }),
        property!("Linger", "b", EMITS_CHANGE, |m, o| user_check_linger_file(
            &m[o.user()]
        ) == Ok(true)),
        LoginVtable::method(
            "Terminate",
            &[],
            &[],
            |m, o, message| bus_user_method_terminate(m, o.user(), message),
            UNPRIVILEGED,
        ),
        LoginVtable::method(
            "Kill",
            &[("i", "signal_number")],
            &[],
            |m, o, message| bus_user_method_kill(m, o.user(), message),
            UNPRIVILEGED,
        ),
    ],
);

pub const USER_OBJECT: LoginObject = LoginObject {
    fallback_vtables: &[(&USER_VTABLE, user_object_find)],
    node_enumerator: Some(user_node_enumerator),
    ..LoginObject::new(
        "/org/freedesktop/login1/user",
        "org.freedesktop.login1.User",
    )
};

pub fn user_send_signal(m: &Manager, u: UserId, new_user: bool) -> Result {
    let user = &m[u];
    m.bus()?.emit_signal(
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        if new_user { "UserNew" } else { "UserRemoved" },
        &(user.uid, ObjectPath::new(user_bus_path(user))),
    )
}

pub fn user_send_changed(m: &mut Manager, u: UserId, properties: &[&str]) {
    if let Ok(bus) = m.bus()
        && m[u].started
    {
        let path = user_bus_path(&m[u]);
        bus_emit_properties_changed(m, &bus, &path, "org.freedesktop.login1.User", properties);
    }
}
