//! `src/udev/udev-config.c`: udev.conf, the command line, the kernel command line and what `udevadm control` says.

use std::cell::Cell;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufReader, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::OnceLock;

use sd_basic::conf_parser::{
    ConfigTableItem, ParseContext, config_parse_enum, config_parse_log_level, config_parse_signal,
};
use sd_basic::cpu_set_util::cpus_in_affinity_mask;
use sd_basic::daemon_util::notify_push_fd;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::limits_util::physical_memory;
use sd_basic::log::{
    LOG_DEBUG, LOG_INFO, LogTarget, log_get_max_level, log_level_from_string, log_set_max_level,
    log_set_target,
};
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse};
use sd_basic::serialize::{
    deserialize_read_line, finish_serialization_fd, open_serialization_fd, serialize_bool_elide,
    serialize_item,
};
use sd_basic::signal_util::signal_from_string;
use sd_basic::string_util::split_pair;
use sd_basic::time::{USEC_PER_HOUR, USEC_PER_SEC, Usec, format_timespan, parse_sec, usec_add};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_notice, log_warning, log_warning_errno,
};
use sd_shared::build::version_only;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, RESOLVE_NAMES, VERSION_WITH_V, option, option_long, option_namespace,
};
use sd_shared::verbs::{Cli, CommandDescription};
use sd_varlink::json::FormatFlags;

use crate::udev_def::{ResolveNameTiming, UdevReloadFlags, udev_property_assignment_is_valid};
use crate::udev_manager::{Manager, manager_terminate_workers, notify_ready};
use crate::udev_worker::{DEFAULT_WORKER_TIMEOUT_USEC, MIN_WORKER_TIMEOUT_USEC};
use sd_shared::udev_util::udev_parse_config_full;

const WORKER_NUM_MAX: u64 = 2048;

thread_local! {
    static DEFAULT_LOG_LEVEL: Cell<i32> = const { Cell::new(LOG_INFO) };
}

/// What one source of configuration says, or in the end all of them together. The default is that it says nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UdevConfig {
    /// -1 if unset.
    pub log_level: i32,
    pub resolve_name_timing: Option<ResolveNameTiming>,
    pub children_max: u32,
    pub exec_delay_usec: Usec,
    pub timeout_usec: Usec,
    pub timeout_signal: i32,
    pub blockdev_read_only: bool,
    pub trace: bool,
}

impl Default for UdevConfig {
    fn default() -> Self {
        Self {
            log_level: -1,
            resolve_name_timing: None,
            children_max: 0,
            exec_delay_usec: 0,
            timeout_usec: 0,
            timeout_signal: 0,
            blockdev_read_only: false,
            trace: false,
        }
    }
}

/// What manager_load() found besides the configuration.
pub enum Load {
    Run {
        daemonize: bool,
    },
    /// Everything that was asked for is done.
    Done,
}

fn config_parse_resolve_name_timing(c: &ParseContext<'_>, config: &mut UdevConfig) -> Result<bool> {
    let mut timing = config
        .resolve_name_timing
        .unwrap_or(ResolveNameTiming::Early);
    let r = config_parse_enum(c, &mut timing, ResolveNameTiming::from_string)?;
    config.resolve_name_timing = Some(timing);
    Ok(r)
}

fn manager_parse_udev_config(config: &mut UdevConfig) {
    use sd_basic::conf_parser::{config_parse_sec, config_parse_unsigned};
    let item = |lvalue, parse| ConfigTableItem {
        section: None,
        lvalue,
        parse,
        ltype: 0,
    };
    let table: [ConfigTableItem<UdevConfig>; 6] = [
        item("udev_log", |c, u| {
            config_parse_log_level(c, &mut u.log_level)
        }),
        item("children_max", |c, u| {
            config_parse_unsigned(c, &mut u.children_max)
        }),
        item("exec_delay", |c, u| {
            config_parse_sec(c, &mut u.exec_delay_usec)
        }),
        item("event_timeout", |c, u| {
            config_parse_sec(c, &mut u.timeout_usec)
        }),
        item("resolve_names", config_parse_resolve_name_timing),
        item("timeout_signal", |c, u| {
            config_parse_signal(c, &mut u.timeout_signal)
        }),
    ];
    let _ = udev_parse_config_full(&table, config);
}

