//! Asking polkit for permission: the messages of src/shared/bus-polkit.c. Keeping track of which
//! calls wait for an answer is up to the caller.

use crate::bus_creds::SD_BUS_CREDS_EUID;
use crate::bus_message::Message;
use crate::bus_util::bus_error_is_unknown_service;
use crate::codec::{BorrowedPairs, Variant};
use crate::error::{BusResult, Error};
use crate::names;
use sd_basic::{Errno, Result};
use std::collections::BTreeMap;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PolkitFlags: u32 {
        /// polkit may ask the user. Usually the call says whether that is wanted.
        const ALLOW_INTERACTIVE = 1 << 0;
        /// Ask polkit even if the client is privileged.
        const ALWAYS_QUERY = 1 << 1;
        /// Without polkit the answer is yes, instead of no.
        const DEFAULT_ALLOW = 1 << 2;
        const DONT_REPLY = 1 << 3;
        /// The ones polkit itself knows.
        const MASK_PUBLIC = Self::ALLOW_INTERACTIVE.bits() | Self::ALWAYS_QUERY.bits();
    }
}

/// Whether the sender is this particular user, and whether it is root.
pub fn bus_message_check_good_user(m: &Message, good_user: Option<u32>) -> BusResult<(bool, bool)> {
    let Some(good_user) = good_user else {
        return Ok((false, false));
    };
    let creds = m.query_sender_creds(SD_BUS_CREDS_EUID)?;
    // What comes from /proc is no basis to grant anything.
    if creds.augmented & SD_BUS_CREDS_EUID != 0 {
        return Err(Errno::EPERM.into());
    }
    let sender_uid = creds.euid()?;
    Ok((sender_uid == good_user, sender_uid == 0))
}

/// The question whether the sender of `m` may do `action`. Send it with `send_with_reply()` and a
/// timeout that gives the user time to answer, and pass the reply to `polkit_read_reply()`.
pub fn bus_message_new_polkit_auth_call_for_bus(
    m: &Message,
    action: &str,
    details: &[(&str, &str)],
    flags: PolkitFlags,
) -> Result<Message> {
    let sender = m.sender().ok_or(Errno::EBADMSG)?;
    let bus = m.bus().ok_or(Errno::ENOTCONN)?;
    let mut c = bus.new_method_call(
        Some("org.freedesktop.PolicyKit1"),
        "/org/freedesktop/PolicyKit1/Authority",
        Some("org.freedesktop.PolicyKit1.Authority"),
        "CheckAuthorization",
    )?;
    c.append(&(
        "system-bus-name",
        BTreeMap::from([("name", Variant(sender))]),
    ))?;
    c.append_args(&(
        action,
        BorrowedPairs(details),
        (flags & PolkitFlags::MASK_PUBLIC).bits(),
        "",
    ))?;
    Ok(c)
}

/// What polkit said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolkitReply {
    /// `admin` if somebody privileged authenticated for it.
    Authorized {
        admin: bool,
    },
    Denied,
    /// It would take a user to authenticate, but the caller did not allow to ask.
    Challenge,
    /// There is no polkit, what that means depends on `PolkitFlags::DEFAULT_ALLOW`.
    Absent,
    Error(Error),
}

impl PolkitReply {
    /// The error to reply to the original call with, `None` if it may go on.
    pub fn to_error(&self, flags: PolkitFlags) -> Option<Error> {
        match self {
            Self::Authorized { .. } => None,
            Self::Absent if flags.contains(PolkitFlags::DEFAULT_ALLOW) => None,
            Self::Absent | Self::Denied => Some(Errno::EACCES.into()),
            Self::Challenge => Some(Error::new(
                names::SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED,
                "Access denied as the requested operation requires interactive authentication. However, interactive authentication has not been enabled by the calling program.",
            )),
            Self::Error(e) => Some(e.clone()),
        }
    }
}

