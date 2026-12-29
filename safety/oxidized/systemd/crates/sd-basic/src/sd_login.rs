//! `src/libsystemd/sd-login/sd-login.c`: what logind and machined tell everybody about sessions,
//! seats, users and machines, in files in /run/systemd/. The functions for processes are those of
//! `cgroup_util`; there is no `sd_login_monitor`.

use crate::cgroup_util::cg_pid_get_session;
use crate::env_file::parse_env_file;
use crate::fs_util::get_files_in_directory;
use crate::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use crate::login_util::session_id_valid;
use crate::parse_util::{parse_boolean, parse_ifindex, parse_pid, safe_atou, safe_atou64};
use crate::path_util::filename_is_valid;
use crate::string_util::string_contains_word;
use crate::strv::{strv_split, strv_uniq};
use crate::time::Usec;
use crate::user_util::{parse_uid, uid_is_valid};
use crate::{Errno, Result};

const SESSIONS: &str = "/run/systemd/sessions";
const SEATS: &str = "/run/systemd/seats";
const USERS: &str = "/run/systemd/users";
const MACHINES: &str = "/run/systemd/machines";

/// The field, `None` if it is empty or not there, and `missing` if the file is not there.
fn read_field(path: &str, field: &str, missing: Errno) -> Result<Option<String>> {
    match parse_env_file(path, [field]) {
        Ok([s]) => Ok(s.filter(|s| !s.is_empty())),
        Err(Errno::ENOENT) => Err(missing),
        Err(e) => Err(e),
    }
}

/// `ENODATA` if a process is in no session, unit or the like. `ENXIO` would mean that there is no such session.
pub fn no_data(e: Errno) -> Errno {
    if matches!(e, Errno::ENXIO | Errno::ENOMEDIUM) {
        Errno::ENODATA
    } else {
        e
    }
}

/// Without a session it is the one of the calling process, as in all functions about sessions.
fn file_of_session(session: Option<&str>) -> Result<String> {
    match session {
        Some(s) if session_id_valid(s) => Ok(format!("{SESSIONS}/{s}")),
        Some(_) => Err(Errno::EINVAL),
        None => {
            let own = cg_pid_get_session(0).map_err(no_data)?;
            Ok(format!("{SESSIONS}/{own}"))
        }
    }
}

fn session_field(session: Option<&str>, field: &str, empty: Errno) -> Result<String> {
    read_field(&file_of_session(session)?, field, Errno::ENXIO)?.ok_or(empty)
}

macro_rules! session_strings {
    ($($name:ident = $field:literal;)*) => {$(
        /// ENODATA if the session has none, ENXIO if there is no such session.
        pub fn $name(session: Option<&str>) -> Result<String> {
            session_field(session, $field, Errno::ENODATA)
        }
    )*};
}

session_strings! {
    sd_session_get_username = "USER";
    sd_session_get_seat = "SEAT";
    sd_session_get_tty = "TTY";
    sd_session_get_service = "SERVICE";
    sd_session_get_type = "TYPE";
    sd_session_get_class = "CLASS";
    sd_session_get_desktop = "DESKTOP";
    sd_session_get_display = "DISPLAY";
    sd_session_get_remote_user = "REMOTE_USER";
    sd_session_get_remote_host = "REMOTE_HOST";
}

pub fn sd_session_is_active(session: Option<&str>) -> Result<bool> {
    parse_boolean(&session_field(session, "ACTIVE", Errno::EIO)?)
}

pub fn sd_session_is_remote(session: Option<&str>) -> Result<bool> {
    parse_boolean(&session_field(session, "REMOTE", Errno::ENODATA)?)
}

pub fn sd_session_get_state(session: Option<&str>) -> Result<String> {
    session_field(session, "STATE", Errno::EIO)
}

pub fn sd_session_get_uid(session: Option<&str>) -> Result<libc::uid_t> {
    parse_uid(&session_field(session, "UID", Errno::EIO)?)
}

pub fn sd_session_get_start_time(session: Option<&str>) -> Result<Usec> {
    safe_atou64(&session_field(session, "REALTIME", Errno::EIO)?)
}

pub fn sd_session_get_vt(session: Option<&str>) -> Result<u32> {
    safe_atou(&session_field(session, "VTNR", Errno::ENODATA)?)
}

pub fn sd_session_get_leader(session: Option<&str>) -> Result<libc::pid_t> {
    parse_pid(&session_field(session, "LEADER", Errno::ENODATA)?)
}

