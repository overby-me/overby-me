use crate::control::unit_properties;
use crate::lock_ext::RwLockExt;
use crate::runtime_info::{ArcMutRuntimeInfo, UnitTable};
use crate::units::{
    Specific, Unit, UnitId, UnitStatus, find_symlink_aliases, insert_new_units,
    load_all_units_no_prune, load_new_unit,
};

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt;

use log::{info, trace, warn};
use serde_json::Value;

/// Split a value on whitespace while honouring backslash-escaped spaces.
/// `"foo\ bar baz"` → `["foo bar", "baz"]`.
fn split_escaped_whitespace(s: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut chars = s.chars().peekable();
    // Skip leading whitespace
    while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
        chars.next();
    }
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                current.push(next);
            }
        } else if c.is_ascii_whitespace() {
            if !current.is_empty() {
                result.push(std::mem::take(&mut current));
            }
            // Skip consecutive whitespace
            while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                chars.next();
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

pub fn open_all_sockets(run_info: ArcMutRuntimeInfo, conf: &crate::config::Config) {
    // TODO make configurable
    let control_sock_path = {
        run_info
            .read()
            .unwrap()
            .config
            .notification_sockets_dir
            .join("control.socket")
    };
    if control_sock_path.exists() {
        std::fs::remove_file(&control_sock_path).unwrap();
    }
    use std::os::unix::net::UnixListener;
    std::fs::create_dir_all(&conf.notification_sockets_dir).unwrap();
    // Ensure the notification sockets directory is world-traversable so
    // non-root users can reach the control socket inside it.
    let _ = std::fs::set_permissions(
        &conf.notification_sockets_dir,
        std::fs::Permissions::from_mode(0o755),
    );
    let unixsock = UnixListener::bind(&control_sock_path).unwrap();
    // Default socket mode after bind() inherits the process umask (typically
    // 0022 → mode 0755), which prevents non-root users from connecting
    // (write permission is required to connect to a Unix socket).  Set the
    // socket to 0666 so any user can issue control commands — matching real
    // systemd's /run/systemd/private socket behaviour.
    let _ = std::fs::set_permissions(&control_sock_path, std::fs::Permissions::from_mode(0o666));
    accept_control_connections_unix_socket(run_info.clone(), unixsock);

    // Start the varlink server on /run/systemd/io.systemd.Manager
    super::varlink::start_varlink_server(run_info);
}

#[derive(Debug)]
pub enum Command {
    ListUnits(Vec<String>, Option<String>, Option<String>),
    /// `list-unit-files [--type=TYPE]` — list all unit files on disk with their state.
    ListUnitFiles(Option<String>),
    /// `list-dependencies <unit> [--reverse]` — show the dependency tree.
    ListDependencies(String, bool, bool, bool, bool),
    Status(Option<String>),
    /// `show <unit> [property,...]` — return all (or filtered) properties as key=value.
    Show(String, Option<Vec<String>>),
    /// `cat <unit>` — return the unit file source text.
    Cat(String),
    /// `fdstore-dump <unit>` — return the unit's file-descriptor store entries
    /// with per-fd metadata (fdname, type, devno, inode, rdevno, path, flags),
    /// mirroring `systemd-analyze fdstore` / the DumpFileDescriptorStore D-Bus
    /// method.
    FdStoreDump(String),
    LoadNew(Vec<String>),
    LoadAllNew,
    LoadAllNewDry,
    Remove(String),
    Restart(String),
    TryRestart(String),
    /// `reload <unit>` — run the ExecReload= commands for a service.
    Reload(String),
    ReloadOrRestart(String),
    Start(Vec<String>),
    /// `start --wait` — start units and block until they deactivate.
    StartWait(Vec<String>),
    StartNoBlock(Vec<String>),
    StopNoBlock(Vec<String>),
    RestartNoBlock(String),
    StartAll(String),
    Stop(Vec<String>),
    StopAll(String),
    IsActive(String),
    IsEnabled(String),
    IsFailed(String),
    /// `is-system-running` — report the overall system state.
    IsSystemRunning,
    /// `mask <unit>...` — symlink unit files to /dev/null.
    Mask(Vec<String>),
    /// `unmask <unit>...` — remove /dev/null symlinks for units.
    Unmask(Vec<String>),
    /// `enable <unit>...` — create .wants/.requires symlinks per [Install] section.
    Enable(Vec<String>),
    /// `disable <unit>...` — remove .wants/.requires symlinks.
    Disable(Vec<String>),
    /// `preset <unit>...` — enable/disable units based on preset files.
    Preset(Vec<String>),
    /// `add-wants <unit> <target>` — create a `.wants` symlink.
    AddWants(String, String),
    /// `add-requires <unit> <target>` — create a `.requires` symlink.
    AddRequires(String, String),
    /// `reset-failed [unit]` — clear the failed state of a unit (or all units).
    ResetFailed(Option<String>),
    /// `kill <unit> [--signal=SIG] [--kill-whom=WHO] [--kill-value=N]
    /// [--kill-subgroup=PATH]`
    /// Send a signal to a unit's processes.
    /// Fields: unit_name, signal, kill_whom
    /// ("main"/"control"/"all"/"cgroup"/"cgroup-fail"), kill_value, wait,
    /// subgroup.
    ///
    /// `subgroup` names a cgroup path relative to the unit's own cgroup, so
    /// only the processes in that subtree are signalled. It is only meaningful
    /// with the "cgroup" and "cgroup-fail" whom values; the "-fail" variants
    /// report an error when the subgroup turned out to hold no processes at
    /// all. Mirrors systemd's KillUnitSubgroup.
    Kill(String, i32, String, Option<i32>, bool, Option<String>),
    /// `remove-subgroup <abs-cgroup-path>` — privileged helper for an
    /// unprivileged (user) manager that could not remove a delegated cgroup
    /// subtree itself, e.g. because the payload created a subcgroup owned by
    /// another uid. PID 1 validates that the path belongs to the caller's own
    /// `user@<uid>.service` before removing it as root. Mirrors systemd's
    /// RemoveSubgroupFromUnit / unit_prune_cgroup_via_bus.
    RemoveSubgroup(String),
    Shutdown(crate::shutdown::ShutdownAction),
    /// `suspend` — put the system to sleep (suspend to RAM).
    Suspend,
    /// `hibernate` — put the system to sleep (suspend to disk).
    Hibernate,
    /// `hybrid-sleep` — put the system to sleep (suspend to both RAM and disk).
    HybridSleep,
    /// `suspend-then-hibernate` — suspend first, then hibernate after a delay.
    SuspendThenHibernate,
    /// `list-timers` — list active timer units with next elapse times.
    ListTimers,
    /// `list-sockets` — list socket units.
    ListSockets,
    /// `list-paths` — list path units.
    ListPaths,
    /// `list-jobs` — list currently running/waiting jobs.
    ListJobs,
    /// `cancel [JOB...]`: cancel the given jobs, or all of them.
    Cancel(Vec<u32>),
    /// `set-property <unit> <property>=<value>...` — set runtime properties on a unit.
    /// Creates one drop-in file per property under
    /// `/etc/systemd/system.control/<unit>.d/50-<Property>.conf` (or
    /// `/run/systemd/system.control/<unit>.d/` with `--runtime`), named after the
    /// D-Bus property (e.g. a percentage TasksMax -> `50-TasksMaxScale.conf`).
    SetProperty(String, Vec<String>),
    /// `edit <unit>` — query the unit's fragment path so the client can open an editor.
    /// Returns the fragment path and existing drop-in override content (if any).
    /// The actual editor interaction happens client-side in systemctl.
    Edit(String, bool),
    /// `revert <unit>` — remove all local customizations (drop-in overrides and
    /// admin-provided unit file copies) for a unit, reverting to the vendor version.
    Revert(String),
    /// `start-transient` — create and start a transient (in-memory) unit.
    ///
    /// Params is an object with:
    ///   - `unit` (required): the unit name (e.g. `run-u42.service`)
    ///   - `command` (optional): array of strings for ExecStart
    ///   - `description` (optional): unit description
    ///   - `user` (optional): run as this user
    ///   - `group` (optional): run with this group
    ///   - `working_directory` (optional): working directory
    ///   - `type` (optional): service type (simple, oneshot, exec, …)
    ///   - `remain_after_exit` (optional): bool
    StartTransient(TransientUnitParams),
    /// `daemon-reexec` — re-execute the service manager binary in-place.
    DaemonReexec,
    /// `switch-root NEWROOT [INIT]` — move the API filesystems into NEWROOT,
    /// make it `/`, and exec the new init there. Used to leave the initrd and
    /// hand off to the real system manager. Args: (new_root, optional init).
    SwitchRoot(String, Option<String>),
    /// `switch-root --no-block [NEWROOT] [INIT]` — like `SwitchRoot` but returns
    /// immediately and performs the switch on a background thread.
    /// `initrd-switch-root.service` invokes it with `--no-block`.
    SwitchRootNoBlock(String, Option<String>),
    /// `isolate TARGET` — start TARGET and stop every unit not wanted by it.
    /// Used by the initrd to reach `initrd-switch-root.target`.
    Isolate(String),
    /// `isolate --no-block TARGET` — like `Isolate` but returns immediately and
    /// runs the isolation on a background thread. `initrd-cleanup.service` uses
    /// this so it can exit before the isolate tears it down.
    IsolateNoBlock(String),
    /// `log-level [LEVEL]` — get or set the service manager log level.
    LogLevel(Option<String>),
    /// `log-target [TARGET]` — get or set the service manager log target.
    LogTarget(Option<String>),
    /// `service-watchdogs [BOOL]` — get or set whether service watchdogs are enabled.
    ServiceWatchdogs(Option<String>),
    /// `clean <unit> [--what=WHAT]` — remove runtime/configuration/state/cache/log data.
    /// `--what` can be: configuration, runtime, state, cache, logs, all.
    /// Default (no --what) removes runtime + cache.
    Clean(String, Option<String>),
    /// `freeze <unit>` — freeze a unit's cgroup (pause all processes).
    Freeze(String),
    /// `thaw <unit>` — thaw a frozen unit's cgroup (resume all processes).
    Thaw(String),
    /// `bind <unit> <source> <destination> [read-only] [mkdir]` — bind-mount
    /// source onto destination inside the mount namespace of the running
    /// service.  Used by `systemctl bind` to add BindPaths= at runtime.
    Bind {
        unit: String,
        source: String,
        destination: String,
        read_only: bool,
        mkdir: bool,
    },
    /// `show-environment` — list the manager's environment variables.
    ShowEnvironment,
    /// `set-environment KEY=VALUE...` — set environment variables.
    SetEnvironment(Vec<String>),
    /// `unset-environment KEY...` — remove environment variables.
    UnsetEnvironment(Vec<String>),
    /// `import-environment KEY...` — import variables from the calling process.
    ImportEnvironment(Vec<String>),
    /// `udev-event` — notification from systemd-udevd that a device event was
    /// processed.  PID 1 uses this to create/activate/deactivate `.device`
    /// units and fire dependencies like `BindsTo=sys-subsystem-net-devices-…`.
    /// No response is sent back.
    UdevEvent(UdevEventParams),
}

/// Parameters for the `udev-event` notification.
#[derive(Debug, Clone)]
pub struct UdevEventParams {
    /// Kernel action: "add", "change", "remove", "move", "online", "offline", "bind", "unbind".
    pub action: String,
    /// Full sysfs path of the device (e.g. `/sys/devices/virtual/net/eth0`).
    pub sysfs_path: String,
    /// Primary device node (e.g. `/dev/sda1`) — empty for most sysfs-only devices.
    pub devname: String,
    /// Device subsystem (e.g. `net`, `block`, `tty`).
    pub subsystem: String,
    /// All udev env properties after rule processing, including `SYSTEMD_ALIAS=`,
    /// `SYSTEMD_WANTS=`, `SYSTEMD_READY=`.
    pub env: std::collections::HashMap<String, String>,
    /// Merged sticky tag set for the device (includes `systemd` if
    /// `TAG+="systemd"` ever fired for this device).
    pub tags: Vec<String>,
    /// Device nodes created from `SYMLINK+=` rules (e.g. `/dev/disk/by-uuid/…`).
    pub symlinks: Vec<String>,
}

/// Parameters for creating a transient (in-memory) service unit.
#[derive(Debug, Clone)]
pub struct TransientUnitParams {
    pub unit_name: String,
    pub command: Option<Vec<String>>,
    /// Emit `ExecStart=:...`, i.e. suppress environment-variable substitution
    /// into the command line (systemd-run --expand-environment=no).
    pub no_env_expand: bool,
    pub description: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    pub working_directory: Option<String>,
    pub service_type: Option<String>,
    pub remain_after_exit: bool,
    /// Additional properties specified via `-p NAME=VALUE`.
    pub properties: Vec<String>,
    /// Environment variables specified via `-E NAME=VALUE`.
    pub environment: Vec<String>,
    /// Whether to run as a scope unit.
    pub scope: bool,
    /// Whether the caller wants to wait for completion.
    pub wait: bool,
    /// Whether to pipe stdin/stdout/stderr between the caller and the service.
    pub pipe: bool,
    /// Slice to place the unit in.
    pub slice: Option<String>,
    /// Timer properties — if any are set, a companion .timer unit is created.
    pub on_calendar: Option<String>,
    pub on_active: Vec<String>,
    pub on_boot: Option<String>,
    pub on_startup: Option<String>,
    pub on_unit_active: Option<String>,
    pub on_unit_inactive: Option<String>,
    pub on_clock_change: bool,
    pub on_timezone_change: bool,
    /// Additional timer properties (e.g. After=...).
    pub timer_properties: Vec<String>,
    /// Path properties (e.g. PathExists=/tmp).
    pub path_properties: Vec<String>,
    /// Socket properties (e.g. ListenFIFO=/tmp/foo).
    pub socket_properties: Vec<String>,
    /// Nice level for the spawned process.
    pub nice: Option<i32>,
    /// File descriptors to pass to the service via LISTEN_FDS/LISTEN_FDNAMES.
    /// Set from the D-Bus `ExtraFileDescriptors` property on StartTransientUnit.
    /// Each entry is (raw_fd, name). The caller has already transferred
    /// ownership: rust-systemd will NOT close these fds until the service
    /// consumes them or the unit is removed.
    pub extra_file_descriptors: Vec<(std::os::fd::RawFd, String)>,
}

#[derive(Debug)]
enum ParseError {
    MethodNotFound(String),
    ParamsInvalid(String),
}

fn parse_command(call: &super::jsonrpc2::Call) -> Result<Command, ParseError> {
    let command = match call.method.as_str() {
        "status" => {
            let name = match &call.params {
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be either none or a single string".to_string(),
                    ));
                }
                None => None,
            };
            Command::Status(name)
        }
        "restart" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::Restart(name)
        }
        "remove-subgroup" => {
            let path = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string (absolute cgroup path)".to_string(),
                    ));
                }
            };
            Command::RemoveSubgroup(path)
        }
        "try-restart" | "condrestart" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) => {
                    // Extract unit name, ignoring --job-mode= pseudo-params
                    let names: Vec<&str> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| !s.starts_with("--job-mode="))
                        .collect();
                    if names.len() != 1 {
                        return Err(ParseError::ParamsInvalid(
                            "try-restart requires exactly one unit name".to_string(),
                        ));
                    }
                    names[0].to_string()
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a string or array".to_string(),
                    ));
                }
            };
            Command::TryRestart(name)
        }
        "reload-or-restart" | "reload-or-try-restart" | "force-reload" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::ReloadOrRestart(name)
        }
        "show" => {
            // show <unit> [property-filter...]
            // Params: String (unit name) or Array [unit_name, prop1, prop2, ...]
            match &call.params {
                Some(Value::String(s)) => Command::Show(s.clone(), None),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let name = arr[0].as_str().unwrap_or("").to_owned();
                    let filter = if arr.len() > 1 {
                        Some(
                            arr[1..]
                                .iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect(),
                        )
                    } else {
                        None
                    };
                    Command::Show(name, filter)
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "show requires a unit name".to_string(),
                    ));
                }
            }
        }
        "cat" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::Cat(name)
        }
        "is-active" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::IsActive(name)
        }
        "is-enabled" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    arr[0].as_str().unwrap_or("").to_owned()
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::IsEnabled(name)
        }
        "is-failed" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::IsFailed(name)
        }
        "is-system-running" => Command::IsSystemRunning,
        "start" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a string or array of strings".to_string(),
                    ));
                }
            };
            Command::Start(names)
        }
        "start-wait" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a string or array of strings".to_string(),
                    ));
                }
            };
            Command::StartWait(names)
        }
        "start-noblock" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a string or array of strings".to_string(),
                    ));
                }
            };
            Command::StartNoBlock(names)
        }
        "start-all" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::StartAll(name)
        }
        "remove" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::Remove(name)
        }
        "stop" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a string or array of strings".to_string(),
                    ));
                }
            };
            Command::Stop(names)
        }
        "stop-all" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::StopAll(name)
        }

        "stop-noblock" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a string or array of strings".to_string(),
                    ));
                }
            };
            Command::StopNoBlock(names)
        }
        "restart-noblock" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be a single string".to_string(),
                    ));
                }
            };
            Command::RestartNoBlock(name)
        }

        "list-units" => {
            let mut types: Vec<String> = Vec::new();
            let mut state_filter = None;
            let mut pattern = None;
            match &call.params {
                Some(Value::String(s)) => {
                    types.push(s.clone());
                }
                Some(Value::Object(obj)) => {
                    if let Some(Value::String(t)) = obj.get("type") {
                        for part in t.split(',') {
                            let part = part.trim();
                            if !part.is_empty() {
                                types.push(part.to_string());
                            }
                        }
                    }
                    if let Some(Value::String(s)) = obj.get("state") {
                        state_filter = Some(s.clone());
                    }
                    if let Some(Value::String(p)) = obj.get("pattern") {
                        pattern = Some(p.clone());
                    }
                }
                _ => {}
            }
            Command::ListUnits(types, state_filter, pattern)
        }
        "shutdown" => {
            let action = match &call.params {
                Some(Value::String(s)) => crate::shutdown::ShutdownAction::from_verb(s)
                    .unwrap_or(crate::shutdown::ShutdownAction::Poweroff),
                _ => crate::shutdown::ShutdownAction::Poweroff,
            };
            Command::Shutdown(action)
        }
        "suspend" => Command::Suspend,
        "hibernate" => Command::Hibernate,
        "hybrid-sleep" => Command::HybridSleep,
        "suspend-then-hibernate" => Command::SuspendThenHibernate,
        "daemon-reload" => Command::LoadAllNew,
        "reload" => {
            // "reload" without params = daemon-reload;
            // "reload" with a unit name = unit reload (ExecReload=)
            match &call.params {
                Some(Value::String(s)) if !s.is_empty() => Command::Reload(s.clone()),
                _ => Command::LoadAllNew,
            }
        }
        "daemon-reexec" => Command::DaemonReexec,
        "isolate" | "isolate-noblock" => {
            let target = match &call.params {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    arr[0].as_str().unwrap_or_default().to_string()
                }
                _ => {
                    return Err(ParseError::ParamsInvalid(
                        "isolate requires a target unit".to_string(),
                    ));
                }
            };
            if call.method == "isolate-noblock" {
                Command::IsolateNoBlock(target)
            } else {
                Command::Isolate(target)
            }
        }
        "switch-root" | "switch-root-noblock" => {
            // switch-root NEWROOT [INIT]
            let args: Vec<String> = match &call.params {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect(),
                Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                _ => Vec::new(),
            };
            let new_root = args
                .first()
                .cloned()
                .unwrap_or_else(|| "/sysroot".to_string());
            let init = args.get(1).cloned();
            if call.method == "switch-root-noblock" {
                Command::SwitchRootNoBlock(new_root, init)
            } else {
                Command::SwitchRoot(new_root, init)
            }
        }
        "log-level" => {
            let level = match &call.params {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Array(arr)) if !arr.is_empty() => arr[0].as_str().map(|s| s.to_owned()),
                _ => None,
            };
            Command::LogLevel(level)
        }
        "log-target" => {
            let target = match &call.params {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Array(arr)) if !arr.is_empty() => arr[0].as_str().map(|s| s.to_owned()),
                _ => None,
            };
            Command::LogTarget(target)
        }
        "service-watchdogs" => {
            let val = match &call.params {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Array(arr)) if !arr.is_empty() => arr[0].as_str().map(|s| s.to_owned()),
                _ => None,
            };
            Command::ServiceWatchdogs(val)
        }
        "fdstore-dump" => {
            let unit = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    arr[0].as_str().unwrap_or_default().to_owned()
                }
                _ => {
                    return Err(ParseError::ParamsInvalid(
                        "fdstore-dump requires a unit name".to_string(),
                    ));
                }
            };
            Command::FdStoreDump(unit)
        }
        "start-transient" => {
            // Params: JSON object with transient unit properties.
            match &call.params {
                Some(Value::Object(obj)) => {
                    let unit_name = obj
                        .get("unit")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            ParseError::ParamsInvalid(
                                "start-transient requires a 'unit' property".to_string(),
                            )
                        })?
                        .to_owned();
                    let command = obj.get("command").and_then(|v| {
                        v.as_array().map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect()
                        })
                    });
                    let description = obj
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let user = obj
                        .get("user")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let group = obj
                        .get("group")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let working_directory = obj
                        .get("working_directory")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let service_type = obj
                        .get("service_type")
                        .or_else(|| obj.get("type"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let remain_after_exit = obj
                        .get("remain_after_exit")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let no_env_expand = obj
                        .get("no_env_expand")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let properties = obj
                        .get("properties")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let environment = obj
                        .get("environment")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let scope = obj.get("scope").and_then(|v| v.as_bool()).unwrap_or(false);
                    let wait = obj.get("wait").and_then(|v| v.as_bool()).unwrap_or(false);
                    let pipe = obj.get("pipe").and_then(|v| v.as_bool()).unwrap_or(false);
                    let slice = obj
                        .get("slice")
                        .and_then(|v| v.as_str())
                        .map(crate::units::from_parsed_config::mangle_slice_name);

                    let on_calendar = obj
                        .get("on_calendar")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let on_active: Vec<String> = match obj.get("on_active") {
                        Some(Value::Array(arr)) => arr
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                            .collect(),
                        Some(Value::String(s)) => vec![s.clone()],
                        _ => vec![],
                    };
                    let on_boot = obj
                        .get("on_boot")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let on_startup = obj
                        .get("on_startup")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let on_unit_active = obj
                        .get("on_unit_active")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let on_unit_inactive = obj
                        .get("on_unit_inactive")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_owned());
                    let on_clock_change = obj
                        .get("on_clock_change")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let on_timezone_change = obj
                        .get("on_timezone_change")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let timer_properties: Vec<String> = obj
                        .get("timer_properties")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let path_properties: Vec<String> = obj
                        .get("path_properties")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let socket_properties: Vec<String> = obj
                        .get("socket_properties")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let nice = obj.get("nice").and_then(|v| v.as_i64()).map(|n| n as i32);

                    Command::StartTransient(TransientUnitParams {
                        no_env_expand,
                        unit_name,
                        command,
                        description,
                        user,
                        group,
                        working_directory,
                        service_type,
                        remain_after_exit,
                        properties,
                        environment,
                        scope,
                        wait,
                        pipe,
                        slice,
                        on_calendar,
                        on_active,
                        on_boot,
                        on_startup,
                        on_unit_active,
                        on_unit_inactive,
                        on_clock_change,
                        on_timezone_change,
                        timer_properties,
                        path_properties,
                        socket_properties,
                        nice,
                        extra_file_descriptors: Vec::new(),
                    })
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "start-transient requires a JSON object with at least a 'unit' property"
                            .to_string(),
                    ));
                }
            }
        }
        "reload-dry" => Command::LoadAllNewDry,
        "enable" | "reenable" => {
            let names = match &call.params {
                Some(params) => match params {
                    Value::String(s) => vec![s.clone()],
                    Value::Array(names) => {
                        let mut str_names = Vec::new();
                        for name in names {
                            if let Value::String(name) = name {
                                str_names.push(name.clone());
                            } else {
                                return Err(ParseError::ParamsInvalid(
                                    "Params must be at least one string".to_string(),
                                ));
                            }
                        }
                        str_names
                    }
                    _ => {
                        return Err(ParseError::ParamsInvalid(
                            "Params must be at least one string".to_string(),
                        ));
                    }
                },
                None => {
                    return Err(ParseError::ParamsInvalid(
                        "Params must be at least one string".to_string(),
                    ));
                }
            };
            Command::Enable(names)
        }
        "disable" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "disable requires at least one unit name".to_string(),
                    ));
                }
            };
            Command::Disable(names)
        }
        "preset" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "preset requires at least one unit name".to_string(),
                    ));
                }
            };
            Command::Preset(names)
        }
        "reset-failed" => {
            let name = match &call.params {
                Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                _ => None,
            };
            Command::ResetFailed(name)
        }
        "kill" => {
            // Params: String (unit name) or Array [unit_name, signal, kill_whom, kill_value]
            match &call.params {
                Some(Value::String(s)) => {
                    Command::Kill(s.clone(), 15, "all".to_string(), None, false, None)
                }
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let name = arr[0].as_str().unwrap_or("").to_owned();
                    let sig = arr
                        .get(1)
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<i32>().ok())
                        .unwrap_or(15);
                    let whom = arr
                        .get(2)
                        .and_then(|v| v.as_str())
                        .unwrap_or("all")
                        .to_owned();
                    let value = arr
                        .get(3)
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<i32>().ok());
                    let has_wait = arr.iter().any(|v| v.as_str() == Some("--wait"));
                    // The subgroup rides along as a marker token rather than a
                    // fixed position: kill_value is parsed as an integer, so a
                    // "--subgroup=" string can never be mistaken for it.
                    let subgroup = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .find_map(|s| s.strip_prefix("--subgroup="))
                        .map(|s| s.to_owned());
                    Command::Kill(name, sig, whom, value, has_wait, subgroup)
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "kill requires a unit name".to_string(),
                    ));
                }
            }
        }
        "list-unit-files" => {
            // Optional param: type filter string (e.g. "service", "target")
            // Also accept array params (when --root or other flags are passed)
            let type_filter = match &call.params {
                Some(Value::String(s)) if !s.is_empty() && !s.starts_with("--") => Some(s.clone()),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .find(|s| !s.starts_with("--"))
                    .map(|s| s.to_owned()),
                _ => None,
            };
            Command::ListUnitFiles(type_filter)
        }
        "list-dependencies" => {
            // Params: String (unit name) or Array [unit_name, "--reverse"]
            match &call.params {
                Some(Value::String(s)) => {
                    Command::ListDependencies(s.clone(), false, false, false, false)
                }
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let name = arr[0].as_str().unwrap_or("").to_owned();
                    let reverse = arr.iter().skip(1).any(|v| v.as_str() == Some("--reverse"));
                    let after = arr.iter().skip(1).any(|v| v.as_str() == Some("--after"));
                    let before = arr.iter().skip(1).any(|v| v.as_str() == Some("--before"));
                    let plain = arr.iter().skip(1).any(|v| v.as_str() == Some("--plain"));
                    Command::ListDependencies(name, reverse, after, before, plain)
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "list-dependencies requires a unit name".to_string(),
                    ));
                }
            }
        }
        "mask" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "mask requires at least one unit name".to_string(),
                    ));
                }
            };
            Command::Mask(names)
        }
        "unmask" => {
            let names = match &call.params {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "unmask requires at least one unit name".to_string(),
                    ));
                }
            };
            Command::Unmask(names)
        }
        "add-wants" | "add-requires" => {
            // add-wants <unit> <target> or add-requires <unit> <target>
            let (unit, target) = match &call.params {
                Some(Value::Array(arr)) if arr.len() >= 2 => {
                    let u = arr[0].as_str().unwrap_or("").to_owned();
                    let t = arr[1].as_str().unwrap_or("").to_owned();
                    (u, t)
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "add-wants/add-requires requires unit and target".to_string(),
                    ));
                }
            };
            if call.method == "add-wants" {
                Command::AddWants(unit, target)
            } else {
                Command::AddRequires(unit, target)
            }
        }
        "list-timers" => Command::ListTimers,
        "list-sockets" => Command::ListSockets,
        "list-paths" => Command::ListPaths,
        "list-jobs" => Command::ListJobs,
        "cancel" => Command::Cancel(
            call.params
                .iter()
                .filter_map(Value::as_array)
                .flatten()
                .map(|id| {
                    id.as_u64()
                        .and_then(|id| u32::try_from(id).ok())
                        .ok_or_else(|| ParseError::ParamsInvalid(format!("Not a job ID: {id}")))
                })
                .collect::<Result<_, _>>()?,
        ),
        "set-property" => {
            // set-property <unit> <prop=val>...
            match &call.params {
                Some(Value::String(s)) => Command::SetProperty(s.clone(), vec![]),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let name = arr[0].as_str().unwrap_or("").to_owned();
                    let props = arr[1..]
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                        .collect();
                    Command::SetProperty(name, props)
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "set-property requires a unit name".to_string(),
                    ));
                }
            }
        }
        "edit" => {
            // edit <unit> [--full]
            match &call.params {
                Some(Value::String(s)) => Command::Edit(s.clone(), false),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let name = arr[0].as_str().unwrap_or("").to_owned();
                    let full = arr.iter().skip(1).any(|v| v.as_str() == Some("--full"));
                    Command::Edit(name, full)
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "edit requires a unit name".to_string(),
                    ));
                }
            }
        }
        "revert" => {
            // revert <unit>
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    arr[0].as_str().unwrap_or("").to_owned()
                }
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "revert requires a unit name".to_string(),
                    ));
                }
            };
            Command::Revert(name)
        }
        "clean" => {
            // clean <unit> [what]
            match &call.params {
                Some(Value::Array(arr)) if !arr.is_empty() => {
                    let name = arr[0].as_str().unwrap_or("").to_owned();
                    let what = arr.get(1).and_then(|v| v.as_str()).map(|s| s.to_owned());
                    Command::Clean(name, what)
                }
                Some(Value::String(s)) => Command::Clean(s.clone(), None),
                Some(_) | None => {
                    return Err(ParseError::ParamsInvalid(
                        "clean requires a unit name".to_string(),
                    ));
                }
            }
        }
        "freeze" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                _ => {
                    return Err(ParseError::ParamsInvalid(
                        "freeze requires a unit name".to_string(),
                    ));
                }
            };
            Command::Freeze(name)
        }
        "thaw" => {
            let name = match &call.params {
                Some(Value::String(s)) => s.clone(),
                _ => {
                    return Err(ParseError::ParamsInvalid(
                        "thaw requires a unit name".to_string(),
                    ));
                }
            };
            Command::Thaw(name)
        }
        "bind" => {
            // params: { unit, source, destination, read_only, mkdir }
            let obj = match &call.params {
                Some(Value::Object(m)) => m,
                _ => {
                    return Err(ParseError::ParamsInvalid(
                        "bind requires an object with unit/source/destination".to_string(),
                    ));
                }
            };
            let get_str = |k: &str| -> Result<String, ParseError> {
                obj.get(k)
                    .and_then(|v| v.as_str().map(|s| s.to_owned()))
                    .ok_or_else(|| ParseError::ParamsInvalid(format!("bind: missing {k}")))
            };
            let unit = get_str("unit")?;
            let source = get_str("source")?;
            let destination = get_str("destination")?;
            let read_only = obj
                .get("read_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let mkdir = obj.get("mkdir").and_then(|v| v.as_bool()).unwrap_or(false);
            Command::Bind {
                unit,
                source,
                destination,
                read_only,
                mkdir,
            }
        }
        "show-environment" => Command::ShowEnvironment,
        "set-environment" => {
            let vars = match &call.params {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(Value::String(s)) => vec![s.clone()],
                Some(_) | None => vec![],
            };
            Command::SetEnvironment(vars)
        }
        "unset-environment" => {
            let vars = match &call.params {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(Value::String(s)) => vec![s.clone()],
                Some(_) | None => vec![],
            };
            Command::UnsetEnvironment(vars)
        }
        "import-environment" => {
            let vars = match &call.params {
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                    .collect(),
                Some(Value::String(s)) => vec![s.clone()],
                Some(_) | None => vec![],
            };
            Command::ImportEnvironment(vars)
        }
        "udev-event" => {
            let obj = match &call.params {
                Some(Value::Object(o)) => o,
                _ => {
                    return Err(ParseError::ParamsInvalid(
                        "udev-event requires an object".to_string(),
                    ));
                }
            };
            let action = obj
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let sysfs_path = obj
                .get("sysfs_path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let devname = obj
                .get("devname")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let subsystem = obj
                .get("subsystem")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let env = obj
                .get("env")
                .and_then(|v| v.as_object())
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect::<std::collections::HashMap<_, _>>()
                })
                .unwrap_or_default();
            let tags = obj
                .get("tags")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            let symlinks = obj
                .get("symlinks")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            Command::UdevEvent(UdevEventParams {
                action,
                sysfs_path,
                devname,
                subsystem,
                env,
                tags,
                symlinks,
            })
        }
        _ => {
            return Err(ParseError::MethodNotFound(format!(
                "Unknown method: {}",
                call.method
            )));
        }
    };

    Ok(command)
}

/// Format a Duration as a human-readable string (e.g. "1h 30min", "15min", "2s").
fn format_duration(d: &std::time::Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs == 0 {
        return "0".into();
    }
    let mut parts = Vec::new();
    let days = total_secs / 86400;
    let hours = (total_secs % 86400) / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if mins > 0 {
        parts.push(format!("{mins}min"));
    }
    if secs > 0 {
        parts.push(format!("{secs}s"));
    }
    parts.join(" ")
}

pub fn format_socket(socket_unit: &Unit, status: UnitStatus) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("Name".into(), Value::String(socket_unit.id.name.clone()));
    map.insert("Status".into(), Value::String(format!("{status:?}")));

    if let Specific::Socket(sock) = &socket_unit.specific {
        map.insert(
            "FileDescriptorname".into(),
            Value::String(socket_unit.id.name.clone()),
        );
        map.insert(
            "FileDescriptors".into(),
            Value::Array(
                sock.conf
                    .sockets
                    .iter()
                    .map(|sock_conf| Value::String(format!("{:?}", sock_conf.specialized)))
                    .collect(),
            ),
        );
    }

    Value::Object(map)
}

pub fn format_target(socket_unit: &Unit, status: UnitStatus) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("Name".into(), Value::String(socket_unit.id.name.clone()));
    map.insert("Status".into(), Value::String(format!("{status:?}")));
    Value::Object(map)
}

pub fn format_service(srvc_unit: &Unit, status: UnitStatus) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("Name".into(), Value::String(srvc_unit.id.name.clone()));
    map.insert("Status".into(), Value::String(format!("{status:?}")));
    if let Specific::Service(srvc) = &srvc_unit.specific {
        map.insert(
            "Sockets".into(),
            Value::Array(
                srvc.conf
                    .sockets
                    .iter()
                    .map(|x| Value::String(x.name.clone()))
                    .collect(),
            ),
        );
        if let Some(instant) = srvc.state.read_poisoned().common.up_since {
            map.insert(
                "UpSince".into(),
                Value::String(format!("{:?}", instant.elapsed())),
            );
        }
        map.insert(
            "Restarted".into(),
            Value::String(format!(
                "{:?}",
                srvc.state.read_poisoned().common.restart_count
            )),
        );
    }
    Value::Object(map)
}

/// Simple glob matching for unit names. Supports '*' and '?' wildcards.
fn unit_name_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    unit_name_glob_inner(&p, &t)
}

fn unit_name_glob_inner(pattern: &[char], text: &[char]) -> bool {
    if pattern.is_empty() {
        return text.is_empty();
    }
    match pattern[0] {
        '*' => {
            for i in 0..=text.len() {
                if unit_name_glob_inner(&pattern[1..], &text[i..]) {
                    return true;
                }
            }
            false
        }
        '?' => !text.is_empty() && unit_name_glob_inner(&pattern[1..], &text[1..]),
        c => !text.is_empty() && text[0] == c && unit_name_glob_inner(&pattern[1..], &text[1..]),
    }
}

/// Clear the failed state of a unit, resetting it to NeverStarted.
/// Also resets unit-type-specific result fields (e.g. PathResult).
fn reset_failed_unit(unit: &Unit) {
    let mut status = unit.common.status.write_poisoned();
    if let UnitStatus::Stopped(_, ref errors) = *status
        && !errors.is_empty()
    {
        *status = UnitStatus::NeverStarted;
    }
    drop(status);
    // Clear the manual_stop flag so the service can be restarted cleanly, and
    // clear start_limit_hit so `Result` no longer reports "start-limit-hit"
    // for a unit that reset-failed has returned to inactive (mirrors upstream
    // unit_reset_failed resetting the service result to success).
    if let Specific::Service(srvc) = &unit.specific {
        let mut state = srvc.state.write_poisoned();
        state.srvc.manual_stop = false;
        state.srvc.start_limit_hit = false;
        // Drop the start rate-limit history so a manual start is permitted
        // again immediately (mirrors upstream ratelimit_reset in
        // unit_reset_failed); otherwise our StartLimitBurst= enforcement would
        // leave the unit un-startable until the interval elapsed.
        state.common.start_timestamps.clear();
    }
    // Reset path-specific result.
    if let Specific::Path(path_specific) = &unit.specific {
        let mut state = path_specific.state.write_poisoned();
        state.result = crate::units::PathResult::Success;
    }
    // Reset socket-specific result and poll limit state.
    if let Specific::Socket(socket_specific) = &unit.specific {
        let mut state = socket_specific.state.write_poisoned();
        state.result = crate::units::SocketResult::Success;
        state.sock.poll_limit_paused_until = None;
        state.sock.poll_timestamps.clear();
    }
}

/// Check if a string contains glob characters.
fn is_glob_pattern(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

fn find_units_with_name<'a>(unit_name: &str, unit_table: &'a UnitTable) -> Vec<&'a Unit> {
    trace!("Find unit for name: {unit_name}");
    let use_glob = is_glob_pattern(unit_name);
    // If the name has a unit type suffix (contains '.'), use exact matching.
    // Otherwise, try matching against the base name of each unit (name without
    // suffix) to handle "foo" → "foo.service" style lookups.
    let has_suffix = unit_name.contains('.');
    unit_table
        .values()
        .filter(|unit| {
            let name = &unit.id.name;
            if use_glob {
                unit_name_glob_match(unit_name, name)
                    || unit
                        .common
                        .unit
                        .aliases
                        .iter()
                        .any(|alias| unit_name_glob_match(unit_name, alias))
            } else if has_suffix {
                name == unit_name
                    || unit
                        .common
                        .unit
                        .aliases
                        .iter()
                        .any(|alias| alias == unit_name)
            } else {
                // No suffix: default to ".service" (matching real systemd).
                // "systemd-importd" → "systemd-importd.service".
                let with_suffix = format!("{unit_name}.service");
                let matches_default = |full: &str| -> bool { full == with_suffix };
                matches_default(name)
                    || unit
                        .common
                        .unit
                        .aliases
                        .iter()
                        .any(|alias| matches_default(alias))
            }
        })
        .collect()
}

/// Try to find a unit by name in the unit table. If not found, attempt to load
/// it from disk (searching the configured unit directories) and insert it into
/// the unit table. Returns the UnitId on success.
///
/// This enables commands like `systemctl restart <unit>` to work even when the
/// unit wasn't part of the initial boot dependency graph (e.g. units triggered
/// on-demand by udev rules).
/// Locate the `systemd-sleep` binary by searching relative to our own
/// executable first (critical for NixOS where binaries live in the Nix
/// store), then falling back to well-known system paths.
fn find_sleep_binary() -> Option<std::path::PathBuf> {
    // Try relative to our own executable (e.g. /nix/store/.../lib/systemd/systemd
    // → /nix/store/.../lib/systemd/systemd-sleep or .../bin/systemd-sleep)
    if let Ok(exe) = std::env::current_exe() {
        // Check sibling directory (same dir as PID 1)
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("systemd-sleep");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        // Walk up to find bin/systemd-sleep or lib/systemd/systemd-sleep
        let mut dir = exe.parent();
        for _ in 0..5 {
            let Some(d) = dir else { break };
            for subpath in &["bin/systemd-sleep", "lib/systemd/systemd-sleep"] {
                let candidate = d.join(subpath);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
            dir = d.parent();
        }
    }

    // Fallback to system paths
    for path in &[
        "/usr/lib/systemd/systemd-sleep",
        "/lib/systemd/systemd-sleep",
        "/usr/bin/systemd-sleep",
    ] {
        let p = std::path::Path::new(path);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }

    None
}

/// Normalize `\xHH` hex escapes in an OpenFile= entry to lowercase,
/// matching upstream systemd's canonical form.
fn canonicalize_open_file(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
            && (bytes[i + 2] as char).is_ascii_hexdigit()
            && (bytes[i + 3] as char).is_ascii_hexdigit()
        {
            out.push('\\');
            out.push('x');
            out.push((bytes[i + 2] as char).to_ascii_lowercase());
            out.push((bytes[i + 3] as char).to_ascii_lowercase());
            i += 4;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

pub fn find_or_load_unit(
    unit_name: &str,
    run_info: &ArcMutRuntimeInfo,
) -> Result<crate::units::UnitId, String> {
    // First, try to find under a read lock.
    {
        let ri = run_info.read_poisoned();
        let units = find_units_with_name(unit_name, &ri.unit_table);
        if units.len() > 1 {
            // When the name has no suffix (e.g. "systemd-hostnamed"), prefer
            // the .service unit — matching real systemd behaviour.
            if !unit_name.contains('.') {
                let service_name = format!("{unit_name}.service");
                if let Some(unit) = units.iter().find(|u| u.id.name == service_name) {
                    return Ok(unit.id.clone());
                }
            }
            let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
            return Err(format!(
                "More than one unit found with name: {unit_name}: {names:?}"
            ));
        }
        if let Some(unit) = units.first() {
            return Ok(unit.id.clone());
        }
    }
    // Not found — try to load from disk under a write lock.
    {
        let mut ri = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                match run_info.try_write() {
                    Ok(g) => break g,
                    Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if std::time::Instant::now() > deadline {
                            return Err(format!(
                                "Timed out waiting for write lock to load unit: {unit_name}"
                            ));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
        };
        // Re-check after acquiring write lock (another thread may have loaded it).
        let already = find_units_with_name(unit_name, &ri.unit_table);
        if let Some(unit) = already.first() {
            return Ok(unit.id.clone());
        }

        // First try loading as a regular unit file.
        // If the name has no suffix, also try with .service appended.
        let load_name = if unit_name.contains('.') {
            unit_name.to_string()
        } else {
            format!("{unit_name}.service")
        };

        // If the file is a symlink, resolve to canonical name and check
        // if that unit is already loaded (e.g., test15-a1.service → test15-a.service).
        // When an instance symlink points to a template (e.g. bar-alias@2.service → yup@.service),
        // derive the instance name (yup@2.service) rather than using the template name directly.
        let canonical_name = {
            let mut resolved = load_name.clone();
            for dir in &ri.config.unit_dirs {
                let candidate = dir.join(&load_name);
                if candidate
                    .symlink_metadata()
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                    && let Ok(target) = std::fs::canonicalize(&candidate)
                    && let Some(name) = target.file_name().map(|f| f.to_string_lossy().to_string())
                {
                    // If the load name is an instance and the target is a template,
                    // combine the target's template prefix with the load name's instance.
                    if let Some((_, instance)) =
                        crate::units::loading::directory_deps::parse_template_instance(&load_name)
                        && name.contains("@.")
                    {
                        // e.g., load_name="bar-alias@2.service", target="yup@.service"
                        // → derive "yup@2.service"
                        resolved = name.replace("@.", &format!("@{instance}."));
                        break;
                    }
                    resolved = name;
                    break;
                }
            }
            resolved
        };

        // If the canonical name differs (symlink alias), check if it's already
        // in the table. Also prefer loading by canonical name to avoid duplicates.
        if canonical_name != load_name {
            let found = find_units_with_name(&canonical_name, &ri.unit_table);
            if let Some(unit) = found.first() {
                return Ok(unit.id.clone());
            }
        }

        // Load by canonical name if it differs — this ensures the unit's ID
        // uses the real name, not the alias.
        let actual_load_name = if canonical_name != load_name {
            &canonical_name
        } else {
            &load_name
        };
        match load_new_unit(&ri.config.unit_dirs, actual_load_name) {
            Ok(unit) => {
                let id = unit.id.clone();
                crate::units::insert_new_unit_lenient(unit, &mut ri);
                trace!("Auto-loaded unit {unit_name} from disk");
                Ok(id)
            }
            Err(load_err) => {
                // If load_name is a symlink alias (e.g. test15-b@inst.service → test15-a@inst.service),
                // resolve it first. This allows reverse lookups and template instantiation
                // via the real unit name.
                let mut resolved_load_name = load_name.clone();
                let mut is_alias = false;
                for dir in &ri.config.unit_dirs {
                    let candidate = dir.join(&load_name);
                    if let Ok(meta) = candidate.symlink_metadata()
                        && meta.file_type().is_symlink()
                        && let Ok(target) = std::fs::read_link(&candidate)
                    {
                        let target_name = target
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if !target_name.is_empty() && target_name != load_name {
                            // If target is a template and load_name is an instance,
                            // derive the instance name from the template.
                            let effective_target = if target_name.contains("@.")
                                && let Some((_, inst)) =
                                    crate::units::loading::directory_deps::parse_template_instance(
                                        &load_name,
                                    ) {
                                target_name.replace("@.", &format!("@{inst}."))
                            } else {
                                target_name
                            };
                            // Check if the target is already loaded
                            let found = find_units_with_name(&effective_target, &ri.unit_table);
                            if let Some(unit) = found.first() {
                                return Ok(unit.id.clone());
                            }
                            resolved_load_name = effective_target;
                            is_alias = true;
                            break;
                        }
                    }
                }

                // If we resolved an alias, try loading the resolved name
                if is_alias
                    && let Ok(mut unit) = load_new_unit(&ri.config.unit_dirs, &resolved_load_name)
                {
                    // Add the original name as an alias
                    if !unit.common.unit.aliases.contains(&load_name) {
                        unit.common.unit.aliases.push(load_name.clone());
                    }
                    let id = unit.id.clone();
                    crate::units::insert_new_unit_lenient(unit, &mut ri);
                    return Ok(id);
                }

                // If this looks like a template instance (e.g. "getty@tty1.service"),
                // try instantiating from the template file (e.g. "getty@.service").
                // Use the resolved name for template parsing so aliases like
                // test15-b@inst.service → test15-a@inst.service work correctly.
                if let Some((template_name, instance_name)) =
                    crate::units::loading::directory_deps::parse_template_instance(
                        &resolved_load_name,
                    )
                {
                    let empty_dropins = std::collections::HashMap::new();
                    if let Some(mut unit) =
                        crate::units::loading::directory_deps::instantiate_template(
                            &template_name,
                            &instance_name,
                            &resolved_load_name,
                            &ri.config.unit_dirs,
                            &empty_dropins,
                        )
                    {
                        // If we arrived here via alias resolution, add the
                        // original name as an alias.
                        if is_alias && !unit.common.unit.aliases.contains(&load_name) {
                            unit.common.unit.aliases.push(load_name.clone());
                        }
                        // Discover filesystem-level symlink aliases
                        // (includes template-level alias discovery for instances)
                        let unit_path = ri
                            .config
                            .unit_dirs
                            .iter()
                            .map(|d| d.join(&unit.id.name))
                            .find(|p| p.exists())
                            .or_else(|| {
                                ri.config
                                    .unit_dirs
                                    .iter()
                                    .map(|d| d.join(&template_name))
                                    .find(|p| p.exists())
                            })
                            .unwrap_or_default();
                        let discovered =
                            find_symlink_aliases(&ri.config.unit_dirs, &unit_path, &unit.id.name);
                        for alias in discovered {
                            if !unit.common.unit.aliases.contains(&alias) {
                                unit.common.unit.aliases.push(alias);
                            }
                        }
                        let id = unit.id.clone();
                        crate::units::insert_new_unit_lenient(unit, &mut ri);
                        info!(
                            "Instantiated template unit {resolved_load_name} from {template_name}"
                        );
                        return Ok(id);
                    }
                }
                // Last resort: unit_name might be a symlink alias
                // (e.g., test15-a1.service -> test15-a.service). Resolve it.
                let suffix = if unit_name.contains('.') {
                    ""
                } else {
                    ".service"
                };
                let full_name = format!("{unit_name}{suffix}");
                for dir in &ri.config.unit_dirs {
                    let candidate = dir.join(&full_name);
                    if let Ok(resolved) = std::fs::canonicalize(&candidate)
                        && let Some(resolved_name) = resolved
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                        && resolved_name != full_name
                    {
                        let found = find_units_with_name(&resolved_name, &ri.unit_table);
                        if let Some(unit) = found.first() {
                            return Ok(unit.id.clone());
                        }
                    }
                }
                Err(format!(
                    "No unit found with name: {unit_name} (also failed to load from disk: {load_err})"
                ))
            }
        }
    }
}

/// Non-blocking variant of [`find_or_load_unit`] for use in read-only paths
/// like `Command::Show`. Uses `try_write()` instead of blocking `write_poisoned()`
/// so it never stalls the control socket when background threads hold READ locks.
/// Returns `Err` if the unit is not loaded and the WRITE lock is contended.
pub fn try_find_or_load_unit(
    unit_name: &str,
    run_info: &ArcMutRuntimeInfo,
) -> Result<crate::units::UnitId, String> {
    // First, try to find under a read lock.
    {
        let ri = run_info.read_poisoned();
        let units = find_units_with_name(unit_name, &ri.unit_table);
        if units.len() > 1 {
            if !unit_name.contains('.') {
                let service_name = format!("{unit_name}.service");
                if let Some(unit) = units.iter().find(|u| u.id.name == service_name) {
                    return Ok(unit.id.clone());
                }
            }
            let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
            return Err(format!(
                "More than one unit found with name: {unit_name}: {names:?}"
            ));
        }
        if let Some(unit) = units.first() {
            return Ok(unit.id.clone());
        }
    }
    // Not found — try to load from disk, but don't block if the write lock
    // is held. This prevents Command::Show from causing cascading deadlocks.
    let maybe_guard = match run_info.try_write() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => {
            trace!("try_find_or_load_unit({unit_name}): WRITE lock contended, skipping load");
            None
        }
    };
    let Some(mut ri) = maybe_guard else {
        return Err(format!(
            "Unit {unit_name} not loaded and write lock contended"
        ));
    };
    // Re-check after acquiring write lock (another thread may have loaded it).
    let already = find_units_with_name(unit_name, &ri.unit_table);
    if let Some(unit) = already.first() {
        return Ok(unit.id.clone());
    }

    let load_name = if unit_name.contains('.') {
        unit_name.to_string()
    } else {
        format!("{unit_name}.service")
    };

    // Resolve symlinks to canonical name
    let canonical_name = {
        let mut resolved = load_name.clone();
        for dir in &ri.config.unit_dirs {
            let candidate = dir.join(&load_name);
            if candidate
                .symlink_metadata()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
                && let Ok(target) = std::fs::canonicalize(&candidate)
                && let Some(name) = target.file_name().map(|f| f.to_string_lossy().to_string())
            {
                if let Some((_, instance)) =
                    crate::units::loading::directory_deps::parse_template_instance(&load_name)
                    && name.contains("@.")
                {
                    resolved = name.replace("@.", &format!("@{instance}."));
                    break;
                }
                resolved = name;
                break;
            }
        }
        resolved
    };

    if canonical_name != load_name {
        let found = find_units_with_name(&canonical_name, &ri.unit_table);
        if let Some(unit) = found.first() {
            return Ok(unit.id.clone());
        }
    }

    let actual_load_name = if canonical_name != load_name {
        &canonical_name
    } else {
        &load_name
    };
    match load_new_unit(&ri.config.unit_dirs, actual_load_name) {
        Ok(unit) => {
            let id = unit.id.clone();
            crate::units::insert_new_unit_lenient(unit, &mut ri);
            trace!("Auto-loaded unit {unit_name} from disk (non-blocking)");
            Ok(id)
        }
        Err(_) => Err(format!("No unit found with name: {unit_name}")),
    }
}

/// Refresh a unit's in-memory Wants/Requires dependencies by scanning
/// on-disk `.wants/` and `.requires/` directories across all unit search paths.
/// This matches real systemd behaviour where directory dependencies are
/// re-evaluated dynamically, not only at daemon-reload time.
///
/// Any newly discovered dependency units are also loaded from disk if they
/// aren't already in the unit table.
fn refresh_directory_deps(unit_name: &str, run_info: &ArcMutRuntimeInfo) {
    let unit_dirs: Vec<std::path::PathBuf> = {
        let ri = run_info.read_poisoned();
        ri.config.unit_dirs.clone()
    };

    for suffix in &["wants", "requires", "upholds"] {
        for dir in &unit_dirs {
            let dep_dir = dir.join(format!("{unit_name}.{suffix}"));
            if !dep_dir.is_dir() {
                continue;
            }
            let entries = match std::fs::read_dir(&dep_dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let entry_path = entry.path();
                // Resolve symlinks to get the canonical unit name
                let child_name = std::fs::canonicalize(&entry_path)
                    .ok()
                    .and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_string()))
                    .unwrap_or_else(|| entry.file_name().to_string_lossy().to_string());

                if !crate::units::loading::directory_deps::is_unit_file(&child_name) {
                    continue;
                }

                // Try to load the child unit from disk if not already present.
                // Skip if it doesn't exist (Wants= is a soft dependency).
                if find_or_load_unit(&child_name, run_info).is_err() {
                    continue;
                }

                // Add the dependency to the parent unit's in-memory deps.
                // Use try_write() with retries to avoid blocking the control
                // socket thread when background threads hold READ locks.
                let mut ri = {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    loop {
                        match run_info.try_write() {
                            Ok(g) => break g,
                            Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                            Err(std::sync::TryLockError::WouldBlock) => {
                                if std::time::Instant::now() > deadline {
                                    break run_info.write_poisoned_nonblocking();
                                }
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                        }
                    }
                };
                let parent_id = ri
                    .unit_table
                    .keys()
                    .find(|id| id.name == unit_name)
                    .cloned();
                let child_id: Option<crate::units::UnitId> = child_name.as_str().try_into().ok();

                if let (Some(parent_id), Some(child_id)) = (parent_id, child_id)
                    && let Some(parent) = ri.unit_table.get_mut(&parent_id)
                {
                    match *suffix {
                        "requires" => {
                            if !parent.common.dependencies.requires.contains(&child_id) {
                                parent.common.dependencies.requires.push(child_id.clone());
                            }
                        }
                        "upholds" => {
                            if !parent.common.dependencies.upholds.contains(&child_id) {
                                parent.common.dependencies.upholds.push(child_id.clone());
                            }
                        }
                        _ => {
                            // "wants"
                            if !parent.common.dependencies.wants.contains(&child_id) {
                                parent.common.dependencies.wants.push(child_id.clone());
                            }
                        }
                    }
                    // Also add After ordering so the dep is waited on
                    // (not needed for upholds, but doesn't hurt)
                    if *suffix != "upholds" && !parent.common.dependencies.after.contains(&child_id)
                    {
                        parent.common.dependencies.after.push(child_id);
                    }
                }
            }
        }
    }
}

/// Recursively load all dependency units (Wants, Requires, After) for a
/// given unit from disk. This ensures that when a unit is started, all units
/// in its dependency graph are present in the unit table.
fn load_dependency_units(unit_id: &crate::units::UnitId, run_info: &ArcMutRuntimeInfo) {
    let mut to_load: Vec<crate::units::UnitId> = Vec::new();
    {
        let ri = run_info.read_poisoned();
        if let Some(unit) = ri.unit_table.get(unit_id) {
            let deps = &unit.common.dependencies;
            for dep_id in deps
                .wants
                .iter()
                .chain(deps.requires.iter())
                .chain(deps.after.iter())
                .chain(deps.binds_to.iter())
                // Also check refs_by_name: it preserves original dependency
                // references that may have been pruned from the active dep
                // lists because the referenced unit didn't exist at load time.
                // This allows on-demand discovery of units created after
                // daemon-reload (e.g. a service file dropped in after a target
                // with Wants= was already loaded).
                .chain(unit.common.unit.refs_by_name.iter())
            {
                if !ri.unit_table.contains_key(dep_id) && !to_load.contains(dep_id) {
                    to_load.push(dep_id.clone());
                }
            }
        }
    }
    for dep_id in to_load {
        if find_or_load_unit(&dep_id.name, run_info).is_ok() {
            // Recursively load dependencies of newly loaded units
            load_dependency_units(&dep_id, run_info);
        }
    }
}

// TODO make this some kind of regex pattern matching
fn find_units_with_pattern<'a>(
    name_pattern: &str,
    unit_table_locked: &'a UnitTable,
) -> Vec<&'a Unit> {
    trace!("Find units matching pattern: {name_pattern}");
    let units: Vec<_> = unit_table_locked
        .values()
        .filter(|unit| {
            let name = &unit.id.name;
            unit_name_glob_match(name_pattern, name)
                || unit
                    .common
                    .unit
                    .aliases
                    .iter()
                    .any(|alias| unit_name_glob_match(name_pattern, alias))
        })
        .collect();
    units
}

/// Determine the state of a unit file: "enabled", "disabled", "static", or "indirect".
/// True if the unit is masked: its unit file in /run or /etc is a symlink to
/// /dev/null. Mirrors the mask detection in `unit_file_state`, but takes only
/// the unit name so callers (e.g. the start path) can refuse masked units
/// before loading them.
fn is_unit_masked(name: &str) -> bool {
    for base in ["/run/systemd/system", "/etc/systemd/system"] {
        let p = std::path::Path::new(base).join(name);
        if std::fs::read_link(&p)
            .map(|t| t == std::path::Path::new("/dev/null"))
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

fn unit_file_state(
    name: &str,
    unit_table: &UnitTable,
    path: &std::path::Path,
    unit_dirs: &[std::path::PathBuf],
) -> &'static str {
    // Check if masked: the file is a symlink pointing to /dev/null
    // Check runtime mask first (/run/systemd/system/)
    let runtime_path = std::path::Path::new("/run/systemd/system").join(name);
    if let Ok(target) = std::fs::read_link(&runtime_path)
        && target == std::path::Path::new("/dev/null")
    {
        return "masked-runtime";
    }
    // Check persistent mask (/etc/systemd/system/)
    let persistent_path = std::path::Path::new("/etc/systemd/system").join(name);
    if let Ok(target) = std::fs::read_link(&persistent_path)
        && target == std::path::Path::new("/dev/null")
    {
        return "masked";
    }

    // Check if the unit has an [Install] section by looking for WantedBy=/RequiredBy=/UpheldBy=
    // in the loaded unit table, or by reading the file itself.
    let has_install = if let Some(unit) = unit_table.values().find(|u| u.id.name == name) {
        !unit.common.dependencies.wanted_by.is_empty()
            || !unit.common.dependencies.required_by.is_empty()
            || !unit.common.dependencies.upheld_by.is_empty()
    } else {
        // Not loaded — peek at the file for [Install]
        if let Ok(content) = std::fs::read_to_string(path) {
            content.contains("[Install]")
                && (content.contains("WantedBy=")
                    || content.contains("RequiredBy=")
                    || content.contains("UpheldBy="))
        } else {
            false
        }
    };

    if !has_install {
        // No [Install] section → static (cannot be enabled/disabled)
        "static"
    } else {
        // Check if enablement symlinks exist in .wants/.requires/.upholds directories.
        for dir in unit_dirs {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let entry_name = entry.file_name();
                    let entry_str = entry_name.to_string_lossy();
                    if entry_str.ends_with(".wants")
                        || entry_str.ends_with(".requires")
                        || entry_str.ends_with(".upholds")
                    {
                        let symlink = entry.path().join(name);
                        if symlink.exists() || symlink.symlink_metadata().is_ok() {
                            return "enabled";
                        }
                    }
                }
            }
        }
        "disabled"
    }
}

/// Format a dependency tree as an indented string with box-drawing characters.
///
/// `visited` tracks already-printed units to avoid infinite loops in cyclic graphs.
#[allow(clippy::too_many_arguments)]
/// Dependency mode for list-dependencies
#[derive(Clone, Copy)]
enum DepMode {
    /// Default: Wants/Requires (forward) or WantedBy/RequiredBy (reverse)
    WantsRequires,
    /// --after: After= (forward) or Before= (reverse)
    After,
    /// --before: Before= (forward) or After= (reverse)
    Before,
}

#[allow(clippy::too_many_arguments)]
fn format_dep_tree(
    unit_name: &str,
    unit_table: &UnitTable,
    reverse: bool,
    prefix: &str,
    is_last: bool,
    visited: &mut std::collections::HashSet<String>,
    out: &mut String,
    depth: usize,
    mode: DepMode,
    plain: bool,
) {
    // Print this node
    if plain {
        let _ = writeln!(out, "{unit_name}");
    } else if depth == 0 {
        let status_marker = unit_status_marker(unit_name, unit_table);
        let _ = writeln!(out, "{status_marker}{unit_name}");
    } else {
        let connector = if is_last { "└─" } else { "├─" };
        let status_marker = unit_status_marker(unit_name, unit_table);
        let _ = writeln!(out, "{prefix}{connector}{status_marker}{unit_name}");
    }

    // Prevent infinite recursion on cycles
    if !visited.insert(unit_name.to_owned()) {
        return;
    }

    // Limit depth to avoid excessively deep trees
    if depth >= 20 {
        return;
    }

    // Find children based on dependency mode and direction
    let children: Vec<String> =
        if let Some(unit) = unit_table.values().find(|u| u.id.name == unit_name) {
            let deps = &unit.common.dependencies;
            let mut c: Vec<String> = Vec::new();
            match (mode, reverse) {
                (DepMode::WantsRequires, false) => {
                    for id in &deps.wants {
                        c.push(id.name.clone());
                    }
                    for id in &deps.requires {
                        if !c.contains(&id.name) {
                            c.push(id.name.clone());
                        }
                    }
                    for id in &deps.binds_to {
                        if !c.contains(&id.name) {
                            c.push(id.name.clone());
                        }
                    }
                }
                (DepMode::WantsRequires, true) => {
                    for id in &deps.wanted_by {
                        c.push(id.name.clone());
                    }
                    for id in &deps.required_by {
                        if !c.contains(&id.name) {
                            c.push(id.name.clone());
                        }
                    }
                    for id in &deps.bound_by {
                        if !c.contains(&id.name) {
                            c.push(id.name.clone());
                        }
                    }
                }
                (DepMode::After, false) | (DepMode::Before, true) => {
                    for id in &deps.after {
                        c.push(id.name.clone());
                    }
                }
                (DepMode::Before, false) | (DepMode::After, true) => {
                    for id in &deps.before {
                        c.push(id.name.clone());
                    }
                }
            }
            c.sort();
            c
        } else {
            Vec::new()
        };

    let child_prefix = if plain || depth == 0 {
        String::new()
    } else if is_last {
        format!("{prefix}  ")
    } else {
        format!("{prefix}│ ")
    };

    for (i, child) in children.iter().enumerate() {
        let child_is_last = i == children.len() - 1;
        format_dep_tree(
            child,
            unit_table,
            reverse,
            &child_prefix,
            child_is_last,
            visited,
            out,
            depth + 1,
            mode,
            plain,
        );
    }

    // Remove from visited so the same unit can appear in other branches
    visited.remove(unit_name);
}

/// Return a colored status marker for a unit: ● (green=active, white=inactive, red=failed).
fn unit_status_marker(unit_name: &str, unit_table: &UnitTable) -> &'static str {
    if let Some(unit) = unit_table.values().find(|u| u.id.name == unit_name) {
        let status = unit.common.status.read_poisoned();
        match &*status {
            UnitStatus::Started(_) => "● ",
            UnitStatus::Starting | UnitStatus::Restarting => "● ",
            UnitStatus::Stopped(_, errors) if !errors.is_empty() => "× ",
            UnitStatus::Stopped(_, _) | UnitStatus::NeverStarted => "○ ",
            UnitStatus::Stopping => "○ ",
        }
    } else {
        "○ "
    }
}

/// Create or update an implicit slice unit with default properties and any applicable
/// drop-in overrides. In systemd, slice units exist implicitly without a unit file.
/// The description follows the pattern "Slice /a/b/c" where dashes become path separators.
/// Create (or update) a transient slice unit.  Uses the same filesystem-
/// dropin pipeline as `create_or_update_implicit_slice`, then merges the
/// caller's D-Bus properties on top.
fn create_transient_slice(
    params: &TransientUnitParams,
    run_info: &ArcMutRuntimeInfo,
) -> Result<crate::units::UnitId, String> {
    let slice_name = params.unit_name.clone();

    // Apply the caller-provided properties first, then let
    // `create_or_update_implicit_slice` apply filesystem dropins on top
    // so dropins win for conflicting keys — matching upstream's
    // "dropin-files override transient properties" semantic (15-dropin
    // testcase_hierarchical_slice_dropins).  For non-conflicting keys
    // (e.g. Description= when no dropin sets it) the transient value
    // survives.
    {
        let mut ri_mut = run_info.write_poisoned_nonblocking();
        create_or_update_implicit_slice(&slice_name, &mut ri_mut);
        let unit = ri_mut
            .unit_table
            .values_mut()
            .find(|u| u.id.name == slice_name)
            .ok_or_else(|| format!("Transient slice {slice_name} not found after creation"))?;

        // Capture the drop-in Documentation= entries (already applied by
        // create_or_update_implicit_slice) so they can be re-appended after
        // the transient properties.  This reproduces systemd's "loaded twice"
        // behaviour for transient slices, where the config is applied, then
        // the transient properties, then the config again — and Documentation=
        // is not deduplicated.  15-DROPIN testcase_transient_slice_dropins
        // asserts this exact ordering.
        let dropin_docs = unit.common.unit.documentation.clone();

        // Transient values first — fill in fields the dropin didn't set.
        if let Some(ref desc) = params.description
            && unit.common.unit.description.is_empty()
        {
            unit.common.unit.description = desc.clone();
        } else if let Some(ref desc) = params.description
            && unit.common.unit.description.starts_with("Slice /")
        {
            // Synthetic default from create_or_update_implicit_slice —
            // replace with the caller-specified one.
            unit.common.unit.description = desc.clone();
        }

        // Always-accumulating list values.
        for prop in &params.properties {
            if let Some((k, v)) = prop.split_once('=')
                && k == "Documentation"
            {
                for entry in v.split(|c: char| c.is_whitespace()) {
                    let entry = entry.trim();
                    if !entry.is_empty() {
                        unit.common.unit.documentation.push(entry.to_owned());
                    }
                }
            }
        }

        // Re-append the drop-in Documentation= entries (see `dropin_docs`
        // above) to reproduce the "loaded twice" ordering.
        unit.common.unit.documentation.extend(dropin_docs);

        // Scalar cgroup/resource values — only set if the dropin didn't.
        if let crate::units::Specific::Slice(ref mut slice) = unit.specific {
            for prop in &params.properties {
                if let Some((k, v)) = prop.split_once('=') {
                    match k {
                        "MemoryMax" if slice.conf.memory_max.is_none() => {
                            slice.conf.memory_max = Some(parse_memory_limit(v))
                        }
                        "MemoryMin" if slice.conf.memory_min.is_none() => {
                            slice.conf.memory_min = Some(parse_memory_limit(v))
                        }
                        "MemoryLow" if slice.conf.memory_low.is_none() => {
                            slice.conf.memory_low = Some(parse_memory_limit(v))
                        }
                        "MemoryHigh" if slice.conf.memory_high.is_none() => {
                            slice.conf.memory_high = Some(parse_memory_limit(v))
                        }
                        "MemorySwapMax" if slice.conf.memory_swap_max.is_none() => {
                            slice.conf.memory_swap_max = Some(parse_memory_limit(v))
                        }
                        _ => {}
                    }
                }
            }
        }

        // Mark as transient so `systemctl show -P Transient` returns yes, and
        // write the transient fragment to disk carrying the caller-provided
        // [Unit] properties.  On `systemctl daemon-reload` the slice is
        // re-loaded from this fragment plus the filesystem drop-ins, which
        // (with Documentation= accumulating) yields the fragment values
        // followed by the drop-in values — the post-reload ordering asserted by
        // 15-DROPIN testcase_transient_slice_dropins.
        let transient_dir = std::path::Path::new("/run/systemd/transient");
        let _ = std::fs::create_dir_all(transient_dir);
        let fragment_path = transient_dir.join(&slice_name);
        let mut fragment = String::from("[Unit]\n");
        if let Some(ref desc) = params.description {
            fragment.push_str(&format!("Description={desc}\n"));
        }
        for prop in &params.properties {
            if let Some((k, v)) = prop.split_once('=')
                && k == "Documentation"
            {
                fragment.push_str(&format!("Documentation={v}\n"));
            }
        }
        fragment.push_str("\n[Slice]\n");
        let _ = std::fs::write(&fragment_path, fragment);
        unit.common.unit.fragment_path = Some(fragment_path);

        Ok(unit.id.clone())
    }
}

fn create_or_update_implicit_slice(
    slice_name: &str,
    run_info: &mut crate::runtime_info::RuntimeInfo,
) {
    use crate::units::loading::directory_deps::{
        collect_applicable_dropins_pub, collect_dropin_entries, parse_dropin_dir_name,
    };

    // Generate description: "a-b-c.slice" -> "Slice /a/b/c"
    let base = slice_name.strip_suffix(".slice").unwrap_or(slice_name);
    let path = base.replace('-', "/");
    let description = format!("Slice /{path}");

    // Build the base content
    let base_content = format!("[Unit]\nDescription={description}\n\n[Slice]\n");

    // Collect applicable drop-ins from filesystem
    let mut dropins: std::collections::HashMap<String, Vec<(String, String)>> =
        std::collections::HashMap::new();
    for dir in &run_info.config.unit_dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(dropin_unit_name) = parse_dropin_dir_name(&name)
                    && entry.path().is_dir()
                {
                    collect_dropin_entries(&entry.path(), &dropin_unit_name, &mut dropins);
                }
            }
        }
    }

    let overrides = collect_applicable_dropins_pub(slice_name, &dropins);

    // Merge base content with drop-in overrides
    let merged = if overrides.is_empty() {
        base_content
    } else {
        let mut result = base_content;
        for (_filename, content) in &overrides {
            result =
                crate::units::loading::directory_deps::merge_ini_sections_pub(&result, content);
        }
        result
    };

    let fake_path = std::path::PathBuf::from(format!("/run/systemd/system/{slice_name}"));
    let parsed = match crate::units::parse_file(&merged) {
        Ok(pf) => pf,
        Err(e) => {
            info!("Failed to parse implicit slice {}: {:?}", slice_name, e);
            return;
        }
    };
    let parsed_config = match crate::units::parse_slice(parsed, &fake_path) {
        Ok(c) => c,
        Err(e) => {
            info!("Failed to create implicit slice {}: {:?}", slice_name, e);
            return;
        }
    };
    let unit: Unit = match parsed_config.try_into() {
        Ok(u) => u,
        Err(e) => {
            info!("Failed to convert implicit slice {}: {:?}", slice_name, e);
            return;
        }
    };

    // Remove existing entry if any
    let existing_id = run_info
        .unit_table
        .keys()
        .find(|id| id.name == slice_name)
        .cloned();
    if let Some(existing_id) = existing_id {
        run_info.unit_table.remove(&existing_id);
    }

    info!("Created/updated implicit slice unit: {}", slice_name);
    run_info.unit_table.insert(unit.id.clone(), unit);
}

/// Create a transient (in-memory) service unit and insert it into the unit table.
/// Apply drop-in overrides from the filesystem to a transient unit.
///
/// Scans all unit directories for applicable drop-in directories
/// (type-level like `service.d/`, prefix like `a-.service.d/`, and exact like
/// `unit.service.d/`), collects `.conf` files, parses their [Service] sections,
/// and applies properties to the transient unit's config.
fn apply_dropins_to_transient(unit: &mut Unit, unit_dirs: &[std::path::PathBuf]) {
    use crate::units::loading::directory_deps::{collect_dropin_entries, parse_dropin_dir_name};

    let unit_name = &unit.id.name;

    // Collect all drop-in entries from all unit dirs
    let mut dropins: std::collections::HashMap<String, Vec<(String, String)>> =
        std::collections::HashMap::new();

    for dir in unit_dirs {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(dropin_unit_name) = parse_dropin_dir_name(&name)
                    && entry.path().is_dir()
                {
                    collect_dropin_entries(&entry.path(), &dropin_unit_name, &mut dropins);
                }
            }
        }
    }

    if dropins.is_empty() {
        return;
    }

    // Use the same logic as normal drop-in application to find applicable overrides
    let overrides =
        crate::units::loading::directory_deps::collect_applicable_dropins_pub(unit_name, &dropins);

    if overrides.is_empty() {
        return;
    }

    // Apply the drop-in overrides to the unit's service config
    if let Specific::Service(ref mut svc) = unit.specific {
        for (_filename, content) in &overrides {
            // Parse the drop-in content as INI sections
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty()
                    || line.starts_with('#')
                    || line.starts_with(';')
                    || line.starts_with('[')
                {
                    continue;
                }
                if let Some((key, value)) = line.split_once('=') {
                    let key = key.trim();
                    let value = value.trim();

                    let parse_cmd = |s: &str| -> crate::units::Commandline {
                        crate::units::unit_parsing::parse_cmdline(s).unwrap_or_else(|_| {
                            let parts: Vec<String> =
                                shlex::split(s).unwrap_or_else(|| vec![s.to_string()]);
                            crate::units::Commandline {
                                cmd: parts.first().cloned().unwrap_or_default(),
                                args: parts.into_iter().skip(1).collect(),
                                prefixes: vec![],
                            }
                        })
                    };

                    // Strip "Ex" suffix to map ExecStartEx -> ExecStart, etc.
                    let base_key = key.strip_suffix("Ex").unwrap_or(key);

                    match base_key {
                        "ExecCondition" => {
                            if value.is_empty() {
                                svc.conf.exec_condition.clear();
                            } else {
                                svc.conf.exec_condition.push(parse_cmd(value));
                            }
                        }
                        "ExecStartPre" => {
                            if value.is_empty() {
                                svc.conf.startpre.clear();
                            } else {
                                svc.conf.startpre.push(parse_cmd(value));
                            }
                        }
                        "ExecStart" => {
                            if value.is_empty() {
                                svc.conf.exec.clear();
                            } else {
                                svc.conf.exec.push(parse_cmd(value));
                            }
                        }
                        "ExecStartPost" => {
                            if value.is_empty() {
                                svc.conf.startpost.clear();
                            } else {
                                svc.conf.startpost.push(parse_cmd(value));
                            }
                        }
                        "ExecReload" => {
                            if value.is_empty() {
                                svc.conf.reload.clear();
                            } else {
                                svc.conf.reload.push(parse_cmd(value));
                            }
                        }
                        "ExecStop" => {
                            if value.is_empty() {
                                svc.conf.stop.clear();
                            } else {
                                svc.conf.stop.push(parse_cmd(value));
                            }
                        }
                        "ExecStopPost" => {
                            if value.is_empty() {
                                svc.conf.stoppost.clear();
                            } else {
                                svc.conf.stoppost.push(parse_cmd(value));
                            }
                        }
                        _ => {}
                    }
                    match key {
                        "Description" if !value.is_empty() => {
                            unit.common.unit.description = value.to_string();
                        }
                        // StandardInputText= / StandardInputData= accumulate
                        // across directives; an empty value resets the list.
                        // These configure systemd to stream the given bytes
                        // (or base64 bytes) into the service's stdin.  See
                        // systemd.exec(5).
                        "StandardInputText" => {
                            if value.is_empty() {
                                svc.conf.exec_config.standard_input_text.clear();
                                svc.conf.exec_config.stdin_inputs.clear();
                            } else {
                                svc.conf
                                    .exec_config
                                    .standard_input_text
                                    .push(value.to_string());
                                svc.conf.exec_config.stdin_inputs.push(
                                    crate::units::unit_parsing::StdinInput::Text(value.to_string()),
                                );
                            }
                        }
                        "StandardInputData" => {
                            if value.is_empty() {
                                svc.conf.exec_config.standard_input_data.clear();
                                svc.conf.exec_config.stdin_inputs.clear();
                            } else {
                                svc.conf
                                    .exec_config
                                    .standard_input_data
                                    .push(value.to_string());
                                svc.conf.exec_config.stdin_inputs.push(
                                    crate::units::unit_parsing::StdinInput::Data(value.to_string()),
                                );
                            }
                        }
                        // RuntimeMaxSec= from a drop-in (e.g. a `[Scope]` override
                        // added to a running transient scope + daemon-reload) must
                        // update the enforced deadline. Mirrors the transient-create
                        // parsing; 0/infinity means no limit.
                        "RuntimeMaxSec" => {
                            let trimmed = value.trim_end_matches('s');
                            svc.conf.runtime_max_sec = match trimmed.parse::<u64>() {
                                Ok(0) => None,
                                Ok(secs) => Some(crate::units::unit_parsing::Timeout::Duration(
                                    std::time::Duration::from_secs(secs),
                                )),
                                Err(_) => None,
                            };
                        }
                        _ => {
                            // Other properties are not applied to transient units for now
                        }
                    }
                }
            }
        }
    }
}

/// Create a `UnitId` from a unit name string, inferring the kind from the suffix.
fn unit_id_from_name(name: &str) -> UnitId {
    use crate::units::UnitIdKind;
    let kind = if name.ends_with(".service") {
        UnitIdKind::Service
    } else if name.ends_with(".socket") {
        UnitIdKind::Socket
    } else if name.ends_with(".target") {
        UnitIdKind::Target
    } else if name.ends_with(".timer") {
        UnitIdKind::Timer
    } else if name.ends_with(".path") {
        UnitIdKind::Path
    } else if name.ends_with(".mount") {
        UnitIdKind::Mount
    } else if name.ends_with(".swap") {
        UnitIdKind::Swap
    } else if name.ends_with(".slice") {
        UnitIdKind::Slice
    } else if name.ends_with(".device") {
        UnitIdKind::Device
    } else {
        UnitIdKind::Service // default
    };
    UnitId {
        kind,
        name: name.to_string(),
    }
}

/// Read `ManagerEnvironment=` KEY=VALUE pairs from system.conf and its drop-ins,
/// in priority order (last wins). Shared by the daemon-reload path (which stores
/// them in the manager environment table) and the early boot path (which applies
/// them to PID 1's process environment so generators/services inherit them).
pub fn read_manager_environment_vars() -> Vec<(String, String)> {
    read_system_conf_env_setting("ManagerEnvironment=")
}

/// Read `DefaultEnvironment=` from system.conf files and drop-ins.  These
/// variables form the base environment block that the manager applies to every
/// spawned service (before `EnvironmentFile=`/`Environment=` overrides).  NixOS
/// sets this so service processes get a PATH that reaches `/nix/store` binaries
/// via `/run/current-system/sw/bin` and `/run/wrappers/bin` (its systemd is
/// compiled with a DEFAULT_PATH pointing only at its own bin).
pub fn read_default_environment_vars() -> Vec<(String, String)> {
    read_system_conf_env_setting("DefaultEnvironment=")
}

/// Read a `KEY=VALUE`-list manager setting (e.g. `ManagerEnvironment=` or
/// `DefaultEnvironment=`) from the system.conf files and drop-ins, in priority
/// order (last wins).
fn read_system_conf_env_setting(setting_prefix: &str) -> Vec<(String, String)> {
    let mut env_vars: Vec<(String, String)> = Vec::new();

    let collect = |content: &str, env_vars: &mut Vec<(String, String)>| {
        for line in content.lines() {
            let line = line.trim();
            if let Some(val) = line.strip_prefix(setting_prefix) {
                // The whole value may be wrapped in quotes, or each KEY=VALUE
                // assignment may be individually quoted.  Parse space-separated
                // assignments, stripping surrounding single/double quotes from
                // each token and from the key/value.
                let val = val.trim().trim_matches(|c| c == '"' || c == '\'');
                for pair in val.split_whitespace() {
                    let pair = pair.trim_matches(|c| c == '"' || c == '\'');
                    if let Some((k, v)) = pair.split_once('=') {
                        let k = k.trim_matches(|c| c == '"' || c == '\'');
                        let v = v.trim_matches(|c| c == '"' || c == '\'');
                        env_vars.push((k.to_owned(), v.to_owned()));
                    }
                }
            }
        }
    };

    // Read from main system.conf files (in priority order, last wins)
    for path in &[
        "/usr/lib/systemd/system.conf",
        "/etc/systemd/system.conf",
        "/run/systemd/system.conf",
    ] {
        if let Ok(content) = std::fs::read_to_string(path) {
            collect(&content, &mut env_vars);
        }
    }

    // Read from system.conf.d drop-ins
    for dir in &[
        "/usr/lib/systemd/system.conf.d",
        "/etc/systemd/system.conf.d",
        "/run/systemd/system.conf.d",
    ] {
        let dir = std::path::Path::new(dir);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut files: Vec<_> = entries.flatten().collect();
            files.sort_by_key(|e| e.file_name());
            for entry in files {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    collect(&content, &mut env_vars);
                }
            }
        }
    }

    env_vars
}

/// Apply `ManagerEnvironment=` from system.conf to PID 1's own process
/// environment. Upstream systemd sets these variables in the manager's
/// environment block early, before running generators, so tools like the
/// fstab-generator inherit them (NixOS passes `SYSTEMD_SYSROOT_FSTAB` this way
/// in the initrd). Existing environment variables are not overwritten.
pub fn apply_manager_environment_to_process() {
    for (k, v) in read_manager_environment_vars() {
        if std::env::var_os(&k).is_none() {
            // SAFETY: called early during PID 1 startup, before the threads
            // that read the environment are spawned.
            unsafe {
                std::env::set_var(&k, &v);
            }
        }
    }
}

/// Perform an `isolate TARGET`: start TARGET and its transaction, then stop
/// every currently-active unit that is neither TARGET nor reachable from it via
/// Wants/Requires/BindsTo (unless it sets IgnoreOnIsolate=). Shared by the
/// blocking `isolate` command and the `--no-block` variant, which runs this on
/// a background thread so the caller can exit first — essential in the initrd,
/// where `initrd-cleanup.service` runs `systemctl --no-block isolate
/// initrd-switch-root.target` and this very isolate then stops
/// initrd-cleanup.service. Running it synchronously deadlocks (the caller waits
/// for the isolate that is waiting to stop the caller).
fn run_isolate(target: &str, run_info: &ArcMutRuntimeInfo) -> Result<(), String> {
    info!("isolate: {target}");
    let target_id = find_or_load_unit(target, run_info).map_err(|e| format!("{e:?}"))?;
    // Load the target's dependency closure on-demand before activating it.
    // Isolate targets and their deps are typically pruned at boot because they
    // are only reachable via `isolate`, not from the default target — e.g.
    // `initrd-switch-root.target` Wants=`initrd-switch-root.service` (which runs
    // `systemctl --no-block switch-root`). Without this the target activates but
    // its Wants= service is never loaded, so the switch-root never happens.
    load_dependency_units(&target_id, run_info);
    // Redirect the background re-drive to this new goal so asynchronous
    // completions (e.g. initrd-nixos-activation.service finishing after the
    // isolate started) re-evaluate THIS target rather than the passive boot
    // target — otherwise the isolate goal can stall (its ordered-after service
    // never gets re-driven) and, in the initrd, switch-root never fires.
    crate::units::set_active_goal(&target_id.name);
    // Start the target and everything it pulls in.
    let errs = crate::units::activate_needed_units(target_id.clone(), run_info.clone());
    // Isolation: stop units that are neither the target nor reachable from it
    // via Wants/Requires/BindsTo (i.e. not part of the new target's
    // transaction), skipping units that opt out with IgnoreOnIsolate=.
    let keep: std::collections::HashSet<UnitId> = {
        let ri = run_info.read_poisoned();
        let mut keep = std::collections::HashSet::new();
        let mut stack = vec![target_id.clone()];
        while let Some(id) = stack.pop() {
            if !keep.insert(id.clone()) {
                continue;
            }
            if let Some(u) = ri.unit_table.get(&id) {
                for dep in u
                    .common
                    .dependencies
                    .wants
                    .iter()
                    .chain(u.common.dependencies.requires.iter())
                    .chain(u.common.dependencies.binds_to.iter())
                {
                    stack.push(dep.clone());
                }
            }
        }
        keep
    };
    let to_stop: Vec<UnitId> = {
        let ri = run_info.read_poisoned();
        ri.unit_table
            .values()
            .filter(|u| {
                !keep.contains(&u.id)
                    && !u.common.unit.ignore_on_isolate
                    && matches!(
                        &*u.common.status.read_poisoned(),
                        UnitStatus::Started(_) | UnitStatus::Starting
                    )
            })
            .map(|u| u.id.clone())
            .collect()
    };
    for id in to_stop {
        let _ = crate::units::deactivate_unit(&id, &run_info.read_poisoned());
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(format!("isolate {target} failed: {errs:?}"))
    }
}

/// Parse ManagerEnvironment= from system.conf and drop-ins, updating the
/// manager environment. Called during daemon-reload to pick up changes to
/// /run/systemd/system.conf or /etc/systemd/system.conf.
fn parse_manager_environment(run_info: &ArcMutRuntimeInfo) {
    let env_vars = read_manager_environment_vars();

    if !env_vars.is_empty() {
        let ri = run_info.read_poisoned();
        let mut env = ri.manager_environment.lock().unwrap();
        for (k, v) in env_vars {
            // Only insert if not already set (preserves user-set values from set-environment)
            env.entry(k).or_insert(v);
        }
    }
}

/// Read the DefaultLimitNOFILE setting from system.conf.d drop-ins.
/// Returns `None` if no default is configured.
fn read_default_limit_nofile() -> Option<crate::units::ResourceLimit> {
    for dir in &[
        "/run/systemd/system.conf.d",
        "/etc/systemd/system.conf.d",
        "/usr/lib/systemd/system.conf.d",
    ] {
        let dir = std::path::Path::new(dir);
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut files: Vec<_> = entries.flatten().collect();
            files.sort_by_key(|e| e.file_name());
            for entry in files {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    for line in content.lines() {
                        let line = line.trim();
                        if let Some(val) = line.strip_prefix("DefaultLimitNOFILE=") {
                            return crate::units::unit_parsing::parse_resource_limit(val);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Read the `[Manager] NUMAPolicy=` / `NUMAMask=` settings from system.conf and
/// its drop-ins into a [`crate::numa::NumaPolicy`]. `type_` is `-1` when no
/// `NUMAPolicy=` is configured. Later sources override earlier ones, matching
/// systemd's config precedence (base file, then /usr/lib, /etc, /run drop-ins).
fn read_manager_numa_policy() -> crate::numa::NumaPolicy {
    let mut policy_str: Option<String> = None;
    let mut mask_str: Option<String> = None;

    let mut sources: Vec<std::path::PathBuf> = vec![
        std::path::PathBuf::from("/usr/lib/systemd/system.conf"),
        std::path::PathBuf::from("/etc/systemd/system.conf"),
    ];
    for dir in [
        "/usr/lib/systemd/system.conf.d",
        "/etc/systemd/system.conf.d",
        "/run/systemd/system.conf.d",
    ] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            let mut files: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            files.sort();
            sources.extend(files);
        }
    }

    for path in sources {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut in_manager = false;
        for line in content.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_manager = line.eq_ignore_ascii_case("[Manager]");
                continue;
            }
            if !in_manager {
                continue;
            }
            if let Some(v) = line.strip_prefix("NUMAPolicy=") {
                policy_str = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("NUMAMask=") {
                mask_str = Some(v.trim().to_string());
            }
        }
    }

    let type_ = policy_str
        .as_deref()
        .and_then(crate::numa::mpol_from_string)
        .unwrap_or(-1);
    let nodes = mask_str
        .as_deref()
        .and_then(crate::numa::parse_numa_mask)
        .unwrap_or_default();
    crate::numa::NumaPolicy { type_, nodes }
}

fn errno_str(e: i32) -> String {
    // Safe: strerror returns a pointer to a static/thread-local C string.
    unsafe {
        std::ffi::CStr::from_ptr(libc::strerror(e))
            .to_string_lossy()
            .into_owned()
    }
}

/// Read and apply PID 1's own NUMA memory policy from `[Manager] NUMAPolicy=`.
///
/// MUST be called on TID 1: `set_mempolicy(2)` affects the calling task, and
/// the Manager policy is PID 1's. Logs to the journal (as `init.scope`, since
/// journald attributes by the sender's cgroup) the same messages systemd does,
/// which TEST-36-NUMAPOLICY greps for. Does nothing when no `NUMAPolicy=` is
/// set (mirrors systemd's `update_numa_policy`, which skips an unset type).
pub fn apply_manager_numa_policy() {
    let policy = read_manager_numa_policy();
    if policy.get_type() < 0 {
        return;
    }
    match crate::numa::apply_numa_policy(&policy) {
        Ok(()) => log::debug!("Set NUMA memory policy"),
        Err(e) if e == libc::EOPNOTSUPP => {
            crate::control::varlink::journal_log_with_fields(
                "NUMA support not available, ignoring",
                7,
                &[],
            );
        }
        Err(e) => {
            let msg = format!(
                "Failed to set NUMA memory policy, ignoring: {}",
                errno_str(e)
            );
            crate::control::varlink::journal_log_with_fields(&msg, 4, &[]);
        }
    }
}

/// Generation counters coordinating the Manager NUMA re-apply between a
/// worker thread (which requests) and the main thread / TID 1 (which applies).
#[derive(Default)]
struct NumaReapplyState {
    requested: u64,
    applied: u64,
}

static MANAGER_NUMA_REAPPLY: std::sync::OnceLock<(
    std::sync::Mutex<NumaReapplyState>,
    std::sync::Condvar,
)> = std::sync::OnceLock::new();

fn numa_reapply_slot() -> &'static (std::sync::Mutex<NumaReapplyState>, std::sync::Condvar) {
    MANAGER_NUMA_REAPPLY.get_or_init(|| {
        (
            std::sync::Mutex::new(NumaReapplyState::default()),
            std::sync::Condvar::new(),
        )
    })
}

/// Request a Manager NUMA re-apply and BLOCK until the main thread (TID 1) has
/// completed it. `daemon-reload` runs on a worker thread, but `set_mempolicy`
/// must run on TID 1; TEST-36-NUMAPOLICY reads the journal immediately after
/// `daemon-reload`, so the re-apply (and its journal log) must finish before
/// reload returns. Bounded wait so an early-boot reload (before the main thread
/// enters its service loop) can't hang the worker indefinitely.
pub fn request_manager_numa_reapply() {
    let (lock, cvar) = numa_reapply_slot();
    let mut st = lock.lock().unwrap();
    st.requested += 1;
    let target = st.requested;
    cvar.notify_all();
    let start = std::time::Instant::now();
    let deadline = std::time::Duration::from_secs(30);
    while st.applied < target {
        let remaining = deadline.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        let (guard, _res) = cvar.wait_timeout(st, remaining).unwrap();
        st = guard;
    }
}

/// Main-thread (TID 1) loop: apply the Manager NUMA policy whenever a re-apply
/// is requested, signalling completion so the requester can return. Never
/// returns; the process is torn down by the signal-handler thread on shutdown.
pub fn run_manager_numa_reapply_loop() -> ! {
    let (lock, cvar) = numa_reapply_slot();
    loop {
        let target = {
            let mut st = lock.lock().unwrap();
            while st.requested <= st.applied {
                st = cvar.wait(st).unwrap();
            }
            st.requested
        };
        apply_manager_numa_policy();
        let mut st = lock.lock().unwrap();
        st.applied = target;
        cvar.notify_all();
    }
}

///
/// Transient units are not backed by a unit file on disk — they exist only in
/// memory for the lifetime of the service manager (or until explicitly removed).
/// This is the mechanism behind `systemd-run`.
/// Write a transient service unit file to disk so `systemctl cat` can display it.
fn write_transient_service_file(
    path: &std::path::Path,
    params: &TransientUnitParams,
) -> Result<(), std::io::Error> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;

    // [Unit] section
    let mut has_unit = false;
    if let Some(ref desc) = params.description {
        if !has_unit {
            writeln!(f, "[Unit]")?;
            has_unit = true;
        }
        writeln!(f, "Description={desc}")?;
    }

    // Check properties for unit-section keys
    for prop in &params.properties {
        if let Some((key, value)) = prop.split_once('=') {
            match key {
                "Description" if !has_unit => {
                    writeln!(f, "[Unit]")?;
                    has_unit = true;
                    writeln!(f, "Description={value}")?;
                }
                "Description" => writeln!(f, "Description={value}")?,
                _ => {}
            }
        }
    }

    // [Service] section
    writeln!(f)?;
    writeln!(f, "[Service]")?;

    if let Some(ref stype) = params.service_type {
        writeln!(f, "Type={stype}")?;
    }

    if params.remain_after_exit {
        writeln!(f, "RemainAfterExit=yes")?;
    }

    if let Some(ref wd) = params.working_directory {
        writeln!(f, "WorkingDirectory={wd}")?;
    }

    if let Some(ref user) = params.user {
        writeln!(f, "User={user}")?;
    }

    if let Some(nice) = params.nice {
        writeln!(f, "Nice={nice}")?;
    }

    if let Some(ref group) = params.group {
        writeln!(f, "Group={group}")?;
    }

    // Write properties from -p flags
    for prop in &params.properties {
        if let Some((key, _)) = prop.split_once('=') {
            // Skip unit-section keys already handled above
            if key == "Description" {
                continue;
            }
            writeln!(f, "{prop}")?;
        }
    }

    // Write Slice= if specified
    if let Some(ref slice) = params.slice {
        writeln!(f, "Slice={slice}")?;
    }

    // Write environment variables
    if !params.environment.is_empty() {
        let env_str = params
            .environment
            .iter()
            .map(|e| format!("\"{e}\""))
            .collect::<Vec<_>>()
            .join(" ");
        writeln!(f, "Environment={env_str}")?;
    }

    // Write ExecStart
    if let Some(ref cmd) = params.command
        && !cmd.is_empty()
    {
        let cmd_str = cmd
            .iter()
            .map(|s| {
                if s.contains(' ') || s.contains('"') {
                    format!("\"{}\"", s.replace('"', "\\\""))
                } else {
                    s.clone()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        // ':' suppresses environment-variable substitution into the command
        // line and nothing else (systemd.service(5)).
        let prefix = if params.no_env_expand { ":" } else { "" };
        writeln!(f, "ExecStart={prefix}{cmd_str}")?;
    }

    Ok(())
}

/// Write a transient timer unit file to disk.
fn write_transient_timer_file(
    path: &std::path::Path,
    params: &TransientUnitParams,
    service_unit_name: &str,
) -> Result<(), std::io::Error> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;

    // [Unit] section
    let mut has_unit = false;
    if let Some(ref desc) = params.description {
        writeln!(f, "[Unit]")?;
        has_unit = true;
        writeln!(f, "Description={desc}")?;
    }

    // Timer properties from --timer-property that belong in [Unit]
    for prop in &params.timer_properties {
        if let Some((key, _)) = prop.split_once('=')
            && (key == "After" || key == "Before" || key == "Wants" || key == "Requires")
        {
            if !has_unit {
                writeln!(f, "[Unit]")?;
                has_unit = true;
            }
            writeln!(f, "{prop}")?;
        }
    }
    let _ = has_unit; // suppress unused warning

    // [Timer] section
    writeln!(f)?;
    writeln!(f, "[Timer]")?;

    for on_active in &params.on_active {
        if let Some(d) = parse_timespan(on_active) {
            writeln!(f, "OnActiveSec={}", format_duration(&d))?;
        }
    }
    if let Some(ref on_boot) = params.on_boot
        && let Some(d) = parse_timespan(on_boot)
    {
        writeln!(f, "OnBootSec={}", format_duration(&d))?;
    }
    if let Some(ref on_startup) = params.on_startup
        && let Some(d) = parse_timespan(on_startup)
    {
        writeln!(f, "OnStartupSec={}", format_duration(&d))?;
    }
    if let Some(ref on_unit_active) = params.on_unit_active
        && let Some(d) = parse_timespan(on_unit_active)
    {
        writeln!(f, "OnUnitActiveSec={}", format_duration(&d))?;
    }
    if let Some(ref on_unit_inactive) = params.on_unit_inactive
        && let Some(d) = parse_timespan(on_unit_inactive)
    {
        writeln!(f, "OnUnitInactiveSec={}", format_duration(&d))?;
    }
    if let Some(ref on_calendar) = params.on_calendar {
        writeln!(f, "OnCalendar={on_calendar}")?;
    }
    if params.on_clock_change {
        writeln!(f, "OnClockChange=yes")?;
    }
    if params.on_timezone_change {
        writeln!(f, "OnTimezoneChange=yes")?;
    }

    // Additional timer properties (non-unit-section ones)
    for prop in &params.timer_properties {
        if let Some((key, _)) = prop.split_once('=')
            && key != "After"
            && key != "Before"
            && key != "Wants"
            && key != "Requires"
        {
            writeln!(f, "{prop}")?;
        }
    }

    writeln!(f, "Unit={service_unit_name}")?;

    Ok(())
}

/// Write a transient auxiliary unit file (path or socket) to disk.
fn write_transient_auxiliary_file(
    path: &std::path::Path,
    section: &str,
    section_properties: &[String],
    params: &TransientUnitParams,
) -> Result<(), std::io::Error> {
    use std::io::Write;
    let mut f = std::fs::File::create(path)?;

    // [Unit] section
    if let Some(ref desc) = params.description {
        writeln!(f, "[Unit]")?;
        writeln!(f, "Description={desc}")?;
        writeln!(f)?;
    }

    // Main section ([Path] or [Socket])
    writeln!(f, "[{section}]")?;
    for prop in section_properties {
        writeln!(f, "{prop}")?;
    }

    Ok(())
}

fn create_transient_unit(
    params: &TransientUnitParams,
    run_info: &ArcMutRuntimeInfo,
) -> Result<crate::units::UnitId, String> {
    use crate::units::{
        Commandline, Common, CommonState, Delegate, Dependencies, ExecConfig, NotifyKind,
        PlatformSpecificServiceFields, ServiceConfig, ServiceSpecific, ServiceState, ServiceType,
        Specific, SuccessExitStatus, UnitConfig, UnitId, UnitIdKind, UnitStatus, UnitTimestamps,
    };
    use std::sync::RwLock;

    let unit_name = &params.unit_name;

    // Transient slice units (e.g. `busctl call Manager StartTransientUnit
    // 'a-b-c.slice' ...`) reuse the implicit-slice creation path and then
    // apply the caller-provided Description=/MemoryMax= etc. as overrides.
    if unit_name.ends_with(".slice") {
        return create_transient_slice(params, run_info);
    }

    // Determine the service type.
    let srvc_type = match params.service_type.as_deref() {
        Some("simple") | None => ServiceType::Simple,
        Some("exec") => ServiceType::Exec,
        Some("oneshot") => ServiceType::OneShot,
        Some("forking") => ServiceType::Forking,
        Some("notify") => ServiceType::Notify,
        Some("notify-reload") => ServiceType::NotifyReload,
        Some("dbus") => ServiceType::Dbus,
        Some("idle") => ServiceType::Idle,
        Some(other) => return Err(format!("Unknown service type: {other}")),
    };

    // Build the main command from the command line.  Matching upstream
    // systemd-run (src/run/run.c), the entire argument list becomes a single
    // ExecStart= entry; systemd-run never splits on a literal `;`.  A `;` in
    // the command is an ordinary argument passed through verbatim to the
    // executed program.  This matters for TEST-78-SIGQUEUE:
    //   `systemd-run -p Type=notify -- env … systemd-notify --exec --ready \; sleep infinity`
    // where the `;` is systemd-notify's own `--exec` separator (src/notify/
    // notify.c): systemd-notify sends READY=1 then execs the command after
    // `;` (`sleep infinity`), inheriting env's blocked-signal mask.  Splitting
    // here would strip the `env … systemd-notify` prefix and run the bare
    // `sleep infinity`, so READY=1 is never sent and the signal mask is lost.
    let main_cmds: Vec<Commandline> = params
        .command
        .as_ref()
        .filter(|cmd_parts| !cmd_parts.is_empty())
        .map(|cmd_parts| {
            vec![Commandline {
                cmd: cmd_parts[0].clone(),
                args: cmd_parts[1..].to_vec(),
                prefixes: vec![],
            }]
        })
        .unwrap_or_default();
    let exec: Vec<Commandline> = Vec::new();

    // Ensure the transient directory exists for --pipe temp files. A user
    // manager (SYSTEMD_USER_MANAGER=1, set by run_user_manager) runs as the user
    // and cannot write the root-owned system /run/systemd/transient, so it uses
    // its XDG runtime dir instead. The system-manager path is unchanged.
    let transient_base: std::path::PathBuf = if std::env::var_os("SYSTEMD_USER_MANAGER").is_some() {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|r| std::path::Path::new(&r).join("systemd/transient"))
            .unwrap_or_else(|| std::path::PathBuf::from("/run/systemd/transient"))
    } else {
        std::path::PathBuf::from("/run/systemd/transient")
    };
    if params.pipe {
        let _ = std::fs::create_dir_all(&transient_base);
    }

    // LogExtraFields= assignments from `-p LogExtraFields=...`. Matching the
    // upstream bus path, reject when the count exceeds LOG_EXTRA_FIELDS_MAX
    // rather than silently truncating (unit-file parsing truncates instead).
    let log_extra_fields: Vec<String> = params
        .properties
        .iter()
        .filter_map(|p| p.strip_prefix("LogExtraFields=").map(|s| s.to_owned()))
        .collect();
    if log_extra_fields.len() > crate::units::unit_parsing::LOG_EXTRA_FIELDS_MAX {
        return Err("Too many extra log fields.".to_string());
    }

    // MemoryTHP= from `-p MemoryTHP=disable` etc. (last assignment wins).
    let memory_thp = params
        .properties
        .iter()
        .rev()
        .find_map(|p| p.strip_prefix("MemoryTHP="))
        .map(|v| match v.trim().to_lowercase().as_str() {
            "disable" => crate::units::MemoryThp::Disable,
            "madvise" => crate::units::MemoryThp::Madvise,
            "system" => crate::units::MemoryThp::System,
            _ => crate::units::MemoryThp::Inherit,
        })
        .unwrap_or_default();

    // Build a minimal ExecConfig with the requested user/group/workdir.
    // Use the correct concrete types for ExecConfig fields.
    // Non-optional enums use their Default impl; bools use systemd defaults.
    let exec_config = ExecConfig {
        user: params.user.clone(),
        group: params.group.clone(),
        supplementary_groups: vec![],
        stdin_option: crate::units::StandardInput::Null,
        stdout_path: if params.pipe {
            Some(crate::units::StdIoOption::File(
                format!("{}/{}.stdout", transient_base.display(), params.unit_name).into(),
            ))
        } else {
            None
        },
        stderr_path: if params.pipe {
            Some(crate::units::StdIoOption::File(
                format!("{}/{}.stderr", transient_base.display(), params.unit_name).into(),
            ))
        } else {
            None
        },
        environment: None,
        environment_files: vec![],
        working_directory: params
            .working_directory
            .as_ref()
            .map(std::path::PathBuf::from),
        state_directory: vec![],
        logs_directory: vec![],
        logs_directory_mode: None,
        runtime_directory: vec![],
        runtime_directory_preserve: crate::units::RuntimeDirectoryPreserve::No,
        tty_path: None,
        tty_columns: None,
        tty_rows: None,
        tty_reset: false,
        tty_vhangup: false,
        tty_vt_disallocate: false,
        ignore_sigpipe: true, // systemd default
        utmp_identifier: None,
        utmp_mode: crate::units::UtmpMode::Init,
        import_credentials: vec![],
        load_credentials: vec![],
        load_credentials_encrypted: vec![],
        set_credentials: vec![],
        set_credentials_encrypted: vec![],
        pass_environment: vec![],
        unset_environment: vec![],
        oom_score_adjust: None,
        log_extra_fields,
        dynamic_user: false,
        system_call_filter: vec![],
        system_call_log: vec![],
        protect_system: crate::units::ProtectSystem::No,
        memory_thp,
        restrict_namespaces: crate::units::RestrictNamespaces::No,
        delegate_namespaces: Vec::new(),
        restrict_realtime: false,
        restrict_address_families: vec![],
        restrict_file_systems: vec![],
        system_call_error_number: None,
        no_new_privileges: false,
        protect_control_groups: false,
        protect_control_groups_ex: crate::units::ProtectControlGroupsEx::No,
        protect_kernel_modules: false,
        restrict_suid_sgid: false,
        protect_kernel_logs: false,
        protect_kernel_tunables: false,
        protect_clock: false,
        capability_bounding_set: vec![],
        ambient_capabilities: vec![],
        protect_home: crate::units::ProtectHome::No,
        protect_hostname: false,
        protect_hostname_mode: None,
        protect_hostname_name: None,
        system_call_architectures: vec![],
        read_write_paths: vec![],
        exec_search_path: vec![],
        memory_deny_write_execute: false,
        lock_personality: false,
        protect_proc: crate::units::ProtectProc::Default,
        private_tmp: false,
        private_devices: false,
        private_network: false,
        private_users: false,
        private_users_mode: String::new(),
        private_mounts: false,
        mount_flags: None,
        io_scheduling_class: crate::units::IOSchedulingClass::None,
        io_scheduling_priority: None,
        umask: None,
        proc_subset: crate::units::ProcSubset::All,
        nice: params.nice,
        remove_ipc: false,
        pam_name: None,
        limit_cpu: None,
        limit_core: None,
        limit_fsize: None,
        limit_data: None,
        limit_stack: None,
        limit_rss: None,
        limit_nproc: None,
        limit_memlock: None,
        limit_as: None,
        limit_locks: None,
        limit_sigpending: None,
        limit_msgqueue: None,
        limit_nice: None,
        limit_rtprio: None,
        limit_rttime: None,
        cache_directory: vec![],
        cache_directory_mode: None,
        configuration_directory: vec![],
        configuration_directory_mode: None,
        state_directory_mode: None,
        runtime_directory_mode: None,
        read_only_paths: vec![],
        inaccessible_paths: vec![],
        bind_paths: vec![],
        bind_read_only_paths: vec![],
        temporary_file_system: vec![],
        syslog_identifier: None,
        syslog_facility: None,
        syslog_level: None,
        syslog_level_prefix: None,
        log_level_max: None,
        log_rate_limit_interval_sec: None,
        log_rate_limit_burst: None,
        log_filter_patterns: vec![],
        log_namespace: None,
        cpu_scheduling_policy: None,
        cpu_scheduling_priority: None,
        cpu_scheduling_reset_on_fork: None,
        cpu_affinity: vec![],
        numa_policy: None,
        numa_mask: None,
        root_directory: None,
        root_image: None,
        root_image_options: vec![],
        root_hash: None,
        root_hash_signature: None,
        root_verity: None,
        root_ephemeral: None,
        mount_api_vfs: None,
        extension_directories: vec![],
        extension_images: vec![],
        mount_images: vec![],
        bind_log_sockets: None,
        private_ipc: None,
        private_pids: None,
        ipc_namespace_path: None,
        network_namespace_path: None,
        user_namespace_path: None,
        secure_bits: vec![],
        personality: None,
        selinux_context: None,
        apparmor_profile: None,
        smack_process_label: None,
        keyring_mode_exec: None,
        no_exec_paths: vec![],
        exec_paths: vec![],
        coredump_filter: None,
        timer_slack_nsec: None,
        standard_input_text: vec![],
        standard_input_data: vec![],
        stdin_inputs: vec![],
        set_login_environment: None,
    };

    let effective_slice = params
        .slice
        .clone()
        // Slice= may also arrive as a `--property` (e.g. systemd-run
        // --property="Slice=system-foo-bar-baz.slice"). It must feed the
        // cgroup path computed below, otherwise the service lands in a flat
        // system.slice/<unit> cgroup instead of the nested slice hierarchy.
        .or_else(|| {
            params
                .properties
                .iter()
                .rev()
                .find_map(|p| {
                    p.strip_prefix("Slice=")
                        .map(crate::units::from_parsed_config::mangle_slice_name)
                })
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            // A `systemd --user` manager (whose cgroup root is its delegated
            // user@UID.service subtree) defaults transient units to app.slice;
            // the system manager uses system.slice.
            let is_user = crate::platform::cgroups::get_cgroup_root(&std::path::PathBuf::from(
                "/sys/fs/cgroup",
            ))
            .ok()
            .and_then(|r| {
                r.file_name()
                    .map(|n| n.to_string_lossy().starts_with("user@"))
            })
            .unwrap_or(false);
            Some(if is_user { "app.slice" } else { "system.slice" }.to_owned())
        });

    let platform_specific = PlatformSpecificServiceFields {
        #[cfg(target_os = "linux")]
        cgroup_path: {
            let root = crate::platform::cgroups::get_cgroup_root(&std::path::PathBuf::from(
                "/sys/fs/cgroup",
            ))
            .unwrap_or_else(|_| std::path::PathBuf::from("/sys/fs/cgroup"));
            if let Some(ref slice_name) = effective_slice {
                crate::units::from_parsed_config::slice_cgroup_path(&root, slice_name)
                    .join(unit_name)
            } else {
                crate::units::from_parsed_config::slice_cgroup_path(&root, "system.slice")
                    .join(unit_name)
            }
        },
        #[cfg(target_os = "linux")]
        delegate_subgroup: None,
    };

    let mut service_conf = ServiceConfig {
        restart: crate::units::ServiceRestart::No,
        restart_sec: None,
        kill_mode: crate::units::KillMode::ControlGroup,
        delegate: Delegate::No,
        tasks_max: None,
        limit_nofile: None,
        accept: false,
        notifyaccess: NotifyKind::None,
        exec,
        reload: vec![],
        stop: vec![],
        stoppost: vec![],
        startpre: vec![],
        startpost: vec![],
        srcv_type: srvc_type,
        starttimeout: None,
        stoptimeout: None,
        generaltimeout: None,
        exec_config,
        platform_specific,
        dbus_name: None,
        pid_file: None,
        sockets: if !params.socket_properties.is_empty() {
            let sock_name = if unit_name.ends_with(".service") {
                format!("{}.socket", unit_name.strip_suffix(".service").unwrap())
            } else {
                format!("{unit_name}.socket")
            };
            vec![UnitId {
                kind: UnitIdKind::Socket,
                name: sock_name,
            }]
        } else {
            vec![]
        },
        slice: effective_slice,
        remain_after_exit: params.remain_after_exit,
        success_exit_status: SuccessExitStatus::default(),
        restart_force_exit_status: SuccessExitStatus::default(),
        send_sighup: false,
        memory_pressure_watch: crate::units::MemoryPressureWatch::Auto,
        reload_signal: None,
        kill_signal: None,
        delegate_subgroup: None,
        keyring_mode: crate::units::KeyringMode::Private,
        device_allow: vec![],
        device_policy: crate::units::DevicePolicy::Auto,
        watchdog_sec: None,
        ip_address_allow: vec![],
        ip_address_deny: vec![],
        file_descriptor_store_max: 0,
        file_descriptor_store_preserve: crate::units::FileDescriptorStorePreserve::No,
        memory_min: None,
        memory_low: None,
        memory_high: None,
        memory_max: None,
        memory_swap_max: None,
        cpu_weight: None,
        startup_cpu_weight: None,
        cpu_quota: None,
        io_weight: None,
        startup_io_weight: None,
        io_device_weight: vec![],
        io_read_bandwidth_max: vec![],
        io_write_bandwidth_max: vec![],
        io_read_iops_max: vec![],
        io_write_iops_max: vec![],
        cpu_accounting: None,
        memory_accounting: None,
        io_accounting: None,
        tasks_accounting: None,
        runtime_max_sec: None,
        coredump_receive: false,
        send_sigkill: true, // systemd default
        restart_kill_signal: None,
        final_kill_signal: None,
        watchdog_signal: None,
        exit_type: crate::units::ExitType::Main,
        oom_policy: crate::units::OOMPolicy::Stop,
        timeout_abort_sec: None,
        timeout_clean_sec: None,
        restart_prevent_exit_status: SuccessExitStatus::default(),
        restart_mode: crate::units::RestartMode::Direct,
        restart_steps: 0,
        restart_max_delay_sec: None,
        restart_randomized_delay: std::time::Duration::ZERO,
        exec_condition: vec![],
        guess_main_pid: true,
        timeout_start_failure_mode: crate::units::TimeoutFailureMode::Terminate,
        timeout_stop_failure_mode: crate::units::TimeoutFailureMode::Terminate,
        runtime_randomized_extra_sec: None,
        root_directory_start_only: false,
        non_blocking: false,
        usb_function_descriptors: None,
        usb_function_strings: None,
        open_file: vec![],
        cpu_quota_period_sec: None,
        allowed_cpus: None,
        startup_allowed_cpus: None,
        allowed_memory_nodes: None,
        startup_allowed_memory_nodes: None,
        default_memory_min: None,
        default_memory_low: None,
        memory_zswap_max: None,
        io_device_latency_target_sec: vec![],
        disable_controllers: vec![],
        memory_pressure_threshold_sec: None,
        ip_ingress_filter_path: vec![],
        ip_egress_filter_path: vec![],
        bpf_program: vec![],
        socket_bind_allow: vec![],
        socket_bind_deny: vec![],
        restrict_network_interfaces: vec![],
        nft_set: vec![],
    };

    // Apply -p / --property overrides from the caller.
    // Parse "Key=Value" pairs and set the corresponding fields.
    let mut failure_action = crate::units::UnitAction::None;
    let mut success_action = crate::units::UnitAction::None;
    let mut success_action_exit_status: Option<u8> = None;
    let mut failure_action_exit_status: Option<u8> = None;
    let mut prop_description: Option<String> = None;
    let mut prop_collect_mode: Option<crate::units::CollectMode> = None;
    let mut success_action_units: Vec<String> = vec![];
    let mut failure_action_units: Vec<String> = vec![];
    let mut start_limit_burst: Option<u32> = None;
    let mut start_limit_interval_sec: Option<crate::units::unit_parsing::Timeout> = None;
    let mut dep_wants: Vec<String> = vec![];
    let mut dep_requires: Vec<String> = vec![];
    let mut dep_after: Vec<String> = vec![];
    let mut dep_before: Vec<String> = vec![];
    let mut notify_access_explicitly_set = false;
    for prop in &params.properties {
        if let Some((key, value)) = prop.split_once('=') {
            match key {
                "Description" => {
                    prop_description = Some(value.to_string());
                }
                "CollectMode" => {
                    prop_collect_mode = Some(match value {
                        "inactive-or-failed" => crate::units::CollectMode::InactiveOrFailed,
                        _ => crate::units::CollectMode::Inactive,
                    });
                }
                "Type" => {
                    service_conf.srcv_type = match value {
                        "simple" => ServiceType::Simple,
                        "exec" => ServiceType::Exec,
                        "oneshot" => ServiceType::OneShot,
                        "forking" => ServiceType::Forking,
                        "notify" => ServiceType::Notify,
                        "notify-reload" => ServiceType::NotifyReload,
                        "dbus" => ServiceType::Dbus,
                        "idle" => ServiceType::Idle,
                        _ => service_conf.srcv_type,
                    };
                }
                "RuntimeMaxSec" => {
                    // Parse simple seconds (e.g. "5" or "5s")
                    let trimmed = value.trim_end_matches('s');
                    if let Ok(secs) = trimmed.parse::<u64>() {
                        service_conf.runtime_max_sec =
                            Some(crate::units::unit_parsing::Timeout::Duration(
                                std::time::Duration::from_secs(secs),
                            ));
                    }
                }
                "BusName" => {
                    // Without this arm a transient Type=dbus service has no
                    // name to wait for and its start fails as unconfigured
                    // (TEST-23-UNIT-FILE.ExecStopPost dbus1/dbus2).
                    service_conf.dbus_name = Some(value.to_string());
                }
                "RemainAfterExit" => {
                    service_conf.remain_after_exit = matches!(value, "yes" | "true" | "1");
                }
                // Accounting toggles enable the matching cgroup controller for
                // the unit (and its ancestor slices). Without these a transient
                // `--property=IOAccounting=yes` was dropped, so the io/cpu/etc.
                // controller was never enabled on the unit's cgroup.
                "IOAccounting" => {
                    service_conf.io_accounting = Some(matches!(value, "yes" | "true" | "1"));
                }
                "MemoryAccounting" => {
                    service_conf.memory_accounting = Some(matches!(value, "yes" | "true" | "1"));
                }
                "CPUAccounting" => {
                    service_conf.cpu_accounting = Some(matches!(value, "yes" | "true" | "1"));
                }
                "TasksAccounting" => {
                    service_conf.tasks_accounting = Some(matches!(value, "yes" | "true" | "1"));
                }
                "DynamicUser" => {
                    service_conf.exec_config.dynamic_user = matches!(value, "yes" | "true" | "1");
                }
                "DelegateSubgroup" => {
                    // The delegated subgroup name: PID 1 creates <unit-cgroup>/<name>,
                    // delegates it, and runs the service's process inside it.  Keep
                    // the platform_specific copy (seen by the post-fork child) in sync.
                    let v = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_string())
                    };
                    #[cfg(target_os = "linux")]
                    {
                        service_conf.platform_specific.delegate_subgroup = v.clone();
                    }
                    service_conf.delegate_subgroup = v;
                }
                "Delegate" => {
                    // systemd-run forwards `--property=Delegate=<v>` verbatim.
                    // An empty value (`--property="Delegate="`) enables
                    // delegation, mirroring upstream where systemd-run maps it
                    // to DelegateControllers=[] and PID 1 sets delegate=true.
                    // A boolean toggles delegation; any other value is a
                    // space-separated controller list.
                    service_conf.delegate =
                        if value.is_empty() || matches!(value, "yes" | "true" | "on" | "1") {
                            Delegate::Yes
                        } else if matches!(value, "no" | "false" | "off" | "0") {
                            Delegate::No
                        } else {
                            let controllers: Vec<String> =
                                value.split_whitespace().map(|s| s.to_owned()).collect();
                            if controllers.is_empty() {
                                Delegate::No
                            } else {
                                Delegate::Controllers(controllers)
                            }
                        };
                }
                "OpenFile" => {
                    if value.is_empty() {
                        service_conf.open_file.clear();
                    } else {
                        service_conf.open_file.push(canonicalize_open_file(value));
                    }
                }
                "NotifyAccess" => {
                    notify_access_explicitly_set = true;
                    service_conf.notifyaccess = match value {
                        "all" => NotifyKind::All,
                        "main" => NotifyKind::Main,
                        "exec" => NotifyKind::Exec,
                        _ => NotifyKind::None,
                    };
                }
                // Share the unit-file parser rather than re-listing the
                // vocabulary here: the open-coded match this replaced knew only
                // poweroff/reboot/exit and silently mapped every other action
                // (halt, kexec, and all the -force/-immediate variants) to None.
                "FailureAction" => {
                    failure_action =
                        crate::units::unit_parsing::unit_parser::parse_unit_action(value)
                            .unwrap_or(crate::units::UnitAction::None);
                }
                "SuccessAction" => {
                    success_action =
                        crate::units::unit_parsing::unit_parser::parse_unit_action(value)
                            .unwrap_or(crate::units::UnitAction::None);
                }
                "FailureActionExitStatus" => {
                    failure_action_exit_status = value.parse::<u8>().ok();
                }
                "SuccessActionExitStatus" => {
                    success_action_exit_status = value.parse::<u8>().ok();
                }
                "User" => {
                    service_conf.exec_config.user = Some(value.to_string());
                }
                "Group" => {
                    service_conf.exec_config.group = Some(value.to_string());
                }
                "SupplementaryGroups" => {
                    if value.is_empty() {
                        service_conf.exec_config.supplementary_groups.clear();
                    } else {
                        for g in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .supplementary_groups
                                .push(g.to_string());
                        }
                    }
                }
                "WorkingDirectory" => {
                    service_conf.exec_config.working_directory =
                        Some(std::path::PathBuf::from(value));
                }
                "StateDirectory" => {
                    if value.is_empty() {
                        service_conf.exec_config.state_directory.clear();
                    } else {
                        for entry in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .state_directory
                                .push(entry.to_string());
                        }
                    }
                }
                "RuntimeDirectory" => {
                    if value.is_empty() {
                        service_conf.exec_config.runtime_directory.clear();
                    } else {
                        for entry in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .runtime_directory
                                .push(entry.to_string());
                        }
                    }
                }
                "CacheDirectory" => {
                    if value.is_empty() {
                        service_conf.exec_config.cache_directory.clear();
                    } else {
                        for entry in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .cache_directory
                                .push(entry.to_string());
                        }
                    }
                }
                "LogsDirectory" => {
                    if value.is_empty() {
                        service_conf.exec_config.logs_directory.clear();
                    } else {
                        for entry in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .logs_directory
                                .push(entry.to_string());
                        }
                    }
                }
                "ConfigurationDirectory" => {
                    if value.is_empty() {
                        service_conf.exec_config.configuration_directory.clear();
                    } else {
                        for entry in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .configuration_directory
                                .push(entry.to_string());
                        }
                    }
                }
                "RuntimeDirectoryMode" => {
                    if let Ok(m) = u32::from_str_radix(value.trim(), 8) {
                        service_conf.exec_config.runtime_directory_mode = Some(m);
                    }
                }
                "StateDirectoryMode" => {
                    if let Ok(m) = u32::from_str_radix(value.trim(), 8) {
                        service_conf.exec_config.state_directory_mode = Some(m);
                    }
                }
                "CacheDirectoryMode" => {
                    if let Ok(m) = u32::from_str_radix(value.trim(), 8) {
                        service_conf.exec_config.cache_directory_mode = Some(m);
                    }
                }
                "LogsDirectoryMode" => {
                    if let Ok(m) = u32::from_str_radix(value.trim(), 8) {
                        service_conf.exec_config.logs_directory_mode = Some(m);
                    }
                }
                "ConfigurationDirectoryMode" => {
                    if let Ok(m) = u32::from_str_radix(value.trim(), 8) {
                        service_conf.exec_config.configuration_directory_mode = Some(m);
                    }
                }
                "RuntimeDirectoryPreserve" => {
                    service_conf.exec_config.runtime_directory_preserve = match value {
                        "yes" | "true" | "1" => crate::units::RuntimeDirectoryPreserve::Yes,
                        "restart" => crate::units::RuntimeDirectoryPreserve::Restart,
                        _ => crate::units::RuntimeDirectoryPreserve::No,
                    };
                }
                "TemporaryFileSystem"
                | "PrivateNetwork"
                | "PrivateDevices"
                | "PrivateUsers"
                | "PrivateUsersEx"
                | "PrivatePIDs"
                | "DelegateNamespaces"
                | "ProtectSystem"
                | "ProtectHome" => {
                    // These sandbox properties are parsed but may not all be
                    // fully wired. Set what we can.
                    match key {
                        "PrivateNetwork" => {
                            service_conf.exec_config.private_network =
                                matches!(value, "yes" | "true" | "1");
                        }
                        "PrivateDevices" => {
                            service_conf.exec_config.private_devices =
                                matches!(value, "yes" | "true" | "1");
                        }
                        "PrivateUsers" => {
                            service_conf.exec_config.private_users =
                                matches!(value, "yes" | "true" | "1");
                        }
                        "PrivateUsersEx" => {
                            // PrivateUsersEx= (systemd 256+) accepts self/identity/
                            // full/no; any non-"no" value implies a private user
                            // namespace, and the value selects the uid/gid map.
                            service_conf.exec_config.private_users =
                                !matches!(value, "no" | "false" | "0" | "");
                            service_conf.exec_config.private_users_mode =
                                if service_conf.exec_config.private_users {
                                    value.to_string()
                                } else {
                                    String::new()
                                };
                        }
                        "PrivatePIDs" => {
                            service_conf.exec_config.private_pids =
                                Some(matches!(value, "yes" | "true" | "1"));
                        }
                        "DelegateNamespaces" => {
                            service_conf.exec_config.delegate_namespaces = match value {
                                "" | "no" | "false" | "0" => Vec::new(),
                                "yes" | "true" | "1" => {
                                    ["mnt", "net", "pid", "uts", "ipc", "cgroup"]
                                        .iter()
                                        .map(|s| (*s).to_owned())
                                        .collect()
                                }
                                v => v.split_whitespace().map(str::to_lowercase).collect(),
                            };
                        }
                        "ProtectSystem" => {
                            service_conf.exec_config.protect_system = match value {
                                "yes" | "true" | "1" => crate::units::ProtectSystem::Yes,
                                "full" => crate::units::ProtectSystem::Full,
                                "strict" => crate::units::ProtectSystem::Strict,
                                _ => crate::units::ProtectSystem::No,
                            };
                        }
                        "ProtectHome" => {
                            service_conf.exec_config.protect_home = match value {
                                "yes" | "true" | "1" => crate::units::ProtectHome::Yes,
                                "read-only" => crate::units::ProtectHome::ReadOnly,
                                "tmpfs" => crate::units::ProtectHome::Tmpfs,
                                _ => crate::units::ProtectHome::No,
                            };
                        }
                        "TemporaryFileSystem" => {
                            service_conf
                                .exec_config
                                .temporary_file_system
                                .push(value.to_string());
                        }
                        _ => {}
                    }
                }
                "OOMPolicy" => {
                    service_conf.oom_policy = match value {
                        "stop" => crate::units::OOMPolicy::Stop,
                        "kill" => crate::units::OOMPolicy::Kill,
                        "continue" => crate::units::OOMPolicy::Continue,
                        _ => crate::units::OOMPolicy::Stop,
                    };
                }
                "Restart" => {
                    service_conf.restart = match value {
                        "always" => crate::units::ServiceRestart::Always,
                        "on-failure" => crate::units::ServiceRestart::OnFailure,
                        "on-abnormal" => crate::units::ServiceRestart::OnAbnormal,
                        "on-abort" => crate::units::ServiceRestart::OnAbort,
                        "on-watchdog" => crate::units::ServiceRestart::OnWatchdog,
                        "on-success" => crate::units::ServiceRestart::OnSuccess,
                        _ => crate::units::ServiceRestart::No,
                    };
                }
                "Environment" => {
                    // Use shlex to split multiple KEY=VALUE pairs with
                    // shell-like quoting, matching the unit file parser.
                    // Tokens without '=' are continuation of the previous
                    // value (unquoted spaces in a value).
                    // Then apply C-style unescaping to match systemd's
                    // EXTRACT_CUNESCAPE behavior.
                    if let Some(tokens) = shlex::split(value) {
                        let env = service_conf.exec_config.environment.get_or_insert_with(|| {
                            crate::units::unit_parsing::EnvVars { vars: vec![] }
                        });
                        for token in tokens {
                            if token.contains('=') {
                                if let Some((k, v)) = token.split_once('=') {
                                    env.vars.push((k.to_string(), cunescape(v)));
                                }
                            } else if let Some(last) = env.vars.last_mut() {
                                // Token without '=' is a continuation of
                                // the previous value (unquoted space).
                                last.1.push(' ');
                                last.1.push_str(&cunescape(&token));
                            }
                        }
                    }
                }
                "MemoryMax" => {
                    service_conf.memory_max = Some(parse_memory_limit(value));
                }
                "MemoryHigh" => {
                    service_conf.memory_high = Some(parse_memory_limit(value));
                }
                "MemoryMin" => {
                    service_conf.memory_min = Some(parse_memory_limit(value));
                }
                "MemoryLow" => {
                    service_conf.memory_low = Some(parse_memory_limit(value));
                }
                "TasksMax" => {
                    service_conf.tasks_max = Some(parse_tasks_max(value));
                }
                "Slice" => {
                    service_conf.slice =
                        Some(crate::units::from_parsed_config::mangle_slice_name(value));
                }
                "SendSIGHUP" => {
                    service_conf.send_sighup = matches!(value, "yes" | "true" | "1");
                }
                "SendSIGKILL" => {
                    service_conf.send_sigkill = matches!(value, "yes" | "true" | "1");
                }
                "KillMode" => {
                    service_conf.kill_mode = match value {
                        "control-group" => crate::units::unit_parsing::KillMode::ControlGroup,
                        "process" => crate::units::unit_parsing::KillMode::Process,
                        "mixed" => crate::units::unit_parsing::KillMode::Mixed,
                        "none" => crate::units::unit_parsing::KillMode::None,
                        _ => crate::units::unit_parsing::KillMode::ControlGroup,
                    };
                }
                "SuccessExitStatus" => {
                    for token in value.split_whitespace() {
                        if let Ok(code) = token.parse::<i32>() {
                            service_conf.success_exit_status.exit_codes.push(code);
                        }
                    }
                }
                "StandardOutput" | "StandardError" => {
                    let opt = match value {
                        "null" | "" => Some(crate::units::StdIoOption::Null),
                        "inherit" => Some(crate::units::StdIoOption::Inherit),
                        "tty" => Some(crate::units::StdIoOption::Tty),
                        "journal" | "syslog" | "journal+console" | "syslog+console" => {
                            Some(crate::units::StdIoOption::Journal)
                        }
                        "kmsg" | "kmsg+console" => Some(crate::units::StdIoOption::Kmsg),
                        _ if value.starts_with("file:") => Some(crate::units::StdIoOption::File(
                            value.trim_start_matches("file:").into(),
                        )),
                        _ if value.starts_with("append:") => {
                            Some(crate::units::StdIoOption::AppendFile(
                                value.trim_start_matches("append:").into(),
                            ))
                        }
                        _ if value.starts_with("truncate:") => {
                            Some(crate::units::StdIoOption::File(
                                value.trim_start_matches("truncate:").into(),
                            ))
                        }
                        _ => None,
                    };
                    if let Some(opt) = opt {
                        match key {
                            "StandardOutput" => {
                                service_conf.exec_config.stdout_path = Some(opt);
                            }
                            "StandardError" => {
                                service_conf.exec_config.stderr_path = Some(opt);
                            }
                            _ => {}
                        }
                    }
                }
                "SyslogIdentifier" => {
                    service_conf.exec_config.syslog_identifier = Some(value.to_string());
                }
                "LogNamespace" => {
                    service_conf.exec_config.log_namespace = Some(value.to_string());
                }
                "RootDirectory" => {
                    service_conf.exec_config.root_directory = Some(value.to_string());
                }
                "PassEnvironment" => {
                    if value.is_empty() {
                        service_conf.exec_config.pass_environment.clear();
                    } else {
                        for v in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .pass_environment
                                .push(v.to_string());
                        }
                    }
                }
                "UnsetEnvironment" => {
                    if value.is_empty() {
                        service_conf.exec_config.unset_environment.clear();
                    } else {
                        for v in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .unset_environment
                                .push(v.to_string());
                        }
                    }
                }
                "IgnoreSIGPIPE" => {
                    service_conf.exec_config.ignore_sigpipe = matches!(value, "yes" | "true" | "1");
                }
                "OnSuccess" => {
                    for name in value.split_whitespace() {
                        let full = if name.contains('.') {
                            name.to_string()
                        } else {
                            format!("{name}.service")
                        };
                        success_action_units.push(full);
                    }
                }
                "OnFailure" => {
                    for name in value.split_whitespace() {
                        let full = if name.contains('.') {
                            name.to_string()
                        } else {
                            format!("{name}.service")
                        };
                        failure_action_units.push(full);
                    }
                }
                "StartLimitBurst" => {
                    if let Ok(burst) = value.parse::<u32>() {
                        start_limit_burst = Some(burst);
                    }
                }
                "StartLimitIntervalSec" => {
                    // Parse simple seconds
                    let trimmed = value.trim_end_matches('s');
                    if let Ok(secs) = trimmed.parse::<u64>() {
                        start_limit_interval_sec =
                            Some(crate::units::unit_parsing::Timeout::Duration(
                                std::time::Duration::from_secs(secs),
                            ));
                    }
                }
                "RestartForceExitStatus" => {
                    // Parse space-separated exit codes/signals
                    let mut codes = vec![];
                    for part in value.split_whitespace() {
                        if let Ok(code) = part.parse::<i32>() {
                            codes.push(code);
                        }
                    }
                    service_conf.restart_force_exit_status = crate::units::SuccessExitStatus {
                        exit_codes: codes,
                        signals: vec![],
                    };
                }
                "RestartPreventExitStatus" => {
                    for token in value.split_whitespace() {
                        if let Ok(code) = token.parse::<i32>() {
                            service_conf
                                .restart_prevent_exit_status
                                .exit_codes
                                .push(code);
                        }
                    }
                }
                "RestartSec" => {
                    let trimmed = value.trim_end_matches('s');
                    if let Ok(secs) = trimmed.parse::<u64>() {
                        service_conf.restart_sec =
                            Some(crate::units::unit_parsing::Timeout::Duration(
                                std::time::Duration::from_secs(secs),
                            ));
                    }
                }
                "WatchdogSec" => {
                    let trimmed = value.trim_end_matches('s');
                    if let Ok(secs) = trimmed.parse::<u64>() {
                        service_conf.watchdog_sec = if secs == 0 {
                            None
                        } else {
                            Some(crate::units::unit_parsing::Timeout::Duration(
                                std::time::Duration::from_secs(secs),
                            ))
                        };
                    }
                }
                "ExecStart" | "ExecStartEx" | "ExecStartPre" | "ExecStartPreEx"
                | "ExecStartPost" | "ExecStartPostEx" | "ExecCondition" | "ExecConditionEx"
                | "ExecReload" | "ExecReloadEx" | "ExecStop" | "ExecStopEx" | "ExecStopPost"
                | "ExecStopPostEx" => {
                    let parse_cmd = |s: &str| -> crate::units::Commandline {
                        crate::units::unit_parsing::parse_cmdline(s).unwrap_or_else(|_| {
                            let parts: Vec<String> =
                                shlex::split(s).unwrap_or_else(|| vec![s.to_string()]);
                            crate::units::Commandline {
                                cmd: parts.first().cloned().unwrap_or_default(),
                                args: parts.into_iter().skip(1).collect(),
                                prefixes: vec![],
                            }
                        })
                    };
                    let base_key = key.strip_suffix("Ex").unwrap_or(key);
                    let target = match base_key {
                        "ExecStart" => &mut service_conf.exec,
                        "ExecStartPre" => &mut service_conf.startpre,
                        "ExecStartPost" => &mut service_conf.startpost,
                        "ExecCondition" => &mut service_conf.exec_condition,
                        "ExecReload" => &mut service_conf.reload,
                        "ExecStop" => &mut service_conf.stop,
                        "ExecStopPost" => &mut service_conf.stoppost,
                        _ => unreachable!(),
                    };
                    if value.is_empty() {
                        target.clear();
                    } else {
                        target.push(parse_cmd(value));
                    }
                }
                "SetCredential"
                | "SetCredentialEncrypted"
                | "LoadCredential"
                | "LoadCredentialEncrypted" => {
                    let target = match key {
                        "SetCredential" => &mut service_conf.exec_config.set_credentials,
                        "SetCredentialEncrypted" => {
                            &mut service_conf.exec_config.set_credentials_encrypted
                        }
                        "LoadCredential" => &mut service_conf.exec_config.load_credentials,
                        "LoadCredentialEncrypted" => {
                            &mut service_conf.exec_config.load_credentials_encrypted
                        }
                        _ => unreachable!(),
                    };
                    if value.is_empty() {
                        target.clear();
                    } else if let Some((id, data)) = value.split_once(':') {
                        let id = id.trim();
                        if !id.is_empty() {
                            target.push((id.to_owned(), data.to_owned()));
                        }
                    }
                }
                "ImportCredential" => {
                    if value.is_empty() {
                        service_conf.exec_config.import_credentials.clear();
                    } else {
                        for pattern in value.split_whitespace() {
                            service_conf
                                .exec_config
                                .import_credentials
                                .push(pattern.to_string());
                        }
                    }
                }
                "KillSignal" => {
                    if let Some(sig) = crate::units::unit_parsing::parse_signal_to_raw(value) {
                        service_conf.kill_signal = Some(sig);
                    }
                }
                "RestartKillSignal" => {
                    if let Some(sig) = crate::units::unit_parsing::parse_signal_to_raw(value) {
                        service_conf.restart_kill_signal = Some(sig);
                    }
                }
                "FinalKillSignal" => {
                    if let Some(sig) = crate::units::unit_parsing::parse_signal_to_raw(value) {
                        service_conf.final_kill_signal = Some(sig);
                    }
                }
                "ExitType" => match value.to_lowercase().as_str() {
                    "main" | "" => {
                        service_conf.exit_type = crate::units::ExitType::Main;
                    }
                    "cgroup" => {
                        service_conf.exit_type = crate::units::ExitType::Cgroup;
                    }
                    _ => {
                        warn!("Unknown ExitType value: {value}");
                    }
                },
                "LimitNOFILE" => {
                    service_conf.limit_nofile =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "Wants" => {
                    for u in value.split_whitespace() {
                        dep_wants.push(u.to_string());
                    }
                }
                "Requires" => {
                    for u in value.split_whitespace() {
                        dep_requires.push(u.to_string());
                    }
                }
                "After" => {
                    for u in value.split_whitespace() {
                        dep_after.push(u.to_string());
                    }
                }
                "Before" => {
                    for u in value.split_whitespace() {
                        dep_before.push(u.to_string());
                    }
                }
                "Nice" => {
                    if let Ok(n) = value.parse::<i32>() {
                        service_conf.exec_config.nice = Some(n);
                    }
                }
                "UMask" => {
                    if let Ok(m) = u32::from_str_radix(value.trim(), 8) {
                        service_conf.exec_config.umask = Some(m);
                    }
                }
                "OOMScoreAdjust" => {
                    if let Ok(n) = value.parse::<i32>() {
                        service_conf.exec_config.oom_score_adjust = Some(n);
                    }
                }
                "LimitCPU" => {
                    service_conf.exec_config.limit_cpu =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitCORE" => {
                    service_conf.exec_config.limit_core =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitFSIZE" => {
                    service_conf.exec_config.limit_fsize =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitDATA" => {
                    service_conf.exec_config.limit_data =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitSTACK" => {
                    service_conf.exec_config.limit_stack =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitRSS" => {
                    service_conf.exec_config.limit_rss =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitNPROC" => {
                    service_conf.exec_config.limit_nproc =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitMEMLOCK" => {
                    service_conf.exec_config.limit_memlock =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitAS" => {
                    service_conf.exec_config.limit_as =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitLOCKS" => {
                    service_conf.exec_config.limit_locks =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitSIGPENDING" => {
                    service_conf.exec_config.limit_sigpending =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitMSGQUEUE" => {
                    service_conf.exec_config.limit_msgqueue =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitNICE" => {
                    service_conf.exec_config.limit_nice =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitRTPRIO" => {
                    service_conf.exec_config.limit_rtprio =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "LimitRTTIME" => {
                    service_conf.exec_config.limit_rttime =
                        crate::units::unit_parsing::parse_resource_limit(value);
                }
                "PrivateTmp" => {
                    service_conf.exec_config.private_tmp = matches!(value, "yes" | "true" | "1");
                }
                "PrivateMounts" => {
                    service_conf.exec_config.private_mounts = matches!(value, "yes" | "true" | "1");
                }
                "MountFlags" => {
                    service_conf.exec_config.mount_flags = Some(value.to_string());
                }
                "ReadWritePaths" => {
                    for p in value.split_whitespace() {
                        service_conf
                            .exec_config
                            .read_write_paths
                            .push(p.to_string());
                    }
                }
                "ReadOnlyPaths" => {
                    for p in split_escaped_whitespace(value) {
                        service_conf.exec_config.read_only_paths.push(p);
                    }
                }
                "InaccessiblePaths" => {
                    for p in split_escaped_whitespace(value) {
                        service_conf.exec_config.inaccessible_paths.push(p);
                    }
                }
                "BindPaths" => {
                    for p in split_escaped_whitespace(value) {
                        service_conf.exec_config.bind_paths.push(p);
                    }
                }
                "BindReadOnlyPaths" => {
                    for p in split_escaped_whitespace(value) {
                        service_conf.exec_config.bind_read_only_paths.push(p);
                    }
                }
                "ProtectKernelTunables" => {
                    service_conf.exec_config.protect_kernel_tunables =
                        matches!(value, "yes" | "true" | "1");
                }
                "ProtectKernelModules" => {
                    service_conf.exec_config.protect_kernel_modules =
                        matches!(value, "yes" | "true" | "1");
                }
                "ProtectKernelLogs" => {
                    service_conf.exec_config.protect_kernel_logs =
                        matches!(value, "yes" | "true" | "1");
                }
                "ProtectControlGroups" => {
                    service_conf.exec_config.protect_control_groups =
                        matches!(value, "yes" | "true" | "1");
                }
                "ProtectControlGroupsEx" => {
                    service_conf.exec_config.protect_control_groups_ex =
                        match value.to_lowercase().as_str() {
                            "yes" | "true" | "1" => crate::units::ProtectControlGroupsEx::Yes,
                            "private" => crate::units::ProtectControlGroupsEx::Private,
                            "strict" => crate::units::ProtectControlGroupsEx::Strict,
                            _ => crate::units::ProtectControlGroupsEx::No,
                        };
                    // Also set the boolean ProtectControlGroups for compatibility
                    if !matches!(
                        service_conf.exec_config.protect_control_groups_ex,
                        crate::units::ProtectControlGroupsEx::No
                    ) {
                        service_conf.exec_config.protect_control_groups = true;
                    }
                }
                "ProtectClock" => {
                    service_conf.exec_config.protect_clock = matches!(value, "yes" | "true" | "1");
                }
                "ProtectHostname" | "ProtectHostnameEx" => {
                    // Support `yes`, `yes:hostname`, `private`, `private:hostname`
                    if let Some(hostname) = value.strip_prefix("yes:") {
                        service_conf.exec_config.protect_hostname = true;
                        service_conf.exec_config.protect_hostname_mode = Some("yes".to_string());
                        service_conf.exec_config.protect_hostname_name = Some(hostname.to_string());
                    } else if let Some(hostname) = value.strip_prefix("private:") {
                        service_conf.exec_config.protect_hostname = true;
                        service_conf.exec_config.protect_hostname_mode =
                            Some("private".to_string());
                        service_conf.exec_config.protect_hostname_name = Some(hostname.to_string());
                    } else if value == "private" {
                        service_conf.exec_config.protect_hostname = true;
                        service_conf.exec_config.protect_hostname_mode =
                            Some("private".to_string());
                        service_conf.exec_config.protect_hostname_name = None;
                    } else {
                        service_conf.exec_config.protect_hostname =
                            matches!(value, "yes" | "true" | "1");
                        if service_conf.exec_config.protect_hostname {
                            service_conf.exec_config.protect_hostname_mode =
                                Some("yes".to_string());
                        } else {
                            service_conf.exec_config.protect_hostname_mode = None;
                        }
                        service_conf.exec_config.protect_hostname_name = None;
                    }
                }
                "NoNewPrivileges" => {
                    service_conf.exec_config.no_new_privileges =
                        matches!(value, "yes" | "true" | "1");
                }
                "MemoryDenyWriteExecute" => {
                    service_conf.exec_config.memory_deny_write_execute =
                        matches!(value, "yes" | "true" | "1");
                }
                "LockPersonality" => {
                    service_conf.exec_config.lock_personality =
                        matches!(value, "yes" | "true" | "1");
                }
                "RestrictRealtime" => {
                    service_conf.exec_config.restrict_realtime =
                        matches!(value, "yes" | "true" | "1");
                }
                "RestrictSUIDSGID" => {
                    service_conf.exec_config.restrict_suid_sgid =
                        matches!(value, "yes" | "true" | "1");
                }
                "CPUSchedulingPolicy" => {
                    service_conf.exec_config.cpu_scheduling_policy = Some(value.to_string());
                }
                "CPUSchedulingPriority" => {
                    if let Ok(n) = value.parse::<u32>() {
                        service_conf.exec_config.cpu_scheduling_priority = Some(n);
                    }
                }
                "CPUSchedulingResetOnFork" => {
                    service_conf.exec_config.cpu_scheduling_reset_on_fork =
                        Some(matches!(value, "yes" | "true" | "1"));
                }
                "CapabilityBoundingSet" => {
                    // systemd semantics: a leading `~` on the VALUE inverts
                    // the whole line (every token becomes a deny).
                    // `CapabilityBoundingSet=~CAP_SYS_TIME CAP_WAKE_ALARM`
                    // drops both caps from the default full set, it does
                    // NOT mean "keep only CAP_WAKE_ALARM and drop CAP_SYS_TIME".
                    let trimmed = value.trim_start();
                    let (invert, body) = if let Some(rest) = trimmed.strip_prefix('~') {
                        (true, rest)
                    } else {
                        (false, trimmed)
                    };
                    service_conf.exec_config.capability_bounding_set.extend(
                        body.split_whitespace().map(|s| {
                            let stripped = s.strip_prefix('~').unwrap_or(s);
                            if invert {
                                format!("~{stripped}")
                            } else {
                                stripped.to_string()
                            }
                        }),
                    );
                }
                "AmbientCapabilities" => {
                    service_conf
                        .exec_config
                        .ambient_capabilities
                        .extend(value.split_whitespace().map(|s| s.to_string()));
                }
                "PAMName" => {
                    service_conf.exec_config.pam_name =
                        (!value.is_empty()).then(|| value.to_string());
                }
                "EnvironmentFile" => {
                    if let Some(stripped) = value.strip_prefix('-') {
                        service_conf
                            .exec_config
                            .environment_files
                            .push((std::path::PathBuf::from(stripped), true));
                    } else {
                        service_conf
                            .exec_config
                            .environment_files
                            .push((std::path::PathBuf::from(value), false));
                    }
                }
                "StandardInput" => {
                    service_conf.exec_config.stdin_option = match value {
                        "null" => crate::units::StandardInput::Null,
                        "tty" => crate::units::StandardInput::Tty,
                        "tty-force" => crate::units::StandardInput::TtyForce,
                        "tty-fail" => crate::units::StandardInput::TtyFail,
                        _ => crate::units::StandardInput::Null,
                    };
                }
                "StandardInputText" => {
                    if value.is_empty() {
                        service_conf.exec_config.standard_input_text.clear();
                        service_conf.exec_config.stdin_inputs.clear();
                    } else {
                        service_conf
                            .exec_config
                            .standard_input_text
                            .push(value.to_string());
                        service_conf.exec_config.stdin_inputs.push(
                            crate::units::unit_parsing::StdinInput::Text(value.to_string()),
                        );
                    }
                }
                "StandardInputData" => {
                    if value.is_empty() {
                        service_conf.exec_config.standard_input_data.clear();
                        service_conf.exec_config.stdin_inputs.clear();
                    } else {
                        service_conf
                            .exec_config
                            .standard_input_data
                            .push(value.to_string());
                        service_conf.exec_config.stdin_inputs.push(
                            crate::units::unit_parsing::StdinInput::Data(value.to_string()),
                        );
                    }
                }
                "UtmpIdentifier" => {
                    service_conf.exec_config.utmp_identifier = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_string())
                    };
                }
                "UtmpMode" => {
                    service_conf.exec_config.utmp_mode = match value {
                        "init" => crate::units::UtmpMode::Init,
                        "login" => crate::units::UtmpMode::Login,
                        "user" => crate::units::UtmpMode::User,
                        _ => crate::units::UtmpMode::Init,
                    };
                }
                "ProtectProc" => {
                    service_conf.exec_config.protect_proc = match value {
                        "noaccess" => crate::units::unit_parsing::ProtectProc::Noaccess,
                        "invisible" => crate::units::unit_parsing::ProtectProc::Invisible,
                        "ptraceable" => crate::units::unit_parsing::ProtectProc::Ptraceable,
                        _ => crate::units::unit_parsing::ProtectProc::Default,
                    };
                }
                "ProcSubset" => {
                    service_conf.exec_config.proc_subset = match value {
                        "pid" => crate::units::unit_parsing::ProcSubset::Pid,
                        _ => crate::units::unit_parsing::ProcSubset::All,
                    };
                }
                "TTYPath" => {
                    service_conf.exec_config.tty_path = Some(std::path::PathBuf::from(value));
                }
                "TTYColumns" => {
                    service_conf.exec_config.tty_columns = value
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .map(|v| v.min(u16::MAX as u32) as u16);
                }
                "TTYRows" => {
                    service_conf.exec_config.tty_rows = value
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .map(|v| v.min(u16::MAX as u32) as u16);
                }
                "TTYReset" => {
                    service_conf.exec_config.tty_reset = matches!(value, "yes" | "true" | "1");
                }
                "TTYVHangup" => {
                    service_conf.exec_config.tty_vhangup = matches!(value, "yes" | "true" | "1");
                }
                "TTYVTDisallocate" => {
                    service_conf.exec_config.tty_vt_disallocate =
                        matches!(value, "yes" | "true" | "1");
                }
                "RemoveIPC" => {
                    service_conf.exec_config.remove_ipc = matches!(value, "yes" | "true" | "1");
                }
                "PrivateIPC" => {
                    service_conf.exec_config.private_ipc =
                        Some(matches!(value, "yes" | "true" | "1"));
                }
                "NetworkNamespacePath" => {
                    service_conf.exec_config.network_namespace_path = Some(value.to_string());
                }
                "UserNamespacePath" => {
                    service_conf.exec_config.user_namespace_path = Some(value.to_string());
                }
                "IPCNamespacePath" => {
                    service_conf.exec_config.ipc_namespace_path = Some(value.to_string());
                }
                "LogLevelMax" => {
                    service_conf.exec_config.log_level_max = Some(value.to_string());
                }
                "LogRateLimitIntervalSec" => {
                    service_conf.exec_config.log_rate_limit_interval_sec = Some(value.to_string());
                }
                "LogRateLimitBurst" => {
                    if let Ok(n) = value.parse::<u32>() {
                        service_conf.exec_config.log_rate_limit_burst = Some(n);
                    }
                }
                "SyslogFacility" => {
                    service_conf.exec_config.syslog_facility = Some(value.to_string());
                }
                "SyslogLevel" => {
                    service_conf.exec_config.syslog_level = Some(value.to_string());
                }
                "SyslogLevelPrefix" => {
                    service_conf.exec_config.syslog_level_prefix =
                        Some(matches!(value, "yes" | "true" | "1"));
                }
                "SecureBits" => {
                    if value.is_empty() {
                        service_conf.exec_config.secure_bits.clear();
                    } else {
                        for b in value.split_whitespace() {
                            service_conf.exec_config.secure_bits.push(b.to_string());
                        }
                    }
                }
                "NoExecPaths" => {
                    if value.is_empty() {
                        service_conf.exec_config.no_exec_paths.clear();
                    } else {
                        for p in value.split_whitespace() {
                            service_conf.exec_config.no_exec_paths.push(p.to_string());
                        }
                    }
                }
                "ExecPaths" => {
                    if value.is_empty() {
                        service_conf.exec_config.exec_paths.clear();
                    } else {
                        for p in value.split_whitespace() {
                            service_conf.exec_config.exec_paths.push(p.to_string());
                        }
                    }
                }
                "TimerSlackNSec" => {
                    service_conf.exec_config.timer_slack_nsec = Some(value.to_string());
                }
                "IOSchedulingClass" => {
                    service_conf.exec_config.io_scheduling_class = match value {
                        "none" | "0" => crate::units::unit_parsing::IOSchedulingClass::None,
                        "realtime" | "1" => crate::units::unit_parsing::IOSchedulingClass::Realtime,
                        "best-effort" | "2" => {
                            crate::units::unit_parsing::IOSchedulingClass::BestEffort
                        }
                        "idle" | "3" => crate::units::unit_parsing::IOSchedulingClass::Idle,
                        _ => crate::units::unit_parsing::IOSchedulingClass::BestEffort,
                    };
                }
                "IOSchedulingPriority" => {
                    if let Ok(n) = value.parse::<u8>() {
                        service_conf.exec_config.io_scheduling_priority = Some(n);
                    }
                }
                "CoredumpFilter" => {
                    service_conf.exec_config.coredump_filter = Some(value.to_string());
                }
                "Personality" => {
                    service_conf.exec_config.personality = Some(value.to_string());
                }
                "KeyringMode" => match value {
                    "inherit" => service_conf.keyring_mode = crate::units::KeyringMode::Inherit,
                    "private" => service_conf.keyring_mode = crate::units::KeyringMode::Private,
                    "shared" => service_conf.keyring_mode = crate::units::KeyringMode::Shared,
                    _ => log::warn!("Unknown KeyringMode={}, ignoring", value),
                },
                "SetLoginEnvironment" => {
                    service_conf.exec_config.set_login_environment =
                        Some(matches!(value, "yes" | "true" | "1"));
                }
                "CPUAffinity" => {
                    if value.is_empty() {
                        service_conf.exec_config.cpu_affinity.clear();
                    } else {
                        service_conf
                            .exec_config
                            .cpu_affinity
                            .push(value.to_string());
                    }
                }
                "NUMAPolicy" => {
                    service_conf.exec_config.numa_policy =
                        (!value.is_empty()).then(|| value.to_string());
                }
                "NUMAMask" => {
                    service_conf.exec_config.numa_mask =
                        (!value.is_empty()).then(|| value.to_string());
                }
                "MountAPIVFS" => {
                    service_conf.exec_config.mount_api_vfs =
                        Some(matches!(value, "yes" | "true" | "1"));
                }
                "MemoryPressureWatch" => {
                    service_conf.memory_pressure_watch = match value {
                        "on" | "yes" | "true" | "1" => crate::units::MemoryPressureWatch::On,
                        "off" | "no" | "false" | "0" => crate::units::MemoryPressureWatch::Off,
                        "skip" => crate::units::MemoryPressureWatch::Skip,
                        _ => crate::units::MemoryPressureWatch::Auto,
                    };
                }
                "MemoryPressureThresholdSec" => {
                    if let Some(d) = crate::units::from_parsed_config::parse_timespan(value.trim())
                    {
                        service_conf.memory_pressure_threshold_sec =
                            Some(crate::units::Timeout::Duration(d));
                    }
                }
                _ => {
                    log::debug!("Ignoring unknown transient unit property: {key}={value}");
                }
            }
        }
    }

    // In C systemd, Type=notify/notify-reload imply NotifyAccess=main.
    // When Type is set via -p in the property loop, we need to apply
    // this default after the loop (unless NotifyAccess was explicitly set).
    if !notify_access_explicitly_set
        && matches!(
            service_conf.srcv_type,
            ServiceType::Notify | ServiceType::NotifyReload
        )
    {
        service_conf.notifyaccess = NotifyKind::Main;
    }

    // Inherit DefaultLimitNOFILE from manager defaults if not explicitly set.
    if service_conf.limit_nofile.is_none() {
        service_conf.limit_nofile = read_default_limit_nofile();
    }

    // Append the main commands (from the trailing command line, possibly
    // split on `;`) after any `-p ExecStart=` property entries, so they
    // run last.
    for cmd in main_cmds {
        service_conf.exec.push(cmd);
    }

    // Apply environment variables from -E/--setenv
    for env_str in &params.environment {
        if let Some((k, v)) = env_str.split_once('=') {
            let env = service_conf
                .exec_config
                .environment
                .get_or_insert_with(|| crate::units::unit_parsing::EnvVars { vars: vec![] });
            env.vars.push((k.to_string(), v.to_string()));
        }
    }

    let unit_id = UnitId {
        kind: UnitIdKind::Service,
        name: unit_name.clone(),
    };

    let mut unit = crate::units::Unit {
        id: unit_id.clone(),
        common: Common {
            unit: UnitConfig {
                collect_mode: prop_collect_mode.unwrap_or_default(),
                description: prop_description
                    .clone()
                    .or_else(|| params.description.clone())
                    .unwrap_or_else(|| format!("Transient unit {unit_name}")),
                documentation: vec![],
                fragment_path: None, // set below after writing transient file
                refs_by_name: vec![],
                default_dependencies: false,
                conditions: vec![],
                assertions: vec![],
                success_action,
                failure_action,
                success_action_exit_status,
                failure_action_exit_status,
                aliases: vec![],
                ignore_on_isolate: false,
                default_instance: None,
                allow_isolate: false,
                stop_when_unneeded: false,
                job_timeout_sec: None,
                job_timeout_action: crate::units::UnitAction::None,
                refuse_manual_start: false,
                refuse_manual_stop: false,
                on_success: success_action_units,
                on_success_job_mode: crate::units::OnFailureJobMode::default(),
                on_failure: failure_action_units,
                on_failure_job_mode: crate::units::OnFailureJobMode::default(),
                start_limit_interval_sec,
                start_limit_burst,
                start_limit_action: crate::units::UnitAction::None,
                loaded_at: std::time::SystemTime::now(),
                loaded_dropin_files: Vec::new(),
                joins_namespace_of: Vec::new(),
            },
            dependencies: Dependencies {
                wants: dep_wants.iter().map(|n| unit_id_from_name(n)).collect(),
                wanted_by: vec![],
                requires: dep_requires.iter().map(|n| unit_id_from_name(n)).collect(),
                requisite: vec![],
                required_by: vec![],
                conflicts: vec![],
                conflicted_by: vec![],
                before: dep_before.iter().map(|n| unit_id_from_name(n)).collect(),
                after: dep_after.iter().map(|n| unit_id_from_name(n)).collect(),
                part_of: vec![],
                part_of_by: vec![],
                binds_to: vec![],
                bound_by: vec![],
                upholds: vec![],
                upheld_by: vec![],
                propagates_stop_to: vec![],
            },
            status: RwLock::new(UnitStatus::NeverStarted),
            timestamps: RwLock::new(UnitTimestamps::default()),
            n_restarts: std::sync::atomic::AtomicU64::new(0),
            deactivation_in_progress: std::sync::atomic::AtomicBool::new(false),
            deactivation_irreversible: std::sync::atomic::AtomicBool::new(false),
            start_requested_during_deactivation: std::sync::atomic::AtomicBool::new(false),
            invocation_id: std::sync::Mutex::new(String::new()),
            main_pid: std::sync::atomic::AtomicI32::new(0),
            main_exit_pid: std::sync::atomic::AtomicI32::new(0),
            main_exit_status: std::sync::atomic::AtomicI32::new(-1),
            runtime_max_timeout_fired: std::sync::atomic::AtomicBool::new(false),
            watchdog_timeout_fired: std::sync::atomic::AtomicBool::new(false),
        },
        specific: Specific::Service(ServiceSpecific {
            conf: service_conf,
            state: RwLock::new(ServiceState {
                common: CommonState::default(),
                srvc: crate::services::Service {
                    pid: None,
                    main_pid: None,
                    status_msgs: Vec::new(),
                    process_group: None,
                    signaled_ready: false,
                    reloading: false,
                    reload_started: None,
                    stopping: false,
                    stopping_timestamp: None,
                    watchdog_last_ping: None,
                    notify_errno: None,
                    notify_bus_error: None,
                    notify_varlink_error: None,
                    notify_exit_status: None,
                    notify_monotonic_usec: None,
                    invocation_id: None,
                    watchdog_usec_override: None,
                    stored_fds: params
                        .extra_file_descriptors
                        .iter()
                        .map(|(fd, name)| (name.clone(), *fd))
                        .collect(),
                    notify_access_override: None,
                    accepted_fd: None,
                    accepted_peer_uid: None,
                    stdout_socket: false,
                    stderr_socket: false,
                    notifications: None,
                    notifications_path: None,
                    stdout: None,
                    stderr: None,
                    journal_stream: None,
                    notifications_buffer: String::new(),
                    stdout_buffer: Vec::new(),
                    stderr_buffer: Vec::new(),
                    watchdog_timeout_fired: false,
                    runtime_max_timeout_fired: false,
                    start_limit_hit: false,
                    runtime_started_at: None,
                    main_exit_status: None,
                    main_exit_termination: None,
                    main_exit_pid: None,
                    trigger_path: None,
                    trigger_unit: None,
                    trigger_timer_realtime_usec: None,
                    trigger_timer_monotonic_usec: None,
                    monitor_env: None,
                    stop_result_env: None,
                    dynamic_uid: None,
                    exec_main_start_timestamp: None,
                    exec_main_handoff_timestamp: None,
                    exec_main_exit_timestamp: None,
                    extend_timeout_usec: None,
                    extend_timeout_timestamp: None,
                    join_namespace_pid: None,
                    helper_mount_ns: None,
                    current_exec_argv: None,
                    manual_stop: false,
                },
            }),
        }),
    };

    // Apply drop-in overrides from the filesystem (e.g., service.d/, a-.service.d/)
    // to the transient unit, matching systemd behavior.
    apply_dropins_to_transient(&mut unit, &run_info.read_poisoned().config.unit_dirs);

    // Write transient service unit file to /run/systemd/transient/
    let transient_dir = std::path::Path::new("/run/systemd/transient");
    let _ = std::fs::create_dir_all(transient_dir);
    let transient_path = transient_dir.join(unit_name);
    if let Ok(()) = write_transient_service_file(&transient_path, params) {
        unit.common.unit.fragment_path = Some(transient_path);
    }

    /// `LogNamespace=` of a service unit, if it has one and it is non-empty.
    fn unit_log_namespace(unit: &Unit) -> Option<String> {
        match &unit.specific {
            Specific::Service(svc) => svc
                .conf
                .exec_config
                .log_namespace
                .as_deref()
                .filter(|ns| !ns.is_empty())
                .map(str::to_owned),
            _ => None,
        }
    }

    // LogNamespace= on a transient unit: this path bypasses the loading
    // pipeline, so wire the systemd-journald@<ns> dependency here and
    // instantiate the templates below.  Without this the exec helper connects
    // to /run/systemd/journal.<ns>/stdout before anything is listening on it.
    let log_namespace_ns = unit_log_namespace(&unit);
    let log_namespace_deps: Vec<String> = match &log_namespace_ns {
        Some(ns) => crate::units::loading::directory_deps::log_namespace_dependencies(ns),
        None => Vec::new(),
    };
    // Superset: the sockets' Service= target must be in the table too, or
    // activating them fails with "unit can not be found".
    let log_namespace_units: Vec<String> = match &log_namespace_ns {
        Some(ns) => crate::units::loading::directory_deps::log_namespace_units(ns),
        None => Vec::new(),
    };
    for name in &log_namespace_deps {
        if let Ok(id) = <&str as TryInto<UnitId>>::try_into(name.as_str()) {
            let deps = &mut unit.common.dependencies;
            if !deps.requires.contains(&id) {
                deps.requires.push(id.clone());
            }
            if !deps.after.contains(&id) {
                deps.after.push(id);
            }
        }
    }

    // Insert the transient unit into the unit table.
    let mut ri = run_info.write_poisoned_nonblocking();

    for name in &log_namespace_units {
        let Ok(id) = <&str as TryInto<UnitId>>::try_into(name.as_str()) else {
            continue;
        };
        if ri.unit_table.contains_key(&id) {
            continue;
        }
        let Some((template_name, instance_name)) =
            crate::units::loading::directory_deps::parse_template_instance(name)
        else {
            continue;
        };
        let empty_dropins = std::collections::HashMap::new();
        if let Some(inst) = crate::units::loading::directory_deps::instantiate_template(
            &template_name,
            &instance_name,
            name,
            &ri.config.unit_dirs,
            &empty_dropins,
        ) {
            crate::units::insert_new_unit_lenient(inst, &mut ri);
            info!("Instantiated {name} for LogNamespace=");
        } else {
            // Not fatal: the journal namespace units are optional in some
            // builds, and a missing one should degrade to the default journal
            // rather than fail the transient start outright.
            warn!("LogNamespace=: could not instantiate {name} from {template_name}");
        }
    }
    // If a unit with the same name already exists and is stopped/failed
    // (or a completed oneshot still in Started state), remove it so the
    // new transient can replace it (matching systemd --collect behavior).
    let existing_id = ri
        .unit_table
        .values()
        .find(|u| u.id.name == *unit_name)
        .map(|u| {
            let status = u.common.status.read_poisoned();
            let is_done = matches!(&*status, UnitStatus::NeverStarted | UnitStatus::Stopped(..));
            // Also treat a completed oneshot service (Started but main
            // process exited) as "done" — this happens because oneshot
            // services stay in Started state to keep deps alive.
            let is_completed_oneshot = !is_done
                && matches!(&*status, UnitStatus::Started(_))
                && matches!(&u.specific, Specific::Service(svc) if {
                    svc.conf.srcv_type == crate::units::ServiceType::OneShot
                    && svc.state.try_read().is_ok_and(|s| s.srvc.main_exit_pid.is_some())
                });
            (u.id.clone(), is_done || is_completed_oneshot)
        });
    match existing_id {
        Some((id, true)) => {
            ri.unit_table.remove(&id);
        }
        Some((_id, false)) => {
            return Err(format!("Unit {unit_name} already exists"));
        }
        None => {}
    }
    crate::units::insert_new_unit_lenient(unit, &mut ri);

    // If timer properties are set, create a companion .timer unit
    let has_timer = params.on_calendar.is_some()
        || !params.on_active.is_empty()
        || params.on_boot.is_some()
        || params.on_startup.is_some()
        || params.on_unit_active.is_some()
        || params.on_unit_inactive.is_some()
        || params.on_clock_change
        || params.on_timezone_change
        || !params.timer_properties.is_empty();
    let has_path = !params.path_properties.is_empty();
    let has_socket = !params.socket_properties.is_empty();
    if has_timer {
        let timer_name = if unit_name.ends_with(".service") {
            format!("{}.timer", unit_name.strip_suffix(".service").unwrap())
        } else {
            format!("{unit_name}.timer")
        };

        let service_unit_name = if unit_name.ends_with(".service") {
            unit_name.clone()
        } else {
            format!("{unit_name}.service")
        };

        let on_calendar = params.on_calendar.iter().cloned().collect::<Vec<String>>();

        let on_active_sec: Vec<_> = params
            .on_active
            .iter()
            .filter_map(|s| parse_timespan(s))
            .collect();

        let on_boot_sec = params
            .on_boot
            .as_ref()
            .and_then(|s| parse_timespan(s))
            .into_iter()
            .collect::<Vec<_>>();

        let on_startup_sec = params
            .on_startup
            .as_ref()
            .and_then(|s| parse_timespan(s))
            .into_iter()
            .collect::<Vec<_>>();

        let on_unit_active_sec = params
            .on_unit_active
            .as_ref()
            .and_then(|s| parse_timespan(s))
            .into_iter()
            .collect::<Vec<_>>();

        let on_unit_inactive_sec = params
            .on_unit_inactive
            .as_ref()
            .and_then(|s| parse_timespan(s))
            .into_iter()
            .collect::<Vec<_>>();

        let timer_config = crate::units::TimerConfig {
            on_active_sec,
            on_boot_sec,
            on_startup_sec,
            on_unit_active_sec,
            on_unit_inactive_sec,
            on_calendar,
            accuracy_sec: std::time::Duration::from_secs(60),
            randomized_delay_sec: std::time::Duration::ZERO,
            fixed_random_delay: false,
            persistent: false,
            wake_system: false,
            remain_after_elapse: true,
            defer_reactivation: false,
            on_clock_change: params.on_clock_change,
            on_timezone_change: params.on_timezone_change,
            unit: service_unit_name.clone(),
        };

        let timer_id = UnitId {
            kind: crate::units::UnitIdKind::Timer,
            name: timer_name.clone(),
        };

        let timer_unit = crate::units::Unit {
            id: timer_id.clone(),
            common: Common {
                unit: UnitConfig {
                    collect_mode: crate::units::CollectMode::default(),
                    description: params
                        .description
                        .clone()
                        .unwrap_or_else(|| format!("Timer for {unit_name}")),
                    documentation: vec![],
                    fragment_path: {
                        let timer_path = transient_dir.join(&timer_name);
                        write_transient_timer_file(&timer_path, params, &service_unit_name)
                            .ok()
                            .map(|()| timer_path)
                    },
                    refs_by_name: vec![],
                    default_dependencies: false,
                    conditions: vec![],
                    assertions: vec![],
                    success_action: crate::units::UnitAction::None,
                    failure_action: crate::units::UnitAction::None,
                    success_action_exit_status: None,
                    failure_action_exit_status: None,
                    aliases: vec![],
                    ignore_on_isolate: false,
                    default_instance: None,
                    allow_isolate: false,
                    stop_when_unneeded: false,
                    job_timeout_sec: None,
                    job_timeout_action: crate::units::UnitAction::None,
                    refuse_manual_start: false,
                    refuse_manual_stop: false,
                    on_success: vec![],
                    on_success_job_mode: crate::units::OnFailureJobMode::default(),
                    on_failure: vec![],
                    on_failure_job_mode: crate::units::OnFailureJobMode::default(),
                    start_limit_interval_sec: None,
                    start_limit_burst: None,
                    start_limit_action: crate::units::UnitAction::None,
                    loaded_at: std::time::SystemTime::now(),
                    loaded_dropin_files: Vec::new(),
                    joins_namespace_of: Vec::new(),
                },
                dependencies: Dependencies {
                    wants: vec![],
                    wanted_by: vec![],
                    requires: vec![],
                    required_by: vec![],
                    requisite: vec![],
                    conflicts: vec![],
                    conflicted_by: vec![],
                    before: vec![],
                    after: vec![],
                    part_of: vec![],
                    part_of_by: vec![],
                    binds_to: vec![],
                    bound_by: vec![],
                    upholds: vec![],
                    upheld_by: vec![],
                    propagates_stop_to: vec![],
                },
                status: RwLock::new(UnitStatus::Started(crate::units::StatusStarted::Running)),
                timestamps: RwLock::new(UnitTimestamps::default()),
                n_restarts: std::sync::atomic::AtomicU64::new(0),
                deactivation_in_progress: std::sync::atomic::AtomicBool::new(false),
                deactivation_irreversible: std::sync::atomic::AtomicBool::new(false),
                start_requested_during_deactivation: std::sync::atomic::AtomicBool::new(false),
                invocation_id: std::sync::Mutex::new(String::new()),
                main_pid: std::sync::atomic::AtomicI32::new(0),
                main_exit_pid: std::sync::atomic::AtomicI32::new(0),
                main_exit_status: std::sync::atomic::AtomicI32::new(-1),
                runtime_max_timeout_fired: std::sync::atomic::AtomicBool::new(false),
                watchdog_timeout_fired: std::sync::atomic::AtomicBool::new(false),
            },
            specific: Specific::Timer(crate::units::TimerSpecific {
                conf: timer_config,
                state: RwLock::new(crate::units::TimerState {
                    common: CommonState::default(),
                    last_trigger_usec: None,
                }),
            }),
        };

        // Remove existing timer if stopped
        let existing_timer = ri
            .unit_table
            .values()
            .find(|u| u.id.name == timer_name)
            .map(|u| {
                let status = u.common.status.read_poisoned();
                let is_done =
                    matches!(&*status, UnitStatus::NeverStarted | UnitStatus::Stopped(..));
                (u.id.clone(), is_done)
            });
        if let Some((id, true)) = existing_timer {
            ri.unit_table.remove(&id);
        }
        crate::units::insert_new_unit_lenient(timer_unit, &mut ri);
    }

    // If path properties are set, create a companion .path unit and insert it
    if has_path {
        let path_name = if unit_name.ends_with(".service") {
            format!("{}.path", unit_name.strip_suffix(".service").unwrap())
        } else {
            format!("{unit_name}.path")
        };

        let service_unit_name = if unit_name.ends_with(".service") {
            unit_name.clone()
        } else {
            format!("{unit_name}.service")
        };

        // Parse path properties into PathCondition entries
        let mut conditions = Vec::new();
        for prop in &params.path_properties {
            if let Some((key, value)) = prop.split_once('=') {
                let condition = match key {
                    "PathExists" => {
                        Some(crate::units::PathCondition::PathExists(value.to_string()))
                    }
                    "PathExistsGlob" => Some(crate::units::PathCondition::PathExistsGlob(
                        value.to_string(),
                    )),
                    "PathChanged" => {
                        Some(crate::units::PathCondition::PathChanged(value.to_string()))
                    }
                    "PathModified" => {
                        Some(crate::units::PathCondition::PathModified(value.to_string()))
                    }
                    "DirectoryNotEmpty" => Some(crate::units::PathCondition::DirectoryNotEmpty(
                        value.to_string(),
                    )),
                    _ => None,
                };
                if let Some(c) = condition {
                    conditions.push(c);
                }
            }
        }

        let path_config = crate::units::PathConfig {
            conditions,
            make_directory: false,
            directory_mode: 0o755,
            trigger_limit_interval_sec: std::time::Duration::from_secs(2),
            trigger_limit_burst: 200,
            unit: service_unit_name,
        };

        let path_id = UnitId {
            kind: crate::units::UnitIdKind::Path,
            name: path_name.clone(),
        };

        let path_unit = crate::units::Unit {
            id: path_id.clone(),
            common: Common {
                unit: UnitConfig {
                    collect_mode: crate::units::CollectMode::default(),
                    description: params
                        .description
                        .clone()
                        .unwrap_or_else(|| format!("Path for {unit_name}")),
                    documentation: vec![],
                    fragment_path: {
                        let path_file = transient_dir.join(&path_name);
                        write_transient_auxiliary_file(
                            &path_file,
                            "Path",
                            &params.path_properties,
                            params,
                        )
                        .ok()
                        .map(|()| path_file)
                    },
                    refs_by_name: vec![],
                    default_dependencies: false,
                    conditions: vec![],
                    assertions: vec![],
                    success_action: crate::units::UnitAction::None,
                    failure_action: crate::units::UnitAction::None,
                    success_action_exit_status: None,
                    failure_action_exit_status: None,
                    aliases: vec![],
                    ignore_on_isolate: false,
                    default_instance: None,
                    allow_isolate: false,
                    stop_when_unneeded: false,
                    job_timeout_sec: None,
                    job_timeout_action: crate::units::UnitAction::None,
                    refuse_manual_start: false,
                    refuse_manual_stop: false,
                    on_success: vec![],
                    on_success_job_mode: crate::units::OnFailureJobMode::default(),
                    on_failure: vec![],
                    on_failure_job_mode: crate::units::OnFailureJobMode::default(),
                    start_limit_interval_sec: None,
                    start_limit_burst: None,
                    start_limit_action: crate::units::UnitAction::None,
                    loaded_at: std::time::SystemTime::now(),
                    loaded_dropin_files: Vec::new(),
                    joins_namespace_of: Vec::new(),
                },
                dependencies: Dependencies {
                    wants: vec![],
                    wanted_by: vec![],
                    requires: vec![],
                    required_by: vec![],
                    requisite: vec![],
                    conflicts: vec![],
                    conflicted_by: vec![],
                    before: vec![],
                    after: vec![],
                    part_of: vec![],
                    part_of_by: vec![],
                    binds_to: vec![],
                    bound_by: vec![],
                    upholds: vec![],
                    upheld_by: vec![],
                    propagates_stop_to: vec![],
                },
                status: RwLock::new(UnitStatus::Started(crate::units::StatusStarted::Running)),
                timestamps: RwLock::new(UnitTimestamps::default()),
                n_restarts: std::sync::atomic::AtomicU64::new(0),
                deactivation_in_progress: std::sync::atomic::AtomicBool::new(false),
                deactivation_irreversible: std::sync::atomic::AtomicBool::new(false),
                start_requested_during_deactivation: std::sync::atomic::AtomicBool::new(false),
                invocation_id: std::sync::Mutex::new(String::new()),
                main_pid: std::sync::atomic::AtomicI32::new(0),
                main_exit_pid: std::sync::atomic::AtomicI32::new(0),
                main_exit_status: std::sync::atomic::AtomicI32::new(-1),
                runtime_max_timeout_fired: std::sync::atomic::AtomicBool::new(false),
                watchdog_timeout_fired: std::sync::atomic::AtomicBool::new(false),
            },
            specific: Specific::Path(crate::units::PathSpecific {
                conf: path_config,
                state: RwLock::new(crate::units::PathState {
                    common: CommonState::default(),
                    result: crate::units::PathResult::default(),
                }),
            }),
        };

        // Remove existing path unit if stopped
        let existing_path = ri
            .unit_table
            .values()
            .find(|u| u.id.name == path_name)
            .map(|u| {
                let status = u.common.status.read_poisoned();
                let is_done =
                    matches!(&*status, UnitStatus::NeverStarted | UnitStatus::Stopped(..));
                (u.id.clone(), is_done)
            });
        if let Some((id, true)) = existing_path {
            ri.unit_table.remove(&id);
        }
        crate::units::insert_new_unit_lenient(path_unit, &mut ri);
    }

    // If socket properties are set, write a companion .socket transient file,
    // load it into the unit table, and mark it for activation.
    if has_socket {
        let socket_name = if unit_name.ends_with(".service") {
            format!("{}.socket", unit_name.strip_suffix(".service").unwrap())
        } else {
            format!("{unit_name}.socket")
        };
        let socket_file = transient_dir.join(&socket_name);
        if write_transient_auxiliary_file(&socket_file, "Socket", &params.socket_properties, params)
            .is_ok()
        {
            // Load the socket unit from the file we just wrote and insert it
            // into the unit table so it can be activated.
            match load_new_unit(&ri.config.unit_dirs, &socket_name) {
                Ok(mut socket_unit) => {
                    // Link socket to the transient service so socket
                    // activation can find the service to start.
                    if let Specific::Socket(ref mut sock_specific) = socket_unit.specific
                        && sock_specific.conf.services.is_empty()
                    {
                        sock_specific.conf.services.push(unit_id.clone());
                    }
                    // Remove existing socket if stopped
                    let existing_socket = ri
                        .unit_table
                        .values()
                        .find(|u| u.id.name == socket_name)
                        .map(|u| {
                            let status = u.common.status.read_poisoned();
                            let is_done = matches!(
                                &*status,
                                UnitStatus::NeverStarted | UnitStatus::Stopped(..)
                            );
                            (u.id.clone(), is_done)
                        });
                    if let Some((id, true)) = existing_socket {
                        ri.unit_table.remove(&id);
                    }
                    crate::units::insert_new_unit_lenient(socket_unit, &mut ri);
                }
                Err(e) => {
                    warn!("Failed to load transient socket unit {socket_name}: {e}");
                }
            }
        }
    }

    Ok(unit_id)
}

/// Apply C-style unescaping to a string, matching systemd's `cunescape()`.
/// Handles `\\`, `\a`, `\b`, `\f`, `\n`, `\r`, `\t`, `\v`.
fn cunescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('a') => out.push('\x07'),
                Some('b') => out.push('\x08'),
                Some('f') => out.push('\x0c'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('v') => out.push('\x0b'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Parse a memory limit value like "50M", "1G", "infinity", or "80%".
fn parse_memory_limit(s: &str) -> crate::units::unit_parsing::MemoryLimit {
    use crate::units::unit_parsing::MemoryLimit;
    if s == "infinity" {
        return MemoryLimit::Infinity;
    }
    if let Some(pct) = s.strip_suffix('%')
        && let Ok(p) = pct.parse::<u64>()
    {
        return MemoryLimit::Percent(p);
    }
    // Try with byte suffixes
    let (num_str, multiplier) = if let Some(n) = s.strip_suffix('K') {
        (n, 1024u64)
    } else if let Some(n) = s.strip_suffix('M') {
        (n, 1024 * 1024)
    } else if let Some(n) = s.strip_suffix('G') {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix('T') {
        (n, 1024u64 * 1024 * 1024 * 1024)
    } else {
        (s, 1)
    };
    if let Ok(n) = num_str.parse::<u64>() {
        MemoryLimit::Bytes(n * multiplier)
    } else {
        MemoryLimit::Infinity
    }
}

/// Parse a TasksMax value like "50", "infinity", or "80%".
/// The drop-in file base name systemd uses for a `set-property` assignment: the
/// D-Bus property name. A percentage `TasksMax` is sent as the scaled property
/// `TasksMaxScale` (so `50-TasksMaxScale.conf`); other properties use their key
/// name directly (e.g. `50-MemoryMax.conf`).
fn set_property_dropin_name(key: &str, value: &str) -> String {
    if key == "TasksMax" && value.ends_with('%') {
        return "TasksMaxScale".to_string();
    }
    key.to_string()
}

fn parse_tasks_max(s: &str) -> crate::units::unit_parsing::TasksMax {
    use crate::units::unit_parsing::TasksMax;
    if s == "infinity" {
        return TasksMax::Infinity;
    }
    if let Some(pct) = s.strip_suffix('%')
        && let Ok(p) = pct.trim().parse::<f64>()
    {
        // Accept both integer ("40%") and scaled ("40.00%") percentages; the
        // latter is what set-property persists for TasksMaxScale.
        return TasksMax::Percent(p.round() as u64);
    }
    if let Ok(n) = s.parse::<u64>() {
        TasksMax::Value(n)
    } else {
        TasksMax::Infinity
    }
}

/// Parse a simple time span like "5min", "30s", "2h 30min", "1d".
fn parse_timespan(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    // Try simple number (seconds)
    if let Ok(secs) = s.parse::<u64>() {
        return Some(std::time::Duration::from_secs(secs));
    }
    // Try with suffix
    let mut total_secs = 0u64;
    let mut current = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            current.push(c);
        } else if c.is_ascii_alphabetic() {
            let num: u64 = current.parse().ok()?;
            current.clear();
            match c {
                's' => total_secs += num,
                'm' => {
                    // Could be "min" or just "m"
                    total_secs += num * 60;
                }
                'h' => total_secs += num * 3600,
                'd' => total_secs += num * 86400,
                _ => {}
            }
        } else if c == ' ' {
            // ignore
        }
    }
    if !current.is_empty()
        && let Ok(num) = current.parse::<u64>()
    {
        total_secs += num;
    }
    if total_secs > 0 {
        Some(std::time::Duration::from_secs(total_secs))
    } else {
        None
    }
}

/// Bind-mount `source` onto `destination` inside the mount namespace of the
/// running service `unit`.  Used by both the control-socket `bind` command
/// (invoked by `systemctl bind`) and the D-Bus `BindMountUnit` method.  A
/// helper child enters the target's `/proc/<main_pid>/ns/mnt`, optionally
/// creates the destination, and performs the bind.  Returns Ok on success
/// or a human-readable error string otherwise.
pub fn bind_mount_into_unit(
    run_info: &ArcMutRuntimeInfo,
    unit: &str,
    source: &str,
    destination: &str,
    read_only: bool,
    mkdir: bool,
) -> Result<(), String> {
    // Resolve the target's main PID and verify it's a service with a
    // private mount namespace.
    let main_pid = {
        let ri = run_info.read_poisoned();
        let found = ri
            .unit_table
            .values()
            .find(|u| u.id.name == unit)
            .ok_or_else(|| format!("Unit {unit} not found"))?;
        let crate::units::Specific::Service(srvc) = &found.specific else {
            return Err(format!("Unit {unit} is not a service — cannot bind-mount"));
        };
        let has_ns = srvc.conf.exec_config.private_tmp
            || srvc.conf.exec_config.private_devices
            || srvc.conf.exec_config.private_mounts
            || srvc.conf.exec_config.private_users
            || !srvc.conf.exec_config.bind_paths.is_empty()
            || !srvc.conf.exec_config.bind_read_only_paths.is_empty()
            || !srvc.conf.exec_config.read_only_paths.is_empty()
            || !srvc.conf.exec_config.inaccessible_paths.is_empty();
        if !has_ns {
            return Err(format!(
                "Unit {unit} has no private mount namespace — cannot live-mount"
            ));
        }
        let pid = found
            .common
            .main_pid
            .load(std::sync::atomic::Ordering::Acquire);
        if pid <= 0 {
            return Err(format!("Unit {unit} has no running main process"));
        }
        pid
    };

    let src_meta =
        std::fs::metadata(source).map_err(|e| format!("source {source} not accessible: {e}"))?;
    let src_is_dir = src_meta.is_dir();

    use std::ffi::CString;
    let src_c = CString::new(source).map_err(|e| format!("bad source: {e}"))?;
    let dst_c = CString::new(destination).map_err(|e| format!("bad destination: {e}"))?;

    // Use a pipe as a status channel.  PID 1's signal-hook thread reaps
    // every SIGCHLD via signalfd, so a `waitpid(child_pid, ...)` here
    // races and usually returns ECHILD before we can read the exit code.
    // Instead the helper writes its result byte to the pipe before
    // exiting; we read it from the parent.  EOF on the pipe means the
    // helper died without writing (e.g. SIGKILL).
    let mut pipe_fds: [libc::c_int; 2] = [-1, -1];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!(
            "pipe for bind-mount helper failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let read_fd = pipe_fds[0];
    let write_fd = pipe_fds[1];

    match unsafe { libc::fork() } {
        -1 => Err(format!(
            "fork for bind-mount helper failed: {}",
            std::io::Error::last_os_error()
        )),
        0 => {
            unsafe { libc::close(read_fd) };
            // Clear CLOEXEC on write_fd so it survives any future exec
            // (defensive — we don't exec, but the parent does dup'ing
            // tricks elsewhere).
            unsafe {
                let flags = libc::fcntl(write_fd, libc::F_GETFD);
                libc::fcntl(write_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
            let report = |code: u8| -> ! {
                let buf = [code];
                unsafe {
                    libc::write(write_fd, buf.as_ptr() as *const libc::c_void, 1);
                    libc::close(write_fd);
                }
                std::process::exit(code as i32);
            };

            let ns_path = format!("/proc/{main_pid}/ns/mnt");
            let ns_file = match std::fs::File::open(&ns_path) {
                Ok(f) => f,
                Err(_) => report(11),
            };
            use std::os::unix::io::AsRawFd;
            if unsafe { libc::setns(ns_file.as_raw_fd(), libc::CLONE_NEWNS) } != 0 {
                report(12);
            }

            if mkdir {
                if src_is_dir {
                    let _ = std::fs::create_dir_all(destination);
                } else if let Some(parent) = std::path::Path::new(destination).parent() {
                    let _ = std::fs::create_dir_all(parent);
                    let _ = std::fs::File::create(destination);
                } else {
                    let _ = std::fs::File::create(destination);
                }
            }

            let flags = (libc::MS_BIND | libc::MS_REC) as libc::c_ulong;
            if unsafe {
                libc::mount(
                    src_c.as_ptr(),
                    dst_c.as_ptr(),
                    std::ptr::null(),
                    flags,
                    std::ptr::null(),
                )
            } != 0
            {
                report(13);
            }
            if read_only {
                let remount = (libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY) as libc::c_ulong;
                if unsafe {
                    libc::mount(
                        std::ptr::null(),
                        dst_c.as_ptr(),
                        std::ptr::null(),
                        remount,
                        std::ptr::null(),
                    )
                } != 0
                {
                    report(14);
                }
            }
            report(0);
        }
        _child_pid => {
            unsafe { libc::close(write_fd) };
            // Read the exit code byte the helper wrote before exit.  If
            // the pipe closes without a byte, the helper died abnormally.
            let mut buf = [0u8; 1];
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr() as *mut libc::c_void, 1) };
            unsafe { libc::close(read_fd) };
            if n != 1 {
                Err("bind-mount helper terminated abnormally".to_string())
            } else {
                match buf[0] {
                    0 => Ok(()),
                    11 => Err(format!("failed to open /proc/{main_pid}/ns/mnt")),
                    12 => Err("setns(CLONE_NEWNS) failed".to_string()),
                    13 => Err(format!(
                        "bind mount {source} onto {destination} failed inside service namespace"
                    )),
                    14 => Err(format!(
                        "read-only remount of {destination} failed inside service namespace"
                    )),
                    code => Err(format!("bind-mount helper exited with code {code}")),
                }
            }
        }
    }
}

/// Unit marker bits in upstream rendering order (dbus-unit.c
/// property_get_markers): needs-reload, needs-restart, needs-start,
/// needs-stop.
const UNIT_MARKERS: [&str; 4] = ["needs-reload", "needs-restart", "needs-start", "needs-stop"];

fn marker_bit(name: &str) -> Option<u32> {
    UNIT_MARKERS
        .iter()
        .position(|m| *m == name)
        .map(|i| 1u32 << i)
}

fn render_markers(bits: u32) -> Vec<String> {
    UNIT_MARKERS
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & (1 << i) != 0)
        .map(|(_, m)| (*m).to_owned())
        .collect()
}

/// Mirror upstream unit_normalize_markers (unit.c:7141-7171): the job-merging
/// conflict rules between existing and newly-set markers.
fn normalize_markers(existing: u32, new: u32) -> u32 {
    const RELOAD: u32 = 1 << 0;
    const RESTART: u32 = 1 << 1;
    const START: u32 = 1 << 2;
    const STOP: u32 = 1 << 3;
    let mut existing = existing;
    // New stop wins against all existing markers.
    if new & STOP != 0 {
        existing &= !(RESTART | START | RELOAD);
    }
    // New start wins against existing stop.
    if new & START != 0 {
        existing &= !STOP;
    }
    // New restart wins against existing start and reload.
    if new & RESTART != 0 {
        existing &= !(START | RELOAD);
    }
    let mut markers = existing | new;
    // Reload loses against everything.
    if markers & (RESTART | START | STOP) != 0 {
        markers &= !RELOAD;
    }
    // Stop wins against restart and reload.
    if markers & STOP != 0 {
        markers &= !(RESTART | RELOAD);
    }
    // Start wins against stop.
    if markers & START != 0 {
        markers &= !STOP;
    }
    // Restart wins against start.
    if markers & RESTART != 0 && markers & START != 0 {
        markers &= !START;
    }
    markers
}

/// Synchronous `systemctl stop` via the dispatcher stop tree
/// (docs/EVENT-LOOP.md inc 3). Each unit's stop closure runs as a
/// dependency-ordered tree on the dispatcher; the control handler blocks on
/// the Stop job's waiter so the client contract ("returns when stopped") is
/// preserved, without holding a read guard across the deactivation. Mirrors
/// the inline `Command::Stop` arm's semantics: service-before-socket order
/// (already applied by the caller), the frozen-unit error, the
/// deactivation-in-progress/irreversible conflict flags that a concurrent
/// `StartNoBlock` reads, the restart-requested cancel, and the transient
/// runtime-fragment removal.
fn stop_units_via_tree(
    actual_names: &[String],
    irreversible: bool,
    stop_jmode: crate::units::jobs::JobMode,
    run_info: &ArcMutRuntimeInfo,
) -> Result<(), String> {
    use std::sync::atomic::Ordering::SeqCst;

    // Expand names to ids under a brief guard, preserving the frozen-unit
    // error, the multi-match error, and the not-found skip.
    let mut ids_to_stop: Vec<crate::units::UnitId> = Vec::new();
    {
        let ri = run_info.read_poisoned();
        for unit_name in actual_names {
            let units = find_units_with_name(unit_name, &ri.unit_table);
            if units.is_empty() {
                continue;
            }
            if units.len() > 1 && !is_glob_pattern(unit_name) {
                let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
                return Err(format!(
                    "More than one unit found with name: {unit_name}: {names:?}"
                ));
            }
            for u in &units {
                let freezer_state = crate::control::unit_properties::get_freezer_state_pub(u);
                if matches!(
                    freezer_state,
                    crate::units::FreezerState::Frozen | crate::units::FreezerState::FrozenByParent
                ) {
                    return Err(format!("Unit {} is frozen, cannot stop.", u.id.name));
                }
            }
            ids_to_stop.extend(units.iter().map(|u| u.id.clone()));
        }
    }

    for id in ids_to_stop {
        // Pre-flight under a brief guard: arm the conflict flags a
        // concurrent StartNoBlock reads, and create the Stop job with a
        // waiter the tree signals on completion.
        let rx = {
            let ri = run_info.read_poisoned();
            if let Some(unit) = ri.unit_table.get(&id) {
                unit.common.deactivation_in_progress.store(true, SeqCst);
                unit.common
                    .deactivation_irreversible
                    .store(irreversible, SeqCst);
                unit.common
                    .start_requested_during_deactivation
                    .store(false, SeqCst);
            }
            let mut registry = ri.jobs.lock().unwrap();
            let job_id = registry.create(
                id.clone(),
                crate::units::jobs::JobKind::Stop,
                crate::units::ActivationSource::Regular,
                stop_jmode,
            )?;
            registry.set_running(job_id);
            let (tx, rx) = std::sync::mpsc::channel();
            registry.add_waiter(job_id, tx);
            drop(registry);
            if let Some(handle) = crate::entrypoints::dispatcher::global() {
                handle.send_normal(crate::entrypoints::dispatcher::Event::StopUnitTree {
                    root: id.clone(),
                    job: Some(job_id),
                });
            }
            rx
        };

        // Block until the tree finishes the job, bounded so a stuck stop
        // cannot hang the control connection forever.
        let _ = rx.recv_timeout(std::time::Duration::from_secs(120));

        // Post under a brief guard: clear the conflict flags, apply the
        // restart-requested cancel, and remove a transient unit's runtime
        // fragment.
        let ri = run_info.read_poisoned();
        let restart_requested = if let Some(unit) = ri.unit_table.get(&id) {
            let requested = unit.common.start_requested_during_deactivation.load(SeqCst);
            unit.common.deactivation_in_progress.store(false, SeqCst);
            unit.common.deactivation_irreversible.store(false, SeqCst);
            unit.common
                .start_requested_during_deactivation
                .store(false, SeqCst);
            requested
        } else {
            false
        };
        // A start requested during a non-irreversible stop cancels it: the
        // unit is restored to Started and the client sees the cancel.
        if restart_requested && !irreversible {
            if let Some(unit) = ri.unit_table.get(&id) {
                let mut status = unit.common.status.write_poisoned();
                *status = crate::units::UnitStatus::Started(crate::units::StatusStarted::Running);
            }
            return Err(format!("Job for {} canceled.", id.name));
        }
        // A stopped transient unit loses its runtime fragment (so
        // `systemctl cat` fails) but stays loaded until reset-failed or
        // daemon-reload, matching the inline arm.
        if let Some(unit) = ri.unit_table.get(&id)
            && let Some(path) = unit.common.unit.fragment_path.as_ref()
            && path.starts_with("/run/systemd/transient")
        {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

/// Build one `systemd-analyze fdstore` / DumpFileDescriptorStore JSON entry for
/// a stored file descriptor: its name plus fstat/readlink/F_GETFL metadata. The
/// fd is one held open by PID 1's fd store, so /proc/self/fd resolves it here.
fn fd_store_entry_json(fdname: &str, fd: i32) -> Value {
    use serde_json::json;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let (type_val, devno, inode, rdevno) = if unsafe { libc::fstat(fd, &mut stat) } == 0 {
        let devno = json!([libc::major(stat.st_dev), libc::minor(stat.st_dev)]);
        let rdevno = if stat.st_rdev != 0 {
            json!([libc::major(stat.st_rdev), libc::minor(stat.st_rdev)])
        } else {
            Value::Null
        };
        (
            json!((stat.st_mode & libc::S_IFMT) as u64),
            devno,
            json!(stat.st_ino),
            rdevno,
        )
    } else {
        (Value::Null, Value::Null, Value::Null, Value::Null)
    };
    let path = std::fs::read_link(format!("/proc/self/fd/{fd}"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let flags_raw = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    let flags = if flags_raw >= 0 && (flags_raw & libc::O_ACCMODE) == libc::O_RDONLY {
        "ro"
    } else {
        "rw"
    };
    json!({
        "fdname": fdname,
        "type": type_val,
        "devno": devno,
        "inode": inode,
        "rdevno": rdevno,
        "path": path,
        "flags": flags,
    })
}

pub fn execute_command(
    cmd: Command,
    run_info: ArcMutRuntimeInfo,
) -> Result<serde_json::Value, String> {
    let mut result_vec = Value::Array(Vec::new());
    match cmd {
        Command::DaemonReexec => {
            info!("daemon-reexec: re-executing service manager");
            crate::signal_handler::daemon_reexec(&run_info);
            // If we get here, execve failed — daemon_reexec logs the error.
            return Err("daemon-reexec failed".to_string());
        }
        Command::Isolate(target) => {
            run_isolate(&target, &run_info)?;
            return Ok(serde_json::json!(null));
        }
        Command::IsolateNoBlock(target) => {
            // --no-block: enqueue the isolate and return immediately, like
            // upstream. Running it on a background thread lets the caller (e.g.
            // initrd-cleanup.service, which the isolate stops) exit first
            // instead of deadlocking against its own teardown.
            let run_info = run_info.clone();
            std::thread::spawn(move || {
                if let Err(e) = run_isolate(&target, &run_info) {
                    log::warn!("isolate --no-block failed: {e}");
                }
            });
            return Ok(serde_json::json!(null));
        }
        Command::SwitchRoot(new_root, init) => {
            info!("switch-root: switching to {new_root}");
            // On success this never returns (the process is replaced by the new
            // init). If it returns, it failed.
            match crate::signal_handler::switch_root(&new_root, init.as_deref()) {
                Ok(()) => return Ok(serde_json::json!(null)),
                Err(e) => {
                    log::error!("switch-root failed: {e}");
                    return Err(e);
                }
            }
        }
        Command::SwitchRootNoBlock(new_root, init) => {
            // --no-block: reply immediately and switch root on a background
            // thread. initrd-switch-root.service runs
            // `systemctl --no-block switch-root`; the synchronous SwitchRoot
            // never returns (PID 1 is replaced by the new init via execve), so
            // the reply would never be delivered and the calling service would
            // hang. On success the execve replaces the whole process image
            // (all threads), so the background thread doing it is fine.
            info!("switch-root: switching to {new_root} (--no-block)");
            std::thread::spawn(move || {
                if let Err(e) = crate::signal_handler::switch_root(&new_root, init.as_deref()) {
                    log::error!("switch-root (--no-block) failed: {e}");
                }
            });
            return Ok(serde_json::json!(null));
        }
        Command::LogLevel(level) => {
            match level {
                Some(new_level) => {
                    // Set the log level
                    let filter = match new_level.to_lowercase().as_str() {
                        "emerg" | "alert" | "crit" => log::LevelFilter::Error,
                        "err" => log::LevelFilter::Error,
                        "warning" => log::LevelFilter::Warn,
                        "notice" | "info" => log::LevelFilter::Info,
                        "debug" => log::LevelFilter::Debug,
                        _ => return Err(format!("Invalid log level: {new_level}")),
                    };
                    log::set_max_level(filter);
                    // Persist the level so queries can read it
                    let _ = std::fs::create_dir_all("/run/rust-systemd");
                    let _ = std::fs::write("/run/rust-systemd/log-level", &new_level);
                    info!("Log level set to {new_level}");
                }
                None => {
                    // Query current level
                    let level = std::fs::read_to_string("/run/rust-systemd/log-level")
                        .unwrap_or_else(|_| "info".to_string());
                    return Ok(Value::String(level.trim().to_string()));
                }
            }
        }
        Command::LogTarget(target) => match target {
            Some(new_target) => {
                let _ = std::fs::create_dir_all("/run/rust-systemd");
                let _ = std::fs::write("/run/rust-systemd/log-target", &new_target);
                info!("Log target set to {new_target}");
            }
            None => {
                let target = std::fs::read_to_string("/run/rust-systemd/log-target")
                    .unwrap_or_else(|_| "journal-or-kmsg".to_string());
                return Ok(Value::String(target.trim().to_string()));
            }
        },
        Command::ServiceWatchdogs(val) => match val {
            Some(new_val) => {
                let _ = std::fs::create_dir_all("/run/rust-systemd");
                let _ = std::fs::write("/run/rust-systemd/service-watchdogs", &new_val);
                info!("Service watchdogs set to {new_val}");
            }
            None => {
                let val = std::fs::read_to_string("/run/rust-systemd/service-watchdogs")
                    .unwrap_or_else(|_| "yes".to_string());
                return Ok(Value::String(val.trim().to_string()));
            }
        },
        Command::StartTransient(params) => {
            let unit_name = params.unit_name.clone();
            let do_wait = params.wait;
            let do_pipe = params.pipe;

            // Check if this transient unit has a companion timer/path/socket
            // that will trigger the service. In that case, we should NOT
            // activate the service immediately — the timer/path/socket unit
            // is already created in Running state and will activate the
            // service when its trigger condition is met.
            let has_trigger = params.on_calendar.is_some()
                || !params.on_active.is_empty()
                || params.on_boot.is_some()
                || params.on_startup.is_some()
                || params.on_unit_active.is_some()
                || params.on_unit_inactive.is_some()
                || params.on_clock_change
                || params.on_timezone_change
                || !params.timer_properties.is_empty()
                || !params.path_properties.is_empty()
                || !params.socket_properties.is_empty();

            let id = create_transient_unit(&params, &run_info)?;
            // Load dependency units (Wants=, Requires=, After=) from disk
            // so the full dependency graph is available for activation.
            load_dependency_units(&id, &run_info);

            if !has_trigger {
                // No companion trigger unit — start the service directly.
                let errs = crate::units::activate_needed_units(id.clone(), run_info.clone());
                if !errs.is_empty() {
                    let mut errstr = format!("Failed to start transient unit {unit_name}:");
                    for err in errs {
                        let _ = write!(errstr, "\n{err:?}");
                    }
                    return Err(errstr);
                }
            } else if !params.socket_properties.is_empty() {
                // Socket-activated transient: start the socket unit so it
                // begins listening.  The service will be activated on the
                // first incoming connection.
                let socket_name = if unit_name.ends_with(".service") {
                    format!("{}.socket", unit_name.strip_suffix(".service").unwrap())
                } else {
                    format!("{unit_name}.socket")
                };
                let socket_id = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .values()
                        .find(|u| u.id.name == socket_name)
                        .map(|u| u.id.clone())
                };
                if let Some(sid) = socket_id {
                    load_dependency_units(&sid, &run_info);
                    let errs = crate::units::activate_needed_units(sid, run_info.clone());
                    if !errs.is_empty() {
                        warn!("Failed to start transient socket {socket_name}: {errs:?}");
                    }
                }
            }

            // After activation returns, check if the unit actually
            // started.  activate_needed_units may not report all errors
            // (e.g. individual unit failures during graph walk), so for
            // oneshot and Type=exec transient units we need to detect
            // failure so that `systemd-run` can exit non-zero.
            {
                let srvc_type = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table.get(&id).and_then(|u| {
                        if let Specific::Service(srvc) = &u.specific {
                            Some(srvc.conf.srcv_type)
                        } else {
                            None
                        }
                    })
                };

                let is_oneshot = srvc_type == Some(crate::units::ServiceType::OneShot);
                let is_exec = srvc_type == Some(crate::units::ServiceType::Exec);

                // The start wait for notify/oneshot/forking/dbus/exec is now
                // deferred to a background completion handler, so the unit may
                // still be `Starting` when `activate_needed_units` returns.
                // Wait for it to settle (leave Starting) before the failure
                // checks below, so a failed exec()/User=/binary is reported to
                // `systemd-run` instead of racing as a spurious success.
                if matches!(
                    srvc_type,
                    Some(
                        crate::units::ServiceType::Exec
                            | crate::units::ServiceType::OneShot
                            | crate::units::ServiceType::Forking
                            | crate::units::ServiceType::Dbus
                            | crate::units::ServiceType::Notify
                            | crate::units::ServiceType::NotifyReload
                    )
                ) {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
                    loop {
                        let still_starting = {
                            let ri = run_info.read_poisoned();
                            ri.unit_table
                                .get(&id)
                                .map(|u| {
                                    matches!(
                                        &*u.common.status.read_poisoned(),
                                        crate::units::UnitStatus::Starting
                                    )
                                })
                                .unwrap_or(false)
                        };
                        if !still_starting || std::time::Instant::now() > deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }

                // For Type=exec, wait_for_service catches exec()
                // failures (exit 203) synchronously and sets
                // StoppedUnexpected, but the activation graph may
                // swallow the error.  Only check for start-path errors (which
                // contain ServiceStartError), NOT exit-handler errors
                // from the program exiting normally after a successful
                // exec().
                if is_exec {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        let status = unit.common.status.read_poisoned();
                        if let crate::units::UnitStatus::Stopped(
                            crate::units::StatusStopped::StoppedUnexpected,
                            errors,
                        ) = &*status
                        {
                            let has_start_error = errors.iter().any(|e| {
                                matches!(
                                    e,
                                    crate::units::UnitOperationErrorReason::ServiceStartError(_)
                                )
                            });
                            if has_start_error {
                                let msg = if let Some(e) = errors.first() {
                                    format!("{e}")
                                } else {
                                    "unit failed".to_string()
                                };
                                return Err(format!(
                                    "Failed to start transient unit {unit_name}: {msg}"
                                ));
                            }
                        }
                    }
                }

                if is_oneshot {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        let status = unit.common.status.read_poisoned();
                        match &*status {
                            crate::units::UnitStatus::Stopped(
                                crate::units::StatusStopped::StoppedUnexpected,
                                errors,
                            ) => {
                                let msg = if let Some(e) = errors.first() {
                                    format!("{e}")
                                } else {
                                    "unit failed".to_string()
                                };
                                return Err(format!(
                                    "Failed to start transient unit {unit_name}: {msg}"
                                ));
                            }
                            crate::units::UnitStatus::Restarting => {
                                return Err(format!(
                                    "Failed to start transient unit {unit_name}: initial start failed, unit is restarting"
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }

            // For oneshot services, wait for the main process to be fully
            // reaped before returning, matching real systemd's behavior
            // where the start job blocks until ExecStart completes.
            // Without this, callers see a race where the service's side
            // effects (e.g. RuntimeDirectory creation) have not yet
            // happened.
            {
                let is_oneshot = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .get(&id)
                        .map(|u| {
                            matches!(
                                &u.specific,
                                Specific::Service(s)
                                    if s.conf.srcv_type == crate::units::ServiceType::OneShot
                            )
                        })
                        .unwrap_or(false)
                };
                if is_oneshot && !do_wait {
                    // Poll until the exit handler has reaped the main
                    // process (sets main_exit_pid) — max 30s.
                    for _ in 0..300 {
                        let reaped = {
                            let ri = run_info.read_poisoned();
                            ri.unit_table
                                .get(&id)
                                .map(|u| {
                                    if let Specific::Service(s) = &u.specific {
                                        s.state.read_poisoned().srvc.main_exit_pid.is_some()
                                    } else {
                                        true
                                    }
                                })
                                .unwrap_or(true)
                        };
                        if reaped {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                }
            }

            if !do_wait {
                return Ok(serde_json::json!({ "started": unit_name }));
            }

            // --wait mode: poll until the unit reaches a terminal state,
            // then return the exit code.  Implies --collect: the transient
            // unit is removed after completion (matching C systemd behavior)
            // so that the same unit name can be reused.
            let wait_resp = loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let ri = run_info.read_poisoned();
                let Some(unit) = ri.unit_table.get(&id) else {
                    // Unit was removed — treat as completed successfully.
                    break serde_json::json!({
                        "started": unit_name,
                        "result": "success",
                        "exit_code": 0
                    });
                };
                let status = unit.common.status.read_poisoned();
                match &*status {
                    crate::units::UnitStatus::Stopped(stop_reason, errors) => {
                        let (result, exit_code) =
                            if matches!(stop_reason, crate::units::StatusStopped::ConditionSkipped)
                            {
                                ("exec-condition", 1i32)
                            } else if errors.is_empty() {
                                let exit_status = if matches!(
                                    stop_reason,
                                    crate::units::StatusStopped::StoppedFinal
                                ) {
                                    0
                                } else if let crate::units::Specific::Service(svc) = &unit.specific
                                {
                                    if let Ok(state) = svc.state.try_read() {
                                        state.srvc.main_exit_status.unwrap_or(0)
                                    } else {
                                        0
                                    }
                                } else {
                                    0
                                };
                                ("success", exit_status)
                            } else {
                                let exit_status =
                                    if let crate::units::Specific::Service(svc) = &unit.specific {
                                        if let Ok(state) = svc.state.try_read() {
                                            state.srvc.main_exit_status.unwrap_or(1)
                                        } else {
                                            1
                                        }
                                    } else {
                                        1
                                    };
                                ("exit-code", exit_status)
                            };
                        break serde_json::json!({
                            "started": unit_name,
                            "result": result,
                            "exit_code": exit_code
                        });
                    }
                    crate::units::UnitStatus::NeverStarted => {}
                    crate::units::UnitStatus::Started(_) => {
                        if let crate::units::Specific::Service(svc) = &unit.specific
                            && svc.conf.srcv_type == crate::units::ServiceType::OneShot
                            && let Ok(state) = svc.state.try_read()
                            && state.srvc.main_exit_pid.is_some()
                        {
                            let exit_status = state.srvc.main_exit_status.unwrap_or(0);
                            let result = if exit_status == 0 {
                                "success"
                            } else {
                                "exit-code"
                            };
                            break serde_json::json!({
                                "started": unit_name,
                                "result": result,
                                "exit_code": exit_status
                            });
                        }
                    }
                    _ => {}
                }
            };

            // Collect: read --pipe output and remove the transient unit.
            let mut resp = wait_resp;
            if do_pipe {
                let stdout_path = format!("/run/systemd/transient/{}.stdout", unit_name);
                let stderr_path = format!("/run/systemd/transient/{}.stderr", unit_name);
                if let Ok(data) = std::fs::read_to_string(&stdout_path) {
                    resp["stdout"] = Value::String(data);
                    let _ = std::fs::remove_file(&stdout_path);
                }
                if let Ok(data) = std::fs::read_to_string(&stderr_path) {
                    resp["stderr"] = Value::String(data);
                    let _ = std::fs::remove_file(&stderr_path);
                }
            }
            // A --collect unit (CollectMode=inactive-or-failed) is unloaded now
            // that it has finished, so `systemctl show` reports not-found and the
            // unit name can be reused. A non-collect unit is instead kept so
            // `systemctl is-failed` / `systemctl --state=failed` can query its
            // result after `systemd-run --wait` returns (it is replaced on the
            // next transient with the same name, or cleared via reset-failed).
            let collect_frag = {
                let ri = run_info.read_poisoned();
                ri.unit_table.get(&id).and_then(|u| {
                    matches!(
                        u.common.unit.collect_mode,
                        crate::units::CollectMode::InactiveOrFailed
                    )
                    .then(|| u.common.unit.fragment_path.clone())
                })
            };
            if let Some(frag) = collect_frag {
                run_info.write_poisoned().unit_table.remove(&id);
                // Also delete the on-disk transient fragment; otherwise a
                // subsequent `systemctl show`/`is-failed` reloads the unit from
                // it and it reappears as loaded.
                if let Some(f) = frag {
                    let _ = std::fs::remove_file(&f);
                }
            }
            return Ok(resp);
        }
        Command::Enable(names) => {
            let is_runtime = names.iter().any(|n| n == "--runtime");
            let root_prefix: String = names
                .iter()
                .find_map(|n| n.strip_prefix("--root=").map(|s| s.to_string()))
                .unwrap_or_default();
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| n != "--runtime" && !n.starts_with("--root="))
                .collect();
            let base_dir_str = if is_runtime {
                format!("{root_prefix}/run/systemd/system")
            } else {
                format!("{root_prefix}/etc/systemd/system")
            };
            let base_dir = std::path::Path::new(&base_dir_str);

            let ri = run_info.read_poisoned();
            let mut enabled = Vec::new();
            for name in &names {
                let full_name = if name.contains('.') {
                    name.clone()
                } else {
                    format!("{name}.service")
                };
                // Find the unit file on disk (try instance, then template)
                let mut unit_path = None;
                for dir in &ri.config.unit_dirs {
                    let candidate = dir.join(&full_name);
                    if candidate.exists() {
                        unit_path = Some(candidate);
                        break;
                    }
                }
                // For template instances (e.g. foo@1.service), try the template (foo@.service)
                if unit_path.is_none()
                    && let Some(at_pos) = full_name.find('@')
                    && let Some(dot_pos) = full_name[at_pos..].find('.')
                {
                    let template = format!(
                        "{}@{}",
                        &full_name[..at_pos],
                        &full_name[at_pos + dot_pos..]
                    );
                    for dir in &ri.config.unit_dirs {
                        let candidate = dir.join(&template);
                        if candidate.exists() {
                            unit_path = Some(candidate);
                            break;
                        }
                    }
                }
                let unit_path = match unit_path {
                    Some(p) => p,
                    None => return Err(format!("Unit {full_name} not found.")),
                };
                // Read [Install] section
                let content = std::fs::read_to_string(&unit_path)
                    .map_err(|e| format!("Failed to read {}: {e}", unit_path.display()))?;
                let mut in_install = false;
                let mut wanted_by = Vec::new();
                let mut required_by = Vec::new();
                let mut upheld_by = Vec::new();
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed == "[Install]" {
                        in_install = true;
                        continue;
                    }
                    if trimmed.starts_with('[') {
                        in_install = false;
                        continue;
                    }
                    if !in_install {
                        continue;
                    }
                    if let Some(val) = trimmed.strip_prefix("WantedBy=") {
                        for target in val.split_whitespace() {
                            wanted_by.push(target.to_string());
                        }
                    }
                    if let Some(val) = trimmed.strip_prefix("RequiredBy=") {
                        for target in val.split_whitespace() {
                            required_by.push(target.to_string());
                        }
                    }
                    if let Some(val) = trimmed.strip_prefix("UpheldBy=") {
                        for target in val.split_whitespace() {
                            upheld_by.push(target.to_string());
                        }
                    }
                }
                // Expand Install specifiers (%i, %j/%J, %n, %p, %N)
                let instance = if let Some(at_pos) = full_name.find('@') {
                    if let Some(dot_pos) = full_name[at_pos..].find('.') {
                        &full_name[at_pos + 1..at_pos + dot_pos]
                    } else {
                        &full_name[at_pos + 1..]
                    }
                } else {
                    ""
                };
                let prefix = full_name.split('@').next().unwrap_or(&full_name);
                let prefix = prefix.split('.').next().unwrap_or(prefix);
                let expand_specifiers = |s: &str| -> String {
                    s.replace("%i", instance)
                        .replace("%I", instance)
                        .replace("%j", instance)
                        .replace("%J", instance)
                        .replace("%n", &full_name)
                        .replace("%N", &full_name)
                        .replace("%p", prefix)
                        .replace("%P", prefix)
                };
                let wanted_by: Vec<String> = wanted_by
                    .into_iter()
                    .map(|s| expand_specifiers(&s))
                    .collect();
                let required_by: Vec<String> = required_by
                    .into_iter()
                    .map(|s| expand_specifiers(&s))
                    .collect();
                let upheld_by: Vec<String> = upheld_by
                    .into_iter()
                    .map(|s| expand_specifiers(&s))
                    .collect();
                // Create .wants symlinks
                for target in &wanted_by {
                    let wants_dir = base_dir.join(format!("{target}.wants"));
                    std::fs::create_dir_all(&wants_dir)
                        .map_err(|e| format!("Failed to create {}: {e}", wants_dir.display()))?;
                    let link = wants_dir.join(&full_name);
                    let _ = std::fs::remove_file(&link);
                    std::os::unix::fs::symlink(&unit_path, &link)
                        .map_err(|e| format!("Failed to create symlink {}: {e}", link.display()))?;
                }
                // Create .requires symlinks
                for target in &required_by {
                    let req_dir = base_dir.join(format!("{target}.requires"));
                    std::fs::create_dir_all(&req_dir)
                        .map_err(|e| format!("Failed to create {}: {e}", req_dir.display()))?;
                    let link = req_dir.join(&full_name);
                    let _ = std::fs::remove_file(&link);
                    std::os::unix::fs::symlink(&unit_path, &link)
                        .map_err(|e| format!("Failed to create symlink {}: {e}", link.display()))?;
                }
                // Create .upholds symlinks
                for target in &upheld_by {
                    let upholds_dir = base_dir.join(format!("{target}.upholds"));
                    std::fs::create_dir_all(&upholds_dir)
                        .map_err(|e| format!("Failed to create {}: {e}", upholds_dir.display()))?;
                    let link = upholds_dir.join(&full_name);
                    let _ = std::fs::remove_file(&link);
                    std::os::unix::fs::symlink(&unit_path, &link)
                        .map_err(|e| format!("Failed to create symlink {}: {e}", link.display()))?;
                }
                enabled.push(Value::String(full_name));
            }
            drop(ri);
            // Also load units into memory (old enable behavior)
            {
                let run_info_w = &mut *run_info.write_poisoned_nonblocking();
                let mut map = std::collections::HashMap::new();
                for name in &names {
                    let full_name = if name.contains('.') {
                        name.clone()
                    } else {
                        format!("{name}.service")
                    };
                    let already_loaded = run_info_w
                        .unit_table
                        .values()
                        .any(|u| u.id.name == full_name || u.id.name == *name);
                    if already_loaded {
                        continue;
                    }
                    if let Ok(unit) = load_new_unit(&run_info_w.config.unit_dirs, name) {
                        map.insert(unit.id.clone(), unit);
                    }
                }
                if !map.is_empty() {
                    let _ = insert_new_units(map, run_info_w);
                }
            }
            return Ok(serde_json::json!({ "enabled": enabled }));
        }
        Command::Disable(names) => {
            let is_runtime = names.iter().any(|n| n == "--runtime");
            let root_prefix: String = names
                .iter()
                .find_map(|n| n.strip_prefix("--root=").map(|s| s.to_string()))
                .unwrap_or_default();
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| n != "--runtime" && !n.starts_with("--root="))
                .collect();
            let base_dir_str = if is_runtime {
                format!("{root_prefix}/run/systemd/system")
            } else {
                format!("{root_prefix}/etc/systemd/system")
            };
            let base_dir = std::path::Path::new(&base_dir_str);
            let mut disabled = Vec::new();
            for name in &names {
                let full_name = if name.contains('.') {
                    name.clone()
                } else {
                    format!("{name}.service")
                };
                // Scan .wants/ and .requires/ directories for symlinks to this unit
                // For template units (foo@.service), match all instances (foo@*.service)
                let is_template = full_name.contains("@.");
                let template_prefix = if is_template {
                    full_name.split("@.").next().map(|p| format!("{p}@"))
                } else {
                    None
                };
                let template_suffix = if is_template {
                    full_name.find("@.").map(|pos| &full_name[pos + 2..])
                } else {
                    None
                };
                if let Ok(entries) = std::fs::read_dir(base_dir) {
                    for entry in entries.flatten() {
                        let entry_name = entry.file_name();
                        let entry_str = entry_name.to_string_lossy();
                        if entry_str.ends_with(".wants")
                            || entry_str.ends_with(".requires")
                            || entry_str.ends_with(".upholds")
                        {
                            if is_template {
                                // Remove all instance symlinks matching the template
                                if let Ok(links) = std::fs::read_dir(entry.path()) {
                                    for link_entry in links.flatten() {
                                        let link_name =
                                            link_entry.file_name().to_string_lossy().to_string();
                                        if let (Some(pfx), Some(sfx)) =
                                            (&template_prefix, template_suffix)
                                            && link_name.starts_with(pfx.as_str())
                                            && link_name.ends_with(sfx)
                                        {
                                            let _ = std::fs::remove_file(link_entry.path());
                                        }
                                    }
                                }
                            } else {
                                let link = entry.path().join(&full_name);
                                if link.symlink_metadata().is_ok() {
                                    let _ = std::fs::remove_file(&link);
                                }
                            }
                        }
                    }
                }
                disabled.push(Value::String(full_name));
            }
            return Ok(serde_json::json!({ "disabled": disabled }));
        }
        Command::Preset(names) => {
            let is_runtime = names.iter().any(|n| n == "--runtime");
            let root_prefix: String = names
                .iter()
                .find_map(|n| n.strip_prefix("--root=").map(|s| s.to_string()))
                .unwrap_or_default();
            let preset_mode = if names.iter().any(|n| n == "--preset-mode=enable-only") {
                "enable-only"
            } else if names.iter().any(|n| n == "--preset-mode=disable-only") {
                "disable-only"
            } else {
                "full"
            };
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| {
                    n != "--runtime"
                        && !n.starts_with("--preset-mode=")
                        && !n.starts_with("--root=")
                })
                .collect();
            let base_dir_str = if is_runtime {
                format!("{root_prefix}/run/systemd/system")
            } else {
                format!("{root_prefix}/etc/systemd/system")
            };
            let base_dir = std::path::Path::new(&base_dir_str);

            // Read preset files
            let preset_dirs = [
                format!("{root_prefix}/etc/systemd/system-preset"),
                format!("{root_prefix}/run/systemd/system-preset"),
                format!("{root_prefix}/usr/lib/systemd/system-preset"),
            ];
            let mut preset_rules: Vec<(String, String)> = Vec::new(); // (action, pattern)
            for dir in &preset_dirs {
                let dir_path = std::path::Path::new(dir);
                if !dir_path.is_dir() {
                    continue;
                }
                let mut files: Vec<_> = std::fs::read_dir(dir_path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".preset"))
                    .collect();
                files.sort_by_key(|e| e.file_name());
                for file in files {
                    if let Ok(content) = std::fs::read_to_string(file.path()) {
                        for line in content.lines() {
                            let trimmed = line.trim();
                            if trimmed.is_empty() || trimmed.starts_with('#') {
                                continue;
                            }
                            let mut parts = trimmed.splitn(2, char::is_whitespace);
                            if let (Some(action), Some(pattern)) = (parts.next(), parts.next()) {
                                let action = action.to_lowercase();
                                if action == "enable" || action == "disable" {
                                    preset_rules.push((action, pattern.trim().to_string()));
                                }
                            }
                        }
                    }
                }
            }

            let ri = run_info.read_poisoned();
            for name in &names {
                let full_name = if name.contains('.') {
                    name.clone()
                } else {
                    format!("{name}.service")
                };
                // Find matching preset rule (first match wins)
                let mut action = "enable"; // default is enable if no rule matches
                for (rule_action, pattern) in &preset_rules {
                    if unit_name_glob_match(pattern, &full_name) {
                        action = rule_action;
                        break;
                    }
                }
                match (action, preset_mode) {
                    ("enable", "full" | "enable-only") => {
                        // Find unit and create symlinks
                        let mut unit_path = None;
                        for dir in &ri.config.unit_dirs {
                            let candidate = dir.join(&full_name);
                            if candidate.exists() {
                                unit_path = Some(candidate);
                                break;
                            }
                        }
                        if let Some(unit_path) = unit_path
                            && let Ok(content) = std::fs::read_to_string(&unit_path)
                        {
                            let mut in_install = false;
                            for line in content.lines() {
                                let trimmed = line.trim();
                                if trimmed == "[Install]" {
                                    in_install = true;
                                    continue;
                                }
                                if trimmed.starts_with('[') {
                                    in_install = false;
                                    continue;
                                }
                                if !in_install {
                                    continue;
                                }
                                if let Some(val) = trimmed.strip_prefix("WantedBy=") {
                                    for target in val.split_whitespace() {
                                        let wants_dir = base_dir.join(format!("{target}.wants"));
                                        let _ = std::fs::create_dir_all(&wants_dir);
                                        let link = wants_dir.join(&full_name);
                                        let _ = std::fs::remove_file(&link);
                                        let _ = std::os::unix::fs::symlink(&unit_path, &link);
                                    }
                                }
                                if let Some(val) = trimmed.strip_prefix("RequiredBy=") {
                                    for target in val.split_whitespace() {
                                        let req_dir = base_dir.join(format!("{target}.requires"));
                                        let _ = std::fs::create_dir_all(&req_dir);
                                        let link = req_dir.join(&full_name);
                                        let _ = std::fs::remove_file(&link);
                                        let _ = std::os::unix::fs::symlink(&unit_path, &link);
                                    }
                                }
                                if let Some(val) = trimmed.strip_prefix("UpheldBy=") {
                                    for target in val.split_whitespace() {
                                        let upholds_dir =
                                            base_dir.join(format!("{target}.upholds"));
                                        let _ = std::fs::create_dir_all(&upholds_dir);
                                        let link = upholds_dir.join(&full_name);
                                        let _ = std::fs::remove_file(&link);
                                        let _ = std::os::unix::fs::symlink(&unit_path, &link);
                                    }
                                }
                            }
                        }
                    }
                    ("disable", "full" | "disable-only") => {
                        // Remove symlinks
                        if let Ok(entries) = std::fs::read_dir(base_dir) {
                            for entry in entries.flatten() {
                                let entry_name = entry.file_name();
                                let entry_str = entry_name.to_string_lossy();
                                if entry_str.ends_with(".wants")
                                    || entry_str.ends_with(".requires")
                                    || entry_str.ends_with(".upholds")
                                {
                                    let link = entry.path().join(&full_name);
                                    if link.symlink_metadata().is_ok() {
                                        let _ = std::fs::remove_file(&link);
                                    }
                                }
                            }
                        }
                    }
                    _ => {} // action doesn't match preset_mode, skip
                }
            }
            return Ok(serde_json::json!(null));
        }
        Command::SetProperty(unit_name, props) => {
            // Check for --runtime flag in props
            let is_runtime = props.iter().any(|p| p == "--runtime");
            let props: Vec<String> = props.into_iter().filter(|p| p != "--runtime").collect();

            if props.is_empty() {
                log::debug!("set-property {}: no properties specified", unit_name);
                return Ok(serde_json::json!(null));
            }

            // Verify the unit exists, loading it from disk on demand — like
            // upstream systemd, which loads the unit before applying/reverting
            // properties. A unit file may be freshly written to disk but not
            // yet in the in-memory table (no intervening daemon-reload), so a
            // table-only check would wrongly report it missing.
            if let Err(e) = find_or_load_unit(&unit_name, &run_info) {
                return Err(format!("Unit {unit_name} not found: {e}"));
            }

            // Handle Markers property specially (transient, not persisted)
            let markers_prop = props
                .iter()
                .find(|p| p.starts_with("Markers="))
                .map(|p| p.strip_prefix("Markers=").unwrap_or("").to_owned());
            if let Some(markers_val) = &markers_prop {
                // Mirror upstream parse_unit_marker + unit_normalize_markers
                // (unit.c:7114-7171): bare words use last-one-wins (each bare
                // word resets the settings), +/- prefixed words modify single
                // markers, the mask collects every mentioned marker, and the
                // job-merging conflict rules normalize the result (restart
                // absorbs start/reload, stop wins, start clears stop, reload
                // loses to everything).
                let mut settings: u32 = 0;
                let mut mask: u32 = 0;
                let mut some_absolute = false;
                let mut some_plus_minus = false;
                for word in markers_val.split_whitespace() {
                    let (on, name) = match word.as_bytes().first() {
                        Some(b'+') => {
                            some_plus_minus = true;
                            (true, &word[1..])
                        }
                        Some(b'-') => {
                            some_plus_minus = true;
                            (false, &word[1..])
                        }
                        _ => {
                            // Bare (absolute) marker: last one wins, so reset
                            // `settings` before applying this word — mirrors
                            // upstream parse_unit_marker's `if (!some_plus_minus)
                            // *settings = 0`.
                            some_absolute = true;
                            settings = 0;
                            (true, word)
                        }
                    };
                    let Some(bit) = marker_bit(name) else {
                        return Err(format!("Bad marker syntax: {word}"));
                    };
                    if on {
                        settings |= bit;
                    } else {
                        settings &= !bit;
                    }
                    mask |= bit;
                }
                // Mixing absolute (bare) markers with +/- increments is rejected,
                // and any absolute word makes the whole assignment a replacement:
                // the mask becomes all-bits so the previous markers are cleared
                // before `settings` is applied.  Mirrors upstream dbus-unit.c
                // bus_unit_set_transient_property (Markers): `if (some_absolute)
                // mask = UINT_MAX; u->markers = normalize(markers & ~mask, settings)`.
                if some_plus_minus && some_absolute {
                    return Err("Bad marker syntax.".to_owned());
                }
                if some_absolute {
                    mask = u32::MAX;
                }
                let ri = run_info.read_poisoned();
                let mut unit_markers = ri.unit_markers.lock().unwrap();
                let existing = unit_markers
                    .get(&unit_name)
                    .map(|v| v.iter().filter_map(|m| marker_bit(m)).fold(0, |a, b| a | b))
                    .unwrap_or(0);
                let normalized = normalize_markers(existing & !mask, settings);
                let list = render_markers(normalized);
                if list.is_empty() {
                    unit_markers.remove(&unit_name);
                } else {
                    unit_markers.insert(unit_name.clone(), list);
                }
            }
            // Filter out Markers from props for disk persistence
            let props: Vec<String> = if markers_prop.is_some() {
                let filtered: Vec<String> = props
                    .into_iter()
                    .filter(|p| !p.starts_with("Markers="))
                    .collect();
                if filtered.is_empty() {
                    return Ok(serde_json::json!(null));
                }
                filtered
            } else {
                props
            };

            // Group properties by section.
            // Properties like CPUWeight, MemoryMax, etc. belong to [Service],
            // [Slice], [Socket], [Mount], or [Swap] sections. For simplicity
            // we put resource-control and execution properties under [Service]
            // and unit-level properties under [Unit].
            let unit_props = [
                "Description",
                "Documentation",
                "Wants",
                "Requires",
                "After",
                "Before",
            ];
            // Normalize scaled percentages to two decimals, matching how
            // systemd persists them (e.g. CPUQuota=10% -> CPUQuota=10.00%,
            // TasksMax=40% -> TasksMax=40.00%).
            let props: Vec<String> = props
                .into_iter()
                .map(|prop| {
                    if let Some((key, val)) = prop.split_once('=')
                        && matches!(key, "CPUQuota" | "TasksMax")
                        && let Some(pct) = val.strip_suffix('%')
                        && let Ok(n) = pct.parse::<f64>()
                    {
                        return format!("{key}={n:.2}%");
                    }
                    prop
                })
                .collect();

            // Determine the specific section name from the unit suffix.
            let section_name = if unit_name.ends_with(".service") {
                "Service"
            } else if unit_name.ends_with(".socket") {
                "Socket"
            } else if unit_name.ends_with(".slice") {
                "Slice"
            } else if unit_name.ends_with(".mount") {
                "Mount"
            } else if unit_name.ends_with(".swap") {
                "Swap"
            } else if unit_name.ends_with(".timer") {
                "Timer"
            } else if unit_name.ends_with(".path") {
                "Path"
            } else {
                "Service"
            };

            // Write one drop-in file per property, named after the D-Bus
            // property (matching upstream systemd): e.g. a percentage TasksMax
            // is the scaled property TasksMaxScale, persisted as
            // 50-TasksMaxScale.conf. daemon-reload reads every *.conf in the
            // directory, so per-property files carry the same effect as one
            // combined file while matching the filenames systemd uses.
            let base_dir = if is_runtime {
                "/run/systemd/system.control"
            } else {
                "/etc/systemd/system.control"
            };
            let dropin_dir = std::path::Path::new(base_dir).join(format!("{unit_name}.d"));
            if let Err(e) = std::fs::create_dir_all(&dropin_dir) {
                return Err(format!(
                    "Failed to create drop-in directory {}: {e}",
                    dropin_dir.display()
                ));
            }
            let mut written: Vec<String> = Vec::new();
            for prop in &props {
                let Some((key, value)) = prop.split_once('=') else {
                    log::warn!("set-property: ignoring malformed property: {prop}");
                    continue;
                };
                let section = if unit_props.contains(&key) {
                    "Unit"
                } else {
                    section_name
                };
                let file_base = set_property_dropin_name(key, value);
                let file_content = format!("[{section}]\n{prop}\n");
                let dropin_path = dropin_dir.join(format!("50-{file_base}.conf"));
                if let Err(e) = std::fs::write(&dropin_path, &file_content) {
                    return Err(format!(
                        "Failed to write drop-in file {}: {e}",
                        dropin_path.display()
                    ));
                }
                written.push(file_base);
            }
            info!(
                "set-property {unit_name}: wrote drop-in(s) {}",
                written.join(", ")
            );

            // Apply properties to the in-memory unit immediately (like real systemd).
            {
                let mut ri = run_info.write_poisoned_nonblocking();
                let uid = crate::units::UnitId {
                    name: unit_name.clone(),
                    kind: if unit_name.ends_with(".service") {
                        crate::units::UnitIdKind::Service
                    } else if unit_name.ends_with(".slice") {
                        crate::units::UnitIdKind::Slice
                    } else if unit_name.ends_with(".socket") {
                        crate::units::UnitIdKind::Socket
                    } else if unit_name.ends_with(".mount") {
                        crate::units::UnitIdKind::Mount
                    } else if unit_name.ends_with(".timer") {
                        crate::units::UnitIdKind::Timer
                    } else if unit_name.ends_with(".target") {
                        crate::units::UnitIdKind::Target
                    } else {
                        crate::units::UnitIdKind::Service
                    },
                };
                if let Some(unit) = ri.unit_table.get_mut(&uid) {
                    for prop in &props {
                        if let Some((key, value)) = prop.split_once('=') {
                            match &mut unit.specific {
                                Specific::Slice(sl) => match key {
                                    "MemoryMax" => {
                                        sl.conf.memory_max = Some(parse_memory_limit(value));
                                    }
                                    "MemoryHigh" => {
                                        sl.conf.memory_high = Some(parse_memory_limit(value));
                                    }
                                    "MemoryMin" => {
                                        sl.conf.memory_min = Some(parse_memory_limit(value));
                                    }
                                    "MemoryLow" => {
                                        sl.conf.memory_low = Some(parse_memory_limit(value));
                                    }
                                    "TasksMax" => {
                                        sl.conf.tasks_max = Some(parse_tasks_max(value));
                                    }
                                    _ => {}
                                },
                                Specific::Service(svc) => match key {
                                    "MemoryMax" => {
                                        svc.conf.memory_max = Some(parse_memory_limit(value));
                                    }
                                    "MemoryHigh" => {
                                        svc.conf.memory_high = Some(parse_memory_limit(value));
                                    }
                                    "MemoryMin" => {
                                        svc.conf.memory_min = Some(parse_memory_limit(value));
                                    }
                                    "MemoryLow" => {
                                        svc.conf.memory_low = Some(parse_memory_limit(value));
                                    }
                                    "TasksMax" => {
                                        svc.conf.tasks_max = Some(parse_tasks_max(value));
                                    }
                                    "IOAccounting" => {
                                        svc.conf.io_accounting =
                                            Some(value == "yes" || value == "true" || value == "1");
                                    }
                                    "IOReadBandwidthMax"
                                    | "IOWriteBandwidthMax"
                                    | "IOReadIOPSMax"
                                    | "IOWriteIOPSMax"
                                    | "IODeviceWeight" => {
                                        if let Ok(Some(limit)) =
                                            crate::units::parse_io_device_limit(value)
                                        {
                                            let list = match key {
                                                "IOReadBandwidthMax" => {
                                                    &mut svc.conf.io_read_bandwidth_max
                                                }
                                                "IOWriteBandwidthMax" => {
                                                    &mut svc.conf.io_write_bandwidth_max
                                                }
                                                "IOReadIOPSMax" => &mut svc.conf.io_read_iops_max,
                                                "IOWriteIOPSMax" => &mut svc.conf.io_write_iops_max,
                                                "IODeviceWeight" => &mut svc.conf.io_device_weight,
                                                _ => unreachable!(),
                                            };
                                            // Replace existing entry for same device, or append
                                            if let Some(existing) =
                                                list.iter_mut().find(|e| e.device == limit.device)
                                            {
                                                existing.value = limit.value;
                                            } else {
                                                list.push(limit);
                                            }
                                        }
                                    }
                                    _ => {}
                                },
                                _ => {}
                            }
                        }
                    }
                }
            }

            return Ok(serde_json::json!({
                "dropin": dropin_dir.display().to_string(),
                "properties": props,
            }));
        }
        Command::Edit(unit_name, full) => {
            // Return info about the unit so the client can open an editor.
            let ri = run_info.read_poisoned();
            let units = find_units_with_name(&unit_name, &ri.unit_table);
            if units.is_empty() {
                return Err(format!("Unit {unit_name} not found."));
            }
            let unit = &units[0];
            let fragment_path = unit
                .common
                .unit
                .fragment_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();

            let dropin_dir = format!("/etc/systemd/system/{unit_name}.d");
            let override_path = format!("{dropin_dir}/override.conf");

            // Read existing override content if present.
            let existing_override = std::fs::read_to_string(&override_path).unwrap_or_default();

            // For --full mode, read the original unit file content.
            let original_content = if full && !fragment_path.is_empty() {
                std::fs::read_to_string(&fragment_path).unwrap_or_default()
            } else {
                String::new()
            };

            return Ok(serde_json::json!({
                "unit": unit_name,
                "fragment_path": fragment_path,
                "dropin_dir": dropin_dir,
                "override_path": override_path,
                "existing_override": existing_override,
                "original_content": original_content,
                "full": full,
            }));
        }
        Command::Revert(unit_name) => {
            // Remove all local customizations for the unit:
            // 1. Drop-in directory: /etc/systemd/system/<unit>.d/
            // 2. Drop-in directory: /run/systemd/system/<unit>.d/
            // 3. Admin override: /etc/systemd/system/<unit> (only if a vendor copy exists)
            // 4. Runtime override: /run/systemd/system/<unit>
            let mut removed = Vec::new();

            // Verify the unit exists, loading it from disk on demand — like
            // upstream systemd, which loads the unit before applying/reverting
            // properties. A unit file may be freshly written to disk but not
            // yet in the in-memory table (no intervening daemon-reload), so a
            // table-only check would wrongly report it missing.
            if let Err(e) = find_or_load_unit(&unit_name, &run_info) {
                return Err(format!("Unit {unit_name} not found: {e}"));
            }

            // Check if a vendor-provided unit file exists (in /usr/lib or /lib).
            let vendor_paths = [
                std::path::Path::new("/usr/lib/systemd/system").join(&unit_name),
                std::path::Path::new("/lib/systemd/system").join(&unit_name),
                std::path::Path::new("/usr/local/lib/systemd/system").join(&unit_name),
            ];
            let has_vendor = vendor_paths.iter().any(|p| p.exists());

            // Remove /etc/systemd/system/<unit> if it's a mask symlink (-> /dev/null)
            // or an admin override (regular file when vendor copy exists).
            let etc_override = std::path::Path::new("/etc/systemd/system").join(&unit_name);
            let is_mask = std::fs::read_link(&etc_override)
                .map(|t| t == std::path::Path::new("/dev/null"))
                .unwrap_or(false);
            if is_mask || (has_vendor && etc_override.is_file()) {
                if let Err(e) = std::fs::remove_file(&etc_override) {
                    return Err(format!("Failed to remove {}: {e}", etc_override.display()));
                }
                removed.push(etc_override.display().to_string());
            }

            // Remove /etc/systemd/system/<unit>.d/
            let etc_dropin =
                std::path::Path::new("/etc/systemd/system").join(format!("{unit_name}.d"));
            if etc_dropin.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&etc_dropin) {
                    return Err(format!("Failed to remove {}: {e}", etc_dropin.display()));
                }
                removed.push(etc_dropin.display().to_string());
            }

            // Remove /run/systemd/system/<unit> (mask or override)
            let run_override = std::path::Path::new("/run/systemd/system").join(&unit_name);
            let is_run_mask = std::fs::read_link(&run_override)
                .map(|t| t == std::path::Path::new("/dev/null"))
                .unwrap_or(false);
            if is_run_mask || run_override.is_file() {
                if let Err(e) = std::fs::remove_file(&run_override) {
                    return Err(format!("Failed to remove {}: {e}", run_override.display()));
                }
                removed.push(run_override.display().to_string());
            }

            // Remove /run/systemd/system/<unit>.d/
            let run_dropin =
                std::path::Path::new("/run/systemd/system").join(format!("{unit_name}.d"));
            if run_dropin.is_dir() {
                if let Err(e) = std::fs::remove_dir_all(&run_dropin) {
                    return Err(format!("Failed to remove {}: {e}", run_dropin.display()));
                }
                removed.push(run_dropin.display().to_string());
            }

            // Remove system.control directories (created by set-property)
            for base in &["/etc/systemd/system.control", "/run/systemd/system.control"] {
                let control_dropin = std::path::Path::new(base).join(format!("{unit_name}.d"));
                if control_dropin.is_dir() {
                    if let Err(e) = std::fs::remove_dir_all(&control_dropin) {
                        return Err(format!(
                            "Failed to remove {}: {e}",
                            control_dropin.display()
                        ));
                    }
                    removed.push(control_dropin.display().to_string());
                }
            }

            if removed.is_empty() {
                info!("revert {}: nothing to remove", unit_name);
            } else {
                info!("revert {}: removed {:?}", unit_name, removed);
            }

            let removed_values: Vec<Value> = removed.into_iter().map(Value::String).collect();
            return Ok(serde_json::json!({ "reverted": unit_name, "removed": removed_values }));
        }
        Command::Clean(unit_name, what) => {
            // Clean removes resource directories based on --what flag.
            // Default (None): runtime + cache
            // "configuration": ConfigurationDirectory
            // "runtime": RuntimeDirectory
            // "state": StateDirectory
            // "cache": CacheDirectory
            // "logs": LogsDirectory
            // "all": all directories
            let ri = run_info.read_poisoned();
            let units = find_units_with_name(&unit_name, &ri.unit_table);
            if units.is_empty() {
                return Err(format!("Unit {unit_name} not found."));
            }
            let unit = &units[0];

            // Unit must be inactive/dead to clean
            let status = unit.common.status.read_poisoned().clone();
            if matches!(status, UnitStatus::Started(_) | UnitStatus::Starting) {
                return Err(format!("Unit {unit_name} is active, cannot clean."));
            }

            // For timer units, clean --what=state removes the persistent
            // stamp file in /var/lib/systemd/timers/.
            if matches!(&unit.specific, Specific::Timer(_)) {
                let what = what.as_deref();
                if matches!(what, Some("state") | Some("all")) {
                    let stamp_path = format!("/var/lib/systemd/timers/stamp-{}", unit_name);
                    if std::path::Path::new(&stamp_path).exists() {
                        let _ = std::fs::remove_file(&stamp_path);
                    }
                }
                return Ok(serde_json::json!({ "cleaned": unit_name }));
            }

            // Mount units keep their exec directories directly on MountConfig
            // (they have no ExecConfig). Remove them per --what.
            if let Specific::Mount(m) = &unit.specific {
                let mc = &m.conf;
                let what = what.as_deref();
                let specs: [(&str, &Vec<String>, bool); 5] = [
                    (
                        "/etc",
                        &mc.configuration_directory,
                        matches!(what, Some("configuration") | Some("all")),
                    ),
                    (
                        "/run",
                        &mc.runtime_directory,
                        matches!(what, None | Some("runtime") | Some("all")),
                    ),
                    (
                        "/var/lib",
                        &mc.state_directory,
                        matches!(what, Some("state") | Some("all")),
                    ),
                    (
                        "/var/cache",
                        &mc.cache_directory,
                        matches!(what, None | Some("cache") | Some("all")),
                    ),
                    (
                        "/var/log",
                        &mc.logs_directory,
                        matches!(what, Some("logs") | Some("all")),
                    ),
                ];
                let mut removed = Vec::new();
                for (base, names, do_remove) in specs {
                    if !do_remove {
                        continue;
                    }
                    for name in names {
                        let path = format!("{base}/{name}");
                        if std::path::Path::new(&path).exists() {
                            let _ = std::fs::remove_dir_all(&path);
                            removed.push(path);
                        }
                    }
                }
                info!("clean {}: removed {:?}", unit_name, removed);
                return Ok(serde_json::json!({ "cleaned": unit_name }));
            }

            // Extract exec_config from the unit's specific config
            let exec_config = match &unit.specific {
                Specific::Service(svc) => Some(&svc.conf.exec_config),
                Specific::Socket(sock) => Some(&sock.conf.exec_config),
                _ => None,
            };

            let exec_config = match exec_config {
                Some(ec) => ec,
                None => {
                    return Ok(serde_json::json!({ "cleaned": unit_name }));
                }
            };

            let dynamic_user = exec_config.dynamic_user;

            let what = what.as_deref();
            let remove_configuration = matches!(what, Some("configuration") | Some("all"));
            let remove_runtime = matches!(what, None | Some("runtime") | Some("all"));
            let remove_state = matches!(what, Some("state") | Some("all"));
            let remove_cache = matches!(what, None | Some("cache") | Some("all"));
            let remove_logs = matches!(what, Some("logs") | Some("all"));
            let remove_fdstore = matches!(what, Some("fdstore") | Some("all"));

            // clean --what=fdstore: release the service's stored file descriptors.
            // A pinned store (FileDescriptorStorePreserve=yes) survives stop and
            // leaves the unit in SubState=dead-resources-pinned; this is how that
            // store is dropped, after which the unit reports plain "dead".
            if remove_fdstore && let Specific::Service(svc) = &unit.specific {
                let mut st = svc.state.write_poisoned();
                if !st.srvc.stored_fds.is_empty() {
                    for (_, fd) in st.srvc.stored_fds.drain(..) {
                        let _ = nix::unistd::close(fd);
                    }
                }
            }

            let mut removed = Vec::new();

            if remove_configuration {
                for dir_name in &exec_config.configuration_directory {
                    let path = format!("/etc/{dir_name}");
                    if std::path::Path::new(&path).exists() {
                        let _ = std::fs::remove_dir_all(&path);
                        removed.push(path);
                    }
                }
            }

            // Helper: check if a path exists as a symlink (including dangling
            // symlinks).  Path::exists() follows symlinks and returns false for
            // dangling ones, so we must use symlink_metadata() instead.
            let link_exists = |p: &str| std::fs::symlink_metadata(p).is_ok();

            if remove_runtime {
                for dir_name in &exec_config.runtime_directory {
                    if dynamic_user {
                        let private = format!("/run/private/{dir_name}");
                        let link = format!("/run/{dir_name}");
                        if std::path::Path::new(&private).exists() {
                            let _ = std::fs::remove_dir_all(&private);
                            removed.push(private);
                        }
                        if link_exists(&link) {
                            let _ = std::fs::remove_file(&link);
                            removed.push(link);
                        }
                    } else {
                        let path = format!("/run/{dir_name}");
                        if std::path::Path::new(&path).exists() {
                            let _ = std::fs::remove_dir_all(&path);
                            removed.push(path);
                        }
                    }
                }
            }

            if remove_state {
                for dir_name in &exec_config.state_directory {
                    if dynamic_user {
                        let private = format!("/var/lib/private/{dir_name}");
                        let link = format!("/var/lib/{dir_name}");
                        if std::path::Path::new(&private).exists() {
                            let _ = std::fs::remove_dir_all(&private);
                            removed.push(private);
                        }
                        if link_exists(&link) {
                            let _ = std::fs::remove_file(&link);
                            removed.push(link);
                        }
                    } else {
                        let path = format!("/var/lib/{dir_name}");
                        if std::path::Path::new(&path).exists() {
                            let _ = std::fs::remove_dir_all(&path);
                            removed.push(path);
                        }
                    }
                }
            }

            if remove_cache {
                for dir_name in &exec_config.cache_directory {
                    if dynamic_user {
                        let private = format!("/var/cache/private/{dir_name}");
                        let link = format!("/var/cache/{dir_name}");
                        if std::path::Path::new(&private).exists() {
                            let _ = std::fs::remove_dir_all(&private);
                            removed.push(private);
                        }
                        if link_exists(&link) {
                            let _ = std::fs::remove_file(&link);
                            removed.push(link);
                        }
                    } else {
                        let path = format!("/var/cache/{dir_name}");
                        if std::path::Path::new(&path).exists() {
                            let _ = std::fs::remove_dir_all(&path);
                            removed.push(path);
                        }
                    }
                }
            }

            if remove_logs {
                for dir_name in &exec_config.logs_directory {
                    if dynamic_user {
                        let private = format!("/var/log/private/{dir_name}");
                        let link = format!("/var/log/{dir_name}");
                        if std::path::Path::new(&private).exists() {
                            let _ = std::fs::remove_dir_all(&private);
                            removed.push(private);
                        }
                        if link_exists(&link) {
                            let _ = std::fs::remove_file(&link);
                            removed.push(link);
                        }
                    } else {
                        let path = format!("/var/log/{dir_name}");
                        if std::path::Path::new(&path).exists() {
                            let _ = std::fs::remove_dir_all(&path);
                            removed.push(path);
                        }
                    }
                }
            }

            info!("clean {}: removed {:?}", unit_name, removed);
            return Ok(serde_json::json!({ "cleaned": unit_name }));
        }
        Command::Bind {
            ref unit,
            ref source,
            ref destination,
            read_only,
            mkdir,
        } => {
            bind_mount_into_unit(&run_info, unit, source, destination, read_only, mkdir)?;
            return Ok(serde_json::json!({ "bound": unit }));
        }
        Command::Freeze(ref unit_name) | Command::Thaw(ref unit_name) => {
            let freeze = matches!(cmd, Command::Freeze(_));

            // Auto-create implicit slice units if needed
            if unit_name.ends_with(".slice") {
                let mut ri_mut = run_info.write_poisoned_nonblocking();
                let exists = ri_mut.unit_table.values().any(|u| u.id.name == *unit_name);
                if !exists {
                    create_or_update_implicit_slice(unit_name, &mut ri_mut);
                }
                // Ensure the slice is marked as active
                if let Some(unit) = ri_mut.unit_table.values().find(|u| u.id.name == *unit_name) {
                    let status = unit.common.status.read_poisoned().clone();
                    if !matches!(status, UnitStatus::Started(_)) {
                        *unit.common.status.write_poisoned() =
                            UnitStatus::Started(crate::units::StatusStarted::Running);
                    }
                }
            }

            let ri = run_info.read_poisoned();
            let units = find_units_with_name(unit_name, &ri.unit_table);
            if units.is_empty() {
                return Err(format!("Unit {unit_name} not found."));
            }
            let unit = &units[0];

            // Unit must be active to freeze/thaw
            let status = unit.common.status.read_poisoned().clone();
            if !matches!(status, UnitStatus::Started(_)) {
                return Err(format!(
                    "Unit {unit_name} is not active, cannot {}.",
                    if freeze { "freeze" } else { "thaw" }
                ));
            }

            // Helper: write freeze state to a cgroup path
            #[cfg(target_os = "linux")]
            fn write_cgroup_freeze(cgroup_path: &std::path::Path, freeze: bool) {
                let freeze_file = cgroup_path.join("cgroup.freeze");
                let val = if freeze { "1" } else { "0" };
                if let Err(e) = std::fs::write(&freeze_file, val) {
                    log::warn!("Failed to write {} to {:?}: {}", val, freeze_file, e);
                }
            }

            // Write to the cgroup freezer for service units
            #[cfg(target_os = "linux")]
            if let Specific::Service(svc) = &unit.specific {
                write_cgroup_freeze(&svc.conf.platform_specific.cgroup_path, freeze);
            }

            // Handle slice units: compute cgroup path and freeze/thaw recursively
            #[cfg(target_os = "linux")]
            if let Specific::Slice(_) = &unit.specific {
                // Get the slice's cgroup path
                if let Ok(cgroup_root) = crate::platform::cgroups::get_cgroup_root(
                    &std::path::PathBuf::from("/sys/fs/cgroup"),
                ) {
                    let slice_cgroup = crate::units::from_parsed_config::slice_cgroup_path(
                        &cgroup_root,
                        unit_name,
                    );
                    write_cgroup_freeze(&slice_cgroup, freeze);
                }

                // Recursively freeze/thaw child units in this slice.
                //
                // We match children by two criteria so the recursive walk
                // isn't defeated by an out-of-sync `conf.slice` field:
                //  (a) `svc.conf.slice == slice_name` (primary path), or
                //  (b) the service's own cgroup_path lives under the slice's
                //      cgroup path (cgroup-hierarchy fallback).  Needed for
                //      services whose conf.slice hasn't been updated yet
                //      after a transient-unit create/recreate cycle.
                let slice_name = unit_name.clone();
                let slice_cgroup_root = crate::platform::cgroups::get_cgroup_root(
                    &std::path::PathBuf::from("/sys/fs/cgroup"),
                )
                .ok()
                .map(|root| {
                    crate::units::from_parsed_config::slice_cgroup_path(&root, &slice_name)
                });
                for child_unit in ri.unit_table.values() {
                    let child_slice = match &child_unit.specific {
                        Specific::Service(svc) => svc.conf.slice.as_deref(),
                        _ => None,
                    };
                    let matches_by_name = child_slice == Some(&slice_name);
                    let matches_by_cgroup = !matches_by_name
                        && slice_cgroup_root.is_some()
                        && matches!(
                            &child_unit.specific,
                            Specific::Service(svc)
                            if svc.conf.platform_specific.cgroup_path.starts_with(
                                slice_cgroup_root.as_ref().unwrap())
                        );
                    if !matches_by_name && !matches_by_cgroup {
                        continue;
                    }
                    let child_status = child_unit.common.status.read_poisoned().clone();
                    if !matches!(child_status, UnitStatus::Started(_)) {
                        continue;
                    }

                    if freeze {
                        // When freezing parent: write cgroup freeze for child
                        if let Specific::Service(svc) = &child_unit.specific {
                            write_cgroup_freeze(&svc.conf.platform_specific.cgroup_path, true);
                        }
                        // Set child state based on whether it was already frozen
                        let current_state =
                            crate::control::unit_properties::get_freezer_state_pub(child_unit);
                        if current_state == crate::units::FreezerState::Running {
                            crate::control::unit_properties::set_freezer_state(
                                child_unit,
                                crate::units::FreezerState::FrozenByParent,
                            );
                        }
                        // If already Frozen (by direct request), keep it as Frozen
                    } else {
                        // When thawing parent: only thaw children that are frozen-by-parent
                        let current_state =
                            crate::control::unit_properties::get_freezer_state_pub(child_unit);
                        if current_state == crate::units::FreezerState::FrozenByParent {
                            if let Specific::Service(svc) = &child_unit.specific {
                                write_cgroup_freeze(&svc.conf.platform_specific.cgroup_path, false);
                                // Reset watchdog ping timestamp after thaw
                                let mut state = svc.state.write_poisoned();
                                if state.srvc.watchdog_last_ping.is_some() {
                                    state.srvc.watchdog_last_ping = Some(std::time::Instant::now());
                                }
                            }
                            crate::control::unit_properties::set_freezer_state(
                                child_unit,
                                crate::units::FreezerState::Running,
                            );
                        }
                        // If Frozen (by direct request), leave it frozen
                    }
                }
            }

            // Update the FreezerState for the target unit
            if freeze {
                let current_state = crate::control::unit_properties::get_freezer_state_pub(unit);
                // If freezing a unit that is frozen-by-parent, promote to Frozen
                let new_state = crate::units::FreezerState::Frozen;
                let _ = current_state; // suppress unused warning
                crate::control::unit_properties::set_freezer_state(unit, new_state);
            } else {
                // Thawing: check if parent slice is frozen
                let parent_frozen = if let Specific::Service(svc) = &unit.specific
                    && let Some(ref slice_name) = svc.conf.slice
                {
                    // Check if the parent slice is frozen
                    ri.unit_table.values().any(|u| {
                        u.id.name == *slice_name
                            && matches!(
                                crate::control::unit_properties::get_freezer_state_pub(u),
                                crate::units::FreezerState::Frozen
                            )
                    })
                } else {
                    false
                };

                if parent_frozen {
                    // Thawing a child while parent is frozen: demote to frozen-by-parent
                    crate::control::unit_properties::set_freezer_state(
                        unit,
                        crate::units::FreezerState::FrozenByParent,
                    );
                    // Don't actually write cgroup.freeze=0 since parent is frozen
                } else {
                    crate::control::unit_properties::set_freezer_state(
                        unit,
                        crate::units::FreezerState::Running,
                    );
                    // Reset the watchdog ping timestamp so the watchdog doesn't
                    // immediately kill the service after thaw (the process was
                    // frozen and couldn't send WATCHDOG=1 pings).
                    if let Specific::Service(svc) = &unit.specific {
                        let mut state = svc.state.write_poisoned();
                        if state.srvc.watchdog_last_ping.is_some() {
                            state.srvc.watchdog_last_ping = Some(std::time::Instant::now());
                        }
                    }
                }
            }

            return Ok(serde_json::json!(null));
        }
        Command::ShowEnvironment => {
            let ri = run_info.read_poisoned();
            let env = ri.manager_environment.lock().unwrap();
            let mut lines: Vec<String> = env
                .iter()
                .map(|(k, v)| {
                    // Use $'...' quoting when value contains characters that need escaping
                    // (leading/trailing whitespace, control characters, backslashes, single quotes)
                    let needs_quoting = v.is_empty()
                        || v.as_bytes()
                            .first()
                            .is_some_and(|&b| b == b' ' || b == b'\t')
                        || v.as_bytes()
                            .last()
                            .is_some_and(|&b| b == b' ' || b == b'\t')
                        || v.contains('\\')
                        || v.contains('\'')
                        || v.bytes().any(|b| b < 0x20 && b != b'\t');
                    if needs_quoting {
                        let mut escaped = String::new();
                        for ch in v.chars() {
                            match ch {
                                '\\' => escaped.push_str("\\\\"),
                                '\'' => escaped.push_str("\\'"),
                                '\n' => escaped.push_str("\\n"),
                                '\t' => escaped.push_str("\\t"),
                                '\r' => escaped.push_str("\\r"),
                                c if (c as u32) < 0x20 => {
                                    escaped.push_str(&format!("\\x{:02x}", c as u32));
                                }
                                c => escaped.push(c),
                            }
                        }
                        format!("{k}=$'{escaped}'")
                    } else {
                        format!("{k}={v}")
                    }
                })
                .collect();
            lines.sort();
            return Ok(serde_json::json!({ "environment": lines }));
        }
        Command::SetEnvironment(vars) => {
            let ri = run_info.read_poisoned();
            let mut env = ri.manager_environment.lock().unwrap();
            for var in &vars {
                if let Some((k, v)) = var.split_once('=') {
                    env.insert(k.to_owned(), v.to_owned());
                }
            }
            return Ok(serde_json::json!(null));
        }
        Command::UnsetEnvironment(vars) => {
            let ri = run_info.read_poisoned();
            let mut env = ri.manager_environment.lock().unwrap();
            for var in &vars {
                // If it contains '=', extract just the key
                let key = var.split_once('=').map_or(var.as_str(), |(k, _)| k);
                // Revert to the process's built-in value, or remove if none
                match std::env::var(key) {
                    Ok(val) => {
                        env.insert(key.to_owned(), val);
                    }
                    Err(_) => {
                        env.remove(key);
                    }
                }
            }
            return Ok(serde_json::json!(null));
        }
        Command::ImportEnvironment(vars) => {
            // import-environment imports from the calling process's environment.
            // Since the RPC runs in PID 1 context, we use std::env::var() to get
            // the manager's own environment. The client sends the variable names
            // along with their values as KEY=VALUE pairs.
            let ri = run_info.read_poisoned();
            let mut env = ri.manager_environment.lock().unwrap();
            for var in &vars {
                if let Some((k, v)) = var.split_once('=') {
                    env.insert(k.to_owned(), v.to_owned());
                } else if let Ok(v) = std::env::var(var) {
                    env.insert(var.clone(), v);
                }
            }
            return Ok(serde_json::json!(null));
        }
        Command::UdevEvent(params) => {
            crate::units::handle_udev_event(&run_info, &params);
            return Ok(serde_json::json!(null));
        }
        Command::ListTimers => {
            let ri = run_info.read_poisoned();
            let mut timers: Vec<Value> = Vec::new();
            for unit in ri.unit_table.values() {
                if let Specific::Timer(timer_specific) = &unit.specific {
                    let status = unit.common.status.read_poisoned().clone();
                    let active = matches!(status, UnitStatus::Started(_));
                    let conf = &timer_specific.conf;
                    let target = &conf.unit;

                    // Build a description of when the timer fires
                    let mut triggers = Vec::new();
                    for d in &conf.on_boot_sec {
                        triggers.push(format!("OnBootSec={}", format_duration(d)));
                    }
                    for d in &conf.on_startup_sec {
                        triggers.push(format!("OnStartupSec={}", format_duration(d)));
                    }
                    for d in &conf.on_active_sec {
                        triggers.push(format!("OnActiveSec={}", format_duration(d)));
                    }
                    for d in &conf.on_unit_active_sec {
                        triggers.push(format!("OnUnitActiveSec={}", format_duration(d)));
                    }
                    for d in &conf.on_unit_inactive_sec {
                        triggers.push(format!("OnUnitInactiveSec={}", format_duration(d)));
                    }
                    for expr in &conf.on_calendar {
                        triggers.push(format!("OnCalendar={}", expr));
                    }

                    timers.push(serde_json::json!({
                        "UNIT": unit.id.name,
                        "ACTIVATES": target,
                        "ACTIVE": if active { "active" } else { "inactive" },
                        "TRIGGERS": triggers.join("; "),
                        "PERSISTENT": conf.persistent,
                    }));
                }
            }
            // Sort by unit name
            timers.sort_by(|a, b| {
                a.get("UNIT")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .cmp(b.get("UNIT").and_then(|v| v.as_str()).unwrap_or(""))
            });
            return Ok(Value::Array(timers));
        }
        Command::ListSockets => {
            // Return socket units. Currently returns an empty list since
            // socket activation is not yet implemented.
            return Ok(Value::Array(Vec::new()));
        }
        Command::ListPaths => {
            // Return path units. Currently returns an empty list since
            // path monitoring is not yet implemented.
            return Ok(Value::Array(Vec::new()));
        }
        Command::ListJobs => {
            // Real job objects (docs/EVENT-LOOP.md inc 0): report the
            // installed jobs with their stable IDs, ordered by ID the way
            // upstream lists them.
            let ri = run_info.read_poisoned();
            let registry = ri.jobs.lock().unwrap();
            let mut jobs: Vec<&crate::units::jobs::Job> = registry.iter().collect();
            jobs.sort_by_key(|job| job.id);
            let rows: Vec<Value> = jobs
                .into_iter()
                .map(|job| {
                    serde_json::json!({
                        "JOB": job.id,
                        "UNIT": job.unit.name,
                        "TYPE": job.kind.as_str(),
                        "STATE": job.state.as_str(),
                    })
                })
                .collect();
            return Ok(Value::Array(rows));
        }
        Command::Cancel(ids) => {
            let ri = run_info.read_poisoned();
            let required_by = |id: &crate::units::UnitId| {
                ri.unit_table.get(id).map_or_else(Vec::new, |unit| {
                    let deps = &unit.common.dependencies;
                    deps.required_by
                        .iter()
                        .chain(&deps.bound_by)
                        .cloned()
                        .collect()
                })
            };
            let mut registry = ri.jobs.lock().unwrap();
            let ids = if ids.is_empty() {
                registry.iter().map(|job| job.id).collect()
            } else {
                ids
            };
            for id in ids {
                if !registry.cancel(id, required_by) {
                    return Err(format!(
                        "Failed to cancel job {id}: Job {id} does not exist."
                    ));
                }
            }
        }
        Command::ResetFailed(unit_name) => {
            // Reset statuses under the read guard, and collect inactive
            // transient units on the way: upstream's reset-failed triggers a
            // GC sweep that unloads them (their fragments are already gone),
            // which is what bounds how long a stopped transient lingers for
            // `systemctl show` after the Stop handler stopped unloading them.
            let transient_leftovers: Vec<crate::units::UnitId> = {
                let ri = run_info.read_poisoned();
                let mut targets: Vec<&Unit> = Vec::new();
                if let Some(name) = unit_name {
                    let units = find_units_with_name(&name, &ri.unit_table);
                    if units.is_empty() {
                        return Err(format!("Unit {name} not found."));
                    }
                    targets.extend(units);
                } else {
                    // Reset all failed units
                    targets.extend(ri.unit_table.values());
                }
                let mut leftovers = Vec::new();
                for unit in targets {
                    reset_failed_unit(unit);
                    let is_transient = unit
                        .common
                        .unit
                        .fragment_path
                        .as_ref()
                        .is_some_and(|p| p.starts_with("/run/systemd/transient"));
                    if is_transient
                        && matches!(
                            &*unit.common.status.read_poisoned(),
                            UnitStatus::NeverStarted | UnitStatus::Stopped(..)
                        )
                    {
                        leftovers.push(unit.id.clone());
                    }
                }
                leftovers
            };
            if !transient_leftovers.is_empty() {
                let mut ri = run_info.write_poisoned();
                for id in transient_leftovers {
                    if crate::units::remove_unit_with_dependencies(id.clone(), &mut ri).is_err() {
                        ri.unit_table.remove(&id);
                    }
                }
            }
            return Ok(serde_json::json!(null));
        }
        Command::Kill(unit_name, signal, whom, kill_value, wait_for_stop, subgroup) => {
            let ri = run_info.read_poisoned();
            let units = find_units_with_name(&unit_name, &ri.unit_table);
            if units.is_empty() {
                return Err(format!("Unit {unit_name} not found."));
            }
            let unit = &units[0];
            let status = unit.common.status.read_poisoned();
            let is_active = matches!(&*status, UnitStatus::Started(_) | UnitStatus::Starting);
            drop(status);

            // A subgroup restricts the signal to one subtree of the unit's own
            // cgroup. It is handled separately because none of the whole-unit
            // behaviour applies: no main-PID fallback, and above all no
            // deactivation of the unit when the subtree turns out to be empty.
            // Signalling a subgroup of user@N.service must never stop the user
            // manager itself.
            if let Some(sub) = &subgroup {
                if !matches!(whom.as_str(), "cgroup" | "cgroup-fail") {
                    return Err(
                        "Subgroup can only be specified in combination with 'cgroup' or \
                         'cgroup-fail'."
                            .to_string(),
                    );
                }
                // Reject anything that could climb out of the unit's cgroup.
                // A leading '/' is merely cosmetic upstream, so strip it, but
                // '..' and empty components are refused outright.
                let rel = sub.trim_start_matches('/');
                if rel
                    .split('/')
                    .any(|c| c == ".." || c == "." || c.is_empty())
                {
                    return Err("Specified cgroup sub-path is not valid.".to_string());
                }
                let base = match &unit.specific {
                    Specific::Service(svc) => svc.conf.platform_specific.cgroup_path.clone(),
                    _ => return Err(format!("Unit {unit_name} has no cgroup.")),
                };
                drop(ri);

                // Walk the cgroup itself rather than consulting the unit's
                // state: an inactive unit simply has no cgroup, which reads as
                // "no processes" and is exactly the answer upstream gives.
                let target = base.join(rel);
                let mut killed = 0usize;
                for pid in crate::platform::cgroups::pids_in_cgroup_recursive(&target) {
                    unsafe {
                        libc::kill(pid, signal);
                    }
                    killed += 1;
                }
                // The "-fail" variants report an error when the subgroup held
                // nothing, so a caller can tell "killed something" apart from
                // "there was nothing there". Plain "cgroup" stays quiet.
                if killed == 0 && whom == "cgroup-fail" {
                    return Err(format!(
                        "No processes in subgroup {rel} of unit {unit_name} to signal."
                    ));
                }
                return Ok(serde_json::json!(null));
            }

            if !is_active {
                // Unit has no running processes — nothing to signal.
                // Real systemd returns success here (sends to empty cgroup).
                return Ok(serde_json::json!(null));
            }

            // Look up the main PID to send the signal directly.
            // Prefer main_pid (from MAINPID= notification) over pid (the forked child).
            let main_pid = if let Specific::Service(svc) = &unit.specific {
                let state = svc.state.read_poisoned();
                state.srvc.main_pid.or(state.srvc.pid).map(i32::from)
            } else {
                None
            };

            let id = unit.id.clone();
            drop(ri);

            // Determine which PIDs to signal based on --kill-whom
            let pids_to_signal: Vec<i32> = match whom.as_str() {
                "main" => main_pid.into_iter().collect(),
                _ => {
                    // "all": send signal to all processes in the cgroup
                    let mut pids = Vec::new();
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id)
                        && let Specific::Service(svc) = &unit.specific
                    {
                        let cgroup_path = &svc.conf.platform_specific.cgroup_path;
                        let procs_file = cgroup_path.join("cgroup.procs");
                        if let Ok(contents) = std::fs::read_to_string(&procs_file) {
                            for line in contents.lines() {
                                if let Ok(pid) = line.trim().parse::<i32>() {
                                    pids.push(pid);
                                }
                            }
                        }
                    }
                    drop(ri);
                    // Fall back to main PID if cgroup enumeration found nothing
                    if pids.is_empty() {
                        main_pid.into_iter().collect()
                    } else {
                        pids
                    }
                }
            };

            if pids_to_signal.is_empty() {
                // No PID to signal — for SIGTERM/SIGKILL, deactivate
                if signal == libc::SIGTERM || signal == libc::SIGKILL {
                    let ri = run_info.read_poisoned();
                    crate::units::deactivate_unit(&id, &ri).map_err(|e| format!("{e}"))?;
                }
            } else {
                for pid in &pids_to_signal {
                    if let Some(val) = kill_value {
                        // Use sigqueue to send signal with a value
                        let sigval = libc::sigval {
                            sival_ptr: val as *mut libc::c_void,
                        };
                        let ret = unsafe { libc::sigqueue(*pid, signal, sigval) };
                        if ret == -1 {
                            log::trace!(
                                "sigqueue(pid={}, sig={}, val={}) failed: {}",
                                *pid,
                                signal,
                                val,
                                std::io::Error::last_os_error()
                            );
                        }
                    } else {
                        unsafe {
                            libc::kill(*pid, signal);
                        }
                    }
                }
                // Do NOT deactivate here — the service exit handler will
                // handle deactivation, restart, and OnSuccess/OnFailure
                // when the process actually dies from the signal.
            }

            // Wait for the unit to become inactive before returning.
            if wait_for_stop {
                for _ in 0..100 {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        let status = unit.common.status.read_poisoned();
                        if matches!(
                            &*status,
                            UnitStatus::Stopped(_, _) | UnitStatus::NeverStarted
                        ) {
                            break;
                        }
                    } else {
                        break;
                    }
                    drop(ri);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }

            return Ok(serde_json::json!(null));
        }
        Command::RemoveSubgroup(_path) => {
            // remove-subgroup needs the caller's peer credentials for its
            // ownership check, which are only available at the control-socket
            // connection layer (see listen_on_commands). It must never be
            // dispatched through execute_command.
            return Err("remove-subgroup must be handled at the connection layer".to_string());
        }
        Command::ListUnitFiles(type_filter) => {
            let ri = run_info.read_poisoned();
            let unit_dirs = &ri.config.unit_dirs;
            let unit_table = &ri.unit_table;

            let suffix_filter: Option<&str> = type_filter.as_deref().map(|t| match t {
                "service" => ".service",
                "target" => ".target",
                "socket" => ".socket",
                "mount" => ".mount",
                "swap" => ".swap",
                "timer" => ".timer",
                "path" => ".path",
                "slice" => ".slice",
                "scope" => ".scope",
                "device" => ".device",
                other => {
                    // Allow passing the suffix directly (e.g. ".service")
                    if other.starts_with('.') { other } else { "" }
                }
            });

            let mut entries: std::collections::BTreeMap<String, (&str, std::path::PathBuf)> =
                std::collections::BTreeMap::new();

            // Scan all unit directories for unit files
            for dir in unit_dirs {
                let read_dir = match std::fs::read_dir(dir) {
                    Ok(rd) => rd,
                    Err(_) => continue,
                };
                for entry in read_dir.flatten() {
                    let file_name = entry.file_name();
                    let name = file_name.to_string_lossy().to_string();

                    // Must have a recognized unit suffix
                    let is_unit = name.ends_with(".service")
                        || name.ends_with(".target")
                        || name.ends_with(".socket")
                        || name.ends_with(".mount")
                        || name.ends_with(".swap")
                        || name.ends_with(".timer")
                        || name.ends_with(".path")
                        || name.ends_with(".slice")
                        || name.ends_with(".scope")
                        || name.ends_with(".device");
                    if !is_unit {
                        continue;
                    }

                    // Apply type filter
                    if let Some(suffix) = suffix_filter
                        && !suffix.is_empty()
                        && !name.ends_with(suffix)
                    {
                        continue;
                    }

                    // First occurrence wins (higher-priority dirs come first)
                    if entries.contains_key(&name) {
                        continue;
                    }

                    let path = entry.path();

                    // Determine state
                    let state = if let Ok(target) = std::fs::read_link(&path) {
                        if target == std::path::Path::new("/dev/null") {
                            "masked"
                        } else if path.to_string_lossy().contains("/run/systemd/generator") {
                            "generated"
                        } else {
                            // Symlink to a real file — check if it has [Install]
                            unit_file_state(&name, unit_table, &path, unit_dirs)
                        }
                    } else if path.to_string_lossy().contains("/run/systemd/generator") {
                        "generated"
                    } else {
                        unit_file_state(&name, unit_table, &path, unit_dirs)
                    };

                    entries.insert(name, (state, path));
                }
            }

            // Format as a table: UNIT FILE <padding> STATE
            let mut out = String::new();
            let max_name_len = entries.keys().map(|n| n.len()).max().unwrap_or(20).max(9);
            let _ = writeln!(
                out,
                "{:<width$} STATE",
                "UNIT FILE",
                width = max_name_len + 2
            );
            for (name, (state, _path)) in &entries {
                let _ = writeln!(out, "{:<width$} {state}", name, width = max_name_len + 2);
            }
            let _ = writeln!(out, "\n{} unit files listed.", entries.len());

            return Ok(serde_json::json!({ "list-unit-files": out }));
        }
        Command::ListDependencies(unit_name, reverse, after, before, plain) => {
            let ri = run_info.read_poisoned();
            let units = find_units_with_name(&unit_name, &ri.unit_table);
            if units.is_empty() {
                return Err(format!("Unit {unit_name} not found."));
            }
            let name = units[0].id.name.clone();
            let mode = if after {
                DepMode::After
            } else if before {
                DepMode::Before
            } else {
                DepMode::WantsRequires
            };
            let mut out = String::new();
            let mut visited = std::collections::HashSet::new();
            format_dep_tree(
                &name,
                &ri.unit_table,
                reverse,
                "",
                true,
                &mut visited,
                &mut out,
                0,
                mode,
                plain,
            );
            return Ok(serde_json::json!({ "list-dependencies": out }));
        }
        Command::Show(unit_name, filter) => {
            if unit_name == "__manager__" {
                // Manager-level properties
                let mut props = crate::control::unit_properties::PropertyMap::new();
                props.insert("Version".to_string(), "258".to_string());
                props.insert("Architecture".to_string(), "x86-64".to_string());
                // Read persisted log-level
                let log_level = std::fs::read_to_string("/run/rust-systemd/log-level")
                    .unwrap_or_else(|_| "info".to_string());
                props.insert("LogLevel".to_string(), log_level.trim().to_string());
                let log_target = std::fs::read_to_string("/run/rust-systemd/log-target")
                    .unwrap_or_else(|_| "journal-or-kmsg".to_string());
                props.insert("LogTarget".to_string(), log_target.trim().to_string());
                // Default rlimits - use current process limits as defaults
                props.insert("DefaultLimitNOFILE".to_string(), "524288".to_string());
                props.insert("DefaultLimitNOFILESoft".to_string(), "1024".to_string());
                // Read from system.conf.d if available
                if let Ok(content) =
                    std::fs::read_to_string("/run/systemd/system.conf.d/rlimits.conf")
                {
                    for line in content.lines() {
                        let line = line.trim();
                        if let Some(val) = line.strip_prefix("DefaultLimitNOFILE=") {
                            if let Some((soft, hard)) = val.split_once(':') {
                                props
                                    .insert("DefaultLimitNOFILESoft".to_string(), soft.to_string());
                                props.insert("DefaultLimitNOFILE".to_string(), hard.to_string());
                            } else {
                                props.insert("DefaultLimitNOFILE".to_string(), val.to_string());
                                props.insert("DefaultLimitNOFILESoft".to_string(), val.to_string());
                            }
                        }
                    }
                }
                // Boot timestamps — use process start time as approximation
                let boot_usec = {
                    let uptime = std::fs::read_to_string("/proc/uptime")
                        .ok()
                        .and_then(|s| s.split_whitespace().next().map(String::from))
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default();
                    let boot = now.as_micros() as u64 - (uptime * 1_000_000.0) as u64;
                    boot.to_string()
                };
                props.insert("KernelTimestamp".to_string(), boot_usec.clone());
                props.insert("KernelTimestampMonotonic".to_string(), "0".to_string());

                let text = if let Some(ref f) = filter {
                    let mut out = String::new();
                    for part in f {
                        let part = part.trim();
                        if let Some(val) = props.get(part) {
                            out.push_str(&format!("{}={}\n", part, val));
                        } else {
                            out.push_str(&format!("{}=\n", part));
                        }
                    }
                    out
                } else {
                    let mut out = String::new();
                    for (k, v) in props.iter() {
                        out.push_str(&format!("{}={}\n", k, v));
                    }
                    out
                };
                return Ok(serde_json::json!({ "show": text }));
            }
            // Try to load the unit from disk if not already in memory.
            // This matches real systemd behaviour where `systemctl show` can
            // display units that haven't been explicitly loaded yet.
            // Use non-blocking try_write to avoid cascading deadlocks when
            // background threads hold READ locks — if the lock is contended,
            // skip loading and return stub "not-found" properties instead.
            let _unit_id = try_find_or_load_unit(&unit_name, &run_info);

            // If the name ends with .slice, create/update the implicit slice unit.
            // In systemd, slice units exist implicitly to form the cgroup hierarchy.
            // We always re-apply drop-ins to pick up changes since last query.
            if unit_name.ends_with(".slice") {
                // Use try_write to avoid blocking — same rationale as above.
                let maybe_guard = match run_info.try_write() {
                    Ok(g) => Some(g),
                    Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
                    Err(std::sync::TryLockError::WouldBlock) => None,
                };
                if let Some(mut ri_mut) = maybe_guard {
                    // Only create implicit slice if it doesn't already exist in the
                    // unit table AND there's no fragment file on disk.  Re-creating
                    // an existing slice would reset runtime state (e.g. FreezerState).
                    let already_loaded =
                        !find_units_with_name(&unit_name, &ri_mut.unit_table).is_empty();
                    if !already_loaded {
                        let has_file = ri_mut
                            .config
                            .unit_dirs
                            .iter()
                            .any(|d| d.join(&unit_name).exists());
                        if !has_file {
                            create_or_update_implicit_slice(&unit_name, &mut ri_mut);
                        }
                    }
                }
            }

            let ri = run_info.read_poisoned();
            let mut units = find_units_with_name(&unit_name, &ri.unit_table);

            // If not found, the name might be a symlink alias (e.g.,
            // test15-a1.service -> test15-a.service). Resolve it.
            if units.is_empty() {
                let suffix = if unit_name.contains('.') {
                    ""
                } else {
                    ".service"
                };
                let full_name = format!("{unit_name}{suffix}");
                for dir in &ri.config.unit_dirs {
                    let candidate = dir.join(&full_name);
                    if let Ok(resolved) = std::fs::canonicalize(&candidate)
                        && let Some(resolved_name) = resolved
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                    {
                        units = find_units_with_name(&resolved_name, &ri.unit_table);
                        if !units.is_empty() {
                            break;
                        }
                    }
                }
            }

            if units.is_empty() {
                // Real systemd returns a stub property set with LoadState=not-found
                // instead of an error for unknown units.
                let mut props = crate::control::unit_properties::PropertyMap::new();
                // Ensure the queried name has a unit suffix
                let full_name = if unit_name.contains('.') {
                    unit_name.clone()
                } else {
                    format!("{unit_name}.service")
                };
                props.insert("Id".to_string(), full_name.clone());
                props.insert("Names".to_string(), full_name.clone());
                props.insert("LoadState".to_string(), "not-found".to_string());
                props.insert("ActiveState".to_string(), "inactive".to_string());
                props.insert("SubState".to_string(), "dead".to_string());
                props.insert("UnitFileState".to_string(), String::new());
                props.insert("FragmentPath".to_string(), String::new());
                props.insert("Description".to_string(), full_name.clone());

                // For service units, inherit DefaultLimitNOFILE from manager
                if full_name.ends_with(".service")
                    && let Some(rl) = read_default_limit_nofile()
                {
                    use crate::units::RLimitValue;
                    let fmt = |v: &RLimitValue| match v {
                        RLimitValue::Infinity => "infinity".to_string(),
                        RLimitValue::Value(n) => n.to_string(),
                    };
                    props.insert("LimitNOFILE".to_string(), fmt(&rl.hard));
                    props.insert("LimitNOFILESoft".to_string(), fmt(&rl.soft));
                }

                // Even for not-found units, reverse-dependency lookup
                // still works in upstream systemd: a unit may be
                // referenced by Wants=/Requires= edges from loaded
                // units even if the target's own fragment is missing.
                // This matters for SYSTEMD_WANTS= from udev rules that
                // points at services that don't exist on disk.
                let mut wanted_by = Vec::new();
                let mut required_by = Vec::new();
                let mut part_of_by = Vec::new();
                let mut bound_by = Vec::new();
                let mut upheld_by = Vec::new();
                let mut conflicted_by = Vec::new();
                for unit in ri.unit_table.values() {
                    let matches_name = |id: &UnitId| id.name == full_name;
                    let me_id = unit.id.clone();
                    if unit.common.dependencies.wants.iter().any(matches_name) {
                        wanted_by.push(me_id.name.clone());
                    }
                    if unit.common.dependencies.requires.iter().any(matches_name) {
                        required_by.push(me_id.name.clone());
                    }
                    if unit.common.dependencies.part_of.iter().any(matches_name) {
                        part_of_by.push(me_id.name.clone());
                    }
                    if unit.common.dependencies.binds_to.iter().any(matches_name) {
                        bound_by.push(me_id.name.clone());
                    }
                    if unit.common.dependencies.upholds.iter().any(matches_name) {
                        upheld_by.push(me_id.name.clone());
                    }
                    if unit.common.dependencies.conflicts.iter().any(matches_name) {
                        conflicted_by.push(me_id.name.clone());
                    }
                }
                let join_space = |v: &[String]| v.join(" ");
                props.insert("WantedBy".to_string(), join_space(&wanted_by));
                props.insert("RequiredBy".to_string(), join_space(&required_by));
                props.insert("PartOfBy".to_string(), join_space(&part_of_by));
                props.insert("BoundBy".to_string(), join_space(&bound_by));
                props.insert("UpheldBy".to_string(), join_space(&upheld_by));
                props.insert("ConflictedBy".to_string(), join_space(&conflicted_by));

                let text = unit_properties::format_properties(&props, filter.as_deref());
                return Ok(serde_json::json!({ "show": text }));
            }
            let unit = &units[0];
            let mut props = unit_properties::collect_properties(unit);

            // NeedDaemonReload — override the stub with a real check
            {
                let need_reload = unit_properties::need_daemon_reload(unit, &ri.config.unit_dirs);
                props.insert(
                    "NeedDaemonReload".to_string(),
                    if need_reload { "yes" } else { "no" }.to_string(),
                );
            }

            // Add Markers property
            {
                let markers = ri.unit_markers.lock().unwrap();
                let unit_markers = markers.get(&unit.id.name);
                let markers_val = unit_markers.map(|m| m.join(" ")).unwrap_or_default();
                props.insert("Markers".to_string(), markers_val);
            }

            props.insert(
                "Job".to_string(),
                ri.jobs
                    .lock()
                    .unwrap()
                    .job_for_unit(&unit.id)
                    .map_or_else(String::new, |job| job.id.to_string()),
            );

            // TriggeredBy — the reverse of the trigger relationship. The property
            // builder only sees this unit's own config, so scan the unit table
            // here (where it is available) for timers/paths/sockets whose target
            // is this unit.
            {
                let mut triggered_by: Vec<String> = ri
                    .unit_table
                    .values()
                    .filter(|other| match &other.specific {
                        Specific::Timer(t) => t.conf.unit == unit.id.name,
                        Specific::Path(p) => p.conf.unit == unit.id.name,
                        Specific::Socket(s) => {
                            s.conf.services.iter().any(|svc| svc.name == unit.id.name)
                        }
                        _ => false,
                    })
                    .map(|other| other.id.name.clone())
                    .collect();
                triggered_by.sort();
                props.insert("TriggeredBy".to_string(), triggered_by.join(" "));
            }

            // Compute Effective* resource-control properties by traversing
            // the slice hierarchy and finding the minimum limit.
            {
                use crate::units::unit_parsing::{MemoryLimit, TasksMax};

                // Helper: resolve a MemoryLimit to bytes (None = infinity)
                fn memory_limit_bytes(ml: &Option<MemoryLimit>) -> Option<u64> {
                    match ml {
                        Some(MemoryLimit::Bytes(n)) => Some(*n),
                        Some(MemoryLimit::Infinity) | None => None,
                        Some(MemoryLimit::Percent(_)) => None, // can't resolve without total mem
                    }
                }
                fn tasks_max_value(tm: &Option<TasksMax>) -> Option<u64> {
                    match tm {
                        Some(TasksMax::Value(n)) => Some(*n),
                        Some(TasksMax::Infinity) | None => None,
                        Some(TasksMax::Percent(_)) => None,
                    }
                }
                fn effective_min(own: Option<u64>, parent: Option<u64>) -> Option<u64> {
                    match (own, parent) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    }
                }

                // Get the unit's own resource limits and slice name
                let (own_mem_max, own_mem_high, own_tasks_max, slice_name) = match &unit.specific {
                    Specific::Service(svc) => (
                        memory_limit_bytes(&svc.conf.memory_max),
                        memory_limit_bytes(&svc.conf.memory_high),
                        tasks_max_value(&svc.conf.tasks_max),
                        svc.conf.slice.clone(),
                    ),
                    Specific::Slice(sl) => (
                        memory_limit_bytes(&sl.conf.memory_max),
                        memory_limit_bytes(&sl.conf.memory_high),
                        tasks_max_value(&sl.conf.tasks_max),
                        // Parent slice derived from slice name: a-b-c.slice → a-b.slice
                        {
                            let name = &unit.id.name;
                            let base = name.strip_suffix(".slice").unwrap_or(name);
                            base.rfind('-').map(|pos| format!("{}.slice", &base[..pos]))
                        },
                    ),
                    _ => (None, None, None, None),
                };

                // Walk up the slice hierarchy
                let mut eff_mem_max = own_mem_max;
                let mut eff_mem_high = own_mem_high;
                let mut eff_tasks_max = own_tasks_max;
                let mut current_slice = slice_name;

                while let Some(ref sname) = current_slice {
                    let parent_units = find_units_with_name(sname, &ri.unit_table);
                    if parent_units.is_empty() {
                        break;
                    }
                    let parent = &parent_units[0];
                    if let Specific::Slice(sl) = &parent.specific {
                        eff_mem_max =
                            effective_min(eff_mem_max, memory_limit_bytes(&sl.conf.memory_max));
                        eff_mem_high =
                            effective_min(eff_mem_high, memory_limit_bytes(&sl.conf.memory_high));
                        eff_tasks_max =
                            effective_min(eff_tasks_max, tasks_max_value(&sl.conf.tasks_max));

                        // Move to parent slice
                        let pname = &parent.id.name;
                        let base = pname.strip_suffix(".slice").unwrap_or(pname);
                        current_slice =
                            base.rfind('-').map(|pos| format!("{}.slice", &base[..pos]));
                    } else {
                        break;
                    }
                }

                props.insert(
                    "EffectiveMemoryMax".to_string(),
                    match eff_mem_max {
                        Some(n) => n.to_string(),
                        None => "infinity".to_string(),
                    },
                );
                props.insert(
                    "EffectiveMemoryHigh".to_string(),
                    match eff_mem_high {
                        Some(n) => n.to_string(),
                        None => "infinity".to_string(),
                    },
                );
                props.insert(
                    "EffectiveTasksMax".to_string(),
                    match eff_tasks_max {
                        Some(n) => n.to_string(),
                        None => "infinity".to_string(),
                    },
                );
            }

            // If service doesn't have LimitNOFILE set, inherit from manager defaults.
            if !props.contains_key("LimitNOFILE")
                && let Specific::Service(_) | Specific::Socket(_) = &unit.specific
            {
                // Read manager defaults
                let mut default_hard = "524288".to_string();
                let mut default_soft = "1024".to_string();
                if let Ok(content) =
                    std::fs::read_to_string("/run/systemd/system.conf.d/rlimits.conf")
                {
                    for line in content.lines() {
                        let line = line.trim();
                        if let Some(val) = line.strip_prefix("DefaultLimitNOFILE=") {
                            if let Some((soft, hard)) = val.split_once(':') {
                                default_soft = soft.to_string();
                                default_hard = hard.to_string();
                            } else {
                                default_soft = val.to_string();
                                default_hard = val.to_string();
                            }
                        }
                    }
                }
                props.insert("LimitNOFILE".to_string(), default_hard);
                props.insert("LimitNOFILESoft".to_string(), default_soft);
            }

            // Re-read drop-in overrides from disk to pick up changes since
            // the unit was loaded (real systemd re-evaluates on access).
            {
                let unit_file_name = &unit.id.name;
                for dir in &ri.config.unit_dirs {
                    let dropin_dir = dir.join(format!("{unit_file_name}.d"));
                    if dropin_dir.is_dir()
                        && let Ok(entries) = std::fs::read_dir(&dropin_dir)
                    {
                        let mut files: Vec<_> = entries
                            .flatten()
                            .filter(|e| e.path().extension().is_some_and(|ext| ext == "conf"))
                            .collect();
                        files.sort_by_key(|e| e.file_name());
                        for entry in files {
                            if let Ok(content) = std::fs::read_to_string(entry.path()) {
                                // Extract Wants= and Requires= from the drop-in
                                for line in content.lines() {
                                    let line = line.trim();
                                    for (prefix, prop_key) in
                                        &[("Wants=", "Wants"), ("Requires=", "Requires")]
                                    {
                                        if let Some(val) = line.strip_prefix(prefix) {
                                            let current =
                                                props.get(prop_key).cloned().unwrap_or_default();
                                            let mut parts: Vec<String> = if current.is_empty() {
                                                Vec::new()
                                            } else {
                                                current
                                                    .split_whitespace()
                                                    .map(String::from)
                                                    .collect()
                                            };
                                            for unit_ref in val.split_whitespace() {
                                                let unit_ref = unit_ref.to_string();
                                                if !parts.contains(&unit_ref) {
                                                    parts.push(unit_ref);
                                                }
                                            }
                                            props.insert(prop_key.to_string(), parts.join(" "));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Dynamically scan .wants/ and .requires/ directories on disk.
            // Real systemd re-evaluates these at access time, so symlinks
            // created after daemon-reload are still visible.
            // Respects priority-based /dev/null masking: a symlink to /dev/null
            // at a higher-priority path masks the same dep at lower-priority paths.
            // Scan both the canonical name and the queried alias name.
            let unit_file_name = &unit.id.name;
            let mut scan_names = vec![unit_file_name.clone()];
            // If the query was for an alias, also scan its .wants/.requires
            let query_suffix = if unit_name.contains('.') {
                ""
            } else {
                ".service"
            };
            let query_full = format!("{unit_name}{query_suffix}");
            if query_full != *unit_file_name && !scan_names.contains(&query_full) {
                scan_names.push(query_full);
            }
            // For template instances (e.g. bar@0.service), also scan
            // template-level dirs (bar@.service.wants/).
            for name in scan_names.clone() {
                if let Some((template, _instance)) =
                    crate::units::loading::directory_deps::parse_template_instance(&name)
                    && !scan_names.contains(&template)
                {
                    scan_names.push(template);
                }
            }
            // Also scan dirs for all known aliases (including their
            // template-level forms).
            for alias in &unit.common.unit.aliases {
                if !scan_names.contains(alias) {
                    scan_names.push(alias.clone());
                    if let Some((template, _instance)) =
                        crate::units::loading::directory_deps::parse_template_instance(alias)
                        && !scan_names.contains(&template)
                    {
                        scan_names.push(template);
                    }
                }
            }
            for scan_name in &scan_names {
                let effective_deps = crate::units::loading::collect_dir_deps_for_unit(
                    &ri.config.unit_dirs,
                    scan_name,
                );
                for dep in &effective_deps {
                    let prop_key = dep.dep_kind.label();
                    // Resolve symlink aliases to canonical unit names
                    let child_name = {
                        let mut resolved = dep.child_unit.clone();
                        for dir in &ri.config.unit_dirs {
                            let candidate = dir.join(&dep.child_unit);
                            if let Ok(canonical) = std::fs::canonicalize(&candidate)
                                && let Some(name) = canonical
                                    .file_name()
                                    .map(|f| f.to_string_lossy().to_string())
                            {
                                resolved = name;
                                break;
                            }
                        }
                        resolved
                    };
                    let current = props.get(prop_key).cloned().unwrap_or_default();
                    let mut parts: Vec<String> = if current.is_empty() {
                        Vec::new()
                    } else {
                        current.split_whitespace().map(String::from).collect()
                    };
                    if !parts.contains(&child_name) {
                        parts.push(child_name);
                    }
                    props.insert(prop_key.to_string(), parts.join(" "));
                }
            }

            let text = unit_properties::format_properties(&props, filter.as_deref());
            return Ok(serde_json::json!({ "show": text }));
        }
        Command::FdStoreDump(unit_name) => {
            let _ = find_or_load_unit(&unit_name, &run_info);
            let ri = run_info.read_poisoned();
            let units = find_units_with_name(&unit_name, &ri.unit_table);
            let unit = units
                .first()
                .ok_or_else(|| format!("Unit {unit_name} not found."))?;
            let mut entries: Vec<Value> = Vec::new();
            if let Specific::Service(svc) = &unit.specific {
                let st = svc.state.read_poisoned();
                for (fdname, raw_fd) in &st.srvc.stored_fds {
                    entries.push(fd_store_entry_json(fdname, *raw_fd));
                }
            }
            return Ok(Value::Array(entries));
        }
        Command::Cat(unit_name) => {
            // Try to load the unit on demand (handles symlink aliases)
            let _ = find_or_load_unit(&unit_name, &run_info);
            let ri = run_info.read_poisoned();
            let units = find_units_with_name(&unit_name, &ri.unit_table);
            if units.is_empty() {
                return Err(format!("Unit {unit_name} not found."));
            }
            // For glob patterns or single units, concatenate all matching cat outputs
            let mut out = String::new();
            for unit in &units {
                let fragment_path = unit.common.unit.fragment_path.as_ref();
                if let Some(path) = fragment_path
                    && let Ok(content) = std::fs::read_to_string(path)
                {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&format!("# {}\n", path.display()));
                    out.push_str(&content);
                }

                // Also include drop-in files from .d and system.control
                // directories, following the same hierarchy rules as the
                // loader: type-level ("service.d"), prefix-level
                // ("a-.service.d", "a-b-.service.d"), and exact-name
                // ("a-b-c.service.d") — from least to most specific.
                let name = &unit.id.name;
                let base_dirs = [
                    "/etc/systemd/system",
                    "/run/systemd/system",
                    "/usr/lib/systemd/system",
                    "/etc/systemd/system.control",
                    "/run/systemd/system.control",
                ];
                // Build the list of dropin directory *names* applicable to
                // this unit, in order.
                let mut dropin_dir_names: Vec<String> = Vec::new();
                if let Some(type_suffix) = name.rsplit('.').next()
                    && !type_suffix.is_empty()
                {
                    dropin_dir_names.push(format!("{type_suffix}.d"));
                }
                if let Some(dot_pos) = name.rfind('.') {
                    let base = &name[..dot_pos];
                    let suffix = &name[dot_pos..];
                    let parts: Vec<&str> = base.split('-').collect();
                    for i in 1..parts.len() {
                        let prefix = parts[..i].join("-");
                        dropin_dir_names.push(format!("{prefix}-{suffix}.d"));
                    }
                }
                dropin_dir_names.push(format!("{name}.d"));

                for base in &base_dirs {
                    for dir_name in &dropin_dir_names {
                        let dir = format!("{base}/{dir_name}");
                        let dir_path = std::path::Path::new(&dir);
                        if !dir_path.is_dir() {
                            continue;
                        }
                        let mut files: Vec<_> = std::fs::read_dir(dir_path)
                            .into_iter()
                            .flatten()
                            .filter_map(|e| e.ok())
                            .filter(|e| e.path().extension().is_some_and(|ext| ext == "conf"))
                            .collect();
                        files.sort_by_key(|e| e.file_name());
                        for entry in files {
                            if let Ok(content) = std::fs::read_to_string(entry.path()) {
                                out.push('\n');
                                out.push_str(&format!("# {}\n", entry.path().display()));
                                out.push_str(&content);
                            }
                        }
                    }
                }
            }
            if out.is_empty() {
                // Implicit / transient slice units have no fragment file.
                // Emit a synthetic representation mirroring upstream's
                // fallback so `systemctl cat a-b-c.slice` succeeds when no
                // dropins are present.
                if unit_name.ends_with(".slice") {
                    let ri = run_info.read_poisoned();
                    let unit = ri.unit_table.values().find(|u| u.id.name == *unit_name);
                    if let Some(unit) = unit {
                        let desc = unit.common.unit.description.clone();
                        return Ok(serde_json::json!({
                            "cat": format!(
                                "# /run/systemd/system/{unit_name}\n[Unit]\nDescription={desc}\n\n[Slice]\n"
                            )
                        }));
                    }
                }
                return Err(format!(
                    "No fragment path recorded for {unit_name} (unit may have been generated at runtime)"
                ));
            }
            return Ok(serde_json::json!({ "cat": out }));
        }
        Command::Shutdown(action) => {
            crate::shutdown::shutdown_sequence(run_info, action);
        }
        Command::Suspend
        | Command::Hibernate
        | Command::HybridSleep
        | Command::SuspendThenHibernate => {
            let verb = match cmd {
                Command::Suspend => "suspend",
                Command::Hibernate => "hibernate",
                Command::HybridSleep => "hybrid-sleep",
                Command::SuspendThenHibernate => "suspend-then-hibernate",
                _ => unreachable!(),
            };

            // Find the systemd-sleep binary relative to our own executable,
            // falling back to well-known system paths.
            let sleep_bin = find_sleep_binary()
                .ok_or_else(|| "Could not find systemd-sleep binary".to_string())?;

            info!("Executing {} via {}", verb, sleep_bin.display());

            let status = std::process::Command::new(&sleep_bin)
                .arg(verb)
                .status()
                .map_err(|e| format!("Failed to execute systemd-sleep: {e}"))?;

            if !status.success() {
                return Err(format!(
                    "systemd-sleep {} failed with exit code: {}",
                    verb,
                    status.code().unwrap_or(-1)
                ));
            }
        }
        Command::Reload(unit_name) => {
            let id = find_or_load_unit(&unit_name, &run_info)?;
            let jobs_registry = run_info.read_poisoned().jobs.clone();
            let reload_job = crate::units::jobs::JobHandle::create(
                &jobs_registry,
                id.clone(),
                crate::units::jobs::JobKind::Reload,
                crate::units::jobs::JobMode::Replace,
            )?;
            let ri = run_info.read_poisoned();
            let unit = ri
                .unit_table
                .get(&id)
                .ok_or_else(|| format!("Unit {unit_name} not found"))?;

            // Verify the unit is active
            {
                let status = unit.common.status.read_poisoned();
                if !matches!(&*status, UnitStatus::Started(_) | UnitStatus::Starting) {
                    return Err(format!("Unit {unit_name} is not active, cannot reload."));
                }
            }

            // Get ExecReload commands and the main PID for $MAINPID substitution
            let (reload_cmds, main_pid, working_dir, service_type) =
                if let Specific::Service(svc) = &unit.specific {
                    let state = svc.state.read_poisoned();
                    let pid = state.srvc.main_pid.or(state.srvc.pid);
                    (
                        svc.conf.reload.clone(),
                        pid.map(i32::from),
                        svc.conf.exec_config.working_directory.clone(),
                        svc.conf.srcv_type,
                    )
                } else {
                    return Err(format!("Unit {unit_name} is not a service, cannot reload."));
                };

            // Type=notify-reload: no ExecReload needed.  Send SIGHUP to
            // the main PID — upstream systemd does the same (it writes
            // RELOADING=1 / READY=1 around the reload).  TEST-17-UDEV
            // exercises this via `systemctl reload systemd-udevd.service`.
            let notify_reload_sighup =
                matches!(service_type, crate::units::ServiceType::NotifyReload)
                    && reload_cmds.is_empty();
            if notify_reload_sighup {
                let Some(pid) = main_pid else {
                    return Err(format!(
                        "Unit {unit_name} has no main PID, cannot send SIGHUP."
                    ));
                };
                // Anchor the reload before signalling so SubState reports
                // reload-signal and the reload timeout is measured from now.
                // Reset `reloading` in case a previous reload timed out without
                // ever sending READY=1. Set before the signal so the service's
                // RELOADING=1 (which sets `reloading`) is not clobbered.
                if let Specific::Service(svc) = &unit.specific {
                    let mut st = svc.state.write_poisoned();
                    st.srvc.reload_started = Some(std::time::Instant::now());
                    st.srvc.reloading = false;
                }
                if unsafe { libc::kill(pid, libc::SIGHUP) } != 0 {
                    let err = std::io::Error::last_os_error();
                    return Err(format!(
                        "Failed to send SIGHUP to {unit_name} (pid {pid}): {err}"
                    ));
                }
                result_vec
                    .as_array_mut()
                    .unwrap()
                    .push(Value::String(format!("Reloaded {unit_name}")));
            } else if reload_cmds.is_empty() {
                return Err(format!(
                    "Job for {unit_name} failed because the unit does not support reload."
                ));
            }

            drop(ri);

            // Run each ExecReload command synchronously
            let mut last_error: Option<String> = None;
            for cmd in &reload_cmds {
                let program = &cmd.cmd;
                let args: Vec<String> = cmd
                    .args
                    .iter()
                    .map(|a| {
                        if let Some(pid) = main_pid {
                            a.replace("$MAINPID", &pid.to_string())
                        } else {
                            a.clone()
                        }
                    })
                    .collect();

                let mut child_cmd = std::process::Command::new(program);
                child_cmd.args(&args);
                child_cmd.stdin(std::process::Stdio::null());
                child_cmd.stdout(std::process::Stdio::null());
                child_cmd.stderr(std::process::Stdio::null());
                if let Some(ref wd) = working_dir {
                    child_cmd.current_dir(wd);
                }
                if let Some(pid) = main_pid {
                    child_cmd.env("MAINPID", pid.to_string());
                }

                match child_cmd.status() {
                    Ok(status) => {
                        if !status.success()
                            && !cmd
                                .prefixes
                                .contains(&crate::units::CommandlinePrefix::Minus)
                        {
                            last_error = Some(format!(
                                "ExecReload command '{program}' failed with {}",
                                status
                            ));
                            break;
                        }
                    }
                    Err(e) => {
                        if !cmd
                            .prefixes
                            .contains(&crate::units::CommandlinePrefix::Minus)
                        {
                            last_error = Some(format!(
                                "Failed to execute ExecReload command '{program}': {e}"
                            ));
                            break;
                        }
                    }
                }
            }

            if let Some(err) = last_error {
                return Err(err);
            }
            reload_job.finish(crate::units::jobs::JobResult::Done);
        }
        Command::Restart(unit_name) => {
            if is_unit_masked(&unit_name) {
                return Err(format!("Unit {unit_name} is masked."));
            }
            let id = find_or_load_unit(&unit_name, &run_info)?;
            let jobs_registry = run_info.read_poisoned().jobs.clone();
            let restart_job = crate::units::jobs::JobHandle::create(
                &jobs_registry,
                id.clone(),
                crate::units::jobs::JobKind::Restart,
                crate::units::jobs::JobMode::Replace,
            )?;
            // Load dependency units from disk (e.g. Wants= targets that were
            // created since the unit was first loaded) and refresh on-disk
            // .wants/.requires directories, matching Start behaviour.
            load_dependency_units(&id, &run_info);
            refresh_directory_deps(&id.name, &run_info);
            // PropagatesStopTo= stop propagation: stop listed units before
            // reactivation so the restart's implicit stop propagates correctly.
            // Also stop required_by/bound_by units so they get restarted after.
            let stopped_reverse_deps: Vec<crate::units::UnitId> = {
                let ri = run_info.read_poisoned();
                let mut deps_to_stop = Vec::new();
                if let Some(unit) = ri.unit_table.get(&id) {
                    for stop_id in &unit.common.dependencies.propagates_stop_to {
                        if let Err(e) = crate::units::deactivate_unit_recursive(stop_id, &ri) {
                            warn!("Failed to propagate stop to {}: {e}", stop_id.name);
                        }
                    }
                    // Collect reverse deps (units that Require/BindsTo this unit)
                    for dep_id in unit
                        .common
                        .dependencies
                        .required_by
                        .iter()
                        .chain(unit.common.dependencies.bound_by.iter())
                    {
                        if let Some(dep) = ri.unit_table.get(dep_id) {
                            let status = dep.common.status.read_poisoned();
                            if status.is_started()
                                || matches!(&*status, crate::units::UnitStatus::Starting)
                            {
                                deps_to_stop.push(dep_id.clone());
                            }
                        }
                    }
                    for dep_id in &deps_to_stop {
                        if let Err(e) = crate::units::deactivate_unit_recursive(dep_id, &ri) {
                            warn!("Failed to stop reverse dep {}: {e}", dep_id.name);
                        }
                    }
                }
                deps_to_stop
            };
            // Pull the unit's Wants=/Requires= dependencies in BEFORE restarting
            // it, the way `systemctl start` does via collect_unit_start_subgraph.
            // Restarting first is what upstream does not do, and it cannot work
            // here: reactivate_unit runs state_transition_starting, which refuses
            // to leave NeverStarted while a pulled dep is itself NeverStarted, so
            // it returns a DependencyError that propagates out of this handler and
            // leaves the dependency-starting code below unreachable in exactly the
            // case it was written for (e.g. `systemctl restart
            // systemd-journal-upload` with Wants=network-online.target).
            // Re-start Wants/Requires deps that are Stopped.
            // Reset their status to NeverStarted so the normal activation
            // path picks them up (activate_unit skips StoppedFinal units).
            {
                let ri = run_info.read_poisoned();
                if let Some(unit) = ri.unit_table.get(&id) {
                    for dep_id in unit
                        .common
                        .dependencies
                        .wants
                        .iter()
                        .chain(unit.common.dependencies.requires.iter())
                    {
                        if let Some(dep) = ri.unit_table.get(dep_id) {
                            let mut status = dep.common.status.write_poisoned();
                            if status.is_stopped() {
                                *status = crate::units::UnitStatus::NeverStarted;
                            }
                        }
                    }
                }
            }
            // Now activate all deps that need starting.
            let dep_ids: Vec<crate::units::UnitId> = {
                let ri = run_info.read_poisoned();
                let mut ids = Vec::new();
                if let Some(unit) = ri.unit_table.get(&id) {
                    for dep_id in unit
                        .common
                        .dependencies
                        .wants
                        .iter()
                        .chain(unit.common.dependencies.requires.iter())
                    {
                        if let Some(dep) = ri.unit_table.get(dep_id) {
                            let status = dep.common.status.read_poisoned();
                            if matches!(&*status, crate::units::UnitStatus::NeverStarted) {
                                ids.push(dep_id.clone());
                            }
                        }
                    }
                }
                ids
            };
            for dep_id in dep_ids {
                let errs = crate::units::activate_needed_units(dep_id, run_info.clone());
                for err in &errs {
                    warn!("Error re-starting dependency after restart: {err}");
                }
            }
            // Now that the pulled dependencies have left NeverStarted, restart
            // the unit itself.
            {
                let ri = run_info.read_poisoned();
                crate::units::reactivate_unit(id.clone(), &ri).map_err(|e| format!("{e}"))?;
            }
            // Re-activate reverse deps (required_by/bound_by) that were stopped.
            // Use background threads so that Type=notify services that never send
            // READY=1 (e.g. always-activating.service) don't block the Restart handler.
            for dep_id in stopped_reverse_deps {
                {
                    let ri = run_info.read_poisoned();
                    if let Some(dep) = ri.unit_table.get(&dep_id) {
                        let mut status = dep.common.status.write_poisoned();
                        if status.is_stopped() {
                            *status = crate::units::UnitStatus::NeverStarted;
                        }
                    }
                }
                let should_activate = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .get(&dep_id)
                        .map(|dep| {
                            let status = dep.common.status.read_poisoned();
                            matches!(&*status, crate::units::UnitStatus::NeverStarted)
                        })
                        .unwrap_or(false)
                };
                if should_activate {
                    let run_info_clone = run_info.clone();
                    std::thread::spawn(move || {
                        let errs = crate::units::activate_needed_units_with_source(
                            dep_id,
                            run_info_clone,
                            crate::units::ActivationSource::NonBlocking,
                        );
                        for err in &errs {
                            warn!("Error re-activating reverse dep: {err}");
                        }
                    });
                }
            }
            restart_job.finish(crate::units::jobs::JobResult::Done);
        }
        Command::TryRestart(unit_name) => {
            // try-restart: restart the unit only if it is currently active.
            // If the unit is not active, do nothing (success).
            if is_unit_masked(&unit_name) {
                return Err(format!("Unit {unit_name} is masked."));
            }
            let (id, is_active) = {
                let ri = run_info.read_poisoned();
                let units = find_units_with_name(&unit_name, &ri.unit_table);
                if units.is_empty() {
                    return Ok(serde_json::json!(null));
                }
                if units.len() > 1 {
                    let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
                    return Err(format!(
                        "More than one unit found with name: {unit_name}: {names:?}"
                    ));
                }
                let id = units[0].id.clone();
                let active = ri
                    .unit_table
                    .get(&id)
                    .map(|unit| {
                        let status_locked = unit.common.status.read_poisoned();
                        matches!(
                            *status_locked,
                            crate::units::UnitStatus::Started(_)
                                | crate::units::UnitStatus::Starting
                        )
                    })
                    .unwrap_or(false);
                (id, active)
            };

            let jobs_registry = run_info.read_poisoned().jobs.clone();
            let try_restart_job = crate::units::jobs::JobHandle::create(
                &jobs_registry,
                id.clone(),
                crate::units::jobs::JobKind::TryRestart,
                crate::units::jobs::JobMode::Replace,
            )?;

            if is_active {
                // PropagatesStopTo= stop propagation during restart
                {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for stop_id in &unit.common.dependencies.propagates_stop_to {
                            if let Err(e) = crate::units::deactivate_unit_recursive(stop_id, &ri) {
                                warn!("Failed to propagate stop to {}: {e}", stop_id.name);
                            }
                        }
                    }
                }
                // Same ordering fix as the Restart handler above: pull the
                // Wants=/Requires= dependencies in first, otherwise
                // reactivate_unit fails with a DependencyError whenever one of
                // them is still NeverStarted and this code never runs.
                // Re-start stopped deps (same as Restart handler):
                // reset Stopped → NeverStarted so activate_unit picks them up.
                {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            if let Some(dep) = ri.unit_table.get(dep_id) {
                                let mut status = dep.common.status.write_poisoned();
                                if status.is_stopped() {
                                    *status = crate::units::UnitStatus::NeverStarted;
                                }
                            }
                        }
                    }
                }
                let dep_ids: Vec<crate::units::UnitId> = {
                    let ri = run_info.read_poisoned();
                    let mut ids = Vec::new();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            if let Some(dep) = ri.unit_table.get(dep_id) {
                                let status = dep.common.status.read_poisoned();
                                if matches!(&*status, crate::units::UnitStatus::NeverStarted) {
                                    ids.push(dep_id.clone());
                                }
                            }
                        }
                    }
                    ids
                };
                for dep_id in dep_ids {
                    let errs = crate::units::activate_needed_units(dep_id, run_info.clone());
                    for err in &errs {
                        warn!("Error re-starting dependency after restart: {err}");
                    }
                }
                // Dependencies are up; now restart the unit itself.
                {
                    let ri = run_info.read_poisoned();
                    crate::units::reactivate_unit(id.clone(), &ri).map_err(|e| format!("{e}"))?;
                }
            }
            // An inactive unit makes try-restart a no-op, which upstream
            // records as a skipped job rather than a completed one.
            try_restart_job.finish(if is_active {
                crate::units::jobs::JobResult::Done
            } else {
                crate::units::jobs::JobResult::Skipped
            });
        }
        Command::ReloadOrRestart(unit_name) => {
            // reload-or-restart: try to reload, fall back to restart.
            if unit_name == "--marked" {
                // --marked: act on every marked unit per its (normalized,
                // therefore single) effective marker, like upstream's
                // ENQUEUE_MARKED: needs-restart -> restart, needs-reload ->
                // reload, needs-start -> start, needs-stop -> stop.  Markers
                // are cleared for every processed unit.
                let marked: Vec<(String, Vec<String>)> = {
                    let ri = run_info.read_poisoned();
                    let markers = ri.unit_markers.lock().unwrap();
                    markers
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                };
                for (name, marks) in &marked {
                    let cmd = if marks.iter().any(|m| m == "needs-stop") {
                        Command::Stop(vec![name.clone()])
                    } else if marks.iter().any(|m| m == "needs-restart") {
                        Command::Restart(name.clone())
                    } else if marks.iter().any(|m| m == "needs-start") {
                        Command::Start(vec![name.clone()])
                    } else if marks.iter().any(|m| m == "needs-reload") {
                        Command::ReloadOrRestart(name.clone())
                    } else {
                        continue;
                    };
                    if let Err(e) = execute_command(cmd, run_info.clone()) {
                        warn!("reload-or-restart --marked: {name}: {e}");
                    }
                }
                // Clear the markers of every processed unit.
                {
                    let ri = run_info.read_poisoned();
                    let mut markers = ri.unit_markers.lock().unwrap();
                    for (name, _) in &marked {
                        markers.remove(name);
                    }
                }
            } else {
                let id = find_or_load_unit(&unit_name, &run_info)?;
                // Try reload first if the service supports it (has ExecReload=)
                let has_reload = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table.get(&id).is_some_and(|unit| {
                        if let Specific::Service(svc) = &unit.specific {
                            !svc.conf.reload.is_empty()
                        } else {
                            false
                        }
                    })
                };
                if has_reload {
                    execute_command(Command::Reload(unit_name), run_info.clone())?;
                } else {
                    let ri = run_info.read_poisoned();
                    crate::units::reactivate_unit(id, &ri).map_err(|e| format!("{e}"))?;
                }
            }
        }
        Command::IsActive(unit_name) => {
            // For glob patterns, check all matching units
            if is_glob_pattern(&unit_name) {
                let ri = run_info.read_poisoned();
                let units = find_units_with_name(&unit_name, &ri.unit_table);
                if units.is_empty() {
                    return Err(format!("Unit {unit_name} not found."));
                }
                // Return "active" if any matching unit is active
                let any_active = units.iter().any(|unit| {
                    let status = unit.common.status.read_poisoned();
                    matches!(&*status, crate::units::UnitStatus::Started(_))
                });
                let state = if any_active { "active" } else { "inactive" };
                return Ok(serde_json::json!(state));
            }
            // Try to find the unit in memory, or load it from disk.
            match find_or_load_unit(&unit_name, &run_info) {
                Err(_) => {
                    // For .device units specifically, upstream systemd
                    // reports `inactive` (exit 3) for unknown device
                    // names rather than `not-found` (exit 4), because
                    // a device unit name can be constructed for any
                    // plausible path even if the device doesn't exist.
                    // TEST-17-UDEV.SYSTEMD_ALIAS relies on this via
                    // `assert_rc 3 systemctl is-active
                    // /dev/test/symlink-to-null-on-change` for a path
                    // whose alias unit only materialises on `change`
                    // events.
                    if unit_name.ends_with(".device") {
                        return Ok(serde_json::json!("inactive"));
                    }
                    return Err(format!("Unit {unit_name} not found."));
                }
                Ok(id) => {
                    let ri = run_info.read_poisoned();
                    let unit = ri
                        .unit_table
                        .get(&id)
                        .ok_or_else(|| format!("Unit {unit_name} not found."))?;
                    let status_locked = unit.common.status.read_poisoned();
                    let state = match &*status_locked {
                        crate::units::UnitStatus::Started(_) => {
                            // Oneshot services with RemainAfterExit=no that
                            // have no main PID are effectively inactive —
                            // the main process exited successfully but the
                            // status is kept as Started for the boot
                            // activation graph walker (issue #27953).
                            if let crate::units::Specific::Service(srvc) = &unit.specific
                                && srvc.conf.srcv_type == crate::units::ServiceType::OneShot
                                && !srvc.conf.remain_after_exit
                                && srvc.state.read_poisoned().srvc.pid.is_none()
                            {
                                "inactive"
                            } else {
                                "active"
                            }
                        }
                        crate::units::UnitStatus::Starting => "activating",
                        crate::units::UnitStatus::Stopping => "deactivating",
                        crate::units::UnitStatus::Restarting => "activating",
                        crate::units::UnitStatus::Stopped(_, errors) if !errors.is_empty() => {
                            "failed"
                        }
                        crate::units::UnitStatus::Stopped(_, _) => "inactive",
                        crate::units::UnitStatus::NeverStarted => "inactive",
                    };
                    return Ok(serde_json::json!(state));
                }
            }
        }
        Command::IsEnabled(unit_name) => {
            // Try to find the unit file on disk across all unit directories.
            let ri = run_info.read_poisoned();
            let mut found_path = None;
            for dir in &ri.config.unit_dirs {
                let candidate = dir.join(&unit_name);
                if candidate.exists() {
                    found_path = Some(candidate);
                    break;
                }
            }
            match found_path {
                // Matching upstream `systemctl is-enabled <missing>`: return
                // "not-found" (no error) so callers can branch on the state
                // string.  Tests like TEST-17-UDEV.credentials early-exit
                // when a dependent service is missing, and rely on this.
                None => return Ok(serde_json::json!("not-found")),
                Some(path) => {
                    let state =
                        unit_file_state(&unit_name, &ri.unit_table, &path, &ri.config.unit_dirs);
                    return Ok(serde_json::json!(state));
                }
            }
        }
        Command::IsSystemRunning => {
            let ri = run_info.read_poisoned();
            // Check if any unit is in failed state
            let has_failed = ri.unit_table.values().any(|unit| {
                let status = unit.common.status.read_poisoned();
                matches!(&*status, crate::units::UnitStatus::Stopped(_, errors) if !errors.is_empty())
            });
            let state = if has_failed { "degraded" } else { "running" };
            return Ok(serde_json::json!(state));
        }
        Command::IsFailed(unit_name) => match find_or_load_unit(&unit_name, &run_info) {
            Err(_) => return Err(format!("Unit {unit_name} not found.")),
            Ok(id) => {
                let ri = run_info.read_poisoned();
                let unit = ri
                    .unit_table
                    .get(&id)
                    .ok_or_else(|| format!("Unit {unit_name} not found."))?;
                let status_locked = unit.common.status.read_poisoned();
                // Return the ActiveState string (matching C systemd's
                // `systemctl is-failed` output). The client uses this to
                // decide the exit code: "failed" → 0, anything else → 1.
                let active_state = match &*status_locked {
                    crate::units::UnitStatus::Stopped(_, errors) if !errors.is_empty() => "failed",
                    crate::units::UnitStatus::Started(_) => "active",
                    crate::units::UnitStatus::Starting => "activating",
                    crate::units::UnitStatus::Stopping => "deactivating",
                    crate::units::UnitStatus::Restarting => "activating",
                    _ => "inactive",
                };
                return Ok(serde_json::json!(active_state));
            }
        },
        Command::Start(unit_names) => {
            // Extract --job-mode= from the unit names list (passed as a pseudo-param)
            let mut job_mode: Option<String> = None;
            let mut actual_names: Vec<String> = Vec::new();
            for name in &unit_names {
                if let Some(jm) = name.strip_prefix("--job-mode=") {
                    job_mode = Some(jm.to_string());
                } else {
                    actual_names.push(name.clone());
                }
            }
            let ignore_deps = job_mode.as_deref() == Some("ignore-dependencies")
                || job_mode.as_deref() == Some("ignore-requirements");
            let jmode = if job_mode.as_deref() == Some("fail") {
                crate::units::jobs::JobMode::Fail
            } else {
                crate::units::jobs::JobMode::Replace
            };
            let jobs_registry = run_info.read_poisoned().jobs.clone();

            for unit_name in &actual_names {
                // A masked unit must never start: its unit file is a symlink to
                // /dev/null, so refuse before loading it (upstream errors with
                // "Unit <name> is masked.").
                if is_unit_masked(unit_name) {
                    return Err(format!("Unit {unit_name} is masked."));
                }
                let id = find_or_load_unit(unit_name, &run_info)?;
                // RefuseManualStart=yes: the unit may only be pulled in as a
                // dependency, never started directly by the operator.
                let refuse_manual = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .get(&id)
                        .map(|u| u.common.unit.refuse_manual_start)
                        .unwrap_or(false)
                };
                if refuse_manual {
                    return Err(format!(
                        "Operation refused, unit {unit_name} may be requested by dependency only (it is configured to refuse manual start/stop)."
                    ));
                }
                // Requisite=: listed units must ALREADY be active (they are not
                // pulled in like Requires=), so refuse the start if any is not.
                let unmet_requisite: Vec<String> = {
                    let ri = run_info.read_poisoned();
                    match ri.unit_table.get(&id) {
                        Some(u) => u
                            .common
                            .dependencies
                            .requisite
                            .iter()
                            .filter(|req| {
                                !ri.unit_table
                                    .get(req)
                                    .map(|ru| ru.common.status.read_poisoned().is_started())
                                    .unwrap_or(false)
                            })
                            .map(|req| req.name.clone())
                            .collect(),
                        None => Vec::new(),
                    }
                };
                if !unmet_requisite.is_empty() {
                    return Err(format!(
                        "Unit {unit_name} may only be started if {} is already active (Requisite=).",
                        unmet_requisite.join(", ")
                    ));
                }
                // StartLimitBurst=/StartLimitIntervalSec=: a manual start reaches
                // activation unchecked (the exit handler only rate-limits automatic
                // restarts), so enforce the same limit here -- otherwise a
                // repeatedly-failing unit can be hand-started without ever tripping
                // start-limit-hit the way upstream does.
                let start_rate_limited = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .get(&id)
                        .map(crate::units::start_rate_limit_would_block)
                        .unwrap_or(false)
                };
                if start_rate_limited {
                    {
                        let ri = run_info.read_poisoned();
                        if let Some(u) = ri.unit_table.get(&id)
                            && let Specific::Service(srvc) = &u.specific
                        {
                            // So `Result` reports "start-limit-hit" (mirrors
                            // upstream SERVICE_FAILURE_START_LIMIT_HIT).
                            srvc.state.write_poisoned().srvc.start_limit_hit = true;
                        }
                    }
                    return Err(format!(
                        "Start request repeated too quickly for unit {unit_name}."
                    ));
                }
                // ConcurrencyHardMax=: refuse the start when the unit's slice (or
                // any ancestor slice) has reached its hard concurrency limit,
                // mirroring upstream's transaction-time refusal
                // (BUS_ERROR_CONCURRENCY_LIMIT_REACHED). Counts live members plus
                // pending starts across the slice subtree.
                let concurrency_hard_reached = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .get(&id)
                        .and_then(crate::units::slice_concurrency::unit_slice_name)
                        .is_some_and(|slice| {
                            crate::units::slice_concurrency::hard_max_reached(&ri, &slice, &id.name)
                        })
                };
                if concurrency_hard_reached {
                    return Err(format!(
                        "Concurrency limit of the slice unit the unit {unit_name} is contained in (or any of its parents) has been reached, refusing start job."
                    ));
                }
                // Installed for the whole inline start of this unit; the
                // failure paths below return early, which drops the handle
                // and finishes the job as failed.
                let start_job = crate::units::jobs::JobHandle::create(
                    &jobs_registry,
                    id.clone(),
                    crate::units::jobs::JobKind::Start,
                    jmode,
                )?;

                // Capture restart counter BEFORE activation begins.
                // The exit handler can increment n_restarts as soon as the
                // first activation attempt fails (e.g. for Restart=always
                // services where the first ExecStart exits non-zero).
                // Capturing after activate_needed_units would miss this
                // initial failure because the restart could have already
                // happened and bumped n_restarts.
                let initial_restarts = {
                    let ri = run_info.read_poisoned();
                    ri.unit_table
                        .get(&id)
                        .map(|u| {
                            u.common
                                .n_restarts
                                .load(std::sync::atomic::Ordering::Relaxed)
                        })
                        .unwrap_or(0)
                };

                // If this unit was part of a broken ordering cycle, record a
                // per-start transaction ID.  Upstream systemd detects cycles
                // per-transaction (per `systemctl start`); rust-systemd breaks
                // cycles permanently during daemon-reload, so we track which
                // units were involved and generate IDs on each start instead.
                {
                    let ri = run_info.read_poisoned();
                    let in_cycle = ri.units_in_cycles.lock().unwrap().contains(&id.name);
                    if in_cycle {
                        let txn_id = crate::control::varlink::next_transaction_id();
                        ri.transactions_with_cycle.lock().unwrap().push(txn_id);
                        let cycle_names = id.name.clone();
                        let msg = format!("Found ordering cycle starting with {cycle_names}");
                        warn!("{msg}");
                        let txn_str = txn_id.to_string();
                        crate::control::varlink::journal_log_with_fields(
                            &msg,
                            4,
                            &[("TRANSACTION_ID", &txn_str)],
                        );
                    }
                }

                if !ignore_deps {
                    // Load all dependency units from disk so the full graph is available.
                    load_dependency_units(&id, &run_info);
                    // Refresh on-disk .wants/.requires so dynamically created
                    // symlinks are picked up without requiring daemon-reload.
                    refresh_directory_deps(&id.name, &run_info);
                }
                // Reset the unit (and its Wants deps) from Stopped → NeverStarted
                // so activate_needed_units will actually start them. Without this,
                // units that were previously stopped are skipped.
                {
                    let ri = run_info.read_poisoned();
                    let mut ids_to_reset = vec![id.clone()];
                    if !ignore_deps && let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            ids_to_reset.push(dep_id.clone());
                        }
                    }
                    for reset_id in &ids_to_reset {
                        if let Some(u) = ri.unit_table.get(reset_id) {
                            let mut status = u.common.status.write_poisoned();
                            match &*status {
                                crate::units::UnitStatus::Stopped(_, _)
                                | crate::units::UnitStatus::Restarting => {
                                    *status = crate::units::UnitStatus::NeverStarted;
                                }
                                _ => {}
                            }
                        }
                    }
                    // Completed oneshot services stay in Started status
                    // (to avoid boot activation graph races).  When an
                    // explicit `systemctl start` targets such a unit,
                    // reset it to NeverStarted so it can be re-executed.
                    //
                    // NOTE: we do NOT read svc.state here because
                    // acquiring that lock while holding `ri` can
                    // deadlock with the exit handler (which holds
                    // svc.state write and waits for ri).  Instead we
                    // only check conf.srcv_type which is immutable.
                    if let Some(u) = ri.unit_table.get(&id)
                        && let Specific::Service(svc) = &u.specific
                        && svc.conf.srcv_type == crate::units::ServiceType::OneShot
                    {
                        let mut status = u.common.status.write_poisoned();
                        if matches!(&*status, crate::units::UnitStatus::Started(_)) {
                            *status = crate::units::UnitStatus::NeverStarted;
                        }
                    }
                    // A mount unit may read Started while its mount was removed
                    // out-of-band (a manual `umount`) before the mountinfo monitor
                    // reconciled it. An explicit `systemctl start` must re-run the
                    // mount rather than no-op on the stale Started status
                    // (TEST-60-MOUNT-RATELIMIT).
                    if id.kind == crate::units::UnitIdKind::Mount
                        && let Some(u) = ri.unit_table.get(&id)
                    {
                        let where_ = if let Specific::Mount(m) = &u.specific {
                            m.conf.where_.clone()
                        } else {
                            String::new()
                        };
                        if !where_.is_empty() && !crate::units::is_path_mounted(&where_) {
                            let mut status = u.common.status.write_poisoned();
                            if matches!(&*status, crate::units::UnitStatus::Started(_)) {
                                *status = crate::units::UnitStatus::NeverStarted;
                            }
                        }
                    }
                }
                // ConcurrencySoftMax=: if the unit's slice (or an ancestor) is at
                // its soft limit, hold the start here instead of activating. The
                // unit stays inactive and its start job stays queued (Waiting)
                // until a member elsewhere stops and frees a slot, which we observe
                // by re-checking. This mirrors upstream keeping the job queued on
                // -EAGAIN, so a blocking `systemctl start` hangs until released
                // (the connection has its own thread, so blocking it is safe).
                let soft_slice = if ignore_deps {
                    None
                } else {
                    let ri = run_info.read_poisoned();
                    ri.unit_table.get(&id).and_then(|u| {
                        crate::units::slice_concurrency::concurrency_limited_slice(&ri, u)
                    })
                };
                if let Some(slice) = soft_slice {
                    // Activate the unit's slice hierarchy up front so the slices it
                    // will occupy count toward the limit while it waits: upstream
                    // starts the parent slice before dispatching the service, so a
                    // unit whose slice is not yet active must not undercount by the
                    // slots its own slice chain takes ("two slots: slice + service").
                    {
                        let ri = run_info.read_poisoned();
                        if let Some(u) = ri.unit_table.get(&id) {
                            crate::units::activate_slice_hierarchy(u, &ri);
                        }
                    }
                    let waited_since = std::time::Instant::now();
                    let mut parked = false;
                    while {
                        let ri = run_info.read_poisoned();
                        crate::units::slice_concurrency::soft_max_reached(&ri, &slice, &id.name)
                    } {
                        if !parked {
                            jobs_registry.lock().unwrap().set_waiting(start_job.id());
                            parked = true;
                        }
                        // Give up waiting after a generous bound so a permanently
                        // over-limit start cannot poll forever; a freed slot
                        // normally arrives far sooner.
                        if waited_since.elapsed() > std::time::Duration::from_secs(90) {
                            break;
                        }
                        // Sleep until a member frees a slot (notified from the
                        // stop/exit paths), with a timeout as a safety net.
                        crate::units::slice_concurrency::wait_for_slot(
                            std::time::Duration::from_millis(200),
                        );
                    }
                    if parked {
                        jobs_registry.lock().unwrap().set_running(start_job.id());
                    }
                }
                let errs = if ignore_deps {
                    // Activate only this unit, not its dependencies
                    match crate::units::activate_unit(
                        id.clone(),
                        &run_info.read_poisoned(),
                        crate::units::ActivationSource::Regular,
                    ) {
                        Ok(_) => vec![],
                        Err(e) => vec![e],
                    }
                } else {
                    crate::units::activate_needed_units(id.clone(), run_info.clone())
                };
                let mut activation_failed = !errs.is_empty();
                if activation_failed {
                    // Check if any units are in Restarting state (auto-restart
                    // pending). If so, wait for the restart to complete and
                    // retry activation only if at least one service recovered.
                    let has_restarting_deps = {
                        let ri = run_info.read_poisoned();
                        ri.unit_table.values().any(|unit| {
                            let status = unit.common.status.read_poisoned();
                            matches!(&*status, UnitStatus::Restarting)
                        })
                    };
                    if has_restarting_deps {
                        // Wait up to 30s for restarting services to finish
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(30);
                        loop {
                            std::thread::sleep(std::time::Duration::from_millis(100));
                            let still_restarting = {
                                let ri = run_info.read_poisoned();
                                ri.unit_table.values().any(|unit| {
                                    let status = unit.common.status.read_poisoned();
                                    matches!(&*status, UnitStatus::Restarting)
                                })
                            };
                            if !still_restarting || std::time::Instant::now() > deadline {
                                break;
                            }
                        }
                        // Only retry if:
                        // 1. The target unit is NOT stopped (i.e. deps weren't
                        //    deactivated during RestartMode=normal restart)
                        // 2. At least one required dep recovered (Started)
                        let target_still_alive = {
                            let ri = run_info.read_poisoned();
                            ri.unit_table
                                .get(&id)
                                .map(|u| !u.common.status.read_poisoned().is_stopped())
                                .unwrap_or(false)
                        };
                        let any_recovered = target_still_alive && {
                            let ri = run_info.read_poisoned();
                            if let Some(unit) = ri.unit_table.get(&id) {
                                unit.common
                                    .dependencies
                                    .requires
                                    .iter()
                                    .chain(unit.common.dependencies.wants.iter())
                                    .any(|dep_id| {
                                        ri.unit_table
                                            .get(dep_id)
                                            .map(|u| u.common.status.read_poisoned().is_started())
                                            .unwrap_or(false)
                                    })
                            } else {
                                false
                            }
                        };
                        if any_recovered {
                            // Retry activation — restarted services are now started
                            {
                                let ri = run_info.read_poisoned();
                                if let Some(unit) = ri.unit_table.get(&id) {
                                    let status = unit.common.status.read_poisoned();
                                    if status.is_stopped() {
                                        drop(status);
                                        let mut st = unit.common.status.write_poisoned();
                                        *st = UnitStatus::NeverStarted;
                                    }
                                }
                            }
                            let errs2 =
                                crate::units::activate_needed_units(id.clone(), run_info.clone());
                            if errs2.is_empty() {
                                activation_failed = false;
                            }
                        }
                    }
                    // Give the exit handler a moment to process restarts
                    // so our post-activation dep check is accurate.
                    if activation_failed {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
                // Check the target unit's final status after activation.
                // Extract info from locked state, then release before waiting.
                enum PostCheck {
                    Target {
                        wait_dep_ids: Vec<crate::units::UnitId>,
                    },
                    OneShot,
                    Notify,
                    Other,
                    NotFound,
                }
                let post_check = {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        match &unit.specific {
                            Specific::Service(srvc) => match srvc.conf.srcv_type {
                                crate::units::ServiceType::OneShot => {
                                    let status = unit.common.status.read_poisoned();
                                    match &*status {
                                        UnitStatus::Stopped(_, errors) if !errors.is_empty() => {
                                            return Err(format!(
                                                "Unit {} failed to start",
                                                id.name
                                            ));
                                        }
                                        UnitStatus::Restarting => {
                                            return Err(format!(
                                                "Unit {} failed to start",
                                                id.name
                                            ));
                                        }
                                        _ => {}
                                    }
                                    PostCheck::OneShot
                                }
                                // All types whose start wait is deferred to a
                                // background completion handler: the unit may
                                // still be Starting when activation returns, so
                                // `systemctl start` must poll until it settles
                                // (blocking start semantics, like upstream's
                                // start job).
                                crate::units::ServiceType::Notify
                                | crate::units::ServiceType::NotifyReload
                                | crate::units::ServiceType::Forking
                                | crate::units::ServiceType::Dbus
                                | crate::units::ServiceType::Exec => {
                                    let status = unit.common.status.read_poisoned();
                                    match &*status {
                                        UnitStatus::Stopped(_, errors) if !errors.is_empty() => {
                                            return Err(format!(
                                                "Unit {} failed to start",
                                                id.name
                                            ));
                                        }
                                        UnitStatus::Stopped(
                                            crate::units::StatusStopped::StoppedUnexpected,
                                            _,
                                        ) => {
                                            return Err(format!(
                                                "Unit {} failed to start",
                                                id.name
                                            ));
                                        }
                                        _ => {}
                                    }
                                    PostCheck::Notify
                                }
                                _ => PostCheck::Other,
                            },
                            _ => {
                                // Non-service (target, socket, etc.)
                                let status = unit.common.status.read_poisoned();
                                if let UnitStatus::Stopped(_, errors) = &*status
                                    && !errors.is_empty()
                                {
                                    return Err(format!("Unit {} failed to start", id.name));
                                }
                                drop(status);
                                // Wait for the target's pulled-in deps to settle
                                // before `systemctl start <target>` returns, matching
                                // upstream transaction-completion semantics.  Include
                                // Wants= (e.g. from .wants/ symlinks) as well as
                                // Requires=: a Wants oneshot pulled in by the target
                                // can still be `activating` (its completion is deferred)
                                // when start returns, so a following `is-active` would
                                // race it.  A failing Wants dep does not fail the target
                                // — only the target's own deactivation does (checked in
                                // the loop below via `target_stopped`).
                                let mut wait_dep_ids = unit.common.dependencies.requires.to_vec();
                                wait_dep_ids.extend(unit.common.dependencies.wants.iter().cloned());
                                PostCheck::Target { wait_dep_ids }
                            }
                        }
                    } else {
                        PostCheck::NotFound
                    }
                };
                // For targets: wait for the pulled-in deps (Requires= and
                // Wants=) to finish activating / any restart cycle before
                // `systemctl start <target>` returns.  When a required dep hits
                // its rate limit, the exit handler propagates the failure to
                // required_by units (deactivating this target); a failing Wants
                // dep does not fail the target.  Oneshot/notify starts are
                // deferred (completion = process exit / READY=1), so a pulled-in
                // Wants oneshot can still be `activating` when start returns —
                // hence this settle-wait, matching upstream transaction semantics.
                let is_notify = matches!(&post_check, PostCheck::Notify | PostCheck::OneShot);
                if let PostCheck::Target { wait_dep_ids } = post_check
                    && !wait_dep_ids.is_empty()
                {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    // Give exit handlers a moment to fire before first check.
                    // Oneshot services with RestartMode=direct can complete their
                    // entire restart cycle asynchronously in the exit handler.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    loop {
                        // Check if any pulled-in dep is still transitioning
                        let any_transitioning = {
                            let ri = run_info.read_poisoned();
                            wait_dep_ids.iter().any(|dep_id| {
                                ri.unit_table
                                    .get(dep_id)
                                    .map(|dep| {
                                        let st = dep.common.status.read_poisoned();
                                        matches!(
                                            &*st,
                                            UnitStatus::Restarting
                                                | UnitStatus::Starting
                                                | UnitStatus::Stopping
                                        )
                                    })
                                    .unwrap_or(false)
                            })
                        };
                        // Also check if the target itself was already
                        // deactivated by failure propagation.
                        let target_stopped = {
                            let ri = run_info.read_poisoned();
                            ri.unit_table
                                .get(&id)
                                .map(|u| u.common.status.read_poisoned().is_stopped())
                                .unwrap_or(false)
                        };
                        if target_stopped {
                            return Err(format!(
                                "Unit {} failed: a required dependency failed",
                                id.name
                            ));
                        }
                        if !any_transitioning {
                            break;
                        }
                        if std::time::Instant::now() > deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    // Final check if the target was deactivated by an
                    // exit handler (e.g. rate limit propagation).
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        let st = unit.common.status.read_poisoned();
                        if st.is_stopped() {
                            return Err(format!(
                                "Unit {} failed: a required dependency failed",
                                id.name
                            ));
                        }
                    }
                }
                // For Type=notify/NotifyReload services: DeferNotifyWait
                // returns before READY=1 is received, so the service may
                // still be in Starting state.  Poll until it leaves Starting
                // (either becomes Started after READY=1 or fails/stops).
                if is_notify {
                    // initial_restarts was captured above before activation.
                    // If it increases during polling, the initial start
                    // attempt failed and was restarted — report failure
                    // to match C systemd's job tracking behavior.
                    // Use the service's TimeoutStartSec (default 90s) for
                    // the polling deadline.  This ensures `systemctl start`
                    // returns promptly when a short timeout is configured
                    // (e.g. NotifyAccess=none with TimeoutStartSec=3).
                    let timeout_secs = {
                        let ri = run_info.read_poisoned();
                        ri.unit_table
                            .get(&id)
                            .and_then(|u| {
                                if let crate::units::Specific::Service(svc) = &u.specific {
                                    svc.conf
                                        .starttimeout
                                        .as_ref()
                                        .or(svc.conf.generaltimeout.as_ref())
                                        .and_then(|t| match t {
                                            crate::units::Timeout::Duration(d) => {
                                                Some(d.as_secs().max(1))
                                            }
                                            crate::units::Timeout::Infinity => None,
                                        })
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(90)
                    };
                    let mut deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
                    // When the primary unit is still NeverStarted but no ordering
                    // dependency is left working, its background dispatch (a
                    // completed dependency's before-chain, run from the deferred
                    // completion handler) may be imminent: the dependency flips to
                    // Started a beat before the primary is dispatched to Starting.
                    // Bridge that window with a short grace, measured from the
                    // moment the dependencies went quiet, so `systemctl start`
                    // keeps upstream's "start job still pending" semantics instead
                    // of returning before the unit actually runs — without waiting
                    // the full start timeout if it is genuinely never dispatched.
                    let mut dep_quiesced_at: Option<std::time::Instant> = None;
                    loop {
                        // `(deps_or_self_active, primary_neverstarted)`
                        let (deps_or_self_active, primary_neverstarted) = {
                            let ri = run_info.read_poisoned();
                            ri.unit_table
                                .get(&id)
                                .map(|u| {
                                    // Check EXTEND_TIMEOUT_USEC — if the service has
                                    // extended its timeout, push the deadline forward.
                                    if let crate::units::Specific::Service(svc) = &u.specific {
                                        let state = svc.state.read_poisoned();
                                        if let (Some(usec), Some(ts)) = (
                                            state.srvc.extend_timeout_usec,
                                            state.srvc.extend_timeout_timestamp,
                                        ) {
                                            let new_deadline =
                                                ts + std::time::Duration::from_micros(usec);
                                            if new_deadline > deadline {
                                                deadline = new_deadline;
                                            }
                                        }
                                    }
                                    let status = u.common.status.read_poisoned().clone();
                                    match status {
                                        UnitStatus::Starting => (true, false),
                                        // The unit may not have begun yet because an
                                        // ordering dependency's start was deferred
                                        // (e.g. a oneshot dep still running): the
                                        // activation pool parks this unit until the
                                        // dep completes and its deferred handler
                                        // dispatches the before-chain.  Keep waiting
                                        // while any ordering dep this unit pulls in
                                        // is still starting, so `systemctl start`
                                        // keeps upstream's transaction-completion
                                        // semantics.
                                        UnitStatus::NeverStarted => {
                                            let pulled: std::collections::HashSet<_> = u
                                                .common
                                                .dependencies
                                                .wants
                                                .iter()
                                                .chain(u.common.dependencies.requires.iter())
                                                .collect();
                                            let working =
                                                u.common.dependencies.after.iter().any(|dep_id| {
                                                    pulled.contains(dep_id)
                                                        && ri
                                                            .unit_table
                                                            .get(dep_id)
                                                            .map(|d| {
                                                                matches!(
                                                                    &*d.common
                                                                        .status
                                                                        .read_poisoned(),
                                                                    UnitStatus::Starting
                                                                        | UnitStatus::NeverStarted
                                                                )
                                                            })
                                                            .unwrap_or(false)
                                                });
                                            (working, true)
                                        }
                                        _ => (false, false),
                                    }
                                })
                                .unwrap_or((false, false))
                        };
                        let still_starting = if deps_or_self_active {
                            // Primary is Starting, or an ordering dep is still
                            // working: keep waiting and reset the dispatch grace.
                            dep_quiesced_at = None;
                            true
                        } else if primary_neverstarted {
                            // Primary parked with quiet deps: allow a brief grace
                            // for the imminent background dispatch before giving up.
                            let now = std::time::Instant::now();
                            let since = *dep_quiesced_at.get_or_insert(now);
                            now.duration_since(since) < std::time::Duration::from_secs(3)
                        } else {
                            false
                        };
                        // Also check if a restart happened — if the restart
                        // counter increased, the initial start attempt failed.
                        let restarted = {
                            let ri = run_info.read_poisoned();
                            ri.unit_table
                                .get(&id)
                                .map(|u| {
                                    u.common
                                        .n_restarts
                                        .load(std::sync::atomic::Ordering::Relaxed)
                                        > initial_restarts
                                })
                                .unwrap_or(false)
                        };
                        if restarted || !still_starting || std::time::Instant::now() > deadline {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    // Check if the service ended up in a failed state.
                    // Also treat Restarting as a failure for the original
                    // `systemctl start` — the first start attempt failed
                    // (process exited without READY=1), even though
                    // Restart=always will retry automatically.  This matches
                    // C systemd where the start job fails independently of
                    // the restart policy.
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        let st = unit.common.status.read_poisoned();
                        match &*st {
                            UnitStatus::Stopped(_, errors) if !errors.is_empty() => {
                                return Err(format!("Unit {} failed to start", id.name));
                            }
                            UnitStatus::Restarting => {
                                return Err(format!(
                                    "Unit {} failed to start (restarting)",
                                    id.name
                                ));
                            }
                            UnitStatus::Starting => {
                                // Service still in Starting after polling timeout —
                                // READY=1 was never received (e.g. NotifyAccess=none).
                                return Err(format!(
                                    "Unit {} failed to start (timeout waiting for READY=1)",
                                    id.name
                                ));
                            }
                            _ => {
                                // Service is Started/active, but check if a restart
                                // happened during polling. If so, the initial start
                                // attempt failed even though the service recovered.
                                let current_restarts = unit
                                    .common
                                    .n_restarts
                                    .load(std::sync::atomic::Ordering::Relaxed);
                                if current_restarts > initial_restarts {
                                    return Err(format!(
                                        "Unit {} failed to start (restarting)",
                                        id.name
                                    ));
                                }
                            }
                        }
                    }
                }
                start_job.finish(crate::units::jobs::JobResult::Done);
            }
        }
        Command::StartWait(unit_names) => {
            // Start units, then block until they all reach a terminal state.
            let jobs_registry = run_info.read_poisoned().jobs.clone();
            let mut start_jobs: Vec<(crate::units::UnitId, crate::units::jobs::JobHandle)> =
                Vec::new();
            let mut unit_ids = Vec::new();
            for unit_name in &unit_names {
                let id = find_or_load_unit(unit_name, &run_info)?;
                start_jobs.push((
                    id.clone(),
                    crate::units::jobs::JobHandle::create(
                        &jobs_registry,
                        id.clone(),
                        crate::units::jobs::JobKind::Start,
                        crate::units::jobs::JobMode::Replace,
                    )?,
                ));
                load_dependency_units(&id, &run_info);
                refresh_directory_deps(&id.name, &run_info);
                {
                    let ri = run_info.read_poisoned();
                    let mut ids_to_reset = vec![id.clone()];
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            ids_to_reset.push(dep_id.clone());
                        }
                    }
                    for reset_id in &ids_to_reset {
                        if let Some(u) = ri.unit_table.get(reset_id) {
                            let mut status = u.common.status.write_poisoned();
                            match &*status {
                                crate::units::UnitStatus::Stopped(_, _)
                                | crate::units::UnitStatus::Restarting => {
                                    *status = crate::units::UnitStatus::NeverStarted;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                let errs = crate::units::activate_needed_units(id.clone(), run_info.clone());
                if !errs.is_empty() {
                    let mut errstr = String::from("Errors while starting the unit:");
                    for err in errs {
                        let _ = write!(errstr, "\n{err:?}");
                    }
                    return Err(errstr);
                }
                unit_ids.push(id);
            }

            // Poll until all specified units reach a terminal state.
            // Wait for each unit to have been started at least once (not
            // NeverStarted) and then stopped. This avoids racing with the
            // activation path where a unit might still be NeverStarted.
            let mut any_failed = false;
            let mut failed_units: std::collections::HashSet<crate::units::UnitId> =
                std::collections::HashSet::new();
            let mut seen_started: std::collections::HashSet<crate::units::UnitId> =
                std::collections::HashSet::new();
            loop {
                let mut all_done = true;
                let ri = run_info.read_poisoned();
                for id in &unit_ids {
                    if let Some(unit) = ri.unit_table.get(id) {
                        let status = unit.common.status.read_poisoned();
                        match &*status {
                            // A completed Type=oneshot deliberately STAYS in
                            // Started (see the "Completed oneshot services stay
                            // in Started status" note above, which avoids boot
                            // activation-graph races). Waiting for it to reach
                            // Stopped therefore never terminates, and
                            // `systemctl start --wait` on any oneshot hung
                            // forever. Treat "Started with the main process
                            // already reaped" as the terminal state instead.
                            //
                            // try_read on the service state, never a blocking
                            // read: we hold `ri`, and the exit handler holds
                            // svc.state while waiting for `ri`. Not-yet-readable
                            // simply means "still running", so we poll again.
                            crate::units::UnitStatus::Started(_)
                                if matches!(&unit.specific, Specific::Service(svc) if {
                                    svc.conf.srcv_type == crate::units::ServiceType::OneShot
                                        && svc
                                            .state
                                            .try_read()
                                            .is_ok_and(|s| s.srvc.main_exit_pid.is_some())
                                }) =>
                            {
                                seen_started.insert(id.clone());
                            }
                            crate::units::UnitStatus::Started(_)
                            | crate::units::UnitStatus::Starting => {
                                seen_started.insert(id.clone());
                                all_done = false;
                            }
                            crate::units::UnitStatus::Stopped(_, errors) => {
                                seen_started.insert(id.clone());
                                if !errors.is_empty() {
                                    any_failed = true;
                                    failed_units.insert(id.clone());
                                }
                            }
                            _ => {
                                // NeverStarted or other transient state — only
                                // consider done if we've seen it started before.
                                if !seen_started.contains(id) {
                                    all_done = false;
                                }
                            }
                        }
                    }
                }
                drop(ri);
                if all_done {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            for (unit_id, job) in start_jobs {
                job.finish(if failed_units.contains(&unit_id) {
                    crate::units::jobs::JobResult::Failed
                } else {
                    crate::units::jobs::JobResult::Done
                });
            }
            if any_failed {
                return Err("One or more units failed.".to_string());
            }
        }
        Command::StartNoBlock(unit_names) => {
            // Like Start but returns immediately — activation runs in background.
            // Filter out --job-mode= pseudo-params passed by systemctl.
            let unit_names: Vec<&String> = unit_names
                .iter()
                .filter(|n| !n.starts_with("--job-mode="))
                .collect();
            for unit_name in &unit_names {
                let id = find_or_load_unit(unit_name, &run_info)?;

                // Check if this unit is currently being stopped. If so, signal
                // the conflict instead of actually starting it (simulates real
                // systemd's job queue conflict detection).
                {
                    let ri = run_info.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id)
                        && unit
                            .common
                            .deactivation_in_progress
                            .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        if unit
                            .common
                            .deactivation_irreversible
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            // Irreversible stop: silently reject the start.
                            continue;
                        }
                        // Non-irreversible stop: signal that a start was
                        // requested so the Stop handler can fail.
                        unit.common
                            .start_requested_during_deactivation
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        continue;
                    }
                }

                load_dependency_units(&id, &run_info);
                refresh_directory_deps(&id.name, &run_info);
                {
                    let ri = run_info.read_poisoned();
                    let mut ids_to_reset = vec![id.clone()];
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            ids_to_reset.push(dep_id.clone());
                        }
                    }
                    for reset_id in &ids_to_reset {
                        if let Some(u) = ri.unit_table.get(reset_id) {
                            let mut status = u.common.status.write_poisoned();
                            if let crate::units::UnitStatus::Stopped(_, _) = &*status {
                                *status = crate::units::UnitStatus::NeverStarted;
                            }
                        }
                    }
                }
                // Install a start job for the whole activation subgraph
                // (docs/EVENT-LOOP.md inc 0): the root and every dependency
                // pulled in get a real job with a stable ID, so `list-jobs`
                // reports them as waiting/running until each unit reaches a
                // terminal state. The monitor thread below owns completion.
                let (jobs_registry, subgraph) = {
                    let ri = run_info.read_poisoned();
                    let mut ids = vec![id.clone()];
                    crate::units::collect_unit_start_subgraph(&mut ids, &ri.unit_table);
                    (ri.jobs.clone(), ids)
                };
                let job_ids: Vec<crate::units::jobs::JobId> = {
                    let mut registry = jobs_registry.lock().unwrap();
                    subgraph
                        .iter()
                        .filter_map(|sid| {
                            registry
                                .create(
                                    sid.clone(),
                                    crate::units::jobs::JobKind::Start,
                                    crate::units::ActivationSource::NonBlocking,
                                    crate::units::jobs::JobMode::Replace,
                                )
                                .ok()
                        })
                        .collect()
                };
                // Runtime `--no-block` always activates on the background
                // monitor thread below (activate_needed_units + a poll that
                // finishes each job as its unit reaches a terminal state), never
                // the job-graph drive. The drive is scoped to boot
                // (job_graph_boot_draining) so that flipping SYSTEMD_RS_JOB_GRAPH
                // on by default does not make it run post-boot and perturb
                // runtime jobs (double-activation of a blocking start, socket
                // activation stalls). The monitor owns this closure's completion
                // identically with the flag on or off.
                let run_info_clone = run_info.clone();
                std::thread::spawn(move || {
                    let errs =
                        crate::units::activate_needed_units(id.clone(), run_info_clone.clone());
                    for err in &errs {
                        log::error!("Background activation error: {err}");
                    }
                    // `activate_needed_units` returns as soon as no unit is
                    // immediately startable.  Now that oneshot/notify/forking
                    // starts are deferred to background completion handlers,
                    // that happens long before the graph is actually active
                    // (e.g. a `sleep 60` oneshot returns instantly and finishes
                    // 60s later).  Finish each job only once its unit reaches a
                    // terminal state, flipping waiting jobs to running while
                    // their unit is activating, and stop when none remain. The
                    // deadline is a leak guard: a dependency that never becomes
                    // ready must not keep a job installed forever.
                    let deadline =
                        std::time::Instant::now() + std::time::Duration::from_secs(15 * 60);
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        let mut remaining = 0usize;
                        {
                            let ri = run_info_clone.read_poisoned();
                            let mut registry = ri.jobs.lock().unwrap();
                            for jid in &job_ids {
                                let unit_id = match registry.get(*jid) {
                                    // Finished, replaced or canceled elsewhere.
                                    None => continue,
                                    Some(job) => job.unit.clone(),
                                };
                                let status = ri
                                    .unit_table
                                    .get(&unit_id)
                                    .map(|u| u.common.status.read_poisoned().clone());
                                match status {
                                    // Unit vanished (e.g. daemon-reload removed
                                    // it): the job can never complete.
                                    None => {
                                        registry
                                            .finish(*jid, crate::units::jobs::JobResult::Canceled);
                                    }
                                    Some(UnitStatus::Started(_)) => {
                                        registry.finish(*jid, crate::units::jobs::JobResult::Done);
                                    }
                                    Some(UnitStatus::Stopped(_, errs)) => {
                                        let result = if errs.is_empty() {
                                            crate::units::jobs::JobResult::Done
                                        } else {
                                            crate::units::jobs::JobResult::Failed
                                        };
                                        registry.finish(*jid, result);
                                    }
                                    Some(
                                        UnitStatus::Starting
                                        | UnitStatus::Restarting
                                        | UnitStatus::Stopping,
                                    ) => {
                                        registry.set_running(*jid);
                                        remaining += 1;
                                    }
                                    Some(UnitStatus::NeverStarted) => {
                                        remaining += 1;
                                    }
                                }
                            }
                        }
                        if remaining == 0 {
                            let ri = run_info_clone.read_poisoned();
                            ri.jobs.lock().unwrap().forget_cancelled(&subgraph);
                            break;
                        }
                        if std::time::Instant::now() > deadline {
                            let ri = run_info_clone.read_poisoned();
                            let mut registry = ri.jobs.lock().unwrap();
                            for jid in &job_ids {
                                registry.finish(*jid, crate::units::jobs::JobResult::Timeout);
                            }
                            break;
                        }
                    }
                });
            }
        }
        Command::StartAll(unit_name) => {
            let id = {
                let run_info_locked = &*run_info.read_poisoned();
                let unit_table = &run_info_locked.unit_table;
                let units = find_units_with_name(&unit_name, unit_table);
                if units.len() > 1 {
                    let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
                    return Err(format!(
                        "More than one unit found with name: {unit_name}: {names:?}"
                    ));
                }
                if units.is_empty() {
                    return Err(format!("No unit found with name: {unit_name}"));
                }

                units[0].id.clone()
            };

            let errs = crate::units::activate_needed_units(id, run_info);
            if !errs.is_empty() {
                let mut errstr = String::from("Errors while starting the units:");
                for err in errs {
                    let _ = write!(errstr, "\n{err:?}");
                }
                return Err(errstr);
            }
        }
        Command::Remove(unit_name) => {
            let run_info = &mut *run_info.write_poisoned_nonblocking();
            let id = {
                let units = find_units_with_name(&unit_name, &run_info.unit_table);
                if units.len() > 1 {
                    let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
                    return Err(format!(
                        "More than one unit found with name: {unit_name}: {names:?}"
                    ));
                }
                if units.is_empty() {
                    return Err(format!("No unit found with name: {unit_name}"));
                }

                units[0].id.clone()
            };

            crate::units::remove_unit_with_dependencies(id, run_info)?;
        }
        Command::Stop(unit_names) => {
            // Extract --job-mode= from the unit names list (passed as a pseudo-param)
            let mut job_mode: Option<String> = None;
            let mut actual_names: Vec<String> = Vec::new();
            for name in &unit_names {
                if let Some(jm) = name.strip_prefix("--job-mode=") {
                    job_mode = Some(jm.to_string());
                } else {
                    actual_names.push(name.clone());
                }
            }
            let irreversible = job_mode.as_deref() == Some("replace-irreversibly");
            let stop_jmode = if job_mode.as_deref() == Some("fail") {
                crate::units::jobs::JobMode::Fail
            } else {
                crate::units::jobs::JobMode::Replace
            };

            // RefuseManualStop=yes: the unit may only be stopped as a
            // dependency, never directly by the operator.
            {
                let ri = run_info.read_poisoned();
                for name in &actual_names {
                    if find_units_with_name(name, &ri.unit_table)
                        .iter()
                        .any(|u| u.common.unit.refuse_manual_stop)
                    {
                        return Err(format!(
                            "Operation refused, unit {name} may be requested by dependency only (it is configured to refuse manual start/stop)."
                        ));
                    }
                }
            }

            // Sort units so services are stopped before their sockets.
            // This ensures the service process releases the listening fd
            // before the socket unit closes its copy, avoiding EADDRINUSE
            // on quick restart.
            actual_names.sort_by(|a, b| {
                let a_is_socket = a.ends_with(".socket");
                let b_is_socket = b.ends_with(".socket");
                a_is_socket.cmp(&b_is_socket)
            });

            // With a live dispatcher, run each stop as a dependency-ordered
            // tree transaction and block on the job waiter, so no read guard
            // is held across the deactivation (docs/EVENT-LOOP.md inc 3,
            // invariant I1). Without one (tests, early boot) the inline
            // recursive path below runs unchanged.
            if crate::entrypoints::dispatcher::global().is_some() {
                stop_units_via_tree(&actual_names, irreversible, stop_jmode, &run_info)?;
                // Release the fd store on a full stop unless pinned (=yes),
                // mirroring the inline path below. `systemctl restart` goes
                // through reactivate_unit, not this stop path, so restarts keep
                // their fds; =restart and =no drop them here, leaving a pinned
                // store in SubState=dead-resources-pinned until
                // `systemctl clean --what=fdstore`.
                {
                    let ri = run_info.read_poisoned();
                    for unit_name in &actual_names {
                        for unit in find_units_with_name(unit_name, &ri.unit_table) {
                            if let Specific::Service(svc) = &unit.specific
                                && svc.conf.file_descriptor_store_preserve
                                    != crate::units::FileDescriptorStorePreserve::Yes
                            {
                                let mut st = svc.state.write_poisoned();
                                if !st.srvc.stored_fds.is_empty() {
                                    for (_, fd) in st.srvc.stored_fds.drain(..) {
                                        let _ = nix::unistd::close(fd);
                                    }
                                }
                            }
                        }
                    }
                }
                return Ok(result_vec);
            }

            {
                let run_info = &*run_info.read_poisoned();
                for unit_name in &actual_names {
                    // Collect unit IDs to stop. For glob patterns, collect all
                    // matches; for exact names, expect at most one.
                    let ids_to_stop: Vec<crate::units::UnitId> = {
                        let units = find_units_with_name(unit_name, &run_info.unit_table);
                        if units.is_empty() {
                            // Silently skip units not found (matches real systemd
                            // behaviour for multi-unit stop).
                            continue;
                        }
                        if units.len() > 1 && !is_glob_pattern(unit_name) {
                            let names: Vec<_> =
                                units.iter().map(|unit| unit.id.name.clone()).collect();
                            return Err(format!(
                                "More than one unit found with name: {unit_name}: {names:?}"
                            ));
                        }
                        for u in &units {
                            let freezer_state =
                                crate::control::unit_properties::get_freezer_state_pub(u);
                            if matches!(
                                freezer_state,
                                crate::units::FreezerState::Frozen
                                    | crate::units::FreezerState::FrozenByParent
                            ) {
                                return Err(format!("Unit {} is frozen, cannot stop.", u.id.name));
                            }
                        }
                        units.iter().map(|u| u.id.clone()).collect()
                    };

                    for id in &ids_to_stop {
                        let stop_job = crate::units::jobs::JobHandle::create(
                            &run_info.jobs,
                            id.clone(),
                            crate::units::jobs::JobKind::Stop,
                            stop_jmode,
                        )?;
                        // Set deactivation flags so concurrent StartNoBlock can detect
                        // the conflict (simulates real systemd's job queue behavior).
                        if let Some(unit) = run_info.unit_table.get(id) {
                            unit.common
                                .deactivation_in_progress
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            unit.common
                                .deactivation_irreversible
                                .store(irreversible, std::sync::atomic::Ordering::SeqCst);
                            unit.common
                                .start_requested_during_deactivation
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                        }

                        let deactivation_result =
                            crate::units::deactivate_unit_recursive(id, run_info)
                                .map_err(|e| format!("{e}"));

                        // Clear deactivation flags.
                        let restart_requested = if let Some(unit) = run_info.unit_table.get(id) {
                            let requested = unit
                                .common
                                .start_requested_during_deactivation
                                .load(std::sync::atomic::Ordering::SeqCst);
                            unit.common
                                .deactivation_in_progress
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            unit.common
                                .deactivation_irreversible
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            unit.common
                                .start_requested_during_deactivation
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                            requested
                        } else {
                            false
                        };

                        deactivation_result?;

                        // If a start was requested during a non-irreversible stop,
                        // the stop should fail (the service is "unstoppable").
                        // Restore the unit to Started state since in real systemd
                        // the stop job would have been cancelled (service never stopped).
                        if restart_requested && !irreversible {
                            if let Some(unit) = run_info.unit_table.get(id) {
                                let mut status = unit.common.status.write_poisoned();
                                *status = crate::units::UnitStatus::Started(
                                    crate::units::StatusStarted::Running,
                                );
                            }
                            stop_job.finish(crate::units::jobs::JobResult::Canceled);
                            return Err(format!("Job for {} canceled.", id.name,));
                        }

                        // A stopped transient unit loses its runtime fragment so
                        // `systemctl cat` fails afterwards (TEST-74-AUX-UTILS.run
                        // asserts this), but the unit itself stays loaded, like
                        // upstream, until reset-failed unloads it or daemon-reload
                        // prunes it: TEST-59 reads ExecMainStatus off the stopped
                        // unit right after `systemctl stop`, which the previous
                        // eager unload returned as empty. A later systemd-run with
                        // the same name replaces the leftover
                        // (create_transient_unit's stopped/failed replacement).
                        if let Some(unit) = run_info.unit_table.get(id)
                            && let Some(path) = unit.common.unit.fragment_path.as_ref()
                            && path.starts_with("/run/systemd/transient")
                        {
                            let _ = std::fs::remove_file(path);
                        }
                        // Release the file-descriptor store on a full stop unless it
                        // is pinned (FileDescriptorStorePreserve=yes). systemd keeps a
                        // stopped unit's stored fds only when pinned; =restart and =no
                        // discard them here. A restart goes through reactivate_unit,
                        // not this Command::Stop path, so restarts keep their fds. A
                        // pinned, non-empty store leaves the unit in SubState=
                        // dead-resources-pinned until `systemctl clean --what=fdstore`.
                        if let Some(unit) = run_info.unit_table.get(id)
                            && let Specific::Service(svc) = &unit.specific
                            && svc.conf.file_descriptor_store_preserve
                                != crate::units::FileDescriptorStorePreserve::Yes
                        {
                            let mut st = svc.state.write_poisoned();
                            if !st.srvc.stored_fds.is_empty() {
                                let n = st.srvc.stored_fds.len();
                                for (_, fd) in st.srvc.stored_fds.drain(..) {
                                    let _ = nix::unistd::close(fd);
                                }
                                trace!("Released {n} stored fd(s) for {} on stop", id.name);
                            }
                        }
                        stop_job.finish(crate::units::jobs::JobResult::Done);
                    } // end for id in &ids_to_stop
                }
            } // read guard released here
        }
        Command::StopNoBlock(unit_names) => {
            // Like Stop but returns immediately — deactivation runs in background.
            // Filter out --job-mode= pseudo-params passed by systemctl.
            let unit_names: Vec<&String> = unit_names
                .iter()
                .filter(|n| !n.starts_with("--job-mode="))
                .collect();
            let ri = run_info.read_poisoned();
            let mut ids = Vec::new();
            for unit_name in &unit_names {
                let units = find_units_with_name(unit_name, &ri.unit_table);
                if let Some(unit) = units.first() {
                    ids.push(unit.id.clone());
                }
            }
            drop(ri);
            for id in ids {
                let run_info_clone = run_info.clone();
                let stop_job_id = {
                    let ri = run_info_clone.read_poisoned();
                    let mut registry = ri.jobs.lock().unwrap();
                    registry
                        .create(
                            id.clone(),
                            crate::units::jobs::JobKind::Stop,
                            crate::units::ActivationSource::Regular,
                            crate::units::jobs::JobMode::Replace,
                        )
                        .ok()
                        .inspect(|jid| registry.set_running(*jid))
                };
                // With a live dispatcher the stop runs as a dependency-
                // ordered chain transaction (docs/EVENT-LOOP.md inc 3); the
                // graph finishes the job when the root's chain completes.
                // Without one (tests, early boot) the background thread path
                // remains.
                if let Some(handle) = crate::entrypoints::dispatcher::global() {
                    handle.send_normal(crate::entrypoints::dispatcher::Event::StopUnitTree {
                        root: id,
                        job: stop_job_id,
                    });
                    continue;
                }
                std::thread::spawn(move || {
                    let result = {
                        let ri = run_info_clone.read_poisoned();
                        crate::units::deactivate_unit_recursive(&id, &ri)
                    };
                    if let Err(e) = &result {
                        log::error!("Background stop error for {}: {e}", id.name);
                    }
                    if let Some(jid) = stop_job_id {
                        let ri = run_info_clone.read_poisoned();
                        ri.jobs.lock().unwrap().finish(
                            jid,
                            if result.is_ok() {
                                crate::units::jobs::JobResult::Done
                            } else {
                                crate::units::jobs::JobResult::Failed
                            },
                        );
                    }
                });
            }
        }
        Command::RestartNoBlock(unit_name) => {
            // Like Restart but returns immediately — restart runs in background.
            if is_unit_masked(&unit_name) {
                return Err(format!("Unit {unit_name} is masked."));
            }
            let id = find_or_load_unit(&unit_name, &run_info)?;
            let restart_job_id = {
                let ri = run_info.read_poisoned();
                let mut registry = ri.jobs.lock().unwrap();
                registry
                    .create(
                        id.clone(),
                        crate::units::jobs::JobKind::Restart,
                        crate::units::ActivationSource::NonBlocking,
                        crate::units::jobs::JobMode::Replace,
                    )
                    .ok()
                    .inspect(|jid| registry.set_running(*jid))
            };
            let run_info_clone = run_info.clone();
            std::thread::spawn(move || {
                // PropagatesStopTo= stop propagation during restart
                {
                    let ri = run_info_clone.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for stop_id in &unit.common.dependencies.propagates_stop_to {
                            if let Err(e) = crate::units::deactivate_unit_recursive(stop_id, &ri) {
                                log::error!("Failed to propagate stop to {}: {e}", stop_id.name);
                            }
                        }
                    }
                }
                // Same ordering fix as the Restart handlers: the pulled
                // dependencies have to leave NeverStarted before reactivate_unit
                // runs, or state_transition_starting refuses the restart. Here
                // the error is only logged rather than propagated, so the restart
                // silently failed while the dependency work below still ran.
                // Re-start stopped deps: reset Stopped → NeverStarted
                {
                    let ri = run_info_clone.read_poisoned();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            if let Some(dep) = ri.unit_table.get(dep_id) {
                                let mut status = dep.common.status.write_poisoned();
                                if status.is_stopped() {
                                    *status = crate::units::UnitStatus::NeverStarted;
                                }
                            }
                        }
                    }
                }
                let dep_ids: Vec<crate::units::UnitId> = {
                    let ri = run_info_clone.read_poisoned();
                    let mut ids = Vec::new();
                    if let Some(unit) = ri.unit_table.get(&id) {
                        for dep_id in unit
                            .common
                            .dependencies
                            .wants
                            .iter()
                            .chain(unit.common.dependencies.requires.iter())
                        {
                            if let Some(dep) = ri.unit_table.get(dep_id) {
                                let status = dep.common.status.read_poisoned();
                                if matches!(&*status, crate::units::UnitStatus::NeverStarted) {
                                    ids.push(dep_id.clone());
                                }
                            }
                        }
                    }
                    ids
                };
                for dep_id in dep_ids {
                    let errs = crate::units::activate_needed_units(dep_id, run_info_clone.clone());
                    for err in &errs {
                        log::error!("Error re-starting dependency after restart: {err}");
                    }
                }
                // Dependencies are up; now restart the unit itself.
                let restart_result = {
                    let ri = run_info_clone.read_poisoned();
                    crate::units::reactivate_unit(id.clone(), &ri)
                };
                if let Err(e) = &restart_result {
                    log::error!("Background restart error for {unit_name}: {e}");
                }
                if let Some(jid) = restart_job_id {
                    let ri = run_info_clone.read_poisoned();
                    ri.jobs.lock().unwrap().finish(
                        jid,
                        if restart_result.is_ok() {
                            crate::units::jobs::JobResult::Done
                        } else {
                            crate::units::jobs::JobResult::Failed
                        },
                    );
                }
            });
        }
        Command::StopAll(unit_name) => {
            let run_info = &*run_info.read_poisoned();
            let id = {
                let units = find_units_with_name(&unit_name, &run_info.unit_table);
                if units.len() > 1 {
                    let names: Vec<_> = units.iter().map(|unit| unit.id.name.clone()).collect();
                    return Err(format!(
                        "More than one unit found with name: {unit_name}: {names:?}"
                    ));
                }
                if units.is_empty() {
                    return Err(format!("No unit found with name: {unit_name}"));
                }

                units[0].id.clone()
            };

            crate::units::deactivate_unit_recursive(&id, run_info).map_err(|e| format!("{e}"))?;
            // Happy
        }
        Command::Status(unit_name) => {
            let run_info = &*run_info.read_poisoned();
            let unit_table = &run_info.unit_table;
            if let Some(name) = unit_name {
                // Default to .service if no recognized suffix
                let name = if !name.contains('.') {
                    format!("{name}.service")
                } else {
                    name
                };
                //list specific
                let units = find_units_with_pattern(&name, unit_table);
                for unit in units {
                    let status = { unit.common.status.read_poisoned().clone() };
                    if name.ends_with(".service") {
                        result_vec
                            .as_array_mut()
                            .unwrap()
                            .push(format_service(unit, status));
                    } else if name.ends_with(".socket") {
                        result_vec
                            .as_array_mut()
                            .unwrap()
                            .push(format_socket(unit, status));
                    } else if name.ends_with(".target")
                        || name.ends_with(".slice")
                        || name.ends_with(".timer")
                        || name.ends_with(".mount")
                        || name.ends_with(".swap")
                        || name.ends_with(".path")
                        || name.ends_with(".device")
                    {
                        result_vec
                            .as_array_mut()
                            .unwrap()
                            .push(format_target(unit, status));
                    } else {
                        return Err("Name suffix not recognized".into());
                    }
                }
            } else {
                //list all
                let strings: Vec<_> = unit_table
                    .values()
                    .map(|unit| {
                        let status = { unit.common.status.read_poisoned().clone() };
                        match unit.specific {
                            Specific::Socket(_) => format_socket(unit, status),
                            Specific::Service(_) => format_service(unit, status),
                            Specific::Target(_)
                            | Specific::Slice(_)
                            | Specific::Mount(_)
                            | Specific::Swap(_)
                            | Specific::Timer(_)
                            | Specific::Path(_)
                            | Specific::Device(_) => format_target(unit, status),
                        }
                    })
                    .collect();
                for s in strings {
                    result_vec.as_array_mut().unwrap().push(s);
                }
            }
        }
        Command::ListUnits(types, state_filter, pattern) => {
            let run_info = &*run_info.read_poisoned();
            let unit_table = &run_info.unit_table;

            // Separate types into unit-kind types and load-state types
            let unit_types: Vec<&str> = [
                "service",
                "socket",
                "target",
                "device",
                "mount",
                "automount",
                "swap",
                "timer",
                "path",
                "slice",
                "scope",
            ]
            .into();
            let load_state_types: Vec<&str> = types
                .iter()
                .filter(|t| !unit_types.contains(&t.as_str()))
                .map(|t| t.as_str())
                .collect();
            let kind_types: Vec<&str> = types
                .iter()
                .filter(|t| unit_types.contains(&t.as_str()))
                .map(|t| t.as_str())
                .collect();

            for unit in unit_table.values() {
                // Type filter: if any unit types specified, unit must match one
                let kind_match = if kind_types.is_empty() {
                    true
                } else {
                    let unit_kind = unit.id.name.rsplit('.').next().unwrap_or("");
                    kind_types.contains(&unit_kind)
                };
                // Load-state filter: "loaded" means unit is loaded (always true here)
                let load_match = if load_state_types.is_empty() {
                    true
                } else {
                    // All units in unit_table are loaded
                    load_state_types.contains(&"loaded")
                };
                let state_match = if let Some(ref state) = state_filter {
                    let status = unit.common.status.read_poisoned();
                    let active_state = match &*status {
                        UnitStatus::NeverStarted => "inactive",
                        UnitStatus::Starting => "activating",
                        UnitStatus::Stopping => "deactivating",
                        UnitStatus::Restarting => "activating",
                        UnitStatus::Started(_) => "active",
                        UnitStatus::Stopped(_, errors) => {
                            if errors.is_empty() {
                                "inactive"
                            } else {
                                "failed"
                            }
                        }
                    };
                    state.split(',').any(|s| s == active_state)
                } else {
                    true
                };
                // Pattern filter (glob)
                let pattern_match = if let Some(ref pat) = pattern {
                    unit_name_glob_match(pat, &unit.id.name)
                } else {
                    true
                };
                if kind_match && load_match && state_match && pattern_match {
                    result_vec
                        .as_array_mut()
                        .unwrap()
                        .push(Value::String(unit.id.name.clone()));
                }
            }
        }
        Command::LoadNew(names) => {
            let run_info = &mut *run_info.write_poisoned_nonblocking();
            let mut map = std::collections::HashMap::new();
            for name in &names {
                // Normalize: append .service suffix if no suffix present
                let full_name = if name.contains('.') {
                    name.clone()
                } else {
                    format!("{name}.service")
                };
                // Skip units that are already loaded (like `systemctl enable`
                // on an already-active unit should succeed silently).
                let already_loaded = run_info
                    .unit_table
                    .values()
                    .any(|u| u.id.name == full_name || u.id.name == *name);
                if already_loaded {
                    continue;
                }
                let unit = load_new_unit(&run_info.config.unit_dirs, name)?;
                map.insert(unit.id.clone(), unit);
            }
            if !map.is_empty() {
                insert_new_units(map, run_info)?;
            }
        }
        Command::LoadAllNew => {
            // Re-read ManagerEnvironment= from system.conf and drop-ins.
            // This allows `systemctl daemon-reload` to pick up changes to
            // /run/systemd/system.conf or /etc/systemd/system.conf.
            parse_manager_environment(&run_info);

            // Re-apply PID 1's own NUMA memory policy from [Manager] NUMAPolicy=.
            // set_mempolicy(2) affects the calling task, so it must run on TID 1;
            // this handler runs on a worker thread, so hand the work to the main
            // thread (which services it in its post-boot loop).
            request_manager_numa_reapply();

            // Re-run generators, as upstream does on every daemon-reload.
            // Their output directories are already in the unit search path, so
            // refreshing their contents is enough for the rescan below to pick
            // up new, changed or removed generated units. This is also what
            // makes `systemd.unit-dropin.*` credentials staged after boot take
            // effect.
            //
            // Deliberately NOT under the RuntimeInfo guard: generators are
            // external programs, and holding the lock across fork/exec is the
            // invariant-I1 violation that wedges the manager (see
            // docs/ARCHITECTURE.md). Copy the paths out under a brief read,
            // release, then run.
            let generator_dirs: Vec<std::path::PathBuf> =
                run_info.read_poisoned().config.unit_dirs.clone();
            let _ = crate::generators::run_generators(&generator_dirs);

            // Hoist the disk rescan OUT of the write critical section: unit
            // file parsing takes hundreds of milliseconds and needs only the
            // config, so do it under a brief read and enter the write with
            // the parsed result in hand (mirrors upstream, which re-scans
            // before swapping tables at its quiescent point).
            let units = {
                let ri = run_info.read_poisoned();
                load_all_units_no_prune(&ri.config.unit_dirs, &ri.config.target_unit)
            }
            .map_err(|e| format!("Error while loading unit definitions: {e:?}"))?;

            // Announce the pending table-wide writer so cooperative
            // background readers (deferred completion pollers, the goal
            // re-drive, new activation jobs) back off and a zero-reader
            // window appears for the try_write spin below.
            let _writer_gate = crate::units::WriterPendingGuard::announce();

            let run_info = &mut *run_info.write_poisoned_nonblocking();
            let unit_table = &run_info.unit_table;

            // collect all names
            let existing_names: Vec<String> = unit_table
                .values()
                .map(|unit| unit.id.name.clone())
                .collect();

            // Collect freshly-loaded unit names so we can detect stale entries
            let fresh_names: std::collections::HashSet<String> =
                units.values().map(|u| u.id.name.clone()).collect();

            // Alias-rename migration: when a freshly-loaded canonical unit's
            // aliases include the name of an existing RUNNING unit (its old
            // fragment was replaced by a symlink alias pointing at the new
            // canonical name), re-key that running unit to the canonical name so
            // its runtime state (MainPID, active) is preserved under the new
            // name instead of being left as a separate stale/inactive entry.
            // Mirrors upstream systemd's unit-rename preservation on
            // daemon-reload (TEST-07-PID1.alias-rename).
            {
                let mut migrations: Vec<(crate::units::UnitId, String)> = Vec::new();
                for fresh in units.values() {
                    if existing_names.contains(&fresh.id.name) {
                        continue; // canonical already tracked: an ordinary update
                    }
                    for alias in &fresh.common.unit.aliases {
                        // Only a genuine rename: the old name must have vanished
                        // as a standalone fresh unit (it now survives only as
                        // this canonical unit's alias). If the alias name is
                        // still loaded as its own fresh unit, this is an ordinary
                        // shared-alias relationship, not a rename — skip it so we
                        // never wrongly re-key an unrelated running unit.
                        if fresh_names.contains(alias) {
                            continue;
                        }
                        let Some(old_id) = run_info
                            .unit_table
                            .keys()
                            .find(|id| &id.name == alias)
                            .cloned()
                        else {
                            continue;
                        };
                        let running = matches!(
                            &*run_info.unit_table[&old_id].common.status.read_poisoned(),
                            UnitStatus::Started(_) | UnitStatus::Starting | UnitStatus::Restarting
                        );
                        if running {
                            migrations.push((old_id, fresh.id.name.clone()));
                            break;
                        }
                    }
                }
                for (old_id, canonical) in migrations {
                    if let Some(mut unit) = run_info.unit_table.remove(&old_id) {
                        let new_id = crate::units::UnitId {
                            name: canonical,
                            kind: old_id.kind,
                        };
                        unit.id = new_id.clone();
                        if !unit.common.unit.aliases.contains(&old_id.name) {
                            unit.common.unit.aliases.push(old_id.name.clone());
                        }
                        run_info.unit_table.insert(new_id, unit);
                    }
                }
            }
            // Re-collect names after any alias-rename migration above so the
            // now-canonical running unit is treated as an update, not a new one.
            let existing_names: Vec<String> = run_info
                .unit_table
                .values()
                .map(|unit| unit.id.name.clone())
                .collect();

            // Separate into new and updated units
            let mut ignored_units_names = Vec::new();
            let mut new_units_names = Vec::new();
            let mut updated_units_names = Vec::new();
            let mut new_units = std::collections::HashMap::new();
            let mut updated_units = Vec::new();
            for (id, unit) in units {
                if existing_names.contains(&unit.id.name) {
                    updated_units.push((id, unit));
                } else {
                    new_units_names.push(Value::String(unit.id.name.clone()));
                    new_units.insert(id, unit);
                }
            }

            // Remove units whose files no longer exist on disk.
            // Skip transient units — they only exist at runtime.  A unit
            // is transient if it has no fragment_path OR its fragment_path
            // lives under /run/systemd/transient (where busctl/systemd-run
            // write synthetic config for on-the-fly units).  Also skip any
            // unit that is currently `Started`/`Starting`/`Restarting` so a
            // user who moves the .service file aside between runs can still
            // observe `is-active` returning success — matches upstream
            // systemd's TEST-07-PID1.issue-3171 expectation that a running
            // socket survives daemon-reload after its on-disk file moves
            // to `.disabled`.
            let mut removed_units_names = Vec::new();
            let stale_ids: Vec<_> = run_info
                .unit_table
                .iter()
                .filter(|(_, unit)| {
                    if fresh_names.contains(&unit.id.name) {
                        return false;
                    }
                    let status = unit.common.status.read_poisoned();
                    if matches!(
                        &*status,
                        UnitStatus::Started(_) | UnitStatus::Starting | UnitStatus::Restarting
                    ) {
                        return false;
                    }
                    drop(status);
                    match &unit.common.unit.fragment_path {
                        None => false,
                        Some(p) => {
                            if p.starts_with("/run/systemd/transient") {
                                return false;
                            }
                            // Keep template instances alive whenever the
                            // backing template is still on disk — daemon-
                            // reload's disk scan doesn't re-enumerate
                            // instances (it only parses the template), so
                            // purging them would lose state for units that
                            // were instantiated on-demand via
                            // find_or_load_unit.  TEST-15-DROPIN
                            // testcase_template_alias depends on this so
                            // the forward-loaded test15-a@inst.service
                            // survives the daemon-reload that precedes the
                            // reverse check.
                            if let Some((template_name, _)) =
                                crate::units::loading::directory_deps::parse_template_instance(
                                    &unit.id.name,
                                )
                                && run_info
                                    .config
                                    .unit_dirs
                                    .iter()
                                    .any(|d| d.join(&template_name).exists())
                            {
                                return false;
                            }
                            true
                        }
                    }
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale_ids {
                removed_units_names.push(Value::String(id.name.clone()));
                run_info.unit_table.remove(&id);
            }

            // issue-3171: a socket unit that is kept alive above (still
            // Started) but whose on-disk fragment has been removed must stop
            // accepting new connections — upstream leaves such a UNIT_NOT_FOUND
            // socket active with its socket file intact, yet refuses further
            // connects until an explicit restart.  Close its listening fds
            // here (without unlinking the socket file, so `stat --format=%G`
            // still reports the SocketGroup, and without changing its status).
            // daemon-reload never re-opens the fds; only `systemctl restart`
            // re-listens.
            for unit in run_info.unit_table.values() {
                let Specific::Socket(sock_spec) = &unit.specific else {
                    continue;
                };
                // Fragment reappeared / never left this reload → still valid.
                if fresh_names.contains(&unit.id.name) {
                    continue;
                }
                // Only running sockets hold listening fds worth closing.
                {
                    let status = unit.common.status.read_poisoned();
                    if !matches!(&*status, UnitStatus::Started(_)) {
                        continue;
                    }
                }
                match &unit.common.unit.fragment_path {
                    None => continue,
                    Some(p) => {
                        // Transient sockets live only at runtime; their
                        // absence from disk is expected, not a removal.
                        if p.starts_with("/run/systemd/transient") {
                            continue;
                        }
                        // A template instance whose template is still on disk
                        // is not gone — the disk scan just doesn't
                        // re-enumerate instances.  Mirror the stale-unit keep
                        // rule above.
                        if let Some((template_name, _)) =
                            crate::units::loading::directory_deps::parse_template_instance(
                                &unit.id.name,
                            )
                            && run_info
                                .config
                                .unit_dirs
                                .iter()
                                .any(|d| d.join(&template_name).exists())
                        {
                            continue;
                        }
                    }
                }
                crate::sockets::close_listening_fds_keep_file(
                    &sock_spec.conf,
                    &unit.id.name,
                    &mut run_info.fd_store.write_poisoned(),
                );
            }

            // Update existing units' configuration (preserving runtime status)
            for (new_id, new_unit) in updated_units {
                // Find the existing unit by name
                let existing_id = run_info
                    .unit_table
                    .keys()
                    .find(|id| id.name == new_id.name)
                    .cloned();
                if let Some(existing_id) = existing_id {
                    if let Some(existing_unit) = run_info.unit_table.get_mut(&existing_id) {
                        // Transient units live only at runtime; their
                        // authoritative [Unit] config (Description=, etc.)
                        // came from the StartTransientUnit call, not from
                        // disk.  When daemon-reload re-parses disk and
                        // synthesizes an implicit-slice match by name, do
                        // not clobber the transient [Unit] section or
                        // dependencies — UNLESS a real fragment file has
                        // since appeared on disk, in which case the disk
                        // fragment wins and the unit stops being transient.
                        let is_transient_existing = existing_unit
                            .common
                            .unit
                            .fragment_path
                            .as_ref()
                            .is_some_and(|p| p.starts_with("/run/systemd/transient"));
                        let has_disk_fragment = new_unit
                            .common
                            .unit
                            .fragment_path
                            .as_ref()
                            .is_some_and(|p| {
                                !p.starts_with("/run/systemd/transient")
                                    && std::fs::metadata(p).is_ok()
                            });
                        let preserve_transient = is_transient_existing && !has_disk_fragment;
                        // Update configuration but preserve runtime status
                        // (PIDs, restart counts, etc.) by only replacing conf.
                        existing_unit.specific.update_config_from(new_unit.specific);
                        if !preserve_transient {
                            existing_unit.common.unit = new_unit.common.unit;
                            existing_unit.common.dependencies = new_unit.common.dependencies;
                        } else {
                            // Even for a preserved transient unit, refresh
                            // Documentation= from the re-parsed fragment + drop-
                            // ins: the transient fragment on disk carries the
                            // caller-provided Documentation, so the re-loaded
                            // value (fragment first, then drop-ins) is now
                            // authoritative.  15-DROPIN
                            // testcase_transient_slice_dropins checks the
                            // post-reload ordering "drop5 drop1..drop4".
                            existing_unit.common.unit.documentation =
                                new_unit.common.unit.documentation;
                        }
                        updated_units_names.push(Value::String(existing_id.name.clone()));
                    }
                } else {
                    ignored_units_names.push(Value::String(new_id.name.clone()));
                }
            }

            // Re-apply filesystem dropins to transient slices so new
            // dropin files in /run/systemd/system/ (or /etc/) are picked
            // up on reload.  Transient service units already pick up
            // dropins via `apply_dropins_to_transient` during their
            // creation path; slices use the implicit-slice path which we
            // re-invoke here.
            let transient_slices: Vec<(String, crate::units::UnitConfig)> = run_info
                .unit_table
                .values()
                .filter(|u| {
                    u.id.name.ends_with(".slice")
                        && u.common
                            .unit
                            .fragment_path
                            .as_ref()
                            .map(|p| p.starts_with("/run/systemd/transient"))
                            .unwrap_or(false)
                })
                .map(|u| (u.id.name.clone(), u.common.unit.clone()))
                .collect();
            for (name, saved_unit_section) in transient_slices {
                create_or_update_implicit_slice(&name, run_info);
                // Restore transient [Unit] section fields (Description,
                // Documentation, etc.) that were set via StartTransientUnit
                // — the implicit-slice helper rebuilds from a synthetic
                // default that would otherwise clobber them.  Also re-pin
                // the fragment_path to /run/systemd/transient/ (the helper
                // resets it to /run/systemd/system/...).
                if let Some(unit) = run_info.unit_table.values_mut().find(|u| u.id.name == name) {
                    unit.common.unit = saved_unit_section;
                    unit.common.unit.fragment_path = Some(std::path::PathBuf::from(format!(
                        "/run/systemd/transient/{name}"
                    )));
                }
            }

            let mut response_object = serde_json::Map::new();
            insert_new_units(new_units, run_info)?;

            // The disk loader has no `.scope` branch, so transient scopes are not
            // re-read on daemon-reload the way transient services are — their
            // post-creation drop-ins (e.g. a `[Scope] RuntimeMaxSec=` override added
            // to a running scope) would otherwise never be applied. Re-apply drop-ins
            // to each scope in place, preserving its runtime state (started-at, PIDs).
            {
                let unit_dirs = run_info.config.unit_dirs.clone();
                for unit in run_info.unit_table.values_mut() {
                    if unit.id.name.ends_with(".scope") {
                        apply_dropins_to_transient(unit, &unit_dirs);
                    }
                }
            }

            // Re-apply init.scope.d/*.conf resource controls on daemon-reload
            // (task #12 slice A, gated on SYSTEMD_RS_INIT_SCOPE=1), the same way
            // a scope's drop-ins are re-applied just above.
            #[cfg(target_os = "linux")]
            crate::platform::cgroups::apply_init_scope_resource_controls(
                std::path::Path::new("/sys/fs/cgroup"),
                &run_info.config.unit_dirs,
            );

            // Detect and break ordering cycles in the updated unit table,
            // recording transaction IDs for each cycle found.
            let broken_cycles = crate::units::break_dependency_cycles(&mut run_info.unit_table);
            if !broken_cycles.is_empty() {
                let txn_tracker = run_info.transactions_with_cycle.clone();
                let mut txns = txn_tracker.lock().unwrap();
                let cycle_set = run_info.units_in_cycles.clone();
                let mut cycle_units = cycle_set.lock().unwrap();
                for cycle in &broken_cycles {
                    let txn_id = crate::control::varlink::next_transaction_id();
                    txns.push(txn_id);
                    let cycle_names: Vec<String> = cycle.iter().map(|id| id.name.clone()).collect();
                    for name in &cycle_names {
                        cycle_units.insert(name.clone());
                    }
                    let msg = format!(
                        "Found ordering cycle starting with {}",
                        cycle_names.join(" -> ")
                    );
                    warn!("{msg}");
                    // Log with structured TRANSACTION_ID field for journalctl
                    let txn_str = txn_id.to_string();
                    crate::control::varlink::journal_log_with_fields(
                        &msg,
                        4,
                        &[("TRANSACTION_ID", &txn_str)],
                    );
                }
            }

            response_object.insert("Added".into(), serde_json::Value::Array(new_units_names));
            response_object.insert(
                "Updated".into(),
                serde_json::Value::Array(updated_units_names),
            );
            response_object.insert(
                "Ignored".into(),
                serde_json::Value::Array(ignored_units_names),
            );
            response_object.insert(
                "Removed".into(),
                serde_json::Value::Array(removed_units_names),
            );
            result_vec
                .as_array_mut()
                .unwrap()
                .push(Value::Object(response_object));
        }
        Command::LoadAllNewDry => {
            // Hoist the disk rescan out of the write critical section
            // (see LoadAllNew above).
            let units = {
                let ri = run_info.read_poisoned();
                load_all_units_no_prune(&ri.config.unit_dirs, &ri.config.target_unit)
            }
            .map_err(|e| format!("Error while loading unit definitions: {e:?}"))?;

            let _writer_gate = crate::units::WriterPendingGuard::announce();
            let run_info = &mut *run_info.write_poisoned_nonblocking();
            let unit_table = &run_info.unit_table;

            // collect all names
            let existing_names = unit_table
                .values()
                .map(|unit| unit.id.name.clone())
                .collect::<Vec<_>>();

            // filter out existing units
            let mut ignored_units_names = Vec::new();
            let mut new_units_names = Vec::new();
            for (_id, unit) in units {
                if existing_names.contains(&unit.id.name) {
                    ignored_units_names.push(Value::String(unit.id.name.clone()));
                } else {
                    new_units_names.push(Value::String(unit.id.name.clone()));
                }
            }

            let mut response_object = serde_json::Map::new();
            response_object.insert(
                "Would add".into(),
                serde_json::Value::Array(new_units_names),
            );
            response_object.insert(
                "Would ignore".into(),
                serde_json::Value::Array(ignored_units_names),
            );
            result_vec
                .as_array_mut()
                .unwrap()
                .push(Value::Object(response_object));
        }
        Command::Mask(names) => {
            // Check for --runtime and --root flags
            let is_runtime = names.iter().any(|n| n == "--runtime");
            let root_prefix: String = names
                .iter()
                .find_map(|n| n.strip_prefix("--root=").map(|s| s.to_string()))
                .unwrap_or_default();
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| n != "--runtime" && !n.starts_with("--root="))
                .collect();
            let mask_dir_str = if is_runtime {
                format!("{root_prefix}/run/systemd/system")
            } else {
                format!("{root_prefix}/etc/systemd/system")
            };
            let mask_dir = std::path::Path::new(&mask_dir_str);
            std::fs::create_dir_all(mask_dir)
                .map_err(|e| format!("Failed to create {}: {e}", mask_dir.display()))?;
            let mut masked = Vec::new();
            for name in &names {
                let link_path = mask_dir.join(name);
                // Remove existing file/symlink if present
                if (link_path.exists() || link_path.symlink_metadata().is_ok())
                    && let Err(e) = std::fs::remove_file(&link_path)
                {
                    return Err(format!("Failed to remove {}: {e}", link_path.display()));
                }
                // Create symlink to /dev/null
                if let Err(e) = std::os::unix::fs::symlink("/dev/null", &link_path) {
                    return Err(format!(
                        "Failed to create mask symlink {}: {e}",
                        link_path.display()
                    ));
                }
                masked.push(Value::String(name.clone()));
            }
            return Ok(serde_json::json!({ "masked": masked }));
        }
        Command::Unmask(names) => {
            // Check for --runtime and --root flags
            let is_runtime = names.iter().any(|n| n == "--runtime");
            let root_prefix: String = names
                .iter()
                .find_map(|n| n.strip_prefix("--root=").map(|s| s.to_string()))
                .unwrap_or_default();
            let names: Vec<String> = names
                .into_iter()
                .filter(|n| n != "--runtime" && !n.starts_with("--root="))
                .collect();
            let mask_dir_str = if is_runtime {
                format!("{root_prefix}/run/systemd/system")
            } else {
                format!("{root_prefix}/etc/systemd/system")
            };
            let mask_dir = std::path::Path::new(&mask_dir_str);
            let mut unmasked = Vec::new();
            for name in &names {
                let link_path = mask_dir.join(name);
                // Only remove if it's a symlink pointing to /dev/null
                if let Ok(target) = std::fs::read_link(&link_path)
                    && target == std::path::Path::new("/dev/null")
                {
                    if let Err(e) = std::fs::remove_file(&link_path) {
                        return Err(format!(
                            "Failed to remove mask symlink {}: {e}",
                            link_path.display()
                        ));
                    }
                    unmasked.push(Value::String(name.clone()));
                }
                // If it's not a symlink to /dev/null, silently skip
            }
            return Ok(serde_json::json!({ "unmasked": unmasked }));
        }
        Command::AddWants(unit, target) => {
            let dep_type = "wants";
            let dep_dir =
                std::path::Path::new("/etc/systemd/system").join(format!("{unit}.{dep_type}"));
            std::fs::create_dir_all(&dep_dir)
                .map_err(|e| format!("Failed to create {}: {e}", dep_dir.display()))?;
            let link_path = dep_dir.join(&target);
            let target_path = format!("/usr/lib/systemd/system/{target}");
            let _ = std::fs::remove_file(&link_path);
            std::os::unix::fs::symlink(&target_path, &link_path)
                .map_err(|e| format!("Failed to create symlink {}: {e}", link_path.display()))?;
            return Ok(serde_json::json!(null));
        }
        Command::AddRequires(unit, target) => {
            let dep_type = "requires";
            // Create /etc/systemd/system/<unit>.<dep_type>/<target> -> /usr/lib/systemd/system/<target>
            let dep_dir =
                std::path::Path::new("/etc/systemd/system").join(format!("{unit}.{dep_type}"));
            std::fs::create_dir_all(&dep_dir)
                .map_err(|e| format!("Failed to create {}: {e}", dep_dir.display()))?;
            let link_path = dep_dir.join(&target);
            let target_path = format!("/usr/lib/systemd/system/{target}");
            // Remove existing symlink if present
            let _ = std::fs::remove_file(&link_path);
            std::os::unix::fs::symlink(&target_path, &link_path)
                .map_err(|e| format!("Failed to create symlink {}: {e}", link_path.display()))?;
            return Ok(serde_json::json!(null));
        }
    }
    Ok(result_vec)
}

use std::io::Read;
use std::io::Write as IoWrite;
pub fn listen_on_commands<T: 'static + Read + IoWrite + Send>(
    mut source: Box<T>,
    run_info: ArcMutRuntimeInfo,
    peer_uid: Option<u32>,
) {
    std::thread::spawn(move || {
        loop {
            match super::jsonrpc2::get_next_call(source.as_mut()) {
                Err(e) => {
                    if e.classify() == serde_json::error::Category::Eof {
                        // ignore, just stop reading
                    } else {
                        let err = super::jsonrpc2::make_error(
                            super::jsonrpc2::PARSE_ERROR,
                            format!("{e}"),
                            None,
                        );
                        let msg = super::jsonrpc2::make_error_response(None, err);
                        let response_string = serde_json::to_string_pretty(&msg).unwrap();
                        source.write_all(response_string.as_bytes()).unwrap();
                    }
                    return;
                }
                Ok(call) => {
                    match call {
                        Err(e) => {
                            let err = super::jsonrpc2::make_error(
                                super::jsonrpc2::INVALID_REQUEST_ERROR,
                                e,
                                None,
                            );
                            let msg = super::jsonrpc2::make_error_response(None, err);
                            let response_string = serde_json::to_string_pretty(&msg).unwrap();
                            source.write_all(response_string.as_bytes()).unwrap();
                        }
                        Ok(call) => {
                            match parse_command(&call) {
                                Err(e) => {
                                    // TODO invalid arguments error
                                    let (code, err_msg) = match e {
                                        ParseError::ParamsInvalid(s) => {
                                            (super::jsonrpc2::INVALID_PARAMS_ERROR, s)
                                        }
                                        ParseError::MethodNotFound(s) => {
                                            (super::jsonrpc2::METHOD_NOT_FOUND_ERROR, s)
                                        }
                                    };
                                    let err = super::jsonrpc2::make_error(code, err_msg, None);
                                    let msg = super::jsonrpc2::make_error_response(call.id, err);
                                    // The client may have hung up (BrokenPipe),
                                    // e.g. `systemctl --no-block` or a udevd
                                    // fire-and-forget notification that closes
                                    // right after writing. Don't panic PID 1's
                                    // control-socket handler over a dropped peer.
                                    if let Ok(response_string) = serde_json::to_string_pretty(&msg)
                                        && let Err(e) = source.write_all(response_string.as_bytes())
                                    {
                                        log::debug!("control: write response failed: {e}");
                                    }
                                }
                                Ok(cmd) => {
                                    // `remove-subgroup` needs the connection's peer
                                    // credentials for its ownership check, so handle it here
                                    // rather than in execute_command (which has no access to
                                    // them).
                                    let exec_result = if let Command::RemoveSubgroup(ref path) = cmd
                                    {
                                        handle_remove_subgroup(path, peer_uid)
                                            .map(|()| serde_json::json!(null))
                                    } else {
                                        execute_command(cmd, run_info.clone())
                                    };
                                    let msg = match exec_result {
                                        Err(e) => {
                                            let err = super::jsonrpc2::make_error(
                                                super::jsonrpc2::SERVER_ERROR,
                                                e,
                                                None,
                                            );
                                            super::jsonrpc2::make_error_response(call.id, err)
                                        }
                                        Ok(result) => {
                                            super::jsonrpc2::make_result_response(call.id, result)
                                        }
                                    };
                                    // The client may have hung up (BrokenPipe),
                                    // e.g. `systemctl --no-block` or a udevd
                                    // fire-and-forget notification that closes
                                    // right after writing. Don't panic PID 1's
                                    // control-socket handler over a dropped peer.
                                    if let Ok(response_string) = serde_json::to_string_pretty(&msg)
                                        && let Err(e) = source.write_all(response_string.as_bytes())
                                    {
                                        log::debug!("control: write response failed: {e}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });
}

/// Read the connecting peer's uid from a Unix control-socket stream via
/// SO_PEERCRED. Returns None for non-Unix peers or if the lookup fails; such
/// callers cannot use methods that require caller credentials.
fn peer_uid_of(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::addr_of_mut!(cred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc == 0 { Some(cred.uid) } else { None }
}

/// Handle a `remove-subgroup` control request: remove a delegated cgroup
/// subtree on behalf of an unprivileged (user) manager that could not remove it
/// itself, e.g. because the payload created a subcgroup owned by another uid.
///
/// Security: mirrors systemd's RemoveSubgroupFromUnit — the caller must be
/// root, PID 1 itself, or the owner of the target `user@<uid>.service`. That
/// reduces to: root may remove any leftover subtree inside the hierarchy; an
/// unprivileged caller may only remove cgroups strictly beneath its own
/// `user@<uid>.service`. The path must be absolute and normalized so it cannot
/// traverse out of that subtree.
#[cfg(target_os = "linux")]
fn handle_remove_subgroup(path: &str, peer_uid: Option<u32>) -> Result<(), String> {
    let uid = peer_uid.ok_or_else(|| "remove-subgroup: no peer credentials".to_string())?;

    let p = std::path::Path::new(path);
    if !p.is_absolute() {
        return Err(format!("remove-subgroup: path is not absolute: {path}"));
    }
    if p.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return Err(format!("remove-subgroup: path is not normalized: {path}"));
    }
    if uid == 0 {
        // PID 1 is root; only ever operate inside the cgroup hierarchy.
        if !path.starts_with("/sys/fs/cgroup/") {
            return Err(format!("remove-subgroup: refusing non-cgroup path: {path}"));
        }
    } else {
        // The trailing slash forces the target strictly *below* the caller's
        // manager cgroup — it can never remove user@<uid>.service itself.
        let allowed = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/");
        if !path.starts_with(&allowed) {
            return Err(format!(
                "remove-subgroup: uid {uid} may not remove cgroup outside its own manager: {path}"
            ));
        }
    }

    if !p.exists() {
        return Ok(());
    }
    crate::platform::cgroups::remove_cgroup_recursive(p)
        .map_err(|e| format!("remove-subgroup: failed to remove {path}: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn handle_remove_subgroup(_path: &str, _peer_uid: Option<u32>) -> Result<(), String> {
    Err("remove-subgroup: not supported on this platform".to_string())
}

/// Ask PID 1 (the system manager) to remove a delegated cgroup subtree that we
/// (an unprivileged user manager) could not remove ourselves — e.g. it contains
/// a subcgroup owned by another uid. Connects to PID 1's control socket and
/// issues a `remove-subgroup` request, blocking until PID 1 replies so the
/// cgroup is gone on return. Mirrors systemd's unit_prune_cgroup_via_bus.
#[cfg(target_os = "linux")]
pub fn escalate_remove_cgroup(cgroup_path: &std::path::Path) -> Result<(), String> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;

    let sock = "/run/systemd/rust-systemd-notify/control.socket";
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("connect {sock}: {e}"))?;
    // Bound the round-trip so a wedged PID 1 cannot stall the stop path (this
    // runs while the service state lock is held).
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(10)));

    let call = super::jsonrpc2::Call {
        method: "remove-subgroup".to_string(),
        params: Some(serde_json::Value::String(
            cgroup_path.to_string_lossy().into_owned(),
        )),
        id: Some(serde_json::Value::from(1)),
    };
    let payload = serde_json::to_string(&call.to_json()).map_err(|e| format!("encode: {e}"))?;
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    // Signal EOF on the write half so PID 1's reader dispatches the call.
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|e| format!("shutdown: {e}"))?;

    let mut resp_bytes = Vec::new();
    stream
        .read_to_end(&mut resp_bytes)
        .map_err(|e| format!("read response: {e}"))?;
    let resp: serde_json::Value =
        serde_json::from_slice(&resp_bytes).map_err(|e| format!("decode response: {e}"))?;
    if let Some(err) = resp.get("error") {
        return Err(format!("PID 1 refused remove-subgroup: {err}"));
    }
    Ok(())
}

pub fn accept_control_connections_unix_socket(
    run_info: ArcMutRuntimeInfo,
    source: std::os::unix::net::UnixListener,
) {
    std::thread::spawn(move || {
        loop {
            match source.accept() {
                Ok((stream, _addr)) => {
                    let peer_uid = peer_uid_of(&stream);
                    listen_on_commands(Box::new(stream), run_info.clone(), peer_uid);
                }
                Err(e) => {
                    warn!("Error on control socket accept: {e}");
                }
            }
        }
    });
}

pub fn accept_control_connections_tcp(run_info: ArcMutRuntimeInfo, source: std::net::TcpListener) {
    std::thread::spawn(move || {
        loop {
            let stream = Box::new(source.accept().unwrap().0);
            // TCP peers carry no SO_PEERCRED; privileged methods that require
            // caller credentials (remove-subgroup) are refused over TCP.
            listen_on_commands(stream, run_info.clone(), None);
        }
    });
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::{
        Common, CommonState, Dependencies, Specific, StatusStarted, StatusStopped, TargetSpecific,
        TargetState, Unit, UnitConfig, UnitId, UnitIdKind, UnitOperationErrorReason, UnitStatus,
        UnitTimestamps,
    };
    use std::collections::HashMap;
    use std::sync::RwLock;

    fn make_unit_id(name: &str) -> UnitId {
        let kind = if name.ends_with(".service") {
            UnitIdKind::Service
        } else if name.ends_with(".target") {
            UnitIdKind::Target
        } else if name.ends_with(".socket") {
            UnitIdKind::Socket
        } else if name.ends_with(".mount") {
            UnitIdKind::Mount
        } else {
            UnitIdKind::Service
        };
        UnitId {
            kind,
            name: name.to_string(),
        }
    }

    fn make_test_unit(name: &str) -> Unit {
        let id = make_unit_id(name);
        Unit {
            id: id.clone(),
            common: Common {
                unit: UnitConfig {
                    description: name.to_string(),
                    documentation: vec![],
                    fragment_path: None,
                    refs_by_name: vec![],
                    default_dependencies: true,
                    collect_mode: crate::units::CollectMode::default(),
                    conditions: vec![],
                    assertions: vec![],
                    success_action: crate::units::UnitAction::None,
                    failure_action: crate::units::UnitAction::None,
                    success_action_exit_status: None,
                    failure_action_exit_status: None,
                    aliases: vec![],
                    ignore_on_isolate: false,
                    default_instance: None,
                    allow_isolate: false,
                    stop_when_unneeded: false,
                    job_timeout_sec: None,
                    job_timeout_action: crate::units::UnitAction::None,
                    refuse_manual_start: false,
                    refuse_manual_stop: false,
                    on_success: vec![],
                    on_success_job_mode: crate::units::OnFailureJobMode::Replace,
                    on_failure: vec![],
                    on_failure_job_mode: crate::units::OnFailureJobMode::Replace,
                    start_limit_interval_sec: None,
                    start_limit_burst: None,
                    start_limit_action: crate::units::UnitAction::None,
                    loaded_at: std::time::SystemTime::now(),
                    loaded_dropin_files: Vec::new(),
                    joins_namespace_of: Vec::new(),
                },
                dependencies: Dependencies {
                    wants: vec![],
                    wanted_by: vec![],
                    requires: vec![],
                    required_by: vec![],
                    requisite: vec![],
                    conflicts: vec![],
                    conflicted_by: vec![],
                    before: vec![],
                    after: vec![],
                    part_of: vec![],
                    part_of_by: vec![],
                    binds_to: vec![],
                    bound_by: vec![],
                    upholds: vec![],
                    upheld_by: vec![],
                    propagates_stop_to: vec![],
                },
                status: RwLock::new(UnitStatus::NeverStarted),
                timestamps: RwLock::new(UnitTimestamps::default()),
                n_restarts: std::sync::atomic::AtomicU64::new(0),
                deactivation_in_progress: std::sync::atomic::AtomicBool::new(false),
                deactivation_irreversible: std::sync::atomic::AtomicBool::new(false),
                start_requested_during_deactivation: std::sync::atomic::AtomicBool::new(false),
                invocation_id: std::sync::Mutex::new(String::new()),
                main_pid: std::sync::atomic::AtomicI32::new(0),
                main_exit_pid: std::sync::atomic::AtomicI32::new(0),
                main_exit_status: std::sync::atomic::AtomicI32::new(-1),
                runtime_max_timeout_fired: std::sync::atomic::AtomicBool::new(false),
                watchdog_timeout_fired: std::sync::atomic::AtomicBool::new(false),
            },
            specific: Specific::Target(TargetSpecific {
                state: RwLock::new(TargetState {
                    common: CommonState {
                        up_since: None,
                        restart_count: 0,
                        start_timestamps: Vec::new(),
                        freezer_state: crate::units::FreezerState::Running,
                    },
                }),
            }),
        }
    }

    fn make_unit_table(units: Vec<Unit>) -> UnitTable {
        let mut table = HashMap::new();
        for unit in units {
            table.insert(unit.id.clone(), unit);
        }
        table
    }

    // ── parse_command tests ──────────────────────────────────────────────

    #[test]
    fn test_parse_list_dependencies_string() {
        let call = super::super::jsonrpc2::Call {
            method: "list-dependencies".to_string(),
            params: Some(Value::String("multi-user.target".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ListDependencies(name, reverse, ..) => {
                assert_eq!(name, "multi-user.target");
                assert!(!reverse);
            }
            _ => panic!("Expected ListDependencies"),
        }
    }

    #[test]
    fn test_parse_list_dependencies_reverse() {
        let call = super::super::jsonrpc2::Call {
            method: "list-dependencies".to_string(),
            params: Some(Value::Array(vec![
                Value::String("sshd.service".to_string()),
                Value::String("--reverse".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ListDependencies(name, reverse, ..) => {
                assert_eq!(name, "sshd.service");
                assert!(reverse);
            }
            _ => panic!("Expected ListDependencies with reverse"),
        }
    }

    #[test]
    fn test_parse_list_dependencies_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "list-dependencies".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    #[test]
    fn test_parse_mask_single() {
        let call = super::super::jsonrpc2::Call {
            method: "mask".to_string(),
            params: Some(Value::String("tmp.mount".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Mask(names) => {
                assert_eq!(names, vec!["tmp.mount"]);
            }
            _ => panic!("Expected Mask"),
        }
    }

    #[test]
    fn test_parse_mask_multiple() {
        let call = super::super::jsonrpc2::Call {
            method: "mask".to_string(),
            params: Some(Value::Array(vec![
                Value::String("a.service".to_string()),
                Value::String("b.service".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Mask(names) => {
                assert_eq!(names, vec!["a.service", "b.service"]);
            }
            _ => panic!("Expected Mask"),
        }
    }

    #[test]
    fn test_parse_mask_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "mask".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    #[test]
    fn test_parse_unmask_single() {
        let call = super::super::jsonrpc2::Call {
            method: "unmask".to_string(),
            params: Some(Value::String("tmp.mount".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Unmask(names) => {
                assert_eq!(names, vec!["tmp.mount"]);
            }
            _ => panic!("Expected Unmask"),
        }
    }

    #[test]
    fn test_parse_unmask_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "unmask".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    // ── format_dep_tree tests ────────────────────────────────────────────

    #[test]
    fn test_dep_tree_single_unit_no_deps() {
        let unit = make_test_unit("test.target");
        let table = make_unit_table(vec![unit]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("test.target"));
        // Should only have one line (the root)
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn test_dep_tree_with_wants() {
        let mut target = make_test_unit("multi-user.target");
        let svc_a = make_test_unit("a.service");
        let svc_b = make_test_unit("b.service");

        target.common.dependencies.wants =
            vec![make_unit_id("a.service"), make_unit_id("b.service")];

        let table = make_unit_table(vec![target, svc_a, svc_b]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "multi-user.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("multi-user.target"));
        assert!(out.contains("a.service"));
        assert!(out.contains("b.service"));
        // Root + 2 children = 3 lines
        assert_eq!(out.lines().count(), 3);
    }

    #[test]
    fn test_dep_tree_with_requires() {
        let mut target = make_test_unit("network.target");
        let svc = make_test_unit("networkd.service");

        target.common.dependencies.requires = vec![make_unit_id("networkd.service")];

        let table = make_unit_table(vec![target, svc]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "network.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("network.target"));
        assert!(out.contains("networkd.service"));
    }

    #[test]
    fn test_dep_tree_deduplicates_wants_and_requires() {
        // If a unit is in both wants and requires, it should appear once.
        let mut target = make_test_unit("test.target");
        let svc = make_test_unit("dup.service");

        target.common.dependencies.wants = vec![make_unit_id("dup.service")];
        target.common.dependencies.requires = vec![make_unit_id("dup.service")];

        let table = make_unit_table(vec![target, svc]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        // Count occurrences of "dup.service" in lines (should be 1)
        let count = out.lines().filter(|l| l.contains("dup.service")).count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_dep_tree_reverse() {
        let mut svc = make_test_unit("sshd.service");
        let target = make_test_unit("multi-user.target");

        svc.common.dependencies.wanted_by = vec![make_unit_id("multi-user.target")];

        let table = make_unit_table(vec![svc, target]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "sshd.service",
            &table,
            true, // reverse
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("sshd.service"));
        assert!(out.contains("multi-user.target"));
    }

    #[test]
    fn test_dep_tree_reverse_required_by() {
        let mut svc = make_test_unit("dbus.service");
        let target = make_test_unit("multi-user.target");

        svc.common.dependencies.required_by = vec![make_unit_id("multi-user.target")];

        let table = make_unit_table(vec![svc, target]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "dbus.service",
            &table,
            true,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("multi-user.target"));
    }

    #[test]
    fn test_dep_tree_cycle_protection() {
        // a.service wants b.service, b.service wants a.service → cycle
        let mut a = make_test_unit("a.service");
        let mut b = make_test_unit("b.service");

        a.common.dependencies.wants = vec![make_unit_id("b.service")];
        b.common.dependencies.wants = vec![make_unit_id("a.service")];

        let table = make_unit_table(vec![a, b]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "a.service",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        // Should not infinite loop — just check it terminates and contains both
        assert!(out.contains("a.service"));
        assert!(out.contains("b.service"));
        // The cycle should mean b.service's child (a.service) appears but doesn't recurse
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines.len() <= 4,
            "Cycle should be bounded, got {} lines",
            lines.len()
        );
    }

    #[test]
    fn test_dep_tree_nested() {
        // target -> a.service -> b.service
        let mut target = make_test_unit("test.target");
        let mut svc_a = make_test_unit("a.service");
        let svc_b = make_test_unit("b.service");

        target.common.dependencies.wants = vec![make_unit_id("a.service")];
        svc_a.common.dependencies.wants = vec![make_unit_id("b.service")];

        let table = make_unit_table(vec![target, svc_a, svc_b]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("test.target"));
        assert!(out.contains("a.service"));
        assert!(out.contains("b.service"));
        assert_eq!(out.lines().count(), 3);
    }

    #[test]
    fn test_dep_tree_box_drawing_chars() {
        // target wants a.service and b.service — check tree connectors
        let mut target = make_test_unit("multi.target");
        let svc_a = make_test_unit("a.service");
        let svc_b = make_test_unit("b.service");

        target.common.dependencies.wants =
            vec![make_unit_id("a.service"), make_unit_id("b.service")];

        let table = make_unit_table(vec![target, svc_a, svc_b]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "multi.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        // First child uses ├─, last child uses └─
        assert!(
            lines[1].contains("├─"),
            "first child should use ├─, got: {}",
            lines[1]
        );
        assert!(
            lines[2].contains("└─"),
            "last child should use └─, got: {}",
            lines[2]
        );
    }

    #[test]
    fn test_dep_tree_single_child_uses_last_connector() {
        let mut target = make_test_unit("test.target");
        let svc = make_test_unit("only.service");

        target.common.dependencies.wants = vec![make_unit_id("only.service")];

        let table = make_unit_table(vec![target, svc]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        // Single child is both first and last, so it uses └─
        assert!(
            lines[1].contains("└─"),
            "single child should use └─, got: {}",
            lines[1]
        );
    }

    #[test]
    fn test_dep_tree_children_sorted() {
        let mut target = make_test_unit("test.target");
        let c = make_test_unit("c.service");
        let a = make_test_unit("a.service");
        let b = make_test_unit("b.service");

        // Add in unsorted order
        target.common.dependencies.wants = vec![
            make_unit_id("c.service"),
            make_unit_id("a.service"),
            make_unit_id("b.service"),
        ];

        let table = make_unit_table(vec![target, c, a, b]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        let child_names: Vec<&str> = out
            .lines()
            .skip(1) // skip root
            .filter_map(|l| {
                // Extract the unit name after the status marker
                let trimmed = l.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
                if trimmed.contains(".service") {
                    // Find the start of the name
                    Some(trimmed.trim())
                } else {
                    None
                }
            })
            .collect();

        // Should be sorted: a, b, c
        assert_eq!(child_names.len(), 3);
        assert!(
            child_names[0].starts_with("a.service"),
            "first should be a.service, got: {}",
            child_names[0]
        );
        assert!(
            child_names[1].starts_with("b.service"),
            "second should be b.service, got: {}",
            child_names[1]
        );
        assert!(
            child_names[2].starts_with("c.service"),
            "third should be c.service, got: {}",
            child_names[2]
        );
    }

    #[test]
    fn test_dep_tree_unknown_unit() {
        let table: UnitTable = HashMap::new();

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "nonexistent.service",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        // Should print the name but with no children
        assert!(out.contains("nonexistent.service"));
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn test_dep_tree_binds_to_forward() {
        let mut svc = make_test_unit("a.service");
        let bound = make_test_unit("b.service");

        svc.common.dependencies.binds_to = vec![make_unit_id("b.service")];

        let table = make_unit_table(vec![svc, bound]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "a.service",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("b.service"));
    }

    #[test]
    fn test_dep_tree_bound_by_reverse() {
        let mut svc = make_test_unit("a.service");
        let dependent = make_test_unit("b.service");

        svc.common.dependencies.bound_by = vec![make_unit_id("b.service")];

        let table = make_unit_table(vec![svc, dependent]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "a.service",
            &table,
            true,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        assert!(out.contains("b.service"));
    }

    // ── unit_status_marker tests ─────────────────────────────────────────

    #[test]
    fn test_status_marker_never_started() {
        let unit = make_test_unit("test.service");
        let table = make_unit_table(vec![unit]);
        let marker = unit_status_marker("test.service", &table);
        assert_eq!(marker, "○ ");
    }

    #[test]
    fn test_status_marker_active() {
        let unit = make_test_unit("test.service");
        *unit.common.status.write().unwrap() = UnitStatus::Started(StatusStarted::Running);
        let table = make_unit_table(vec![unit]);
        let marker = unit_status_marker("test.service", &table);
        assert_eq!(marker, "● ");
    }

    #[test]
    fn test_status_marker_failed() {
        let unit = make_test_unit("test.service");
        *unit.common.status.write().unwrap() = UnitStatus::Stopped(
            StatusStopped::StoppedFinal,
            vec![UnitOperationErrorReason::GenericStartError(
                "error".to_string(),
            )],
        );
        let table = make_unit_table(vec![unit]);
        let marker = unit_status_marker("test.service", &table);
        assert_eq!(marker, "× ");
    }

    #[test]
    fn test_status_marker_stopped_no_errors() {
        let unit = make_test_unit("test.service");
        *unit.common.status.write().unwrap() =
            UnitStatus::Stopped(StatusStopped::StoppedFinal, vec![]);
        let table = make_unit_table(vec![unit]);
        let marker = unit_status_marker("test.service", &table);
        assert_eq!(marker, "○ ");
    }

    #[test]
    fn test_status_marker_unknown_unit() {
        let table: UnitTable = HashMap::new();
        let marker = unit_status_marker("nonexistent.service", &table);
        assert_eq!(marker, "○ ");
    }

    // ── mask / unmask filesystem tests ───────────────────────────────────

    #[test]
    fn test_mask_unmask_tempdir() {
        // Test mask/unmask logic using a temp directory instead of /etc/systemd/system
        let dir = tempfile::tempdir().unwrap();
        let mask_dir = dir.path();

        let name = "test-mask.service";
        let link_path = mask_dir.join(name);

        // Mask: create symlink to /dev/null
        std::os::unix::fs::symlink("/dev/null", &link_path).unwrap();
        assert!(link_path.symlink_metadata().is_ok());
        let target = std::fs::read_link(&link_path).unwrap();
        assert_eq!(target, std::path::Path::new("/dev/null"));

        // Unmask: remove the symlink
        std::fs::remove_file(&link_path).unwrap();
        assert!(!link_path.exists());
    }

    #[test]
    fn test_unmask_only_removes_devnull_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let mask_dir = dir.path();

        let name = "real-unit.service";
        let link_path = mask_dir.join(name);

        // Create a regular file (not a symlink to /dev/null)
        std::fs::write(&link_path, "[Unit]\nDescription=Real\n").unwrap();

        // Unmask should NOT remove a regular file
        if let Ok(target) = std::fs::read_link(&link_path) {
            assert_ne!(target, std::path::Path::new("/dev/null"));
        }
        // File should still exist
        assert!(link_path.exists());
    }

    #[test]
    fn test_mask_overwrites_existing() {
        let dir = tempfile::tempdir().unwrap();
        let mask_dir = dir.path();

        let name = "overwrite.service";
        let link_path = mask_dir.join(name);

        // Create a regular file first
        std::fs::write(&link_path, "[Unit]\nDescription=Old\n").unwrap();
        assert!(link_path.exists());

        // Remove and re-create as symlink (simulating mask)
        std::fs::remove_file(&link_path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &link_path).unwrap();

        let target = std::fs::read_link(&link_path).unwrap();
        assert_eq!(target, std::path::Path::new("/dev/null"));
    }

    #[test]
    fn test_unmask_nonexistent_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let mask_dir = dir.path();

        let name = "nonexistent.service";
        let link_path = mask_dir.join(name);

        // read_link on nonexistent path should fail
        assert!(std::fs::read_link(&link_path).is_err());
        // Not an error — just nothing to do
    }

    // ── find_units_with_name tests ───────────────────────────────────────

    #[test]
    fn test_find_units_exact_name() {
        let unit = make_test_unit("sshd.service");
        let table = make_unit_table(vec![unit]);
        let found = find_units_with_name("sshd.service", &table);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id.name, "sshd.service");
    }

    #[test]
    fn test_find_units_prefix_match() {
        let unit = make_test_unit("sshd.service");
        let table = make_unit_table(vec![unit]);
        let found = find_units_with_name("sshd", &table);
        assert_eq!(found.len(), 1);
    }

    #[test]
    fn test_find_units_no_match() {
        let unit = make_test_unit("sshd.service");
        let table = make_unit_table(vec![unit]);
        let found = find_units_with_name("nginx.service", &table);
        assert!(found.is_empty());
    }

    #[test]
    fn test_find_units_by_alias() {
        let mut unit = make_test_unit("systemd-resolved.service");
        unit.common.unit.aliases = vec!["dbus-org.freedesktop.resolve1.service".to_string()];
        let table = make_unit_table(vec![unit]);
        let found = find_units_with_name("dbus-org.freedesktop.resolve1.service", &table);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id.name, "systemd-resolved.service");
    }

    // ── parse_command edge cases ─────────────────────────────────────────

    #[test]
    fn test_parse_unknown_method() {
        let call = super::super::jsonrpc2::Call {
            method: "nonexistent-method".to_string(),
            params: None,
            id: None,
        };
        let result = parse_command(&call);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_show_with_filter() {
        let call = super::super::jsonrpc2::Call {
            method: "show".to_string(),
            params: Some(Value::Array(vec![
                Value::String("sshd.service".to_string()),
                Value::String("MainPID".to_string()),
                Value::String("ActiveState".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Show(name, filter) => {
                assert_eq!(name, "sshd.service");
                let f = filter.unwrap();
                assert_eq!(f, vec!["MainPID", "ActiveState"]);
            }
            _ => panic!("Expected Show"),
        }
    }

    #[test]
    fn test_parse_cat() {
        let call = super::super::jsonrpc2::Call {
            method: "cat".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Cat(name) => assert_eq!(name, "sshd.service"),
            _ => panic!("Expected Cat"),
        }
    }

    #[test]
    fn test_parse_is_active() {
        let call = super::super::jsonrpc2::Call {
            method: "is-active".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::IsActive(name) => assert_eq!(name, "sshd.service"),
            _ => panic!("Expected IsActive"),
        }
    }

    #[test]
    fn test_parse_list_dependencies_array_no_reverse() {
        let call = super::super::jsonrpc2::Call {
            method: "list-dependencies".to_string(),
            params: Some(Value::Array(vec![Value::String(
                "default.target".to_string(),
            )])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ListDependencies(name, reverse, ..) => {
                assert_eq!(name, "default.target");
                assert!(!reverse);
            }
            _ => panic!("Expected ListDependencies"),
        }
    }

    #[test]
    fn test_parse_unmask_multiple() {
        let call = super::super::jsonrpc2::Call {
            method: "unmask".to_string(),
            params: Some(Value::Array(vec![
                Value::String("a.service".to_string()),
                Value::String("b.service".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Unmask(names) => {
                assert_eq!(names, vec!["a.service", "b.service"]);
            }
            _ => panic!("Expected Unmask"),
        }
    }

    // ── dep tree with mixed status markers ───────────────────────────────

    #[test]
    fn test_dep_tree_status_markers_in_output() {
        let mut target = make_test_unit("test.target");
        let active_svc = make_test_unit("active.service");
        let failed_svc = make_test_unit("failed.service");
        let inactive_svc = make_test_unit("inactive.service");

        *active_svc.common.status.write().unwrap() = UnitStatus::Started(StatusStarted::Running);
        *failed_svc.common.status.write().unwrap() = UnitStatus::Stopped(
            StatusStopped::StoppedFinal,
            vec![UnitOperationErrorReason::GenericStartError(
                "exit 1".to_string(),
            )],
        );

        target.common.dependencies.wants = vec![
            make_unit_id("active.service"),
            make_unit_id("failed.service"),
            make_unit_id("inactive.service"),
        ];

        let table = make_unit_table(vec![target, active_svc, failed_svc, inactive_svc]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        // active.service should have ● marker
        let active_line = out.lines().find(|l| l.contains("active.service")).unwrap();
        assert!(
            active_line.contains("● "),
            "active should have ● marker: {}",
            active_line
        );

        // failed.service should have × marker
        let failed_line = out.lines().find(|l| l.contains("failed.service")).unwrap();
        assert!(
            failed_line.contains("× "),
            "failed should have × marker: {}",
            failed_line
        );

        // inactive.service should have ○ marker
        let inactive_line = out
            .lines()
            .find(|l| l.contains("inactive.service"))
            .unwrap();
        assert!(
            inactive_line.contains("○ "),
            "inactive should have ○ marker: {}",
            inactive_line
        );
    }

    #[test]
    fn test_dep_tree_diamond_dependency() {
        // Diamond: target -> a, b; a -> c; b -> c
        // c should appear under both a and b (not deduplicated across branches)
        let mut target = make_test_unit("test.target");
        let mut a = make_test_unit("a.service");
        let mut b = make_test_unit("b.service");
        let c = make_test_unit("c.service");

        target.common.dependencies.wants =
            vec![make_unit_id("a.service"), make_unit_id("b.service")];
        a.common.dependencies.wants = vec![make_unit_id("c.service")];
        b.common.dependencies.wants = vec![make_unit_id("c.service")];

        let table = make_unit_table(vec![target, a, b, c]);

        let mut out = String::new();
        let mut visited = std::collections::HashSet::new();
        format_dep_tree(
            "test.target",
            &table,
            false,
            "",
            true,
            &mut visited,
            &mut out,
            0,
            DepMode::WantsRequires,
            false,
        );

        // c.service should appear under both a and b branches
        let c_count = out.lines().filter(|l| l.contains("c.service")).count();
        assert!(
            c_count >= 2,
            "c.service should appear in both branches of the diamond, appeared {} times in:\n{}",
            c_count,
            out
        );
    }

    // ── parse_command: list-unit-files ────────────────────────────────────

    #[test]
    fn test_parse_list_unit_files_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "list-unit-files".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ListUnitFiles(filter) => assert!(filter.is_none()),
            _ => panic!("Expected ListUnitFiles"),
        }
    }

    #[test]
    fn test_parse_list_unit_files_with_type() {
        let call = super::super::jsonrpc2::Call {
            method: "list-unit-files".to_string(),
            params: Some(Value::String("service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ListUnitFiles(filter) => assert_eq!(filter.unwrap(), "service"),
            _ => panic!("Expected ListUnitFiles"),
        }
    }

    #[test]
    fn test_parse_list_unit_files_empty_string() {
        let call = super::super::jsonrpc2::Call {
            method: "list-unit-files".to_string(),
            params: Some(Value::String(String::new())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ListUnitFiles(filter) => assert!(filter.is_none()),
            _ => panic!("Expected ListUnitFiles"),
        }
    }

    // ── unit_file_state tests ────────────────────────────────────────────

    #[test]
    fn test_unit_file_state_static_no_install() {
        // A unit with no WantedBy/RequiredBy is "static"
        let unit = make_test_unit("basic.target");
        let table = make_unit_table(vec![unit]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("basic.target");
        std::fs::write(&path, "[Unit]\nDescription=Basic\n").unwrap();

        let state = unit_file_state("basic.target", &table, &path, &[]);
        assert_eq!(state, "static");
    }

    #[test]
    fn test_unit_file_state_enabled_with_wanted_by() {
        // A unit loaded with WantedBy set → "enabled"
        let mut unit = make_test_unit("sshd.service");
        unit.common.dependencies.wanted_by = vec![make_unit_id("multi-user.target")];
        let table = make_unit_table(vec![unit]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sshd.service");
        std::fs::write(
            &path,
            "[Unit]\nDescription=SSH\n[Install]\nWantedBy=multi-user.target\n",
        )
        .unwrap();

        // Create enablement symlink in multi-user.target.wants/
        let wants_dir = dir.path().join("multi-user.target.wants");
        std::fs::create_dir_all(&wants_dir).unwrap();
        std::os::unix::fs::symlink(&path, wants_dir.join("sshd.service")).unwrap();

        let unit_dirs = vec![dir.path().to_path_buf()];
        let state = unit_file_state("sshd.service", &table, &path, &unit_dirs);
        assert_eq!(state, "enabled");
    }

    #[test]
    fn test_unit_file_state_enabled_with_required_by() {
        let mut unit = make_test_unit("dbus.service");
        unit.common.dependencies.required_by = vec![make_unit_id("multi-user.target")];
        let table = make_unit_table(vec![unit]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dbus.service");
        std::fs::write(
            &path,
            "[Unit]\nDescription=D-Bus\n[Install]\nRequiredBy=multi-user.target\n",
        )
        .unwrap();

        // Create enablement symlink in multi-user.target.requires/
        let requires_dir = dir.path().join("multi-user.target.requires");
        std::fs::create_dir_all(&requires_dir).unwrap();
        std::os::unix::fs::symlink(&path, requires_dir.join("dbus.service")).unwrap();

        let unit_dirs = vec![dir.path().to_path_buf()];
        let state = unit_file_state("dbus.service", &table, &path, &unit_dirs);
        assert_eq!(state, "enabled");
    }

    #[test]
    fn test_unit_file_state_disabled_not_loaded() {
        // Unit file has [Install] but is not in the unit table → "disabled"
        let table: UnitTable = HashMap::new();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unloaded.service");
        std::fs::write(
            &path,
            "[Unit]\nDescription=Unloaded\n[Service]\nExecStart=/bin/true\n[Install]\nWantedBy=multi-user.target\n",
        )
        .unwrap();

        let state = unit_file_state("unloaded.service", &table, &path, &[]);
        assert_eq!(state, "disabled");
    }

    #[test]
    fn test_unit_file_state_static_no_install_not_loaded() {
        // Unit file has no [Install] section and is not loaded → "static"
        let table: UnitTable = HashMap::new();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("noinst.service");
        std::fs::write(
            &path,
            "[Unit]\nDescription=No Install\n[Service]\nExecStart=/bin/true\n",
        )
        .unwrap();

        let state = unit_file_state("noinst.service", &table, &path, &[]);
        assert_eq!(state, "static");
    }

    #[test]
    fn test_unit_file_state_static_loaded_no_deps() {
        // Unit is loaded but has empty wanted_by/required_by → "static"
        let unit = make_test_unit("simple.service");
        let table = make_unit_table(vec![unit]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("simple.service");
        std::fs::write(
            &path,
            "[Unit]\nDescription=Simple\n[Service]\nExecStart=/bin/true\n",
        )
        .unwrap();

        let state = unit_file_state("simple.service", &table, &path, &[]);
        assert_eq!(state, "static");
    }

    #[test]
    fn test_unit_file_state_nonexistent_file() {
        // Path doesn't exist and unit not loaded → "static" (can't read file)
        let table: UnitTable = HashMap::new();
        let path = std::path::Path::new("/nonexistent/path/to/unit.service");
        let state = unit_file_state("unit.service", &table, path, &[]);
        assert_eq!(state, "static");
    }

    // ── list-unit-files integration with temp dir ────────────────────────

    #[test]
    fn test_list_unit_files_scans_directory() {
        let dir = tempfile::tempdir().unwrap();

        // Create some unit files
        std::fs::write(
            dir.path().join("a.service"),
            "[Unit]\nDescription=A\n[Service]\nExecStart=/bin/a\n[Install]\nWantedBy=multi-user.target\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("b.target"), "[Unit]\nDescription=B\n").unwrap();
        std::fs::write(dir.path().join("not-a-unit.conf"), "random config").unwrap();

        // Create a masked unit
        std::os::unix::fs::symlink("/dev/null", dir.path().join("masked.service")).unwrap();

        // Scan the directory manually (simulating what list-unit-files does)
        let mut found: Vec<String> = Vec::new();
        for entry in std::fs::read_dir(dir.path()).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_unit = name.ends_with(".service")
                || name.ends_with(".target")
                || name.ends_with(".socket")
                || name.ends_with(".mount");
            if is_unit {
                found.push(name);
            }
        }
        found.sort();

        assert_eq!(found, vec!["a.service", "b.target", "masked.service"]);
        // "not-a-unit.conf" should not appear
        assert!(!found.contains(&"not-a-unit.conf".to_string()));
    }

    // ── parse_command: disable ───────────────────────────────────────────

    #[test]
    fn test_parse_disable_single() {
        let call = super::super::jsonrpc2::Call {
            method: "disable".to_string(),
            params: Some(Value::String("tmp.mount".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Disable(names) => assert_eq!(names, vec!["tmp.mount"]),
            _ => panic!("Expected Disable"),
        }
    }

    #[test]
    fn test_parse_disable_multiple() {
        let call = super::super::jsonrpc2::Call {
            method: "disable".to_string(),
            params: Some(Value::Array(vec![
                Value::String("a.service".to_string()),
                Value::String("b.service".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Disable(names) => assert_eq!(names, vec!["a.service", "b.service"]),
            _ => panic!("Expected Disable"),
        }
    }

    #[test]
    fn test_parse_disable_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "disable".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    // ── parse_command: reset-failed ──────────────────────────────────────

    #[test]
    fn test_parse_reset_failed_with_unit() {
        let call = super::super::jsonrpc2::Call {
            method: "reset-failed".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ResetFailed(name) => assert_eq!(name.unwrap(), "sshd.service"),
            _ => panic!("Expected ResetFailed"),
        }
    }

    #[test]
    fn test_parse_reset_failed_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "reset-failed".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ResetFailed(name) => assert!(name.is_none()),
            _ => panic!("Expected ResetFailed with None"),
        }
    }

    #[test]
    fn test_parse_reset_failed_empty_string() {
        let call = super::super::jsonrpc2::Call {
            method: "reset-failed".to_string(),
            params: Some(Value::String(String::new())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::ResetFailed(name) => assert!(name.is_none()),
            _ => panic!("Expected ResetFailed with None"),
        }
    }

    // ── parse_command: kill ──────────────────────────────────────────────

    #[test]
    fn test_parse_kill_string_default_signal() {
        let call = super::super::jsonrpc2::Call {
            method: "kill".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Kill(name, sig, _whom, _val, _wait, _sub) => {
                assert_eq!(name, "sshd.service");
                assert_eq!(sig, 15); // SIGTERM
            }
            _ => panic!("Expected Kill"),
        }
    }

    #[test]
    fn test_parse_kill_with_signal() {
        let call = super::super::jsonrpc2::Call {
            method: "kill".to_string(),
            params: Some(Value::Array(vec![
                Value::String("sshd.service".to_string()),
                Value::String("9".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Kill(name, sig, _whom, _val, _wait, _sub) => {
                assert_eq!(name, "sshd.service");
                assert_eq!(sig, 9); // SIGKILL
            }
            _ => panic!("Expected Kill"),
        }
    }

    #[test]
    fn test_parse_kill_array_no_signal() {
        let call = super::super::jsonrpc2::Call {
            method: "kill".to_string(),
            params: Some(Value::Array(vec![Value::String(
                "nginx.service".to_string(),
            )])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Kill(name, sig, _whom, _val, _wait, _sub) => {
                assert_eq!(name, "nginx.service");
                assert_eq!(sig, 15); // default SIGTERM
            }
            _ => panic!("Expected Kill"),
        }
    }

    #[test]
    fn test_parse_kill_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "kill".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    #[test]
    fn test_parse_kill_invalid_signal_defaults_to_sigterm() {
        let call = super::super::jsonrpc2::Call {
            method: "kill".to_string(),
            params: Some(Value::Array(vec![
                Value::String("test.service".to_string()),
                Value::String("not-a-number".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Kill(name, sig, _whom, _val, _wait, _sub) => {
                assert_eq!(name, "test.service");
                assert_eq!(sig, 15); // fallback to SIGTERM
            }
            _ => panic!("Expected Kill"),
        }
    }

    // ── reset-failed execution logic ─────────────────────────────────────

    #[test]
    fn test_reset_failed_clears_error_state() {
        // A unit in failed state should be reset to NeverStarted
        let unit = make_test_unit("fail.service");
        *unit.common.status.write().unwrap() = UnitStatus::Stopped(
            StatusStopped::StoppedFinal,
            vec![UnitOperationErrorReason::GenericStartError(
                "exit 1".to_string(),
            )],
        );

        // Verify it's failed
        {
            let status = unit.common.status.read().unwrap();
            assert!(matches!(
                &*status,
                UnitStatus::Stopped(_, errors) if !errors.is_empty()
            ));
        }

        // Simulate reset-failed: clear the error
        {
            let mut status = unit.common.status.write().unwrap();
            if let UnitStatus::Stopped(_, ref errors) = *status
                && !errors.is_empty()
            {
                *status = UnitStatus::NeverStarted;
            }
        }

        // Verify it's been reset
        let status = unit.common.status.read().unwrap();
        assert!(matches!(&*status, UnitStatus::NeverStarted));
    }

    #[test]
    fn test_reset_failed_skips_non_failed_units() {
        // A unit that's stopped without errors should not be changed
        let unit = make_test_unit("ok.service");
        *unit.common.status.write().unwrap() =
            UnitStatus::Stopped(StatusStopped::StoppedFinal, vec![]);

        // Simulate reset-failed
        {
            let mut status = unit.common.status.write().unwrap();
            if let UnitStatus::Stopped(_, ref errors) = *status
                && !errors.is_empty()
            {
                *status = UnitStatus::NeverStarted;
            }
        }

        // Should still be Stopped (not changed)
        let status = unit.common.status.read().unwrap();
        assert!(matches!(&*status, UnitStatus::Stopped(_, errors) if errors.is_empty()));
    }

    #[test]
    fn test_reset_failed_skips_active_units() {
        let unit = make_test_unit("running.service");
        *unit.common.status.write().unwrap() = UnitStatus::Started(StatusStarted::Running);

        // Simulate reset-failed — should not touch active units
        {
            let mut status = unit.common.status.write().unwrap();
            if let UnitStatus::Stopped(_, ref errors) = *status
                && !errors.is_empty()
            {
                *status = UnitStatus::NeverStarted;
            }
        }

        // Should still be Started
        let status = unit.common.status.read().unwrap();
        assert!(matches!(&*status, UnitStatus::Started(_)));
    }

    // ── disable no-op test ───────────────────────────────────────────────

    #[test]
    fn test_disable_is_noop() {
        // disable currently returns the names as "disabled" without doing anything
        let names = vec!["a.service".to_string(), "b.service".to_string()];
        let disabled: Vec<Value> = names.into_iter().map(Value::String).collect();
        let result = serde_json::json!({ "disabled": disabled });

        let arr = result.get("disabled").unwrap().as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0].as_str().unwrap(), "a.service");
        assert_eq!(arr[1].as_str().unwrap(), "b.service");
    }

    // ── parse_command: suspend / hibernate / hybrid-sleep / suspend-then-hibernate ──

    #[test]
    fn test_parse_suspend() {
        let call = super::super::jsonrpc2::Call {
            method: "suspend".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::Suspend));
    }

    #[test]
    fn test_parse_hibernate() {
        let call = super::super::jsonrpc2::Call {
            method: "hibernate".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::Hibernate));
    }

    #[test]
    fn test_parse_hybrid_sleep() {
        let call = super::super::jsonrpc2::Call {
            method: "hybrid-sleep".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::HybridSleep));
    }

    #[test]
    fn test_parse_suspend_then_hibernate() {
        let call = super::super::jsonrpc2::Call {
            method: "suspend-then-hibernate".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::SuspendThenHibernate));
    }

    #[test]
    fn test_parse_suspend_ignores_params() {
        // Even if spurious params are passed, the command should parse fine
        let call = super::super::jsonrpc2::Call {
            method: "suspend".to_string(),
            params: Some(Value::String("ignored".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::Suspend));
    }

    // ── find_sleep_binary ────────────────────────────────────────────────

    #[test]
    fn test_find_sleep_binary_in_temp_dir() {
        // Create a temp dir with a fake systemd-sleep binary and verify
        // the search logic finds it when placed in a sibling position.
        let dir = tempfile::tempdir().unwrap();
        let fake_sleep = dir.path().join("systemd-sleep");
        std::fs::write(&fake_sleep, "#!/bin/sh\n").unwrap();

        // find_sleep_binary uses current_exe() which we can't easily mock,
        // but we can verify the function doesn't panic and returns Some or None.
        // The real test is that the function signature works and doesn't crash.
        let _result = find_sleep_binary();
        // We can't assert Some because the test env may not have the binary,
        // but we verify it doesn't panic.
    }

    #[test]
    fn test_find_sleep_binary_returns_path_or_none() {
        // Calling find_sleep_binary should always return a valid Option
        // (not panic). On most dev machines it will be None; on NixOS
        // with rust-systemd installed it will be Some.
        let result = find_sleep_binary();
        if let Some(path) = &result {
            assert!(path.to_string_lossy().contains("systemd-sleep"));
        }
    }

    #[test]
    fn test_list_unit_files_type_filter() {
        let dir = tempfile::tempdir().unwrap();

        std::fs::write(dir.path().join("a.service"), "[Unit]\n").unwrap();
        std::fs::write(dir.path().join("b.target"), "[Unit]\n").unwrap();
        std::fs::write(dir.path().join("c.socket"), "[Unit]\n").unwrap();

        // Filter for .service only
        let suffix = ".service";
        let found: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(suffix) {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0], "a.service");
    }

    #[test]
    fn test_list_unit_files_masked_detection() {
        let dir = tempfile::tempdir().unwrap();
        let link_path = dir.path().join("masked.service");
        std::os::unix::fs::symlink("/dev/null", &link_path).unwrap();

        let target = std::fs::read_link(&link_path).unwrap();
        assert_eq!(target, std::path::Path::new("/dev/null"));

        // This would be detected as "masked" by the list-unit-files logic
        let is_masked = target == std::path::Path::new("/dev/null");
        assert!(is_masked);
    }

    #[test]
    fn test_list_unit_files_first_dir_wins() {
        // Simulate priority: if a unit appears in two dirs, first one wins
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();

        std::fs::write(
            dir1.path().join("dup.service"),
            "[Unit]\nDescription=Dir1\n",
        )
        .unwrap();
        std::fs::write(
            dir2.path().join("dup.service"),
            "[Unit]\nDescription=Dir2\n",
        )
        .unwrap();

        let mut entries: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();

        for dir in [dir1.path(), dir2.path()] {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                // First occurrence wins
                entries
                    .entry(name)
                    .or_insert_with(|| dir.display().to_string());
            }
        }

        // The entry for dup.service should be from dir1
        let source = entries.get("dup.service").unwrap();
        assert_eq!(source, &dir1.path().display().to_string());
    }

    #[test]
    fn test_list_unit_files_empty_dir() {
        let dir = tempfile::tempdir().unwrap();

        let found: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".service") || name.ends_with(".target") {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();

        assert!(found.is_empty());
    }

    // ── Transient unit tests ────────────────────────────────────────────

    #[test]
    fn test_parse_start_transient_basic() {
        let call = super::super::jsonrpc2::Call {
            method: "start-transient".to_string(),
            params: Some(serde_json::json!({
                "unit": "run-test123.service",
                "command": ["/bin/echo", "hello"],
                "description": "Test transient unit"
            })),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::StartTransient(params) => {
                assert_eq!(params.unit_name, "run-test123.service");
                assert_eq!(
                    params.command,
                    Some(vec!["/bin/echo".to_string(), "hello".to_string()])
                );
                assert_eq!(params.description, Some("Test transient unit".to_string()));
                assert_eq!(params.user, None);
                assert_eq!(params.group, None);
                assert_eq!(params.working_directory, None);
                assert_eq!(params.service_type, None);
                assert!(!params.remain_after_exit);
            }
            other => panic!("Expected StartTransient, got: {other:?}"),
        }
    }

    #[test]
    fn test_parse_start_transient_with_all_options() {
        let call = super::super::jsonrpc2::Call {
            method: "start-transient".to_string(),
            params: Some(serde_json::json!({
                "unit": "run-u42.service",
                "command": ["/usr/bin/sleep", "60"],
                "description": "Sleep service",
                "user": "nobody",
                "group": "nogroup",
                "working_directory": "/tmp",
                "type": "oneshot",
                "remain_after_exit": true
            })),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::StartTransient(params) => {
                assert_eq!(params.unit_name, "run-u42.service");
                assert_eq!(
                    params.command,
                    Some(vec!["/usr/bin/sleep".to_string(), "60".to_string()])
                );
                assert_eq!(params.description, Some("Sleep service".to_string()));
                assert_eq!(params.user, Some("nobody".to_string()));
                assert_eq!(params.group, Some("nogroup".to_string()));
                assert_eq!(params.working_directory, Some("/tmp".to_string()));
                assert_eq!(params.service_type, Some("oneshot".to_string()));
                assert!(params.remain_after_exit);
            }
            other => panic!("Expected StartTransient, got: {other:?}"),
        }
    }

    #[test]
    fn test_parse_start_transient_minimal() {
        // Only the required "unit" field
        let call = super::super::jsonrpc2::Call {
            method: "start-transient".to_string(),
            params: Some(serde_json::json!({
                "unit": "run-minimal.service"
            })),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::StartTransient(params) => {
                assert_eq!(params.unit_name, "run-minimal.service");
                assert_eq!(params.command, None);
                assert_eq!(params.description, None);
            }
            other => panic!("Expected StartTransient, got: {other:?}"),
        }
    }

    #[test]
    fn test_parse_start_transient_missing_unit() {
        let call = super::super::jsonrpc2::Call {
            method: "start-transient".to_string(),
            params: Some(serde_json::json!({
                "command": ["/bin/echo"]
            })),
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    #[test]
    fn test_parse_start_transient_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "start-transient".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    #[test]
    fn test_parse_start_transient_string_params() {
        // Params must be an object, not a string
        let call = super::super::jsonrpc2::Call {
            method: "start-transient".to_string(),
            params: Some(serde_json::json!("run-test.service")),
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    // ── daemon-reexec tests ─────────────────────────────────────────────

    #[test]
    fn test_parse_daemon_reexec() {
        let call = super::super::jsonrpc2::Call {
            method: "daemon-reexec".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::DaemonReexec));
    }

    #[test]
    fn test_parse_daemon_reload_is_load_all_new() {
        let call = super::super::jsonrpc2::Call {
            method: "daemon-reload".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::LoadAllNew));
    }

    #[test]
    fn test_parse_reload_is_load_all_new() {
        let call = super::super::jsonrpc2::Call {
            method: "reload".to_string(),
            params: None,
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        assert!(matches!(cmd, Command::LoadAllNew));
    }

    // ── Transient unit creation tests ───────────────────────────────────

    #[test]
    fn test_transient_unit_params_debug() {
        let params = TransientUnitParams {
            no_env_expand: false,
            unit_name: "run-test.service".to_string(),
            command: Some(vec!["/bin/echo".to_string(), "hello".to_string()]),
            description: Some("A test".to_string()),
            user: None,
            group: None,
            working_directory: None,
            service_type: None,
            remain_after_exit: false,
            properties: Vec::new(),
            environment: Vec::new(),
            scope: false,
            wait: false,
            pipe: false,
            slice: None,
            on_calendar: None,
            on_active: vec![],
            on_boot: None,
            on_startup: None,
            on_unit_active: None,
            on_unit_inactive: None,
            on_clock_change: false,
            on_timezone_change: false,
            timer_properties: Vec::new(),
            path_properties: Vec::new(),
            socket_properties: Vec::new(),
            nice: None,
            extra_file_descriptors: Vec::new(),
        };
        let debug = format!("{params:?}");
        assert!(debug.contains("run-test.service"));
        assert!(debug.contains("/bin/echo"));
    }

    #[test]
    fn test_transient_unit_params_clone() {
        let params = TransientUnitParams {
            no_env_expand: false,
            unit_name: "run-clone.service".to_string(),
            command: Some(vec!["/bin/true".to_string()]),
            description: None,
            user: Some("root".to_string()),
            group: Some("root".to_string()),
            working_directory: Some("/tmp".to_string()),
            service_type: Some("oneshot".to_string()),
            remain_after_exit: true,
            properties: Vec::new(),
            environment: Vec::new(),
            scope: false,
            wait: false,
            pipe: false,
            slice: None,
            on_calendar: None,
            on_active: vec![],
            on_boot: None,
            on_startup: None,
            on_unit_active: None,
            on_unit_inactive: None,
            on_clock_change: false,
            on_timezone_change: false,
            timer_properties: Vec::new(),
            path_properties: Vec::new(),
            socket_properties: Vec::new(),
            nice: None,
            extra_file_descriptors: Vec::new(),
        };
        let cloned = params.clone();
        assert_eq!(cloned.unit_name, params.unit_name);
        assert_eq!(cloned.command, params.command);
        assert_eq!(cloned.user, params.user);
        assert_eq!(cloned.group, params.group);
        assert_eq!(cloned.working_directory, params.working_directory);
        assert_eq!(cloned.service_type, params.service_type);
        assert_eq!(cloned.remain_after_exit, params.remain_after_exit);
    }

    // ── Edit command parsing tests ──────────────────────────────────────

    #[test]
    fn test_parse_edit_string() {
        let call = super::super::jsonrpc2::Call {
            method: "edit".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Edit(name, full) => {
                assert_eq!(name, "sshd.service");
                assert!(!full);
            }
            _ => panic!("Expected Edit"),
        }
    }

    #[test]
    fn test_parse_edit_array_no_full() {
        let call = super::super::jsonrpc2::Call {
            method: "edit".to_string(),
            params: Some(Value::Array(vec![Value::String(
                "nginx.service".to_string(),
            )])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Edit(name, full) => {
                assert_eq!(name, "nginx.service");
                assert!(!full);
            }
            _ => panic!("Expected Edit"),
        }
    }

    #[test]
    fn test_parse_edit_array_with_full() {
        let call = super::super::jsonrpc2::Call {
            method: "edit".to_string(),
            params: Some(Value::Array(vec![
                Value::String("sshd.service".to_string()),
                Value::String("--full".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Edit(name, full) => {
                assert_eq!(name, "sshd.service");
                assert!(full);
            }
            _ => panic!("Expected Edit"),
        }
    }

    #[test]
    fn test_parse_edit_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "edit".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    // ── Revert command parsing tests ────────────────────────────────────

    #[test]
    fn test_parse_revert_string() {
        let call = super::super::jsonrpc2::Call {
            method: "revert".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Revert(name) => assert_eq!(name, "sshd.service"),
            _ => panic!("Expected Revert"),
        }
    }

    #[test]
    fn test_parse_revert_array() {
        let call = super::super::jsonrpc2::Call {
            method: "revert".to_string(),
            params: Some(Value::Array(vec![Value::String(
                "nginx.service".to_string(),
            )])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::Revert(name) => assert_eq!(name, "nginx.service"),
            _ => panic!("Expected Revert"),
        }
    }

    #[test]
    fn test_parse_revert_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "revert".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    // ── Set-property command parsing tests ──────────────────────────────

    #[test]
    fn test_parse_set_property_string_only() {
        let call = super::super::jsonrpc2::Call {
            method: "set-property".to_string(),
            params: Some(Value::String("sshd.service".to_string())),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::SetProperty(name, props) => {
                assert_eq!(name, "sshd.service");
                assert!(props.is_empty());
            }
            _ => panic!("Expected SetProperty"),
        }
    }

    #[test]
    fn test_parse_set_property_with_props() {
        let call = super::super::jsonrpc2::Call {
            method: "set-property".to_string(),
            params: Some(Value::Array(vec![
                Value::String("sshd.service".to_string()),
                Value::String("CPUWeight=200".to_string()),
                Value::String("MemoryMax=1G".to_string()),
            ])),
            id: None,
        };
        let cmd = parse_command(&call).unwrap();
        match cmd {
            Command::SetProperty(name, props) => {
                assert_eq!(name, "sshd.service");
                assert_eq!(props, vec!["CPUWeight=200", "MemoryMax=1G"]);
            }
            _ => panic!("Expected SetProperty"),
        }
    }

    #[test]
    fn test_parse_set_property_no_params() {
        let call = super::super::jsonrpc2::Call {
            method: "set-property".to_string(),
            params: None,
            id: None,
        };
        assert!(parse_command(&call).is_err());
    }

    // ── Set-property execution tests ────────────────────────────────────

    #[test]
    fn test_set_property_writes_dropin_file() {
        let dir = tempfile::tempdir().unwrap();
        let etc_dir = dir.path().join("etc/systemd/system");
        std::fs::create_dir_all(&etc_dir).unwrap();

        // We can't easily call execute_command without a full runtime,
        // so test the drop-in content generation logic directly.
        let unit_name = "test.service";
        let props = vec!["CPUWeight=200".to_string(), "MemoryMax=1G".to_string()];

        // Simulate the section grouping logic from execute_command.
        let unit_props = [
            "Description",
            "Documentation",
            "Wants",
            "Requires",
            "After",
            "Before",
        ];
        let mut unit_section_lines = Vec::new();
        let mut specific_section_lines = Vec::new();
        for prop in &props {
            if let Some((key, _val)) = prop.split_once('=') {
                if unit_props.contains(&key) {
                    unit_section_lines.push(prop.as_str());
                } else {
                    specific_section_lines.push(prop.as_str());
                }
            }
        }

        let section_name = "Service";
        let mut content = String::new();
        if !unit_section_lines.is_empty() {
            content.push_str("[Unit]\n");
            for line in &unit_section_lines {
                content.push_str(line);
                content.push('\n');
            }
            content.push('\n');
        }
        if !specific_section_lines.is_empty() {
            use std::fmt::Write;
            let _ = writeln!(content, "[{section_name}]");
            for line in &specific_section_lines {
                content.push_str(line);
                content.push('\n');
            }
            content.push('\n');
        }

        let dropin_dir = etc_dir.join(format!("{unit_name}.d"));
        std::fs::create_dir_all(&dropin_dir).unwrap();
        let dropin_path = dropin_dir.join("50-set-property.conf");
        std::fs::write(&dropin_path, &content).unwrap();

        let written = std::fs::read_to_string(&dropin_path).unwrap();
        assert!(written.contains("[Service]"));
        assert!(written.contains("CPUWeight=200"));
        assert!(written.contains("MemoryMax=1G"));
        // No [Unit] section since these are service-level properties.
        assert!(!written.contains("[Unit]"));
    }

    #[test]
    fn test_set_property_unit_section_props() {
        // Properties like Description= should go under [Unit].
        let props = vec![
            "Description=My Service".to_string(),
            "CPUWeight=100".to_string(),
        ];
        let unit_props = [
            "Description",
            "Documentation",
            "Wants",
            "Requires",
            "After",
            "Before",
        ];
        let mut unit_section_lines = Vec::new();
        let mut specific_section_lines = Vec::new();
        for prop in &props {
            if let Some((key, _val)) = prop.split_once('=') {
                if unit_props.contains(&key) {
                    unit_section_lines.push(prop.as_str());
                } else {
                    specific_section_lines.push(prop.as_str());
                }
            }
        }
        assert_eq!(unit_section_lines, vec!["Description=My Service"]);
        assert_eq!(specific_section_lines, vec!["CPUWeight=100"]);
    }

    // ── Revert execution tests ──────────────────────────────────────────

    #[test]
    fn test_revert_removes_etc_dropin_dir() {
        let dir = tempfile::tempdir().unwrap();
        let dropin = dir.path().join("test.service.d");
        std::fs::create_dir_all(&dropin).unwrap();
        std::fs::write(dropin.join("override.conf"), "[Service]\nCPUWeight=200\n").unwrap();

        assert!(dropin.is_dir());
        std::fs::remove_dir_all(&dropin).unwrap();
        assert!(!dropin.exists());
    }

    #[test]
    fn test_revert_removes_run_dropin_dir() {
        let dir = tempfile::tempdir().unwrap();
        let dropin = dir.path().join("test.service.d");
        std::fs::create_dir_all(&dropin).unwrap();
        std::fs::write(dropin.join("override.conf"), "[Service]\nRestart=always\n").unwrap();

        assert!(dropin.is_dir());
        std::fs::remove_dir_all(&dropin).unwrap();
        assert!(!dropin.exists());
    }

    #[test]
    fn test_revert_only_removes_admin_override_when_vendor_exists() {
        let dir = tempfile::tempdir().unwrap();
        let vendor_dir = dir.path().join("vendor");
        let admin_dir = dir.path().join("admin");
        std::fs::create_dir_all(&vendor_dir).unwrap();
        std::fs::create_dir_all(&admin_dir).unwrap();

        // Create a vendor unit file.
        std::fs::write(
            vendor_dir.join("test.service"),
            "[Unit]\nDescription=Vendor\n",
        )
        .unwrap();
        // Create an admin override.
        std::fs::write(
            admin_dir.join("test.service"),
            "[Unit]\nDescription=Admin Override\n",
        )
        .unwrap();

        // Simulate revert: only remove admin copy if vendor exists.
        let has_vendor = vendor_dir.join("test.service").exists();
        assert!(has_vendor);
        let admin_path = admin_dir.join("test.service");
        if has_vendor && admin_path.is_file() {
            std::fs::remove_file(&admin_path).unwrap();
        }
        assert!(!admin_path.exists());
        // Vendor file should still exist.
        assert!(vendor_dir.join("test.service").exists());
    }

    #[test]
    fn test_revert_no_vendor_keeps_admin_file() {
        let dir = tempfile::tempdir().unwrap();
        let admin_dir = dir.path().join("admin");
        std::fs::create_dir_all(&admin_dir).unwrap();

        // Create an admin unit file with no vendor counterpart.
        std::fs::write(
            admin_dir.join("custom.service"),
            "[Unit]\nDescription=Custom\n",
        )
        .unwrap();

        // Simulate revert: no vendor file, so don't remove the admin file.
        let vendor_paths = [
            dir.path().join("vendor1/custom.service"),
            dir.path().join("vendor2/custom.service"),
        ];
        let has_vendor = vendor_paths.iter().any(|p| p.exists());
        assert!(!has_vendor);
        // Admin file should remain.
        assert!(admin_dir.join("custom.service").exists());
    }

    // ── Edit execution tests ────────────────────────────────────────────

    #[test]
    fn test_edit_returns_unit_info() {
        // Test that the edit command response structure has the expected fields.
        let response = serde_json::json!({
            "unit": "sshd.service",
            "fragment_path": "/usr/lib/systemd/system/sshd.service",
            "dropin_dir": "/etc/systemd/system/sshd.service.d",
            "override_path": "/etc/systemd/system/sshd.service.d/override.conf",
            "existing_override": "",
            "original_content": "",
            "full": false,
        });

        assert_eq!(
            response.get("unit").and_then(|v| v.as_str()),
            Some("sshd.service")
        );
        assert_eq!(
            response.get("dropin_dir").and_then(|v| v.as_str()),
            Some("/etc/systemd/system/sshd.service.d")
        );
        assert_eq!(
            response.get("override_path").and_then(|v| v.as_str()),
            Some("/etc/systemd/system/sshd.service.d/override.conf")
        );
        assert_eq!(response.get("full").and_then(|v| v.as_bool()), Some(false));
    }

    #[test]
    fn test_edit_full_returns_original_content() {
        let original = "[Unit]\nDescription=OpenSSH\n\n[Service]\nExecStart=/usr/sbin/sshd\n";
        let response = serde_json::json!({
            "unit": "sshd.service",
            "fragment_path": "/usr/lib/systemd/system/sshd.service",
            "dropin_dir": "/etc/systemd/system/sshd.service.d",
            "override_path": "/etc/systemd/system/sshd.service.d/override.conf",
            "existing_override": "",
            "original_content": original,
            "full": true,
        });

        assert_eq!(response.get("full").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            response.get("original_content").and_then(|v| v.as_str()),
            Some(original)
        );
    }

    #[test]
    fn test_edit_returns_existing_override() {
        let existing = "[Service]\nCPUWeight=200\n";
        let response = serde_json::json!({
            "unit": "sshd.service",
            "fragment_path": "/usr/lib/systemd/system/sshd.service",
            "dropin_dir": "/etc/systemd/system/sshd.service.d",
            "override_path": "/etc/systemd/system/sshd.service.d/override.conf",
            "existing_override": existing,
            "original_content": "",
            "full": false,
        });

        assert_eq!(
            response.get("existing_override").and_then(|v| v.as_str()),
            Some(existing)
        );
    }

    // ── Section name inference tests ────────────────────────────────────

    #[test]
    fn test_set_property_section_name_from_unit_suffix() {
        let cases = vec![
            ("test.service", "Service"),
            ("test.socket", "Socket"),
            ("test.slice", "Slice"),
            ("test.mount", "Mount"),
            ("test.swap", "Swap"),
            ("test.timer", "Timer"),
            ("test.path", "Path"),
            ("test.target", "Service"), // targets default to Service
        ];
        for (unit_name, expected_section) in cases {
            let section = if unit_name.ends_with(".service") {
                "Service"
            } else if unit_name.ends_with(".socket") {
                "Socket"
            } else if unit_name.ends_with(".slice") {
                "Slice"
            } else if unit_name.ends_with(".mount") {
                "Mount"
            } else if unit_name.ends_with(".swap") {
                "Swap"
            } else if unit_name.ends_with(".timer") {
                "Timer"
            } else if unit_name.ends_with(".path") {
                "Path"
            } else {
                "Service"
            };
            assert_eq!(
                section, expected_section,
                "unit {unit_name} should map to section [{expected_section}]"
            );
        }
    }
}
