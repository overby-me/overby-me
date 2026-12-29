//! The half of `src/shared/luo-util.c` that carries file descriptor stores over a kexec. PID 1 hands
//! them to us with a JSON document that says what they are. The system calls are in sd-basic.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd};

use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd};
use sd_basic::luo_util::{
    LUO_MAPPING_INDEX, LUO_SESSION_NAME, luo_create_session, luo_open_device,
    luo_session_preserve_fd,
};
use sd_basic::memfd_util::memfd_new_and_seal;
use sd_basic::parse_util::parse_fd;
use sd_basic::time::DualTimestamp;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_warning, log_warning_errno,
};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    Builder, DispatchField, DispatchFlags, FormatFlags, Kind, MANDATORY, Map, ParseFlags, Value,
    VariantType, dispatch, dispatch_int32, dispatch_string, format, merge_object, parse, set_field,
};

/// What PID 1 passed us, and the descriptors that have to survive until kexec.
#[derive(Default)]
pub struct LuoSerialization {
    pub json: Option<Value>,
    pub fds: Vec<RawFd>,
}

/// A descriptor in the store of a unit.
struct Entry {
    kind: Option<String>,
    name: Option<String>,
    fd: RawFd,
    session_name: Option<String>,
}

impl Entry {
    const EMPTY: Self = Self {
        kind: None,
        name: None,
        fd: -libc::EBADF,
        session_name: None,
    };
}

/// All that matters for keeping the descriptors open.
const FD_TABLE: &[DispatchField<Entry>] = dispatch_table! { Entry;
    "fd", _, dispatch_int32, fd, 0;
};

const ENTRY_TABLE: &[DispatchField<Entry>] = dispatch_table! { Entry;
    "type",        VariantType::String, dispatch_string, kind,         MANDATORY;
    "name",        VariantType::String, dispatch_string, name,         MANDATORY;
    "fd",          _,                   dispatch_int32,  fd,           0;
    "sessionName", VariantType::String, dispatch_string, session_name, 0;
};

fn dispatch_entry(entry: &Value, table: &[DispatchField<Entry>]) -> Option<Entry> {
    let flags = DispatchFlags::ALLOW_EXTENSIONS | DispatchFlags::LOG | DispatchFlags::WARNING;
    let mut p = Entry::EMPTY;
    dispatch(entry, table, flags, &mut p).ok()?;
    Some(p)
}

/// Fails for anything but an object. Nothing is an empty one.
fn units_of(serialization: &Value) -> std::result::Result<Option<&Map<String, Value>>, ()> {
    match serialization.get("units") {
        None => Ok(None),
        Some(units) => units.as_object().map(Some).ok_or(()),
    }
}

pub fn luo_parse_serialization() -> Result<LuoSerialization> {
    let Some(luo_fd_str) = secure_getenv("SYSTEMD_LUO_SERIALIZE_FD") else {
        return Ok(LuoSerialization::default());
    };

    let serialize_fd = parse_fd(&luo_fd_str).map_err(|e| {
        log_warning_errno!(e, "Failed to parse SYSTEMD_LUO_SERIALIZE_FD='{luo_fd_str}'")
    })?;

    let failed = |e: Errno| log_warning_errno!(e, "Failed to parse LUO serialization JSON");
    // SAFETY: the descriptor was passed to us by PID 1, and nothing here closes it.
    let fd = unsafe { BorrowedFd::borrow_raw(serialize_fd) };
    let text = read_full_fd(fd, Some(0), None, ReadFullFileFlags::empty()).map_err(failed)?;
    let root = parse(&text, ParseFlags::MUST_BE_OBJECT).map_err(|e| failed(e.errno))?;

    // Collect all fd numbers referenced in the JSON (plus the serialization fd itself) so that the
    // caller can protect them from close_all_fds().
    let Ok(units) = units_of(&root) else {
        log_warning!("LUO serialization 'units' field is not an object, ignoring.");
        return Err(Errno::EINVAL);
    };

    let mut fds = Vec::new();
    for unit_json in units.into_iter().flat_map(Map::values) {
        let entries = match unit_json.get("fdstore").map(Value::kind) {
            None => continue,
            Some(Kind::Array(entries)) => entries,
            Some(_) => {
                log_warning!("LUO serialization 'fdstore' field is not an array, skipping.");
                continue;
            }
        };
        for entry in entries {
            if let Some(p) = dispatch_entry(entry, FD_TABLE)
                && p.fd >= 0
            {
                fds.push(p.fd);
            }
        }
    }
    fds.push(serialize_fd);

    log_debug!(
        "Parsed LUO serialization with {} fd(s) to preserve.",
        fds.len()
    );
    Ok(LuoSerialization {
        json: Some(root),
        fds,
    })
}