pub fn sd_session_get_extra_device_access(session: Option<&str>) -> Result<Vec<String>> {
    let s = read_field(
        &file_of_session(session)?,
        "EXTRA_DEVICE_ACCESS",
        Errno::ENXIO,
    )?;
    Ok(s.map_or_else(Vec::new, |s| strv_split(&s, None)))
}

fn file_of_uid(uid: libc::uid_t) -> Result<String> {
    if !uid_is_valid(uid) {
        return Err(Errno::EINVAL);
    }
    Ok(format!("{USERS}/{uid}"))
}

pub fn sd_uid_get_state(uid: libc::uid_t) -> Result<String> {
    match read_field(&file_of_uid(uid)?, "STATE", Errno::ENOENT) {
        Err(Errno::ENOENT) => Ok("offline".into()),
        r => r?.ok_or(Errno::EIO),
    }
}

pub fn sd_uid_get_display(uid: libc::uid_t) -> Result<String> {
    read_field(&file_of_uid(uid)?, "DISPLAY", Errno::ENODATA)?.ok_or(Errno::ENODATA)
}

/// ENXIO if the user is not logged in.
pub fn sd_uid_get_login_time(uid: libc::uid_t) -> Result<Usec> {
    let [state, realtime] = match parse_env_file(&file_of_uid(uid)?, ["STATE", "REALTIME"]) {
        Err(Errno::ENOENT) => return Err(Errno::ENXIO),
        r => r?.map(|s| s.filter(|s| !s.is_empty())),
    };
    let (Some(state), Some(realtime)) = (state, realtime) else {
        return Err(Errno::EIO);
    };
    if !matches!(state.as_str(), "active" | "online") {
        return Err(Errno::ENXIO);
    }
    safe_atou64(&realtime)
}

/// Which of the sessions or seats of a user are meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Require {
    Active,
    Online,
    Any,
}

fn uid_get_array(uid: libc::uid_t, require: Require, what: &str) -> Result<Vec<String>> {
    let prefix = match require {
        Require::Active => "ACTIVE_",
        Require::Online => "ONLINE_",
        Require::Any => "",
    };
    let s = match read_field(
        &file_of_uid(uid)?,
        &format!("{prefix}{what}"),
        Errno::ENOENT,
    ) {
        Err(Errno::ENOENT) => None,
        r => r?,
    };
    let mut a = s.map_or_else(Vec::new, |s| strv_split(&s, None));
    strv_uniq(&mut a);
    Ok(a)
}

pub fn sd_uid_get_sessions(uid: libc::uid_t, require: Require) -> Result<Vec<String>> {
    uid_get_array(uid, require, "SESSIONS")
}

pub fn sd_uid_get_seats(uid: libc::uid_t, require: Require) -> Result<Vec<String>> {
    uid_get_array(uid, require, "SEATS")
}

/// Without a seat it is the one of the session of the calling process.
fn file_of_seat(seat: Option<&str>) -> Result<String> {
    match seat {
        Some(s) if filename_is_valid(s) => Ok(format!("{SEATS}/{s}")),
        Some(_) => Err(Errno::EINVAL),
        None => Ok(format!("{SEATS}/{}", sd_session_get_seat(None)?)),
    }
}

