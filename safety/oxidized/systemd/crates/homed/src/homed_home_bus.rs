//! `src/home/homed-home-bus.c`: `org.freedesktop.home1.Home`

use std::rc::Rc;

use libc::uid_t;
use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::errno::strerror;
use sd_basic::user_util::parse_uid;
use sd_basic::{Result, log_warning_errno, log_warning_errno_field};
use sd_bus::bus_creds::SD_BUS_CREDS_EUID;
use sd_bus::bus_objects::{
    ObjectContext, SD_BUS_VTABLE_PROPERTY_CONST as CONST,
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
    SD_BUS_VTABLE_SENSITIVE as SENSITIVE, SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED, VtableEntry,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::names::{
    BUS_ERROR_HOME_ABSENT, BUS_ERROR_HOME_BUSY, BUS_ERROR_HOME_LOCKED, BUS_ERROR_HOME_NOT_ACTIVE,
};
use sd_bus::{BusResult, Error, Message, UnixFd, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;
use sd_event::PRIORITY_IDLE;
use sd_home_shared::{
    BlobFds, SD_HOMED_UPDATE_FLAGS_ALL, SecretRecord, user_record_ensure_blob_manifest,
    user_record_is_supported,
};
use sd_userdb::{UserRecord, UserRecordLoadFlags as L};
use sd_varlink::json::{self, FormatFlags};

use crate::homed_bus::{
    bus_message_read_blobs, bus_message_read_home_record, bus_message_read_secret, invalid_args,
};
use crate::homed_home::{
    Home, HomeState as S, home_activate, home_augment_status, home_authenticate, home_create,
    home_create_fifo, home_deactivate, home_fixate, home_get_state, home_lock, home_passwd,
    home_remove, home_resize, home_schedule_operation, home_set_current_message, home_unlock,
    home_unregister, home_update,
};
use crate::homed_manager::{HomeId, Manager, Object, manager_get_home_by_name};
use crate::homed_operation::{Failure, OperationType, operation_new};

#[expect(
    clippy::unreachable,
    reason = "the vtable with these handlers is only registered for homes"
)]
pub fn home_id(o: &Object) -> HomeId {
    match o {
        Object::Home(h) => *h,
        Object::Manager => unreachable!("not a home"),
    }
}

/// What the methods and properties say about a home beyond its name and UID: GID, real name, directory, shell.
pub fn unix_record(h: &Home) -> (u32, Option<&str>, &str, &str) {
    (
        h.record.gid(),
        h.record.real_name(),
        h.record.home_directory(),
        h.record.shell(),
    )
}

fn property_get_unix_record(m: &mut Manager, o: &Object, reply: &mut Message) -> BusResult {
    let h = &m[home_id(o)];
    let (gid, real_name, home_directory, shell) = unix_record(h);
    let name = h.user_name.as_str();
    Ok(reply.append(&(name, h.uid, gid, real_name, home_directory, shell))?)
}

fn property_get_state(m: &mut Manager, o: &Object, reply: &mut Message) -> BusResult {
    Ok(reply.append(home_get_state(&m[home_id(o)]).as_str())?)
}

/// Whether the caller is the user the home belongs to, or root unless `strict` is set.
fn bus_home_client_is_trusted(
    h: &Home,
    message: Option<&Message>,
    strict: bool,
) -> BusResult<bool> {
    let message = message.ok_or(sd_basic::Errno::EINVAL)?;
    let euid = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;
    Ok((!strict && euid == 0) || h.uid == euid)
}

/// Whether to go on. If not polkit is being asked.
fn home_verify_polkit_async(
    m: &mut Manager,
    h: HomeId,
    message: &Message,
    action: &str,
    good_uid: Option<uid_t>,
) -> BusResult<bool> {
    let (uid, name) = (m[h].uid.to_string(), m[h].user_name.clone());
    let details = [("uid", uid.as_str()), ("username", name.as_str())];
    let r =
        bus_verify_polkit_async_full(m, message, action, &details, good_uid, PolkitFlags::empty())?;
    Ok(r.is_some())
}

