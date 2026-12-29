//! `src/core/luo.c`: the live update orchestrator of the kernel keeps file
//! descriptors across a kexec, among them the stores of services.
//!
//! What the descriptors belong to is in a JSON document in the same session.

use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use sd_basic::errno::errno_is_device_absent;
use sd_basic::fd_util::fd_cloexec;
use sd_basic::fdset::FdSet;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd};
use sd_basic::json::{Kind, Map, ParseFlags, Value, json, parse_with_source};
use sd_basic::log::LOG_DEBUG;
use sd_basic::luo_util::{
    LUO_MAPPING_INDEX, LUO_PROTOCOL_VERSION, LUO_SESSION_NAME, fd_get_luo_session_name,
    luo_open_device, luo_retrieve_session, luo_session_finish, luo_session_retrieve_fd,
};
use sd_basic::serialize::serialization_to_fd;
use sd_basic::time::DualTimestamp;
use sd_basic::unit_def::UnitType;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_warning,
    log_warning_errno,
};

use crate::execute::ExecPreserveMode;
use crate::manager::{Manager, ManagerTimestamp, manager_dispatch_external_fd_to_unit};

/// Tells the kernel that we are done with the session.
struct Session(OwnedFd);

impl Drop for Session {
    fn drop(&mut self) {
        let _ = luo_session_finish(self.0.as_fd());
    }
}

fn luo_read_mapping(session: &Session) -> Result<Map<String, Value>> {
    let fd = luo_session_retrieve_fd(session.0.as_fd(), LUO_MAPPING_INDEX)
        .map_err(|e| log_warning_errno!(e, "Failed to retrieve LUO mapping fd (fd_index 0)"))?;
    let invalid = |e| log_warning_errno!(e, "Failed to parse LUO mapping JSON");
    // From the start, no matter where the previous kernel left the offset.
    let text =
        read_full_fd(fd.as_fd(), Some(0), None, ReadFullFileFlags::empty()).map_err(invalid)?;
    let v = parse_with_source(&text, "luo-mapping", ParseFlags::MUST_BE_OBJECT);
    match v.map_err(|e| invalid(e.errno))?.into_kind() {
        Kind::Object(m) => Ok(m),
        _ => Err(Errno::EINVAL),
    }
}

/// Large integers may be written as strings.
fn as_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}

fn read_timestamp(state: &Map<String, Value>, name: &str) -> Result<DualTimestamp> {
    let t = match state.get(name) {
        None => return Ok(DualTimestamp::NULL),
        Some(t) if t.is_null() => return Ok(DualTimestamp::NULL),
        Some(t) => t.as_object().ok_or(Errno::EINVAL)?,
    };
    let usec = |clock: &str| t.get(clock).map_or(Some(0), as_u64).ok_or(Errno::EINVAL);
    Ok(DualTimestamp {
        realtime: usec("realtime")?,
        monotonic: usec("monotonic")?,
    })
}

/// Takes over what the previous boot says about itself, all or nothing.
fn restore_state(m: &mut Manager, state: &Map<String, Value>) -> Result {
    let kexec_count = match state.get("KExecCount") {
        None => 0,
        Some(v) => as_u64(v)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(Errno::EINVAL)?,
    };
    let timestamps = [
        (
            ManagerTimestamp::PreviousShutdownStart,
            read_timestamp(state, "ShutdownStartTimestamp")?,
        ),
        (
            ManagerTimestamp::PreviousShutdownFinish,
            read_timestamp(state, "ShutdownFinishTimestamp")?,
        ),
        (
            ManagerTimestamp::PreviousShutdownLateStart,
            read_timestamp(state, "ShutdownLateStartTimestamp")?,
        ),
        (
            ManagerTimestamp::PreviousShutdownLateFinish,
            read_timestamp(state, "ShutdownLateFinishTimestamp")?,
        ),
    ];
    m.kexec_count = kexec_count;
    for (which, t) in timestamps {
        m.timestamps[which as usize] = t;
    }
    Ok(())
}