/// `async_polkit_read_reply()`
pub fn polkit_read_reply(reply: &Message) -> Result<PolkitReply> {
    if let Some(e) = reply.error() {
        return Ok(if bus_error_is_unknown_service(e) {
            PolkitReply::Absent
        } else if e.has_names(&[
            "org.freedesktop.PolicyKit1.Error.Failed",
            "org.freedesktop.PolicyKit1.Error.Cancelled",
            "org.freedesktop.PolicyKit1.Error.NotAuthorized",
        ]) {
            PolkitReply::Denied
        } else {
            PolkitReply::Error(e.clone())
        });
    }

    let (authorized, challenge, details): (bool, bool, BTreeMap<&str, &str>) = reply.read()?;
    Ok(if authorized {
        PolkitReply::Authorized {
            admin: matches!(
                details.get("polkit.result"),
                Some(&("auth_admin" | "auth_admin_keep"))
            ),
        }
    } else if challenge {
        PolkitReply::Challenge
    } else {
        PolkitReply::Denied
    })
}

/// Whether the sender may do something, without asking the user. Blocks. `Challenge` if asking the
/// user could help.
pub fn bus_test_polkit(
    call: &Message,
    action: &str,
    details: &[(&str, &str)],
    good_user: Option<u32>,
) -> BusResult<PolkitReply> {
    if bus_message_check_good_user(call, good_user)?.0 || call.query_sender_privilege(None)? {
        return Ok(PolkitReply::Authorized { admin: false });
    }

    let request =
        bus_message_new_polkit_auth_call_for_bus(call, action, details, PolkitFlags::empty())?;
    let bus = call.bus().ok_or(Errno::ENOTCONN)?;
    match bus.call(request, 0) {
        Ok(reply) => Ok(polkit_read_reply(&reply)?),
        Err(e) if bus_error_is_unknown_service(&e) => Ok(PolkitReply::Denied),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(authorized: bool, challenge: bool, result: &str) -> PolkitReply {
        let mut m = Message::new_method_call(None, "/", None, "Foo").unwrap();
        m.append(&(
            authorized,
            challenge,
            BTreeMap::from([("polkit.result", result)]),
        ))
        .unwrap();
        m.seal(1, 0).unwrap();
        polkit_read_reply(&m).unwrap()
    }

    #[test]
    fn replies() {
        assert_eq!(
            reply(true, false, "auth_admin_keep"),
            PolkitReply::Authorized { admin: true }
        );
        assert_eq!(
            reply(true, false, "yes"),
            PolkitReply::Authorized { admin: false }
        );
        assert_eq!(reply(false, true, "auth_self"), PolkitReply::Challenge);
        assert_eq!(reply(false, false, "no"), PolkitReply::Denied);

        let error = |name: &str| {
            let mut m = Message::new_method_call(None, "/", None, "Foo").unwrap();
            m.seal(1, 0).unwrap();
            let mut e = m.new_method_error(&Error::new(name, "")).unwrap();
            e.seal(2, 0).unwrap();
            polkit_read_reply(&e).unwrap()
        };
        assert_eq!(
            error(names::SD_BUS_ERROR_SERVICE_UNKNOWN),
            PolkitReply::Absent
        );
        assert_eq!(
            error("org.freedesktop.PolicyKit1.Error.Cancelled"),
            PolkitReply::Denied
        );
        assert_eq!(
            error("foo.Bar"),
            PolkitReply::Error(Error::new("foo.Bar", ""))
        );

        let e = |r: PolkitReply, f| r.to_error(f).map(|e| e.errno());
        assert_eq!(e(PolkitReply::Absent, PolkitFlags::DEFAULT_ALLOW), None);
        assert_eq!(
            e(PolkitReply::Absent, PolkitFlags::empty()),
            Some(Errno::EACCES)
        );
        assert_eq!(
            e(PolkitReply::Denied, PolkitFlags::DEFAULT_ALLOW),
            Some(Errno::EACCES)
        );
    }
}