/// The record as text, and whether something was left out. `message` is what asks for it, if anything does.
pub fn bus_home_get_record_json(h: &Home, message: Option<&Message>) -> Result<(String, bool)> {
    let trusted = bus_home_client_is_trusted(h, message, false).unwrap_or_else(|e| {
        log_warning_errno_field!(
            e,
            "Failed to determine whether client is trusted, assuming untrusted."
        );
        false
    });
    let augmented = home_augment_status(h, record_flags(trusted))?;
    let json = json::format(&augmented.json, FormatFlags::empty())?;
    Ok((json, augmented.incomplete))
}

/// What of a record somebody gets to see.
pub fn record_flags(trusted: bool) -> L {
    let flags = L::REQUIRE_REGULAR
        | L::ALLOW_PER_MACHINE
        | L::ALLOW_BINDING
        | L::STRIP_SECRET
        | L::ALLOW_STATUS
        | L::ALLOW_SIGNATURE
        | L::PERMISSIVE;
    if trusted {
        flags | L::ALLOW_PRIVILEGED
    } else {
        flags | L::STRIP_PRIVILEGED
    }
}

fn property_get_user_record(m: &mut Manager, o: &Object, reply: &mut Message) -> BusResult {
    let call = m.daemon.bus_event.current_message.clone();
    let (json, incomplete) = bus_home_get_record_json(&m[home_id(o)], call.as_ref())?;
    Ok(reply.append(&(json, incomplete))?)
}

// The methods, for a home that is known. They are used by the manager's as well, which read the name first.

/// The operation is in process, so the reply comes later.
fn reply_later(m: &mut Manager, h: HomeId, message: &Message, flags: u64) -> BusResult {
    Ok(home_set_current_message(&mut m[h], message, flags)?)
}

fn has_suffix(message: &Message, suffix: &str) -> bool {
    message.member().is_some_and(|m| m.ends_with(suffix))
}

