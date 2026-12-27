//! `src/login/logind-shutdown.c`: who may shut the system down.

use sd_basic::cgroup_util::cg_pidref_get_unit;
use sd_basic::login_util::{
    SD_LOGIND_INTERACTIVE, SD_LOGIND_ROOT_CHECK_INHIBITORS, SD_LOGIND_SKIP_INHIBITORS,
};
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::process_util::pidref_get_comm;
use sd_basic::{Errno, log_notice};
use sd_bus::bus_creds::SD_BUS_CREDS_EUID;
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::names::BUS_ERROR_BLOCKED_BY_INHIBITOR_LOCK;
use sd_bus::{BusResult, Error, Message};
use sd_daemon_shared::bus_polkit::{
    bus_verify_polkit_async_full, varlink_verify_polkit_async_full,
};
use sd_varlink::json::Builder;

use crate::logind::{Manager, VarlinkLink};
use crate::logind_action::HandleActionData;
use crate::logind_inhibit::{InhibitMode, ManagerIsInhibitedFlags, manager_is_inhibited};

/// Whether other users are logged in. Greeters do not count, and neither does what is not a login session.
pub fn manager_have_multiple_sessions(m: &Manager, uid: u32) -> bool {
    m.sessions
        .iter()
        .any(|(s, session)| session.class.is_inhibitor_like() && m.session_uid(s) != uid)
}

pub fn log_shutdown_caller(caller: &PidRef, method: &str) {
    if !pidref_is_set(caller) {
        log_notice!("{method} requested from unknown client PID...");
        return;
    }
    let comm =
        pidref_get_comm(caller).map_or_else(|_| String::new(), |comm| format!(" ('{comm}')"));
    let unit =
        cg_pidref_get_unit(caller).map_or_else(|_| String::new(), |unit| format!(" (unit {unit})"));
    log_notice!(
        "{method} requested from client PID {}{comm}{unit}...",
        caller.pid
    );
}

/// Where a request came from.
#[derive(Clone, Copy)]
pub enum Caller<'a> {
    Bus(&'a Message),
    Varlink(&'a VarlinkLink),
}

impl Caller<'_> {
    fn verify_polkit(self, m: &mut Manager, action: &str, flags: PolkitFlags) -> BusResult<bool> {
        let r = match self {
            Self::Bus(message) => {
                bus_verify_polkit_async_full(m, message, action, &[], None, flags)?
            }
            Self::Varlink(link) => {
                let bus = m.bus.clone();
                varlink_verify_polkit_async_full(m, link, bus.as_ref(), action, &[], None, flags)?
            }
        };
        Ok(r.is_some())
    }
}

/// False if polkit is being asked, or a Varlink client was refused: then the method returns without doing anything.
pub fn manager_verify_shutdown_creds(
    m: &mut Manager,
    caller: Caller<'_>,
    a: &HandleActionData,
    flags: u64,
) -> BusResult<bool> {
    let uid = match caller {
        Caller::Bus(message) => message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?,
        Caller::Varlink(link) => link.peer_uid()?,
    };
    let multiple_sessions = manager_have_multiple_sessions(m, uid);
    let offending = manager_is_inhibited(m, a.inhibit_what, ManagerIsInhibitedFlags::empty(), uid)
        .map(|i| i.offending);
    let interactive = if flags & SD_LOGIND_INTERACTIVE != 0 {
        PolkitFlags::ALLOW_INTERACTIVE
    } else {
        PolkitFlags::empty()
    };

    if multiple_sessions {
        match caller.verify_polkit(m, a.polkit_action_multiple_sessions, interactive) {
            Ok(true) => (),
            Ok(false) => return Ok(false),
            // There is an answer already, but to the other question, which is asked again below and has it.
            Err(e) if offending.is_some() && e.errno() == Errno::EBUSY => (),
            Err(e) => return Err(e),
        }
    }

    if let Some(offending) = offending {
        let weak = m[offending].mode == Some(InhibitMode::BlockWeak);
        if flags & SD_LOGIND_SKIP_INHIBITORS == 0
            && (!weak || uid == 0 && flags & SD_LOGIND_ROOT_CHECK_INHIBITORS != 0)
        {
            return match caller {
                Caller::Varlink(link) => {
                    let parameters = Builder::new()
                        .string("who", m[offending].who.as_deref())
                        .string("why", m[offending].why.as_deref());
                    link.error("io.systemd.Shutdown.BlockedByInhibitor", parameters)?;
                    Err(Errno::EACCES.into())
                }
                Caller::Bus(_) => Err(Error::new(
                    BUS_ERROR_BLOCKED_BY_INHIBITOR_LOCK,
                    "Operation denied due to active block inhibitor",
                )),
            };
        }

        // Even root has to be allowed to ignore it, unless it is a weak one.
        let always = if weak {
            PolkitFlags::empty()
        } else {
            PolkitFlags::ALWAYS_QUERY
        };
        if !caller.verify_polkit(m, a.polkit_action_ignore_inhibit, interactive | always)? {
            return Ok(false);
        }
    }

    if !multiple_sessions && offending.is_none() {
        return caller.verify_polkit(m, a.polkit_action, interactive);
    }
    Ok(true)
}

pub const SHUTDOWN_SCHEDULE_FILE: &str = "/run/systemd/shutdown/scheduled";