/// Adds our timestamps to the document, so that the next boot can expose them as the previous
/// boot's shutdown timestamps.
pub fn luo_serialization_add_shutdown_timestamps(
    serialization: &mut LuoSerialization,
    shutdown_late_start: &DualTimestamp,
    shutdown_late_finish: &DualTimestamp,
) -> Result<bool> {
    let Some(json) = &mut serialization.json else {
        return Ok(false);
    };
    if !shutdown_late_start.is_set() && !shutdown_late_finish.is_set() {
        return Ok(false);
    }

    let mut new_state = json
        .get("state")
        .cloned()
        .unwrap_or_else(|| Value::from(Map::new()));
    let timestamps = Builder::new()
        .dual_timestamp_non_null("ShutdownLateStartTimestamp", shutdown_late_start)
        .dual_timestamp_non_null("ShutdownLateFinishTimestamp", shutdown_late_finish)
        .build();
    merge_object(&mut new_state, &timestamps)
        .map_err(|e| log_error_errno!(e, "Failed to merge LUO shutdown timestamps into state"))?;

    set_field(json, "state", new_state)
        .map_err(|e| log_error_errno!(e, "Failed to update LUO 'state' object"))?;
    Ok(true)
}

/// Preserves the regular descriptors of a unit in our session, and returns the entries of the
/// mapping for them. Sessions survive kexec on their own, as they cannot be nested.
fn preserve_unit(
    session_fd: BorrowedFd<'_>,
    unit_id: &str,
    entries: &[Value],
    token: &mut u64,
) -> Vec<Value> {
    let mut fd_list = Vec::new();
    for entry in entries {
        let Some(p) = dispatch_entry(entry, ENTRY_TABLE) else {
            continue;
        };
        let kind = p.kind.unwrap_or_default();
        let name = p.name.unwrap_or_default();
        match kind.as_str() {
            "fd" => {
                if p.fd < 0 {
                    log_warning!(
                        "LUO mapping for unit '{unit_id}' fd '{name}': missing or negative fd, skipping."
                    );
                    continue;
                }
                // SAFETY: luo_parse_serialization() kept the descriptors of the document open.
                let fd = unsafe { BorrowedFd::borrow_raw(p.fd) };
                if let Err(e) = luo_session_preserve_fd(session_fd, fd, *token) {
                    log_warning_errno!(
                        e,
                        "Failed to preserve LUO fd {} (name '{name}') with token {token}, will be lost across kexec",
                        p.fd
                    );
                    continue;
                }
                fd_list.push(
                    Builder::new()
                        .string("type", "fd")
                        .string("name", name.as_str())
                        .pair("token", *token)
                        .build(),
                );
                *token += 1;
            }
            "luo_session" => {
                let Some(session_name) = p.session_name else {
                    log_warning!(
                        "LUO mapping for unit '{unit_id}' fd '{name}': missing sessionName, skipping."
                    );
                    continue;
                };
                fd_list.push(
                    Builder::new()
                        .string("type", "luo_session")
                        .string("name", name.as_str())
                        .string("sessionName", session_name.as_str())
                        .build(),
                );
                log_debug!(
                    "LUO session fd '{name}' (session '{session_name}') recorded in mapping."
                );
            }
            _ => {
                log_warning!("Unknown fd type '{kind}' for unit '{unit_id}' fd '{name}', skipping.")
            }
        }
    }
    fd_list
}