/// Understands these options, whose names may have underscores or dashes:
///   udev.log_level=LEVEL
///   udev.children_max=NUMBER        events are fully serialized if set to 1
///   udev.exec_delay=SECONDS         before each program
///   udev.event_timeout=SECONDS
///   udev.timeout_signal=SIGNAL
///   udev.blockdev_read_only[=BOOL]
///   udev.trace[=BOOL]
fn parse_proc_cmdline_item(key: &str, value: Option<&str>, config: &mut UdevConfig) {
    let is = |name| proc_cmdline_key_streq(key, name);

    if is("udev.blockdev_read_only") || is("udev.trace") {
        let is_trace = is("udev.trace");
        let target = if is_trace {
            &mut config.trace
        } else {
            &mut config.blockdev_read_only
        };
        match value.map_or(Ok(true), parse_boolean) {
            Ok(b) => *target = b,
            Err(e) => {
                let name = if is_trace {
                    "udev.trace"
                } else {
                    "udev.blockdev-read-only"
                };
                let value = value.unwrap_or_default();
                log_warning!("Failed to parse {name} argument, ignoring: {value}");
                let _ = e;
            }
        }
        if !is_trace && config.blockdev_read_only {
            log_notice!("All physical block devices will be marked read-only.");
        }
        return;
    }

    let known = [
        "udev.log_level",
        // For compatibility.
        "udev.log_priority",
        "udev.event_timeout",
        "udev.children_max",
        "udev.exec_delay",
        "udev.timeout_signal",
    ];
    if !known.iter().any(|name| is(name)) {
        if key.starts_with("udev.") {
            log_warning!("Unknown udev kernel command line option \"{key}\", ignoring.");
        }
        return;
    }
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        log_warning!("Missing argument for {key}= kernel command line switch, ignoring.");
        return;
    };
    let r = if is("udev.event_timeout") {
        parse_sec(value).map(|t| config.timeout_usec = t)
    } else if is("udev.children_max") {
        safe_atou(value).map(|n| config.children_max = n)
    } else if is("udev.exec_delay") {
        parse_sec(value).map(|t| config.exec_delay_usec = t)
    } else if is("udev.timeout_signal") {
        signal_from_string(value).map(|s| config.timeout_signal = s)
    } else {
        log_level_from_string(value)
            .ok_or(Errno::EINVAL)
            .map(|l| config.log_level = l)
    };
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to parse \"{key}={value}\", ignoring");
    }
}

/// systemd-udevd is the same program as udevadm, but has no verbs.
pub const COMMAND: CommandDescription = CommandDescription {
    names: &["systemd-udevd"],
    abstract_: "Rule-based manager for device events and files.",
    man_pages: &["systemd-udevd.service(8)"],
    option_namespace: Some("udevd"),
    ..CommandDescription::EMPTY
};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevd"),
    HELP,
    VERSION_WITH_V,
    option("d", "daemon", "", "Detach and run in the background"),
    option("D", "debug", "", "Enable debug output"),
    option("c", "children-max", "INT", "Set maximum number of workers"),
    option(
        "e",
        "exec-delay",
        "SECONDS",
        "Seconds to wait before executing RUN=",
    ),
    option(
        "t",
        "event-timeout",
        "SECONDS",
        "Seconds to wait before terminating an event",
    ),
    RESOLVE_NAMES,
    option_long(
        "timeout-signal",
        "SIGNAL",
        "Signal used when terminating an event",
    ),
    INTROSPECT_CLI,
];

/// Returns whether to run in the background, and whether to log to the console. `None` if there is nothing left to do.
fn parse_argv(
    cli: &Cli<()>,
    argv: Vec<OsString>,
    config: &mut UdevConfig,
) -> Result<Option<(bool, bool)>> {
    let (mut daemonize, mut debug) = (false, false);
    let mut opts = cli.option_parser(argv).namespace("udevd");
    while let Some(c) = opts.option_parse()? {
        let invalid = |e, name: &str, value: &str| {
            log_warning_errno!(e, "Failed to parse --{name}= value '{value}', ignoring");
        };
        match c {
            "help" => {
                return cli
                    .command_print_help_name("systemd-udevd", None)
                    .map(|_| None);
            }
            "version" => {
                version_only();
                return Ok(None);
            }
            "introspect-cli" => return cli.introspect_cli(FormatFlags::OFF).map(|_| None),
            "daemon" => daemonize = true,
            "debug" => {
                debug = true;
                config.log_level = LOG_DEBUG;
            }
            "resolve-names" => match ResolveNameTiming::from_string(opts.arg()) {
                Some(t) => config.resolve_name_timing = Some(t),
                None => log_warning!("Invalid --resolve-names= value '{}', ignoring.", opts.arg()),
            },
            name => {
                let value = opts.arg();
                let r = match name {
                    "children-max" => safe_atou(value).map(|n| config.children_max = n),
                    "exec-delay" => parse_sec(value).map(|t| config.exec_delay_usec = t),
                    "event-timeout" => parse_sec(value).map(|t| config.timeout_usec = t),
                    _ => signal_from_string(value).map(|s| config.timeout_signal = s),
                };
                if let Err(e) = r {
                    invalid(e, name, value);
                }
            }
        }
    }
    Ok(Some((daemonize, debug)))
}