pub fn bus_home_method_activate(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let uid = m[h].uid;
    let action = "org.freedesktop.home1.activate-home";
    if bus_verify_polkit_async_full(m, message, action, &[], Some(uid), PolkitFlags::empty())?
        .is_none()
    {
        return Ok(());
    }
    let secret = bus_message_read_secret(message)?;
    if home_activate(m, h, has_suffix(message, "IfReferenced"), &secret)? {
        return Ok(message.reply_method_return(&())?);
    }
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_deactivate(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    home_deactivate(m, h, false)?;
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_unregister(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    if !home_verify_polkit_async(m, h, message, "org.freedesktop.home1.remove-home", None)? {
        return Ok(());
    }
    home_unregister(m, h)?;
    Ok(message.reply_method_return(&())?)
}

pub fn bus_home_method_realize(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let secret = bus_message_read_secret(message)?;
    if !home_verify_polkit_async(m, h, message, "org.freedesktop.home1.create-home", None)? {
        return Ok(());
    }
    home_create(m, h, &secret, None, 0)?;
    m[h].unregister_on_failure = false;
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_remove(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    if !home_verify_polkit_async(m, h, message, "org.freedesktop.home1.remove-home", None)? {
        return Ok(());
    }
    if home_remove(m, h)? {
        return Ok(message.reply_method_return(&())?);
    }
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_fixate(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let secret = bus_message_read_secret(message)?;
    home_fixate(m, h, &secret)?;
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_authenticate(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let secret = bus_message_read_secret(message)?;
    let uid = m[h].uid;
    if !home_verify_polkit_async(
        m,
        h,
        message,
        "org.freedesktop.home1.authenticate-home",
        Some(uid),
    )? {
        return Ok(());
    }
    home_authenticate(m, h, &secret)?;
    reply_later(m, h, message, 0)
}

/// Has the record say which files there are, or checks that it does.
pub fn ensure_blob_manifest(hr: &mut UserRecord, blobs: &BlobFds) -> BusResult {
    user_record_ensure_blob_manifest(hr, blobs).map_err(|(e, failed)| match e {
        sd_basic::Errno::EINVAL => {
            invalid_args("Provided blob files do not correspond to blob manifest.")
        }
        e => Error::from_errno(
            e,
            format!(
                "Failed to generate hash for blob {}: {}",
                failed.as_deref().unwrap_or("n/a"),
                strerror(e)
            ),
        ),
    })
}

/// `hr` is what `message` wants the record to be.
pub fn bus_home_update_record(
    m: &mut Manager,
    h: HomeId,
    message: &Message,
    mut hr: SecretRecord,
    blobs: Option<&BlobFds>,
    flags: u64,
) -> BusResult {
    user_record_is_supported(&hr)?;
    if flags & !SD_HOMED_UPDATE_FLAGS_ALL != 0 {
        return Err(invalid_args("Invalid flags provided."));
    }
    if let Some(blobs) = blobs {
        ensure_blob_manifest(&mut hr, blobs)?;
    }

    let home = &m[h];
    let relax_access = match home.record.self_changes_allowed(&hr) {
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to determine if changes to user record are permitted, assuming not"
            );
            false
        }
        Ok(false) => false,
        Ok(true) => bus_home_client_is_trusted(home, Some(message), true).unwrap_or_else(|e| {
            log_warning_errno!(
                e.errno(),
                "Failed to determine whether client is trusted, assuming not"
            );
            false
        }),
    };
    let action = if relax_access {
        "org.freedesktop.home1.update-home-by-owner"
    } else {
        "org.freedesktop.home1.update-home"
    };
    if !home_verify_polkit_async(m, h, message, action, None)? {
        return Ok(());
    }
    home_update(m, h, &hr, blobs, flags)?;
    reply_later(m, h, message, flags)
}

pub const UPDATE_LOAD_FLAGS: L = L::REQUIRE_REGULAR
    .union(L::ALLOW_SECRET)
    .union(L::ALLOW_PRIVILEGED)
    .union(L::ALLOW_PER_MACHINE)
    .union(L::ALLOW_SIGNATURE);

/// The arguments that only the methods whose names end with "Ex" have.
pub fn read_blobs_and_flags(message: &Message) -> BusResult<(Option<BlobFds>, u64)> {
    if !has_suffix(message, "Ex") {
        return Ok((None, 0));
    }
    Ok((Some(bus_message_read_blobs(message)?), message.read()?))
}

pub fn bus_home_method_update(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let hr = bus_message_read_home_record(message, UPDATE_LOAD_FLAGS | L::PERMISSIVE)?;
    let (blobs, flags) = read_blobs_and_flags(message)?;
    bus_home_update_record(m, h, message, hr, blobs.as_ref(), flags)
}

pub fn bus_home_method_resize(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let sz: u64 = message.read()?;
    let secret = bus_message_read_secret(message)?;
    if !home_verify_polkit_async(m, h, message, "org.freedesktop.home1.resize-home", None)? {
        return Ok(());
    }
    home_resize(m, h, sz, Some(&secret))?;
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_change_password(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let new_secret = bus_message_read_secret(message)?;
    let old_secret = bus_message_read_secret(message)?;
    // Users may always change their own password, since homework checks the old one in any case.
    let uid = m[h].uid;
    if !home_verify_polkit_async(
        m,
        h,
        message,
        "org.freedesktop.home1.passwd-home",
        Some(uid),
    )? {
        return Ok(());
    }
    home_passwd(m, h, &new_secret, &old_secret)?;
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_lock(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    home_lock(m, h)?;
    reply_later(m, h, message, 0)
}

pub fn bus_home_method_unlock(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let secret = bus_message_read_secret(message)?;
    home_unlock(m, h, &secret)?;
    reply_later(m, h, message, 0)
}

fn fifo_failure(h: &Home, e: sd_basic::Errno) -> Error {
    Error::from_errno(
        e,
        format!(
            "Failed to allocate FIFO for {}: {}",
            h.user_name,
            strerror(e)
        ),
    )
}

pub fn bus_home_method_acquire(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let secret = bus_message_read_secret(message)?;
    let please_suspend: bool = message.read()?;

    // It may not be possible at once, so it is queued.
    let fd = home_create_fifo(m, h, please_suspend).map_err(|e| fifo_failure(&m[h], e))?;
    let mut o = operation_new(OperationType::Acquire, Some(message));
    o.secret = Some(secret);
    o.send_fd = Some(fd);
    Ok(home_schedule_operation(m, h, Some(Rc::new(o)))?)
}

pub fn bus_home_method_ref(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    // A reference to a home that is not active yet.
    let unrestricted = message.member().is_some_and(|m| m.contains("Unrestricted"));
    let please_suspend: bool = message.read()?;

    if !unrestricted {
        let n = &m[h].user_name;
        let refuse = |name: &str, message: String| Err(Error::new(name, message));
        match home_get_state(&m[h]) {
            S::Absent => {
                return refuse(
                    BUS_ERROR_HOME_ABSENT,
                    format!("Home {n} is currently missing or not plugged in."),
                );
            }
            S::Unfixated | S::Inactive | S::Dirty => {
                return refuse(BUS_ERROR_HOME_NOT_ACTIVE, format!("Home {n} not active."));
            }
            S::Locked => {
                return refuse(
                    BUS_ERROR_HOME_LOCKED,
                    format!("Home {n} is currently locked."),
                );
            }
            state if state.is_active() => {}
            _ => {
                return refuse(
                    BUS_ERROR_HOME_BUSY,
                    format!("An operation on home {n} is currently being executed."),
                );
            }
        }
    }

    let fd = home_create_fifo(m, h, please_suspend).map_err(|e| fifo_failure(&m[h], e))?;
    Ok(message.reply_method_return(&(UnixFd(fd),))?)
}

pub fn bus_home_method_release(m: &mut Manager, h: HomeId, message: &Message) -> BusResult {
    let o = operation_new(OperationType::Release, Some(message));
    Ok(home_schedule_operation(m, h, Some(Rc::new(o)))?)
}

const HOME_PREFIX: &str = "/org/freedesktop/home1/home/";

pub fn bus_home_path(h: &Home) -> String {
    format!("{HOME_PREFIX}{}", bus_label_escape(&h.user_name))
}

fn bus_home_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    let Some(e) = c.path.strip_prefix(HOME_PREFIX).filter(|e| !e.is_empty()) else {
        return Ok(None);
    };
    let e = bus_label_unescape(e);
    let h = match parse_uid(&e) {
        Ok(uid) => m.home_by_uid(uid),
        Err(_) => manager_get_home_by_name(m, &e),
    };
    Ok(h.map(Object::Home))
}

fn bus_home_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.homes.values().map(bus_home_path).collect())
}

macro_rules! method {
    ($name:literal, $args:expr, $result:expr, $handler:ident, $flags:expr) => {
        Vtable::method(
            $name,
            $args,
            $result,
            |m, o, message| $handler(m, home_id(o), message),
            $flags,
        )
    };
}

const SECRET: &[(&str, &str)] = &[("s", "secret")];
const SEND_FD: &[(&str, &str)] = &[("h", "send_fd")];
const PLEASE_SUSPEND: &[(&str, &str)] = &[("b", "please_suspend")];

const HOME_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    Vtable::property(
        "UserName",
        "s",
        |m, o, reply| Ok(reply.append(m[home_id(o)].user_name.as_str())?),
        CONST,
    ),
    Vtable::property(
        "UID",
        "u",
        |m, o, reply| Ok(reply.append(&m[home_id(o)].uid)?),
        EMITS_CHANGE,
    ),
    Vtable::property(
        "UnixRecord",
        "(suusss)",
        property_get_unix_record,
        EMITS_CHANGE,
    ),
    Vtable::property("State", "s", property_get_state, 0),
    Vtable::property(
        "UserRecord",
        "(sb)",
        property_get_user_record,
        EMITS_INVALIDATION | SENSITIVE,
    ),
    method!(
        "Activate",
        SECRET,
        &[],
        bus_home_method_activate,
        UNPRIVILEGED | SENSITIVE
    ),
    method!(
        "ActivateIfReferenced",
        SECRET,
        &[],
        bus_home_method_activate,
        UNPRIVILEGED | SENSITIVE
    ),
    method!("Deactivate", &[], &[], bus_home_method_deactivate, 0),
    method!(
        "Unregister",
        &[],
        &[],
        bus_home_method_unregister,
        UNPRIVILEGED
    ),
    method!(
        "Realize",
        SECRET,
        &[],
        bus_home_method_realize,
        UNPRIVILEGED | SENSITIVE
    ),
    method!("Remove", &[], &[], bus_home_method_remove, UNPRIVILEGED),
    method!("Fixate", SECRET, &[], bus_home_method_fixate, SENSITIVE),
    method!(
        "Authenticate",
        SECRET,
        &[],
        bus_home_method_authenticate,
        UNPRIVILEGED | SENSITIVE
    ),
    method!(
        "Update",
        &[("s", "user_record")],
        &[],
        bus_home_method_update,
        UNPRIVILEGED | SENSITIVE
    ),
    method!(
        "UpdateEx",
        &[("s", "user_record"), ("a{sh}", "blobs"), ("t", "flags")],
        &[],
        bus_home_method_update,
        UNPRIVILEGED | SENSITIVE
    ),
    method!(
        "Resize",
        &[("t", "size"), ("s", "secret")],
        &[],
        bus_home_method_resize,
        UNPRIVILEGED | SENSITIVE
    ),
    method!(
        "ChangePassword",
        &[("s", "new_secret"), ("s", "old_secret")],
        &[],
        bus_home_method_change_password,
        UNPRIVILEGED | SENSITIVE
    ),
    method!("Lock", &[], &[], bus_home_method_lock, 0),
    method!("Unlock", SECRET, &[], bus_home_method_unlock, SENSITIVE),
    method!(
        "Acquire",
        &[("s", "secret"), ("b", "please_suspend")],
        SEND_FD,
        bus_home_method_acquire,
        SENSITIVE
    ),
    method!("Ref", PLEASE_SUSPEND, SEND_FD, bus_home_method_ref, 0),
    method!(
        "RefUnrestricted",
        PLEASE_SUSPEND,
        SEND_FD,
        bus_home_method_ref,
        0
    ),
    method!("Release", &[], &[], bus_home_method_release, 0),
];

static HOME_VTABLE: Vtable<Manager, Object> = Vtable::new(0, HOME_ENTRIES);

pub const HOME_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&HOME_VTABLE, bus_home_object_find)],
    node_enumerator: Some(bus_home_node_enumerator),
    manager: true,
    ..BusObjectImplementation::new("/org/freedesktop/home1/home", "org.freedesktop.home1.Home")
};