/// Gets the descriptor of one entry, and its name.
fn retrieve_entry<'a>(
    unit_id: &str,
    entry: &'a Value,
    device: &OwnedFd,
    session: &Session,
) -> Option<(&'a str, OwnedFd)> {
    let (Some(kind), Some(name)) = (entry["type"].as_str(), entry["name"].as_str()) else {
        log_warning!(
            "LUO mapping for unit '{unit_id}' has an entry without type or name, skipping."
        );
        return None;
    };
    let what = format!("LUO mapping for unit '{unit_id}' fd '{name}'");
    match kind {
        "fd" => {
            let Some(token) = as_u64(&entry["token"]).filter(|t| *t != u64::MAX) else {
                log_warning!("{what}: missing 'token' field.");
                return None;
            };
            if token == LUO_MAPPING_INDEX {
                log_warning!("{what}: token {token} is reserved for the mapping memfd.");
                return None;
            }
            match luo_session_retrieve_fd(session.0.as_fd(), token) {
                Ok(fd) => Some((name, fd)),
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to retrieve LUO fd for unit '{unit_id}' name '{name}' token {token}"
                    );
                    None
                }
            }
        }
        // A session of the service itself, which cannot be nested in ours.
        "luo_session" => {
            let Some(session_name) = entry["sessionName"].as_str() else {
                log_warning!("{what}: missing sessionName.");
                return None;
            };
            match luo_retrieve_session(device.as_fd(), session_name) {
                Ok(fd) => {
                    log_debug!(
                        "Retrieved LUO session '{session_name}' for unit fd store '{name}'."
                    );
                    Some((name, fd))
                }
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to retrieve LUO session '{session_name}' for unit '{unit_id}' name '{name}'"
                    );
                    None
                }
            }
        }
        kind => {
            log_warning!("{what}: unknown type '{kind}', skipping.");
            None
        }
    }
}

/// Puts the descriptors back into the stores. Returns how many there were.
pub fn manager_luo_restore_fd_stores(m: &mut Manager) -> Result<u32> {
    if m.is_user() {
        return Ok(0);
    }
    let device = match luo_open_device() {
        Ok(fd) => fd,
        Err(e) if errno_is_device_absent(e) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "No /dev/liveupdate device found, skipping LUO fd store restoration."
            );
            return Ok(0);
        }
        Err(e) => return Err(log_warning_errno!(e, "Failed to open /dev/liveupdate")),
    };
    let session = match luo_retrieve_session(device.as_fd(), LUO_SESSION_NAME) {
        Ok(fd) => Session(fd),
        Err(Errno::ENOENT) => {
            log_debug!("No LUO session '{LUO_SESSION_NAME}' found, skipping fd store restoration.");
            return Ok(0);
        }
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Failed to retrieve LUO session '{LUO_SESSION_NAME}'"
            ));
        }
    };
    log_debug!("Found LUO session '{LUO_SESSION_NAME}', restoring fd stores.");

    let mapping = luo_read_mapping(&session)?;
    let Some(version) = mapping.get("version").and_then(as_u64) else {
        log_warning!("LUO mapping has no valid version.");
        return Err(Errno::EINVAL);
    };
    if version > LUO_PROTOCOL_VERSION {
        log_warning!("LUO mapping has unsupported version {version}, skipping state restoration.");
        return Ok(0);
    }

    if let Some(state) = mapping.get("state").and_then(Value::as_object)
        && let Err(e) = restore_state(m, state)
    {
        log_warning_errno!(e, "Failed to parse the state in the LUO mapping, ignoring");
    }
    // The session being there means that we were booted with kexec.
    m.kexec_count = m.kexec_count.saturating_add(1);

    let mut n_total = 0;
    for (unit_id, unit) in mapping
        .get("units")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if !unit_name_is_valid(unit_id, UnitNameFlags::ANY) {
            log_warning!("Invalid unit name '{unit_id}' in LUO mapping, skipping.");
            continue;
        }
        let Some(entries) = unit["fdstore"].as_array() else {
            log_warning!("LUO mapping fdstore for unit '{unit_id}' is not a JSON array, skipping.");
            continue;
        };
        for entry in entries {
            if let Some((name, fd)) = retrieve_entry(unit_id, entry, &device, &session)
                && manager_dispatch_external_fd_to_unit(m, unit_id, name, 0, fd, "LUO").is_ok()
            {
                n_total += 1;
            }
        }
    }
    if n_total > 0 {
        log_debug!("Restored {n_total} fd(s) total from LUO session.");
    }
    Ok(n_total)
}

