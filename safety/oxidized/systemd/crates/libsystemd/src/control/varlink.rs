//! Varlink server for the `io.systemd.Manager` interface.
//!
//! Listens on `/run/systemd/io.systemd.Manager` and handles the
//! `io.systemd.Manager.Describe` method, matching upstream systemd's
//! varlink interface closely enough for `varlinkctl` to work.
//!
//! The varlink wire protocol is JSON messages delimited by NUL bytes ('\0')
//! over a Unix stream socket.

use crate::runtime_info::ArcMutRuntimeInfo;
use log::{trace, warn};
use std::io::{Read, Write};
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::sync::atomic::{AtomicU64, Ordering};

/// Global transaction ID counter for ordering cycles.
static NEXT_TRANSACTION_ID: AtomicU64 = AtomicU64::new(1);

/// Allocate a new unique transaction ID.
pub fn next_transaction_id() -> u64 {
    NEXT_TRANSACTION_ID.fetch_add(1, Ordering::Relaxed)
}

const VARLINK_SOCKET_PATH: &str = "/run/systemd/io.systemd.Manager";

/// Start the varlink server on `/run/systemd/io.systemd.Manager`.
pub fn start_varlink_server(run_info: ArcMutRuntimeInfo) {
    let sock_path = std::path::Path::new(VARLINK_SOCKET_PATH);

    // Remove stale socket if it exists
    if sock_path.exists() {
        let _ = std::fs::remove_file(sock_path);
    }

    // Ensure parent directory exists
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let listener = match UnixListener::bind(sock_path) {
        Ok(l) => l,
        Err(e) => {
            warn!("Failed to bind varlink socket at {VARLINK_SOCKET_PATH}: {e}");
            return;
        }
    };

    // Make socket world-accessible (like systemd does)
    let _ = std::fs::set_permissions(
        sock_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o666),
    );

    std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((stream, _addr)) => {
                    let ri = run_info.clone();
                    std::thread::spawn(move || {
                        handle_varlink_connection(stream, ri);
                    });
                }
                Err(e) => {
                    warn!("Varlink accept error: {e}");
                }
            }
        }
    });
}

/// Handle a single varlink connection.
/// Reads NUL-delimited JSON messages and dispatches methods.
fn handle_varlink_connection(
    mut stream: std::os::unix::net::UnixStream,
    run_info: ArcMutRuntimeInfo,
) {
    let mut buf = Vec::new();
    let mut read_buf = [0u8; 4096];

    loop {
        match stream.read(&mut read_buf) {
            Ok(0) => return, // EOF
            Ok(n) => {
                buf.extend_from_slice(&read_buf[..n]);
            }
            Err(e) => {
                trace!("Varlink read error: {e}");
                return;
            }
        }

        // Process all complete messages (NUL-delimited)
        while let Some(nul_pos) = buf.iter().position(|&b| b == 0) {
            let msg_bytes = buf[..nul_pos].to_vec();
            buf.drain(..=nul_pos);

            let response = match process_varlink_message(&msg_bytes, &run_info) {
                Ok(resp) => resp,
                Err(err_resp) => err_resp,
            };

            // Send response: JSON + NUL
            let mut resp_bytes = serde_json::to_vec(&response).unwrap_or_default();
            resp_bytes.push(0);
            if stream.write_all(&resp_bytes).is_err() {
                return;
            }
        }
    }
}