/// The first of the sources that says something, from the most important to the least.
fn merge<T: Copy>(
    manager: &Manager,
    get: impl Fn(&UdevConfig) -> T,
    is_set: impl Fn(T) -> bool,
    default: T,
) -> T {
    [
        &manager.config_by_control,
        &manager.config_by_kernel,
        &manager.config_by_command,
        &manager.config_by_udev_conf,
    ]
    .into_iter()
    .map(get)
    .find(|v| is_set(*v))
    .unwrap_or(default)
}

fn manager_merge_config_log_level(manager: &mut Manager) {
    manager.config.trace = merge(manager, |c| c.trace, |t| t, false);
    manager.config.log_level = if manager.config.trace {
        LOG_DEBUG
    } else {
        merge(
            manager,
            |c| c.log_level,
            |l| l >= 0,
            DEFAULT_LOG_LEVEL.get(),
        )
    };
}

fn manager_merge_config(manager: &mut Manager) {
    manager_merge_config_log_level(manager);
    manager.config.resolve_name_timing = merge(
        manager,
        |c| c.resolve_name_timing,
        |t| t.is_some(),
        Some(ResolveNameTiming::Early),
    );
    manager.config.children_max = merge(manager, |c| c.children_max, |n| n != 0, 0);
    manager.config.exec_delay_usec = merge(manager, |c| c.exec_delay_usec, |t| t != 0, 0);
    manager.config.timeout_usec = merge(
        manager,
        |c| c.timeout_usec,
        |t| t != 0,
        DEFAULT_WORKER_TIMEOUT_USEC,
    );
    manager.config.timeout_signal = merge(manager, |c| c.timeout_signal, |s| s != 0, libc::SIGKILL);
    manager.config.blockdev_read_only = merge(manager, |c| c.blockdev_read_only, |b| b, false);
}

fn udev_config_set_default_children_max(config: &mut UdevConfig) {
    if config.children_max != 0 {
        return;
    }
    let cpu_count = cpus_in_affinity_mask().unwrap_or_else(|e| {
        log_warning_errno!(e, "Failed to determine number of local CPUs, ignoring");
        1
    });
    let cpu_limit = cpu_count as u64 * 2 + 16;
    let mem_limit = (physical_memory() / (128 * 1024 * 1024)).max(10);
    config.children_max = cpu_limit.min(mem_limit).min(WORKER_NUM_MAX) as u32;
    log_debug!("Set children_max to {}", config.children_max);
}

/// 0 makes the maximum depend on the resources of the system.
pub(crate) fn manager_set_children_max(manager: &mut Manager, n: u32) {
    manager.config_by_control.children_max = n;
    udev_config_set_default_children_max(&mut manager.config_by_control);
    manager.config.children_max = manager.config_by_control.children_max;
    notify_ready(manager);
}

pub(crate) fn manager_set_log_level(manager: &mut Manager, log_level: i32) {
    let old = log_get_max_level();
    manager.config_by_control.log_level = log_level;
    manager_merge_config_log_level(manager);
    if manager.config.log_level != old {
        log_set_max_level(manager.config.log_level);
        manager_terminate_workers(manager);
    }
}

pub(crate) fn manager_set_trace(manager: &mut Manager, enable: bool) {
    let old = manager.config.trace;
    manager.config_by_control.trace = enable;
    manager_merge_config_log_level(manager);
    if manager.config.trace != old {
        log_set_max_level(manager.config.log_level);
        manager_terminate_workers(manager);
    }
}