/// The entries for the store of one service, whose descriptors are added to
/// `fds` as duplicates.
fn serialize_fd_store(m: &Manager, u: crate::unit::UnitIdx, fds: &mut FdSet) -> Result<Vec<Value>> {
    let id = &m[u].id;
    let mut entries = Vec::new();
    for fs in &m[u].service().fd_store {
        let session_name = match fd_get_luo_session_name(fs.fd.as_fd()) {
            Ok(name) => Some(name),
            Err(Errno::EMEDIUMTYPE) => None,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to check if fd '{}' of unit '{id}' is a LUO session, skipping",
                    fs.fdname
                );
                continue;
            }
        };
        // That is ours, and will be created right before the kexec.
        if session_name.as_deref() == Some(LUO_SESSION_NAME) {
            log_warning!(
                "Skipping fd '{}' of unit '{id}' for LUO serialization, as the session name '{LUO_SESSION_NAME}' \
                 infringes systemd's namespace.",
                fs.fdname
            );
            continue;
        }

        let copy = fds
            .put_dup(fs.fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to duplicate fd for LUO serialization"))?;
        let kind = if session_name.is_some() {
            "luo_session"
        } else {
            "fd"
        };
        let mut entry = json!({ "type": kind, "name": fs.fdname, "fd": copy });
        if let Some(session_name) = session_name.filter(|n| !n.is_empty()) {
            entry["sessionName"] = session_name.into();
        }
        entries.push(entry);
    }
    Ok(entries)
}

/// The document and the descriptors for systemd-shutdown, which creates the
/// session. Nothing in user managers.
pub fn manager_luo_serialize_fd_stores(m: &Manager) -> Result<Option<(File, FdSet)>> {
    if m.is_user() {
        return Ok(None);
    }

    let mut fds = FdSet::new();
    let mut units = Map::new();
    let mut n_serialized = 0;
    for u in m.all_units() {
        if m[u].unit_type() != UnitType::Service
            || !matches!(
                m[u].service().fd_store_preserve_mode,
                ExecPreserveMode::Yes | ExecPreserveMode::OnSuccess
            )
        {
            continue;
        }
        let entries = serialize_fd_store(m, u, &mut fds)?;
        n_serialized += entries.len();
        if !entries.is_empty() {
            units.insert(m[u].id.clone(), json!({ "fdstore": entries }));
        }
    }

    let mut state = Map::new();
    state.insert("KExecCount".into(), m.kexec_count.into());
    for (name, which) in [
        ("ShutdownStartTimestamp", ManagerTimestamp::ShutdownStart),
        ("ShutdownFinishTimestamp", ManagerTimestamp::ShutdownFinish),
    ] {
        let t = &m.timestamps[which as usize];
        if t.is_set() {
            state.insert(
                name.into(),
                json!({ "realtime": t.realtime, "monotonic": t.monotonic }),
            );
        }
    }
    let mut root = Map::new();
    root.insert("version".into(), LUO_PROTOCOL_VERSION.into());
    root.insert("state".into(), state.into());
    if !units.is_empty() {
        root.insert("units".into(), units.into());
    }

    let fd = serialization_to_fd("luo-fd-store", &Value::from(root).to_string())
        .map_err(|e| log_error_errno!(e, "Failed to create LUO serialization file"))?;
    fd_cloexec(fd.as_fd(), false)
        .map_err(|e| log_error_errno!(e, "Failed to disable O_CLOEXEC for LUO serialization"))?;
    fds.cloexec(false).map_err(|e| {
        log_error_errno!(e, "Failed to disable O_CLOEXEC for LUO serialization fds")
    })?;

    log_info!("Serialized {n_serialized} fd store entries for LUO.");
    Ok(Some((File::from(fd), fds)))
}