pub fn sd_uid_is_on_seat(
    uid: libc::uid_t,
    require_active: bool,
    seat: Option<&str>,
) -> Result<bool> {
    if !uid_is_valid(uid) {
        return Err(Errno::EINVAL);
    }
    let field = if require_active { "ACTIVE_UID" } else { "UIDS" };
    match read_field(&file_of_seat(seat)?, field, Errno::ENOENT) {
        Ok(Some(content)) => string_contains_word(&content, None, &uid.to_string()),
        Ok(None) | Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The active session of a seat and its user, each if there is one.
pub fn sd_seat_get_active(seat: Option<&str>) -> Result<(Option<String>, Option<libc::uid_t>)> {
    let [session, uid] = match parse_env_file(&file_of_seat(seat)?, ["ACTIVE", "ACTIVE_UID"]) {
        Err(Errno::ENOENT) => return Err(Errno::ENXIO),
        r => r?,
    };
    Ok((session, uid.map(|u| parse_uid(&u)).transpose()?))
}

/// The sessions on a seat and their users.
pub fn sd_seat_get_sessions(seat: Option<&str>) -> Result<Vec<(String, Option<libc::uid_t>)>> {
    let [sessions, uids] = match parse_env_file(&file_of_seat(seat)?, ["SESSIONS", "UIDS"]) {
        Err(Errno::ENOENT) => return Err(Errno::ENXIO),
        r => r?,
    };
    let sessions = sessions.map_or_else(Vec::new, |s| strv_split(&s, None));
    let Some(uids) = uids else {
        return Ok(sessions.into_iter().map(|s| (s, None)).collect());
    };
    let uids = strv_split(&uids, None)
        .iter()
        .map(|u| parse_uid(u))
        .collect::<Result<Vec<_>>>()?;
    if uids.len() != sessions.len() {
        return Err(Errno::EUCLEAN);
    }
    Ok(sessions
        .into_iter()
        .zip(uids.into_iter().map(Some))
        .collect())
}

fn seat_get_can(seat: Option<&str>, field: &str) -> Result<bool> {
    parse_boolean(&read_field(&file_of_seat(seat)?, field, Errno::ENXIO)?.ok_or(Errno::ENODATA)?)
}

pub fn sd_seat_can_tty(seat: Option<&str>) -> Result<bool> {
    seat_get_can(seat, "CAN_TTY")
}

pub fn sd_seat_can_graphical(seat: Option<&str>) -> Result<bool> {
    seat_get_can(seat, "CAN_GRAPHICAL")
}

fn list(directory: &str) -> Result<Vec<String>> {
    match get_files_in_directory(directory) {
        Err(Errno::ENOENT) => Ok(Vec::new()),
        r => r,
    }
}

pub fn sd_get_seats() -> Result<Vec<String>> {
    list(SEATS)
}

pub fn sd_get_sessions() -> Result<Vec<String>> {
    list(SESSIONS)
}

pub fn sd_get_uids() -> Result<Vec<libc::uid_t>> {
    Ok(list(USERS)?
        .iter()
        .filter_map(|u| parse_uid(u).ok())
        .collect())
}

pub fn sd_get_machine_names() -> Result<Vec<String>> {
    let mut l = list(MACHINES)?;
    // There also are symlinks from the units.
    l.retain(|m| !m.starts_with("unit:") && hostname_is_valid(m, ValidHostnameFlags::empty()));
    Ok(l)
}

fn file_of_machine(machine: &str) -> Result<String> {
    if !hostname_is_valid(machine, ValidHostnameFlags::empty()) {
        return Err(Errno::EINVAL);
    }
    Ok(format!("{MACHINES}/{machine}"))
}

pub fn sd_machine_get_class(machine: &str) -> Result<String> {
    if machine == ".host" {
        return Ok("host".into());
    }
    read_field(&file_of_machine(machine)?, "CLASS", Errno::ENXIO)?.ok_or(Errno::EIO)
}

/// EUCLEAN if there is something in the file that is no interface index.
pub fn sd_machine_get_ifindices(machine: &str) -> Result<Vec<i32>> {
    let s = read_field(&file_of_machine(machine)?, "NETIF", Errno::ENXIO)?;
    let words = s.map_or_else(Vec::new, |s| strv_split(&s, None));
    words
        .iter()
        .map(|w| {
            parse_ifindex(w).map_err(|e| {
                if e == Errno::EINVAL {
                    Errno::EUCLEAN
                } else {
                    e
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_names() {
        assert_eq!(sd_session_get_uid(Some("/")), Err(Errno::EINVAL));
        assert_eq!(sd_seat_can_tty(Some("../x")), Err(Errno::EINVAL));
        assert_eq!(sd_machine_get_class("foo/bar"), Err(Errno::EINVAL));
        assert_eq!(sd_machine_get_class(".host").as_deref(), Ok("host"));
        assert_eq!(sd_uid_get_state(u32::MAX), Err(Errno::EINVAL));
    }

    #[test]
    fn nothing_there() {
        assert_eq!(sd_session_get_uid(Some("nosuchsession")), Err(Errno::ENXIO));
        assert_eq!(sd_uid_get_state(4_000_000_000).as_deref(), Ok("offline"));
        assert_eq!(sd_uid_get_sessions(4_000_000_000, Require::Any), Ok(vec![]));
        assert_eq!(sd_uid_get_login_time(4_000_000_000), Err(Errno::ENXIO));
    }

    /// As in test-login.c, whatever there is has to be readable.
    #[test]
    fn enumerate() {
        for s in sd_get_sessions().unwrap() {
            // It may be gone by now.
            if let Ok(uid) = sd_session_get_uid(Some(&s)) {
                assert!(uid_is_valid(uid));
            }
        }
        sd_get_seats().unwrap();
        sd_get_uids().unwrap();
        sd_get_machine_names().unwrap();
    }
}