fn manager_adjust_config(config: &mut UdevConfig) {
    log_set_max_level(config.log_level);

    if config.timeout_usec < MIN_WORKER_TIMEOUT_USEC {
        log_debug!(
            "Timeout ({}) for processing event is too small, using the default: {}",
            format_timespan(config.timeout_usec, 1),
            format_timespan(DEFAULT_WORKER_TIMEOUT_USEC, 1)
        );
        config.timeout_usec = DEFAULT_WORKER_TIMEOUT_USEC;
    }

    if config.exec_delay_usec >= config.timeout_usec {
        log_debug!(
            "Delay ({}) for executing RUN= commands is too large compared with the timeout ({}) for event execution, ignoring the delay.",
            format_timespan(config.exec_delay_usec, 1),
            format_timespan(config.timeout_usec, 1)
        );
        config.exec_delay_usec = 0;
    }

    udev_config_set_default_children_max(config);
}

/// Returns whether that changed anything.
fn manager_set_environment_one(manager: &mut Manager, s: &str) -> Result<bool> {
    let (key, value) = split_pair(s, "=")?;
    if value.is_empty() {
        return Ok(manager.properties.shift_remove(key).is_some());
    }
    Ok(manager
        .properties
        .insert(key.to_owned(), value.to_owned())
        .as_deref()
        != Some(value))
}

pub(crate) fn manager_set_environment(manager: &mut Manager, assignments: &[String]) {
    let mut changed = false;
    for s in assignments {
        match manager_set_environment_one(manager, s) {
            Err(e) => {
                log_debug_errno!(e, "Failed to update environment '{s}', ignoring");
            }
            Ok(c) => changed |= c,
        }
    }
    if changed {
        manager_terminate_workers(manager);
    }
}

/// `cli` has [`COMMAND`] and [`OPTIONS`] among those of udevadm.
pub fn manager_load(manager: &mut Manager, cli: &Cli<()>, argv: Vec<OsString>) -> Result<Load> {
    DEFAULT_LOG_LEVEL.set(log_get_max_level());

    manager_parse_udev_config(&mut manager.config_by_udev_conf);

    let Some((daemonize, debug)) = parse_argv(cli, argv, &mut manager.config_by_command)? else {
        return Ok(Load::Done);
    };

    let config = &mut manager.config_by_kernel;
    let r = proc_cmdline_parse(
        |key, value| {
            parse_proc_cmdline_item(key, value, config);
            Ok(())
        },
        ProcCmdlineFlags::STRIP_RD_PREFIX,
    );
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }

    manager_merge_config(manager);

    if debug {
        log_set_target(LogTarget::Console);
    }

    manager_adjust_config(&mut manager.config);
    Ok(Load::Run { daemonize })
}

fn manager_needs_reload(manager: &Manager, old: &UdevConfig) -> UdevReloadFlags {
    let new = &manager.config;
    if new.resolve_name_timing != old.resolve_name_timing {
        return UdevReloadFlags::RULES | UdevReloadFlags::KILL_WORKERS;
    }
    // The number of workers does not matter to those that exist.
    if *new
        != (UdevConfig {
            children_max: new.children_max,
            ..old.clone()
        })
    {
        return UdevReloadFlags::KILL_WORKERS;
    }
    UdevReloadFlags::empty()
}

pub(crate) fn manager_reload_config(manager: &mut Manager) -> UdevReloadFlags {
    let old = manager.config.clone();
    manager.config_by_udev_conf = UdevConfig::default();
    manager_parse_udev_config(&mut manager.config_by_udev_conf);
    manager_merge_config(manager);
    manager_adjust_config(&mut manager.config);
    manager_needs_reload(manager, &old)
}

/// Forgets everything `udevadm control` said.
pub(crate) fn manager_revert_config(manager: &mut Manager) -> UdevReloadFlags {
    let mut flags = UdevReloadFlags::empty();
    if !manager.properties.is_empty() {
        flags |= UdevReloadFlags::KILL_WORKERS;
        manager.properties.clear();
    }
    let old = manager.config.clone();
    manager.config_by_control = UdevConfig::default();
    manager_merge_config(manager);
    manager_adjust_config(&mut manager.config);
    flags | manager_needs_reload(manager, &old)
}

