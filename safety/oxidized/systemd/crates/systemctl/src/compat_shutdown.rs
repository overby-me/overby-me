//! `src/systemctl/systemctl-compat-shutdown.c`: shutdown. Like halt it is only for compatibility.

use std::ffi::OsString;

use sd_basic::ansi_color::ansi_highlight_red;
use sd_basic::parse_util::safe_atou64;
use sd_basic::reboot_util::kexec_loaded;
use sd_basic::time::{
    USEC_INFINITY, USEC_PER_MINUTE, Usec, localtime_or_gmtime_usec, mktime_or_timegm_usec, now,
};
use sd_basic::{Errno, Result, log_warning};
use sd_shared::log_error_synthetic;
use sd_varlink::json::FormatFlags;

use crate::systemctl::{Action, CLI, Context};

/// What strtol() accepts: white space and a sign may come first. Returns the rest too.
fn strtol(s: &str) -> Option<(i64, &str)> {
    let t = s.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match t.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        // Nothing was read, which counts as 0.
        return Some((0, s));
    }
    let n: i64 = digits[..end].parse().ok()?;
    Some((if negative { -n } else { n }, &digits[end..]))
}

/// "now", minutes from now with or without a "+", or HH:MM.
fn parse_shutdown_time_spec(t: &str) -> Result<Usec> {
    if t == "now" {
        return Ok(0);
    }
    if !t.contains(':') {
        let u = safe_atou64(t).map_err(|_e| Errno::EINVAL)?;
        return Ok(now(libc::CLOCK_REALTIME).wrapping_add(USEC_PER_MINUTE.wrapping_mul(u)));
    }

    let (hour, rest) = strtol(t).ok_or(Errno::EINVAL)?;
    let rest = rest.strip_prefix(':').ok_or(Errno::EINVAL)?;
    let (minute, rest) = strtol(rest).ok_or(Errno::EINVAL)?;
    if !rest.is_empty() || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return Err(Errno::EINVAL);
    }

    let n = now(libc::CLOCK_REALTIME);
    let mut tm = localtime_or_gmtime_usec(n, false)?;
    (tm.tm_hour, tm.tm_min, tm.tm_sec) = (hour as i32, minute as i32, 0);
    let s = mktime_or_timegm_usec(&mut tm, false)?;
    if s > n {
        return Ok(s);
    }

    // It is tomorrow at that time. Adding 24 hours would be wrong when the clocks change.
    let (requested_hour, requested_min) = (tm.tm_hour, tm.tm_min);
    tm.tm_mday += 1;
    tm.tm_isdst = -1;
    let s = mktime_or_timegm_usec(&mut tm, false)?;
    if (tm.tm_hour, tm.tm_min) != (requested_hour, requested_min) {
        log_warning!(
            "Requested shutdown time {requested_hour:02}:{requested_min:02} does not exist. Rescheduling to {:02}:{:02}.",
            tm.tm_hour,
            tm.tm_min
        );
    }
    Ok(s)
}

/// Returns false if there is nothing else to do.
pub fn shutdown_parse_argv(
    c: &mut Context,
    argv: Vec<OsString>,
    log_level_shift: i32,
) -> Result<bool> {
    let mut opts = CLI
        .option_parser(argv)
        .namespace("shutdown")
        .log_level_shift(log_level_shift);
    while let Some(o) = opts.option_parse()? {
        match o {
            "help" => {
                CLI.command_print_help_full(
                    Some("shutdown"),
                    ansi_highlight_red(),
                    Some(c.pager_flags),
                )?;
                return Ok(false);
            }
            "halt" => c.action = Action::Halt,
            "poweroff" => c.action = Action::Poweroff,
            "reboot" => {
                c.action = if kexec_loaded() {
                    Action::Kexec
                } else {
                    Action::Reboot
                }
            }
            "h" => {
                if c.action != Action::Halt {
                    c.action = Action::Poweroff;
                }
            }
            "k" => c.dry_run = true,
            "no-wall" => c.no_wall = true,
            "c" => c.action = Action::CancelShutdown,
            "show" => c.action = Action::ShowShutdown,
            "kexec" => c.action = Action::Kexec,
            "a" | "f" | "F" | "t" => {}
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| false),
            #[expect(
                clippy::unreachable,
                reason = "the parser only returns options of the table, and each has an arm"
            )]
            _ => unreachable!("option {o} is in the table"),
        }
    }

    let args = opts.args();
    let cancel = c.action == Action::CancelShutdown;
    c.when = match args.first() {
        Some(time) if !cancel => parse_shutdown_time_spec(time)
            .map_err(|e| log_error_synthetic!(e, "Failed to parse time specification: {time}"))?,
        // logind chooses.
        _ => USEC_INFINITY,
    };

    // There is no time to cancel something at.
    let wall = if cancel {
        &args[..]
    } else {
        args.get(1..).unwrap_or_default()
    };
    if !wall.is_empty() {
        c.wall = wall.to_vec();
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_spec() {
        let n = now(libc::CLOCK_REALTIME);
        assert_eq!(parse_shutdown_time_spec("now"), Ok(0));
        let t = parse_shutdown_time_spec("+5").unwrap();
        assert!((n + 5 * USEC_PER_MINUTE..n + 6 * USEC_PER_MINUTE).contains(&t));
        assert!(parse_shutdown_time_spec("12:34").unwrap() > n);
        for t in [
            "", "foo", "12:", "24:00", "12:60", "12:34x", ":", "-1:00", "12:34:56",
        ] {
            assert_eq!(
                parse_shutdown_time_spec(t).err(),
                (t != "12:" && t != ":").then_some(Errno::EINVAL),
                "{t}"
            );
        }
    }
}