/// Preserves the descriptors, with a document of the same form that has a token instead of each
/// descriptor. The session has to stay open until the kexec, otherwise the kernel discards it.
pub fn luo_preserve_fd_stores(serialization: &LuoSerialization) -> Result<Option<OwnedFd>> {
    let Some(serialization) = &serialization.json else {
        return Ok(None);
    };

    let device_fd = match luo_open_device() {
        Ok(fd) => fd,
        Err(e) if errno_is_device_absent(e) => return Ok(None),
        Err(e) => return Err(log_error_errno!(e, "Failed to open /dev/liveupdate")),
    };
    let session_fd = luo_create_session(device_fd.as_fd(), LUO_SESSION_NAME)
        .map_err(|e| log_error_errno!(e, "Failed to create LUO session '{LUO_SESSION_NAME}'"))?;

    let Ok(unit_object) = units_of(serialization) else {
        log_warning!("LUO serialization 'units' field is not an object");
        return Err(Errno::EINVAL);
    };

    let mut token = LUO_MAPPING_INDEX + 1;
    let mut units = Map::new();
    for (unit_id, unit_json) in unit_object.into_iter().flatten() {
        let Some(Kind::Array(entries)) = unit_json.get("fdstore").map(Value::kind) else {
            log_warning!("LUO mapping fdstore for unit '{unit_id}' is not a JSON array, skipping.");
            continue;
        };
        let fd_list = preserve_unit(session_fd.as_fd(), unit_id, entries, &mut token);
        if !fd_list.is_empty() {
            units.insert(
                unit_id.clone(),
                Builder::new().pair("fdstore", fd_list).build(),
            );
        }
    }

    let Some(version) = serialization
        .get("version")
        .filter(|v| v.as_u64().is_some())
    else {
        log_warning!("LUO serialization 'version' field is missing or not an unsigned integer");
        return Err(Errno::EINVAL);
    };

    let mut mapping = Builder::new().pair("version", version.clone());
    if let Some(state) = serialization.get("state") {
        mapping = mapping.pair("state", state.clone());
    }
    if !units.is_empty() {
        mapping = mapping.pair("units", units);
    }

    let mapping_text = format(&mapping.build(), FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format LUO mapping JSON"))?;
    let mapping_fd = memfd_new_and_seal(Some("luo-mapping"), mapping_text.as_bytes())
        .map_err(|e| log_error_errno!(e, "Failed to create LUO mapping memfd"))?;
    luo_session_preserve_fd(session_fd.as_fd(), mapping_fd.as_fd(), LUO_MAPPING_INDEX)
        .map_err(|e| log_error_errno!(e, "Failed to preserve LUO mapping memfd"))?;

    log_info!("Preserved fd stores in LUO session '{LUO_SESSION_NAME}' for kexec.");
    Ok(Some(session_fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &LuoSerialization) -> String {
        format(s.json.as_ref().unwrap(), FormatFlags::empty()).unwrap()
    }

    #[test]
    fn timestamps_join_what_the_state_has() {
        let (a, b) = (
            DualTimestamp {
                realtime: 5,
                monotonic: 6,
            },
            DualTimestamp {
                realtime: 7,
                monotonic: 8,
            },
        );
        let mut s = LuoSerialization::default();
        assert_eq!(
            luo_serialization_add_shutdown_timestamps(&mut s, &a, &b),
            Ok(false)
        );

        let json = r#"{"version":1,"state":{"KExecCount":3},"units":{}}"#;
        s.json = Some(parse(json, ParseFlags::empty()).unwrap());
        let null = DualTimestamp::NULL;
        assert_eq!(
            luo_serialization_add_shutdown_timestamps(&mut s, &null, &null),
            Ok(false)
        );
        assert_eq!(text(&s), json);

        assert_eq!(
            luo_serialization_add_shutdown_timestamps(&mut s, &a, &b),
            Ok(true)
        );
        let state = &s.json.as_ref().unwrap()["state"];
        assert_eq!(state["KExecCount"], 3);
        assert_eq!(state["ShutdownLateStartTimestamp"]["realtime"], 5);
        assert_eq!(state["ShutdownLateFinishTimestamp"]["monotonic"], 8);
    }

    #[test]
    fn without_a_serialization_there_is_nothing_to_preserve() {
        assert!(
            luo_preserve_fd_stores(&LuoSerialization::default())
                .unwrap()
                .is_none()
        );
    }
}