/// Parse and dispatch a single varlink message.
fn process_varlink_message(
    msg_bytes: &[u8],
    run_info: &ArcMutRuntimeInfo,
) -> Result<serde_json::Value, serde_json::Value> {
    let msg: serde_json::Value = serde_json::from_slice(msg_bytes).map_err(|e| {
        serde_json::json!({
            "error": "org.varlink.service.InvalidParameter",
            "parameters": {"parameter": format!("JSON parse error: {e}")}
        })
    })?;

    let method = msg.get("method").and_then(|v| v.as_str()).ok_or_else(|| {
        serde_json::json!({
            "error": "org.varlink.service.InvalidParameter",
            "parameters": {"parameter": "missing 'method' field"}
        })
    })?;

    match method {
        "io.systemd.Manager.Describe" => {
            let response = build_describe_response(run_info);
            Ok(response)
        }
        "org.varlink.service.GetInfo" => Ok(serde_json::json!({
            "parameters": {
                "vendor": "rust-systemd",
                "product": "rust-systemd",
                "version": "0.1.0",
                "url": "",
                "interfaces": ["io.systemd.Manager", "io.systemd.Unit"]
            }
        })),
        "io.systemd.Unit.SetProperties" => {
            // {"runtime": bool, "name": "unit", "properties": {"Key": <value>}}
            // Route to the same set-property logic as the control socket so
            // Markers= and friends share one implementation.
            let params = msg
                .get("parameters")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let (name, props) =
                parse_set_properties(&params).ok_or_else(|| invalid_parameter("name"))?;
            match crate::control::execute_command(
                crate::control::Command::SetProperty(name, props),
                run_info.clone(),
            ) {
                Ok(_) => Ok(serde_json::json!({ "parameters": {} })),
                Err(e) => Err(serde_json::json!({
                    "error": "io.systemd.Unit.PropertyReadOnly",
                    "parameters": {"message": e}
                })),
            }
        }
        "io.systemd.Manager.EnqueueMarkedJobs" => {
            // Varlink equivalent of `systemctl reload-or-restart --marked`.
            match crate::control::execute_command(
                crate::control::Command::ReloadOrRestart("--marked".to_owned()),
                run_info.clone(),
            ) {
                Ok(_) => Ok(serde_json::json!({ "parameters": {} })),
                Err(e) => Err(serde_json::json!({
                    "error": "io.systemd.Manager.JobError",
                    "parameters": {"message": e}
                })),
            }
        }
        _ => Err(serde_json::json!({
            "error": "org.varlink.service.MethodNotFound",
            "parameters": {"method": method}
        })),
    }
}

/// Translate the `io.systemd.Unit.SetProperties` parameters object into the
/// `(unit name, textual property assignments)` pair the control-socket
/// `set-property` handler expects.  Returns `None` if the mandatory `name`
/// field is missing.  Multi-valued properties (e.g. `Markers`) arrive as a
/// JSON array and are joined with spaces to match the textual syntax.
fn parse_set_properties(params: &serde_json::Value) -> Option<(String, Vec<String>)> {
    let name = params.get("name").and_then(|v| v.as_str())?.to_owned();
    let mut props: Vec<String> = Vec::new();
    if let Some(obj) = params.get("properties").and_then(|v| v.as_object()) {
        for (key, value) in obj {
            let rendered = match value {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Array(a) => a
                    .iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                serde_json::Value::Bool(b) => b.to_string(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Null => String::new(),
                _ => continue,
            };
            props.push(format!("{key}={rendered}"));
        }
    }
    if params
        .get("runtime")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        props.push("--runtime".to_owned());
    }
    Some((name, props))
}

/// Build an `org.varlink.service.InvalidParameter` error for a missing or
/// malformed named parameter.
fn invalid_parameter(param: &str) -> serde_json::Value {
    serde_json::json!({
        "error": "org.varlink.service.InvalidParameter",
        "parameters": {"parameter": param}
    })
}

/// Send a structured log message to the journal with custom fields.
/// Uses the native journal protocol (datagram to /run/systemd/journal/socket).
/// `priority` follows syslog levels: 4=warning, 6=info, etc.
pub fn journal_log_with_fields(message: &str, priority: u8, fields: &[(&str, &str)]) {
    let sock = match UnixDatagram::unbound() {
        Ok(s) => s,
        Err(_) => return,
    };

    // The manager (PID 1) must NEVER block on journal logging.  This function
    // is called from hot paths that hold locks — e.g.
    // `state_transition_starting` sends the "Starting ..." lifecycle line while
    // holding the unit's status write lock and its ordering deps' read locks
    // (from `acquire_locks`).  If journald is not draining
    // `/run/systemd/journal/socket` (not yet started, or its datagram receive
    // buffer filled by the burst of lifecycle messages during early boot), a
    // blocking `send_to` would stall that thread with the status locks held,
    // cascading into an activation-wide deadlock as every other unit blocks in
    // `acquire_locks`.  Match systemd's non-blocking journal client: set the
    // socket non-blocking so a full buffer drops the message (EAGAIN) instead
    // of blocking.
    let _ = sock.set_nonblocking(true);

    let mut payload = String::new();
    payload.push_str(&format!("MESSAGE={message}\n"));
    payload.push_str(&format!("PRIORITY={priority}\n"));
    payload.push_str("SYSLOG_IDENTIFIER=systemd\n");
    for (key, value) in fields {
        payload.push_str(&format!("{key}={value}\n"));
    }

    let _ = sock.send_to(payload.as_bytes(), "/run/systemd/journal/socket");
}