fn on_deferred_change(m: &mut Manager, h: HomeId) {
    let mut source = m[h].deferred_change_event_source.take();
    m.daemon.event.drop_source(&mut source);

    let Some(bus) = m.bus.clone() else { return };
    let path = bus_home_path(&m[h]);
    let objects = m.daemon.bus_event.objects.clone();
    let r = if m[h].announced {
        objects.emit_properties_changed(m, &bus, &path, "org.freedesktop.home1.Home", None)
    } else {
        objects.emit_object_added(m, &bus, &path)
    };
    match r {
        Ok(()) => m[h].announced = true,
        Err(e) => drop(log_warning_errno!(
            e.errno(),
            "Failed to send home change event, ignoring"
        )),
    }
}

pub fn bus_home_emit_change(m: &mut Manager, h: HomeId) {
    if m[h].deferred_change_event_source.is_some() {
        return;
    }
    m[h].deferred_change_event_source = m.add_deferred(
        "deferred-change-event",
        "deferred change",
        PRIORITY_IDLE + 5,
        Rc::new(move |m: &mut Manager, _, _| {
            on_deferred_change(m, h);
            Ok(())
        }),
    );
}

pub fn bus_home_emit_remove(m: &mut Manager, h: HomeId) {
    let Some(bus) = m.bus.clone().filter(|_| m[h].announced) else {
        return;
    };
    let path = bus_home_path(&m[h]);
    let objects = m.daemon.bus_event.objects.clone();
    if objects.emit_object_removed(m, &bus, &path).is_ok() {
        m[h].announced = false;
    }
}

impl From<Failure> for sd_basic::Errno {
    fn from(f: Failure) -> Self {
        f.errno
    }
}