/// Leaves what `udevadm control` said with the service manager, for the next udevd.
pub(crate) fn manager_serialize_config(manager: &Manager) -> Result {
    let fd = open_serialization_fd("systemd-udevd")
        .map_err(|e| log_warning_errno!(e, "Failed to open new serialization file"))?;

    let config = &manager.config_by_control;
    let mut text = String::new();
    if config.log_level >= 0 {
        serialize_item(
            &mut text,
            "log-level",
            config.log_level.to_string().as_str(),
        )?;
    }
    if config.children_max > 0 {
        serialize_item(
            &mut text,
            "children-max",
            config.children_max.to_string().as_str(),
        )?;
    }
    serialize_bool_elide(&mut text, "trace", config.trace)?;
    for (k, v) in &manager.properties {
        serialize_item(&mut text, "property", format!("{k}={v}").as_str())?;
    }

    let mut f = File::from(fd);
    f.write_all(text.as_bytes())
        .map_err(|e| errno_of(&e))
        .and_then(|()| finish_serialization_fd(f.as_fd()))
        .map_err(|e| log_warning_errno!(e, "Failed to finalize serialization file"))?;

    // Not worth more, as this may fail on shutdown.
    notify_push_fd(f.as_fd(), "config-serialization")
        .map_err(|e| log_debug_errno!(e, "Failed to push serialization fd to service manager"))?;
    log_debug!("Serialized configurations.");
    Ok(())
}

pub(crate) fn manager_deserialize_config(manager: &mut Manager, fd: OwnedFd) -> Result {
    let mut f = BufReader::new(File::from(fd));
    while let Some(l) = deserialize_read_line(&mut f)? {
        let Some((key, value)) = l.split_once('=') else {
            log_debug!("Unknown serialization item, ignoring: {l}");
            continue;
        };
        let config = &mut manager.config_by_control;
        let (what, r) = match key {
            "log-level" => (
                "parse serialized log level",
                log_level_from_string(value)
                    .ok_or(Errno::EINVAL)
                    .map(|l| config.log_level = l),
            ),
            "children-max" => (
                "parse serialized children max",
                safe_atou(value).map(|n| config.children_max = n),
            ),
            "trace" => (
                "parse serialized trace",
                parse_boolean(value).map(|b| config.trace = b),
            ),
            "property" => (
                "deserialize property",
                if udev_property_assignment_is_valid(value) {
                    manager_set_environment_one(manager, value).map(drop)
                } else {
                    Err(Errno::EINVAL)
                },
            ),
            _ => {
                log_debug!("Unknown serialization item, ignoring: {l}");
                continue;
            }
        };
        if let Err(e) = r {
            log_debug_errno!(e, "Failed to {what} ({value}), ignoring");
        }
    }

    manager_merge_config(manager);
    manager_adjust_config(&mut manager.config);
    log_debug!("Deserialized configurations.");
    Ok(())
}

fn extra_timeout_usec() -> Usec {
    static CACHED: OnceLock<Usec> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let default = 10 * USEC_PER_SEC;
        let Some(e) = secure_getenv("SYSTEMD_UDEV_EXTRA_TIMEOUT_SEC") else {
            return default;
        };
        match parse_sec(&e) {
            Err(error) => {
                log_debug_errno!(
                    error,
                    "Failed to parse $SYSTEMD_UDEV_EXTRA_TIMEOUT_SEC={e}, ignoring"
                );
                default
            }
            // Some upper bound.
            Ok(timeout) if timeout > 5 * USEC_PER_HOUR => {
                log_debug!("Parsed $SYSTEMD_UDEV_EXTRA_TIMEOUT_SEC={e} is too large, ignoring.");
                default
            }
            Ok(timeout) => timeout,
        }
    })
}

/// When to kill a worker. Programs that it runs have the same timeout as an event, so with some more time it notices
/// that, kills them itself and finishes the event.
pub(crate) fn manager_kill_worker_timeout(manager: &Manager) -> Usec {
    usec_add(manager.config.timeout_usec, extra_timeout_usec())
}

#[cfg(test)]
mod tests {
    use sd_shared::verbs::command;

    use super::*;

    static CLI: Cli<()> = Cli {
        items: &[command(COMMAND)],
        options: OPTIONS,
    };

    /// `src/udev/test-udev-manager.c`
    #[test]
    fn command_line_sets_children_max() {
        let mut manager = Manager::new().unwrap();
        let argv = ["systemd-udevd", "--children-max=1"]
            .map(OsString::from)
            .to_vec();
        assert!(matches!(
            manager_load(&mut manager, &CLI, argv),
            Ok(Load::Run { daemonize: false })
        ));
        assert_eq!(manager.config.children_max, 1);
    }
}