/// Convert a syslog level name to its numeric value.
pub fn parse_log_level(level: &str) -> Option<u8> {
    match level {
        "emerg" | "0" => Some(0),
        "alert" | "1" => Some(1),
        "crit" | "2" => Some(2),
        "err" | "error" | "3" => Some(3),
        "warning" | "warn" | "4" => Some(4),
        "notice" | "5" => Some(5),
        "info" | "6" => Some(6),
        "debug" | "7" => Some(7),
        _ => None,
    }
}

/// Log a unit lifecycle event to the journal (e.g. "Starting ...", "Started ...",
/// "Deactivated successfully."). These correspond to the structured messages
/// that C systemd's PID 1 sends with UNIT= and SYSLOG_IDENTIFIER=systemd.
///
/// Respects `LogLevelMax=`: if the unit has a max log level set, lifecycle
/// messages (priority 6/info) are suppressed when the max is below info.
pub fn journal_log_unit_lifecycle(message: &str, unit_name: &str, log_level_max: Option<&str>) {
    const LIFECYCLE_PRIORITY: u8 = 6; // LOG_INFO
    if let Some(max_str) = log_level_max
        && let Some(max_level) = parse_log_level(max_str)
        && LIFECYCLE_PRIORITY > max_level
    {
        return;
    }
    journal_log_with_fields(message, LIFECYCLE_PRIORITY, &[("UNIT", unit_name)]);
}

/// Log a debug message about a unit, if the manager logs at debug level.
pub fn journal_log_unit_debug(message: &str, unit_name: &str) {
    if log::max_level() >= log::LevelFilter::Debug {
        journal_log_with_fields(message, 7, &[("UNIT", unit_name)]);
    }
}

/// Build the response for `io.systemd.Manager.Describe`.
fn build_describe_response(run_info: &ArcMutRuntimeInfo) -> serde_json::Value {
    let ri = run_info.read().unwrap();

    // Collect transaction IDs for ordering cycles
    let cycle_txns: Vec<u64> = ri.transactions_with_cycle.lock().unwrap().clone();
    let cycle_txns_json: Vec<serde_json::Value> = cycle_txns
        .into_iter()
        .map(serde_json::Value::from)
        .collect();

    let n_names = ri.unit_table.len();
    let n_failed = ri
        .unit_table
        .values()
        .filter(|u| {
            let status = u.common.status.read().unwrap();
            matches!(&*status, crate::units::UnitStatus::Stopped(_, errs) if !errs.is_empty())
        })
        .count();

    serde_json::json!({
        "parameters": {
            "context": {
                "ShowStatus": false,
                "LogLevel": {
                    "console": "info",
                    "kmsg": "info",
                    "syslog": "info",
                    "journal": "info"
                },
                "LogTarget": "journal-or-kmsg",
                "ServiceWatchdogs": true
            },
            "runtime": {
                "Version": "rust-systemd 0.1.0",
                "Architecture": std::env::consts::ARCH,
                "Features": "",
                "Virtualization": "",
                "ConfidentialVirtualization": "",
                "NNames": n_names,
                "NFailedUnits": n_failed,
                "NJobs": 0,
                "NInstalledJobs": 0,
                "NFailedJobs": 0,
                "TransactionsWithOrderingCycle": if cycle_txns_json.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::Array(cycle_txns_json)
                },
                "Progress": 1.0,
                "SystemState": "running",
                "ExitCode": 0,
                "SoftRebootsCount": 0
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::parse_set_properties;

    #[test]
    fn set_properties_markers_array_from_varlinkctl() {
        // The exact parameters object TEST-26-SYSTEMCTL sends via
        // `varlinkctl call ... io.systemd.Unit.SetProperties`.
        let params = serde_json::json!({
            "runtime": true,
            "name": "systemctl-test-13715.service",
            "properties": {"Markers": ["needs-reload", "needs-restart"]}
        });
        let (name, props) = parse_set_properties(&params).expect("name present");
        assert_eq!(name, "systemctl-test-13715.service");
        assert!(
            props.contains(&"Markers=needs-reload needs-restart".to_owned()),
            "props did not contain the joined Markers assignment: {props:?}"
        );
        assert!(
            props.contains(&"--runtime".to_owned()),
            "runtime flag missing: {props:?}"
        );
    }
}
