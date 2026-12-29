//! `src/run/run-polkit.c`: temporary authorizations, which polkit has instead of sudo's timestamps.

use std::os::fd::AsFd;

use sd_basic::env_util::getenv;
use sd_basic::pidref::pidref_set_self;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno_field};
use sd_bus::{Bus, DictEntry, Message, Variant};
use sd_bus_shared::bus_locator::BusLocator;
use sd_bus_shared::bus_locator::bus_message_new_method_call;
use sd_bus_shared::bus_util::{bus_log_create_error, bus_log_parse_error};
use sd_shared::log_error_synthetic;

const AUTHORITY: BusLocator<'static> = BusLocator {
    destination: "org.freedesktop.PolicyKit1",
    path: "/org/freedesktop/PolicyKit1/Authority",
    interface: "org.freedesktop.PolicyKit1.Authority",
};
const ACTION: &str = "org.freedesktop.systemd1.manage-units";

/// `POLKIT_ALLOW_INTERACTIVE`
pub const ALLOW_INTERACTIVE: u32 = 1 << 0;
/// `POLKIT_ALWAYS_QUERY`: even if we are privileged.
pub const ALWAYS_QUERY: u32 = 1 << 1;

/// Whether we are authorized, and the ID of the temporary authorization if that is why.
pub fn polkit_check_authorization(bus: &Bus, flags: u32) -> Result<(bool, Option<String>)> {
    let mut m = bus_message_new_method_call(bus, &AUTHORITY, "CheckAuthorization")
        .map_err(bus_log_create_error)?;

    // Temporary authorizations only count for a process that is identified by its pidfd.
    let own = pidref_set_self().and_then(|p| {
        if p.pidfd().is_some() {
            Ok(p)
        } else {
            Err(Errno::EOPNOTSUPP)
        }
    });
    let own = own.map_err(|e| log_debug_errno!(e, "pidfd_open failed"))?;
    let pidfd = own.pidfd().ok_or(Errno::EBADF)?;

    let r = (|| -> Result {
        m.with_container(b'r', "sa{sv}", |m| -> Result {
            m.append("unix-process")?;
            m.with_container(b'a', "{sv}", |m| -> Result {
                m.append(&DictEntry("pid", Variant(own.pid as u32)))?;
                m.append(&DictEntry("start-time", Variant(0u64)))?;
                m.append(&DictEntry(
                    "uid",
                    Variant(nix::unistd::geteuid().as_raw() as i32),
                ))?;
                m.append(&DictEntry("pidfd", Variant(pidfd.as_fd())))
            })
        })?;
        m.append(ACTION)?;
        m.append(&Vec::<DictEntry<&str, &str>>::new())?;
        m.append(&flags)?;
        m.append("")
    })();
    r.map_err(bus_log_create_error)?;

    let reply = bus.call(m, 0).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to check authorization: {}",
            e.bus_error_message()
        )
    })?;
    let (is_authorized, _, details) = reply
        .read::<(bool, bool, Vec<DictEntry<String, String>>)>()
        .map_err(bus_log_parse_error)?;
    let id = details
        .into_iter()
        .find(|d| d.0 == "polkit.temporary_authorization_id")
        .map(|d| d.1);
    Ok((is_authorized, id.filter(|_| is_authorized)))
}

pub fn polkit_revoke_temporary_authorization_by_id(bus: &Bus, id: &str) -> Result {
    let mut m = bus_message_new_method_call(bus, &AUTHORITY, "RevokeTemporaryAuthorizationById")
        .map_err(bus_log_create_error)?;
    m.append(id).map_err(bus_log_create_error)?;

    log_debug!("Revoking temporary authorization {id}");
    bus.call(m, 0).map(drop).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to revoke temporary authorization {id}: {}",
            e.bus_error_message()
        )
    })
}

/// Reads the subject, and returns whether it is one of our own processes.
fn check_polkit_subject_for_uid(m: &Message) -> Result<bool> {
    let mut uid = None;
    m.enter_container(b'r', Some("sa{sv}"))?;
    m.read::<&str>()?;
    m.enter_container(b'a', Some("{sv}"))?;
    while m.enter_container(b'e', Some("sv"))? {
        let key = m.read::<&str>()?;
        let expected = match key {
            "pid" => Some("u"),
            "start-time" => Some("t"),
            "uid" => Some("i"),
            "pidfd" => Some("h"),
            _ => None,
        };
        let contents = m.peek_type()?.and_then(|(_, c)| c);
        if expected.is_some() && contents.as_deref() != expected {
            return Err(Errno::EINVAL);
        }
        if key == "uid" {
            uid = Some(m.read::<Variant<i32>>()?.0 as u32);
        } else {
            m.skip(Some("v"))?;
        }
        m.exit_container()?;
    }
    m.exit_container()?;
    m.exit_container()?;
    Ok(uid.is_some_and(|u| u != u32::MAX && u == nix::unistd::geteuid().as_raw()))
}

/// Those of our session that let us manage units.
pub fn polkit_revoke_temporary_authorizations(bus: &Bus) -> Result {
    let Some(session_id) = getenv("XDG_SESSION_ID") else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "XDG_SESSION_ID is not set"
        ));
    };
    let mut m = bus_message_new_method_call(bus, &AUTHORITY, "EnumerateTemporaryAuthorizations")
        .map_err(bus_log_create_error)?;
    m.append(&(
        "unix-session",
        vec![DictEntry("session-id", Variant(session_id.as_str()))],
    ))
    .map_err(bus_log_create_error)?;
    let reply = bus.call(m, 0).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to enumerate temporary authorizations: {}",
            e.bus_error_message()
        )
    })?;

    let next = || -> Result<Option<(String, bool)>> {
        if !reply.enter_container(b'r', Some("ss(sa{sv})tt"))? {
            return Ok(None);
        }
        let id = reply.read::<String>()?;
        let ours = if reply.read::<&str>()? == ACTION {
            check_polkit_subject_for_uid(&reply)?
        } else {
            reply.skip(Some("(sa{sv})"))?;
            false
        };
        reply.skip(Some("tt"))?;
        reply.exit_container()?;
        Ok(Some((id, ours)))
    };
    reply
        .enter_container(b'a', Some("(ss(sa{sv})tt)"))
        .map_err(bus_log_parse_error)?;
    while let Some((id, ours)) = next().map_err(bus_log_parse_error)? {
        if ours {
            polkit_revoke_temporary_authorization_by_id(bus, &id)?;
        }
    }
    reply.exit_container().map_err(bus_log_parse_error)
}
