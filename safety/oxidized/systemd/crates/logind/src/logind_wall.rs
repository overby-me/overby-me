//! `src/login/logind-wall.c`: messages about a shutdown to everybody who is logged in on a terminal.

use std::rc::Rc;

use nix::unistd::unlink;
use sd_basic::fs_util::unlink_or_warn;
use sd_basic::log::{LOG_INFO, LOG_NOTICE};
use sd_basic::path_util::path_startswith;
use sd_basic::sd_messages::SD_MESSAGE_SHUTDOWN_SCHEDULED;
use sd_basic::time::{USEC_INFINITY, USEC_PER_HOUR, USEC_PER_MINUTE, Usec, format_timestamp, now};
use sd_basic::user_util::{UID_INVALID, uid_to_name};
use sd_basic::wall::wall;
use sd_basic::{Result, log_error_errno, log_struct};
use sd_event::{Enabled, SourceId};

use crate::logind::Manager;
use crate::logind_dbus::manager_send_changed;
use crate::logind_shutdown::SHUTDOWN_SCHEDULE_FILE;
use crate::timer;

pub fn manager_reset_scheduled_shutdown(m: &mut Manager) {
    for mut source in [
        m.scheduled_shutdown_timeout_source.take(),
        m.wall_message_timeout_source.take(),
        m.nologin_timeout_source.take(),
    ] {
        m.daemon.event.drop_source(&mut source);
    }

    m.scheduled_shutdown_action = None;
    m.scheduled_shutdown_timeout = USEC_INFINITY;
    m.scheduled_shutdown_uid = UID_INVALID;
    m.scheduled_shutdown_tty = None;
    m.shutdown_dry_run = false;

    if m.unlink_nologin {
        let _ = unlink_or_warn("/run/nologin");
        m.unlink_nologin = false;
    }
    let _ = unlink(SHUTDOWN_SCHEDULE_FILE);
    manager_send_changed(m, &["ScheduledShutdown"]);
}

/// How many minutes before the time there is a message. For longer times it is one per hour.
const WALL_TIMERS: [Usec; 19] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 25, 40, 55, 70, 100, 130, 150, 180,
];

/// How long it takes until the next message, 0 for none.
fn when_wall(n: Usec, elapse: Usec) -> Usec {
    if n >= elapse {
        return 0;
    }
    let left = elapse - n;
    match WALL_TIMERS
        .windows(2)
        .find(|w| w[1] * USEC_PER_MINUTE >= left)
    {
        Some(w) => left - w[0] * USEC_PER_MINUTE,
        None => left % USEC_PER_HOUR,
    }
}

/// Which terminals get the message.
pub fn logind_wall_tty_filter(m: &Manager) -> impl FnMut(&str, bool) -> bool {
    let is_sleep = m.scheduled_shutdown_action.is_some_and(|a| a.is_sleep());
    let own = m.scheduled_shutdown_tty.clone();
    move |tty, is_local| {
        let Some(p) = path_startswith(tty, "/dev/") else {
            return true;
        };
        // Who sits in front of the system notices that it sleeps, and does not need to read it afterwards.
        if is_local && is_sleep {
            return false;
        }
        own.as_deref() != Some(p)
    }
}

/// Returns false if there is nothing to announce.
fn warn_wall(m: &Manager, n: Usec) -> bool {
    let Some(action) = m.scheduled_shutdown_action else {
        return false;
    };
    let left = m.scheduled_shutdown_timeout > n;

    let when = if left {
        format!(
            "at {}",
            format_timestamp(m.scheduled_shutdown_timeout).unwrap_or_default()
        )
    } else {
        "now".into()
    };
    let wall_message = m
        .wall_message
        .as_deref()
        .filter(|w| !w.is_empty())
        .map(|w| format!("{w}\n"));
    let l = format!(
        "{}The system will {} {when}!",
        wall_message.unwrap_or_default(),
        action.verb()
    );
    let username = uid_to_name(m.scheduled_shutdown_uid);

    log_struct!(
        if left { LOG_INFO } else { LOG_NOTICE },
        ["ACTION" => action, "MESSAGE_ID" => SD_MESSAGE_SHUTDOWN_SCHEDULED, "OPERATOR" => username],
        "{l}"
    );
    if m.wall_messages {
        let mut filter = logind_wall_tty_filter(m);
        let _ = wall(
            &l,
            Some(&username),
            m.scheduled_shutdown_tty.as_deref(),
            Some(&mut filter),
        );
    }
    true
}

fn wall_message_timeout_handler(m: &mut Manager, s: SourceId) -> Result {
    let n = now(libc::CLOCK_REALTIME);
    if !warn_wall(m, n) {
        return Ok(());
    }
    let next = when_wall(n, m.scheduled_shutdown_timeout);
    if next > 0 {
        m.daemon
            .event
            .set_time(s, n + next)
            .map_err(|e| log_error_errno!(e, "sd_event_source_set_time() failed"))?;
        m.daemon
            .event
            .set_enabled(s, Enabled::OneShot)
            .map_err(|e| log_error_errno!(e, "sd_event_source_set_enabled() failed"))?;
    }
    Ok(())
}

pub fn manager_setup_wall_message_timer(m: &mut Manager) -> Result {
    let n = now(libc::CLOCK_REALTIME);
    let elapse = m.scheduled_shutdown_timeout;
    if m.scheduled_shutdown_action.is_none() || elapse > 0 && elapse < n {
        return Ok(());
    }

    // Right away if there is not much time left.
    if (elapse == 0 || elapse - n < 15 * USEC_PER_MINUTE) && !warn_wall(m, n) {
        return Ok(());
    }
    let next = when_wall(n, elapse);
    if next == 0 {
        return Ok(());
    }

    let handler = Rc::new(|m: &mut Manager, s, _| wall_message_timeout_handler(m, s));
    let clock = libc::CLOCK_REALTIME;
    timer::reset_time(
        m,
        |m| &mut m.wall_message_timeout_source,
        clock,
        n + next,
        handler,
        "wall-message-timer",
    )
    .map_err(|e| {
        let mut source = m.wall_message_timeout_source.take();
        m.daemon.event.drop_source(&mut source);
        log_error_errno!(e, "Failed to set up wall message timer")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_get_more_frequent() {
        const MINUTE: Usec = USEC_PER_MINUTE;
        let n = 1_000_000 * MINUTE;
        for (left, next) in [
            (0, 0),
            (1, 1),
            (2, 1),
            (10, 1),
            (11, 1),
            (25, 15),
            (26, 1),
            (180, 30),
            (181, 1),
            (240, 0),
        ] {
            assert_eq!(when_wall(n, n + left * MINUTE), next * MINUTE, "{left}");
        }
        assert_eq!(when_wall(n, n + 30 * 1_000_000), 30 * 1_000_000);
        assert_eq!(when_wall(n, n - 1), 0);
    }
}
