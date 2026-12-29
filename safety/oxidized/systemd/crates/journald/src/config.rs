//! `src/journal/journald-config.c`: settings from credentials, configuration files and the kernel command line.

use sd_basic::common_signal::SignalInfo;
use sd_basic::conf_parser::*;
use sd_basic::config::JOURNAL_STORAGE_DEFAULT;
use sd_basic::creds_util::read_credential_string;
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, notify_reloading};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::*;
use sd_basic::parse_util::{parse_boolean, parse_size};
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::socket_address::SocketAddress;
use sd_basic::socket_netlink::socket_address_parse;
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_MONTH, USEC_PER_SEC, Usec, format_timespan};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_info, log_syntax,
    log_warning, log_warning_errno, string_table,
};
use sd_journal::journal_file::JournalMetrics;

use crate::audit::manager_reset_kernel_audit;
use crate::context::manager_refresh_client_contexts_on_reload;
use crate::kmsg::manager_reopen_dev_kmsg;
use crate::manager::{Manager, manager_reopen_journals};
use crate::socket::manager_reload_forward_socket;

const DEFAULT_SYNC_INTERVAL_USEC: Usec = 5 * USEC_PER_MINUTE;
const DEFAULT_RATE_LIMIT_INTERVAL: Usec = 30 * USEC_PER_SEC;
const DEFAULT_RATE_LIMIT_BURST: u32 = 10000;
const DEFAULT_MAX_FILE_USEC: Usec = USEC_PER_MONTH;

/// Fits into AF_UNIX and AF_INET datagrams, and even leaves some room for additional metadata.
const DEFAULT_LINE_MAX: usize = 48 * 1024;

string_table! {
    pub enum Storage {
        Auto = "auto",
        Volatile = "volatile",
        Persistent = "persistent",
        None = "none",
    }
}

string_table! {
    pub enum SplitMode {
        Uid = "uid",
        /// deprecated
        Login = "login",
        None = "none",
    }
}

string_table! {
    /// What to do with the audit subsystem of the kernel when starting
    pub enum AuditSetMode {
        No = "no",
        Yes = "yes",
        Keep = "keep",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalCompressOptions {
    pub enabled: Option<bool>,
    pub threshold_bytes: u64,
}

impl Default for JournalCompressOptions {
    fn default() -> Self {
        Self {
            enabled: None,
            threshold_bytes: u64::MAX,
        }
    }
}

/// What one source of settings says. `None`, 0 for times and sizes, and -1 for log levels stand for nothing.
#[derive(Clone, Debug)]
pub struct JournalConfig {
    pub storage: Option<Storage>,
    pub compress: JournalCompressOptions,
    pub seal: Option<bool>,
    pub read_kmsg: Option<bool>,
    pub set_audit: Option<AuditSetMode>,
    pub sync_interval_usec: Usec,
    pub ratelimit_interval: Usec,
    pub ratelimit_burst: u32,
    pub system_storage_metrics: JournalMetrics,
    pub runtime_storage_metrics: JournalMetrics,
    pub max_retention_usec: Usec,
    pub max_file_usec: Usec,
    pub forward_to_syslog: Option<bool>,
    pub forward_to_kmsg: Option<bool>,
    pub forward_to_console: Option<bool>,
    pub forward_to_wall: Option<bool>,
    pub forward_to_socket: Option<SocketAddress>,
    pub tty_path: Option<String>,
    pub max_level_store: i32,
    pub max_level_syslog: i32,
    pub max_level_kmsg: i32,
    pub max_level_console: i32,
    pub max_level_wall: i32,
    pub max_level_socket: i32,
    pub split_mode: Option<SplitMode>,
    pub line_max: usize,
}

/// `journal_config_set_defaults()`
impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            storage: None,
            compress: JournalCompressOptions::default(),
            seal: None,
            read_kmsg: None,
            set_audit: None,
            sync_interval_usec: 0,
            ratelimit_interval: DEFAULT_RATE_LIMIT_INTERVAL,
            ratelimit_burst: DEFAULT_RATE_LIMIT_BURST,
            system_storage_metrics: JournalMetrics::default(),
            runtime_storage_metrics: JournalMetrics::default(),
            max_retention_usec: 0,
            max_file_usec: 0,
            forward_to_syslog: None,
            forward_to_kmsg: None,
            forward_to_console: None,
            forward_to_wall: None,
            forward_to_socket: None,
            tty_path: None,
            max_level_store: -1,
            max_level_syslog: -1,
            max_level_kmsg: -1,
            max_level_console: -1,
            max_level_wall: -1,
            max_level_socket: -1,
            split_mode: None,
            line_max: 0,
        }
    }
}

/// The settings that apply, `Manager.config` in C.
#[derive(Clone, Debug)]
pub struct MergedConfig {
    pub storage: Storage,
    pub compress: bool,
    pub compress_threshold_bytes: u64,
    pub seal: bool,
    pub read_kmsg: bool,
    pub set_audit: AuditSetMode,
    pub sync_interval_usec: Usec,
    pub ratelimit_interval: Usec,
    pub ratelimit_burst: u32,
    pub system_storage_metrics: JournalMetrics,
    pub runtime_storage_metrics: JournalMetrics,
    pub max_retention_usec: Usec,
    pub max_file_usec: Usec,
    pub forward_to_syslog: bool,
    pub forward_to_kmsg: bool,
    pub forward_to_console: bool,
    pub forward_to_wall: bool,
    pub forward_to_socket: Option<SocketAddress>,
    pub tty_path: Option<String>,
    pub max_level_store: i32,
    pub max_level_syslog: i32,
    pub max_level_kmsg: i32,
    pub max_level_console: i32,
    pub max_level_wall: i32,
    pub max_level_socket: i32,
    pub split_mode: SplitMode,
    pub line_max: usize,
}

/// `manager_merge_configs()`: from highest to lowest priority, the kernel command line, the configuration file
/// and credentials.
pub fn merge_configs(
    cmdline: &JournalConfig,
    conf: &JournalConfig,
    cred: &JournalConfig,
    namespace: bool,
) -> MergedConfig {
    macro_rules! some {
        ($name:ident) => {
            cmdline
                .$name
                .clone()
                .or_else(|| conf.$name.clone())
                .or_else(|| cred.$name.clone())
        };
    }
    macro_rules! level {
        ($name:ident, $default:expr) => {
            [cmdline.$name, conf.$name, cred.$name]
                .into_iter()
                .find(|l| *l >= 0)
                .unwrap_or($default)
        };
    }
    macro_rules! non_zero {
        ($name:ident, $default:expr) => {
            [cmdline.$name, conf.$name, cred.$name]
                .into_iter()
                .find(|v| *v != 0)
                .unwrap_or($default)
        };
    }

    let mut storage = some!(storage)
        .or_else(|| Storage::from_string(JOURNAL_STORAGE_DEFAULT))
        .unwrap_or(Storage::Persistent);
    // In the initrd, only 'none' and 'volatile' make sense.
    if in_initrd() && matches!(storage, Storage::Persistent | Storage::Auto) {
        storage = Storage::Volatile;
    }

    // The threshold comes from where the switch comes from.
    let compress = [cmdline.compress, conf.compress, cred.compress]
        .into_iter()
        .find(|c| c.enabled.is_some())
        .unwrap_or(JournalCompressOptions {
            enabled: Some(true),
            threshold_bytes: u64::MAX,
        });

    MergedConfig {
        storage,
        compress: compress.enabled == Some(true),
        compress_threshold_bytes: compress.threshold_bytes,
        seal: some!(seal).unwrap_or(true),
        // Only the main instance reads /dev/kmsg and controls auditing by default.
        read_kmsg: some!(read_kmsg).unwrap_or(!namespace),
        set_audit: some!(set_audit).unwrap_or(if namespace {
            AuditSetMode::Keep
        } else {
            AuditSetMode::Yes
        }),
        sync_interval_usec: non_zero!(sync_interval_usec, DEFAULT_SYNC_INTERVAL_USEC),
        // Neither the command line nor credentials can set these.
        ratelimit_interval: conf.ratelimit_interval,
        ratelimit_burst: conf.ratelimit_burst,
        system_storage_metrics: conf.system_storage_metrics,
        runtime_storage_metrics: conf.runtime_storage_metrics,
        max_retention_usec: non_zero!(max_retention_usec, 0),
        max_file_usec: non_zero!(max_file_usec, DEFAULT_MAX_FILE_USEC),
        forward_to_syslog: some!(forward_to_syslog).unwrap_or(false),
        forward_to_kmsg: some!(forward_to_kmsg).unwrap_or(false),
        forward_to_console: some!(forward_to_console).unwrap_or(false),
        forward_to_wall: some!(forward_to_wall).unwrap_or(true),
        forward_to_socket: some!(forward_to_socket),
        tty_path: some!(tty_path),
        max_level_store: level!(max_level_store, LOG_DEBUG),
        max_level_syslog: level!(max_level_syslog, LOG_DEBUG),
        max_level_kmsg: level!(max_level_kmsg, LOG_NOTICE),
        max_level_console: level!(max_level_console, LOG_INFO),
        max_level_wall: level!(max_level_wall, LOG_EMERG),
        max_level_socket: level!(max_level_socket, LOG_DEBUG),
        split_mode: some!(split_mode).unwrap_or(SplitMode::Uid),
        line_max: non_zero!(line_max, DEFAULT_LINE_MAX),
    }
}

pub fn manager_merge_configs(m: &mut Manager) {
    m.config = merge_configs(
        &m.config_by_cmdline,
        &m.config_by_conf,
        &m.config_by_cred,
        m.namespace.is_some(),
    );
}

fn manager_adjust_configs(m: &mut Manager) {
    let c = &mut m.config;
    if (c.ratelimit_interval == 0) != (c.ratelimit_burst == 0) {
        log_debug!(
            "Setting both rate limit interval and burst from {}/{} to 0/0",
            format_timespan(c.ratelimit_interval, USEC_PER_SEC),
            c.ratelimit_burst
        );
        c.ratelimit_interval = 0;
        c.ratelimit_burst = 0;
    }

    m.system_storage.metrics = c.system_storage_metrics;
    m.runtime_storage.metrics = c.runtime_storage_metrics;

    if c.forward_to_socket.is_some() && m.namespace.is_some() {
        log_debug!("ForwardToSocket= is not supported in non-default namespace instance.");
        c.forward_to_socket = None;
    }
}

fn parse_proc_cmdline_item(key: &str, value: Option<&str>, c: &mut JournalConfig) -> Result {
    let switches: [(&str, &str, &mut Option<bool>); 4] = [
        (
            "systemd.journald.forward_to_syslog",
            "syslog",
            &mut c.forward_to_syslog,
        ),
        (
            "systemd.journald.forward_to_kmsg",
            "kmsg",
            &mut c.forward_to_kmsg,
        ),
        (
            "systemd.journald.forward_to_console",
            "console",
            &mut c.forward_to_console,
        ),
        (
            "systemd.journald.forward_to_wall",
            "wall",
            &mut c.forward_to_wall,
        ),
    ];
    for (name, what, switch) in switches {
        if proc_cmdline_key_streq(key, name) {
            match value.map_or(Ok(true), parse_boolean) {
                Ok(b) => *switch = Some(b),
                Err(_) => {
                    log_warning!(
                        "Failed to parse forward to {what} switch \"{}\". Ignoring.",
                        value.unwrap_or_default()
                    );
                }
            }
            return Ok(());
        }
    }

    let levels: [(&str, &str, &mut i32); 6] = [
        (
            "systemd.journald.max_level_console",
            "console",
            &mut c.max_level_console,
        ),
        (
            "systemd.journald.max_level_store",
            "store",
            &mut c.max_level_store,
        ),
        (
            "systemd.journald.max_level_syslog",
            "syslog",
            &mut c.max_level_syslog,
        ),
        (
            "systemd.journald.max_level_kmsg",
            "kmsg",
            &mut c.max_level_kmsg,
        ),
        (
            "systemd.journald.max_level_wall",
            "wall",
            &mut c.max_level_wall,
        ),
        (
            "systemd.journald.max_level_socket",
            "socket",
            &mut c.max_level_socket,
        ),
    ];
    for (name, what, level) in levels {
        if proc_cmdline_key_streq(key, name) {
            if proc_cmdline_value_missing(key, value) {
                return Ok(());
            }
            let value = value.unwrap_or_default();
            match sd_basic::syslog_util::log_level_from_string(value) {
                Some(l) => *level = l,
                None => {
                    log_warning!("Failed to parse max level {what} value \"{value}\". Ignoring.")
                }
            }
            return Ok(());
        }
    }

    if key.starts_with("systemd.journald") {
        log_warning!("Unknown journald kernel command line option \"{key}\". Ignoring.");
    }
    Ok(())
}

sd_basic::config_items! {
    fn journald_gperf_lookup(c: &mut JournalConfig) {
        "Journal.Storage": config_parse_storage => c.storage;
        "Journal.Compress": config_parse_compress => c.compress;
        "Journal.Seal": config_parse_tristate => c.seal;
        "Journal.ReadKMsg": config_parse_tristate => c.read_kmsg;
        "Journal.Audit": config_parse_audit_set_mode => c.set_audit;
        "Journal.SyncIntervalSec": config_parse_sec => c.sync_interval_usec;
        // a legacy name
        "Journal.RateLimitInterval": config_parse_sec => c.ratelimit_interval;
        "Journal.RateLimitIntervalSec": config_parse_sec => c.ratelimit_interval;
        "Journal.RateLimitBurst": config_parse_unsigned => c.ratelimit_burst;
        "Journal.SystemMaxUse": config_parse_iec_uint64 => c.system_storage_metrics.max_use;
        "Journal.SystemMaxFileSize": config_parse_iec_uint64 => c.system_storage_metrics.max_size;
        "Journal.SystemKeepFree": config_parse_iec_uint64 => c.system_storage_metrics.keep_free;
        "Journal.SystemMaxFiles": config_parse_uint64 => c.system_storage_metrics.n_max_files;
        "Journal.RuntimeMaxUse": config_parse_iec_uint64 => c.runtime_storage_metrics.max_use;
        "Journal.RuntimeMaxFileSize": config_parse_iec_uint64 => c.runtime_storage_metrics.max_size;
        "Journal.RuntimeKeepFree": config_parse_iec_uint64 => c.runtime_storage_metrics.keep_free;
        "Journal.RuntimeMaxFiles": config_parse_uint64 => c.runtime_storage_metrics.n_max_files;
        "Journal.MaxRetentionSec": config_parse_sec => c.max_retention_usec;
        "Journal.MaxFileSec": config_parse_sec => c.max_file_usec;
        "Journal.ForwardToSyslog": config_parse_tristate => c.forward_to_syslog;
        "Journal.ForwardToKMsg": config_parse_tristate => c.forward_to_kmsg;
        "Journal.ForwardToConsole": config_parse_tristate => c.forward_to_console;
        "Journal.ForwardToWall": config_parse_tristate => c.forward_to_wall;
        "Journal.ForwardToSocket": config_parse_forward_to_socket => c.forward_to_socket;
        "Journal.TTYPath": config_parse_path => c.tty_path;
        "Journal.MaxLevelStore": config_parse_log_level => c.max_level_store;
        "Journal.MaxLevelSyslog": config_parse_log_level => c.max_level_syslog;
        "Journal.MaxLevelKMsg": config_parse_log_level => c.max_level_kmsg;
        "Journal.MaxLevelConsole": config_parse_log_level => c.max_level_console;
        "Journal.MaxLevelWall": config_parse_log_level => c.max_level_wall;
        "Journal.MaxLevelSocket": config_parse_log_level => c.max_level_socket;
        "Journal.SplitMode": config_parse_split_mode => c.split_mode;
        "Journal.LineMax": config_parse_line_max => c.line_max;
    }
}

fn manager_parse_config_file(m: &mut Manager) {
    let conf_file = match &m.namespace {
        Some(namespace) => format!("systemd/journald@{namespace}.conf"),
        None => "systemd/journald.conf".to_owned(),
    };
    let _ = config_parse_standard_file_with_dropins(
        &conf_file,
        Some(&["Journal"]),
        &config_item_perf_lookup(journald_gperf_lookup),
        ConfigParseFlags::WARN,
        &mut m.config_by_conf,
    );
}

fn manager_load_credentials(c: &mut JournalConfig) {
    match read_credential_string("journal.forward_to_socket") {
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to read credential 'journal.forward_to_socket', ignoring"
            );
        }
        Ok(data) => match socket_address_parse(&data) {
            Ok(a) => c.forward_to_socket = Some(a),
            Err(e) => {
                log_debug_errno_field!(
                    e,
                    "Failed to parse journal.forward_to_socket credential, ignoring: {data}"
                );
            }
        },
    }
    match read_credential_string("journal.storage") {
        Err(e) => {
            log_debug_errno!(e, "Failed to read credential journal.storage, ignoring");
        }
        Ok(data) => match Storage::from_string(&data) {
            Some(s) => c.storage = Some(s),
            None => {
                log_debug_errno_field!(
                    Errno::EINVAL,
                    "Failed to parse journal.storage credential, ignoring: {data}"
                );
            }
        },
    }
}

pub fn manager_load_config(m: &mut Manager) {
    manager_load_credentials(&mut m.config_by_cred);
    manager_parse_config_file(m);

    // The kernel command line is about the main instance only.
    if m.namespace.is_none() {
        let c = &mut m.config_by_cmdline;
        let r = proc_cmdline_parse(
            |key, value| parse_proc_cmdline_item(key, value, c),
            ProcCmdlineFlags::STRIP_RD_PREFIX,
        );
        if let Err(e) = r {
            log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
        }
    }

    manager_merge_configs(m);
    manager_adjust_configs(m);
}

fn manager_reload_config(m: &mut Manager) {
    m.config_by_conf = JournalConfig::default();
    manager_parse_config_file(m);
    manager_merge_configs(m);
    manager_adjust_configs(m);
}

pub fn manager_dispatch_reload_signal(m: &mut Manager, _si: &SignalInfo) {
    let _ = notify_reloading();

    let old = m.config.clone();
    manager_reload_config(m);

    let _ = manager_reopen_dev_kmsg(m, old.read_kmsg);
    manager_reset_kernel_audit(m, old.set_audit);
    manager_reload_forward_socket(m, old.forward_to_socket.as_ref());
    manager_refresh_client_contexts_on_reload(m, old.ratelimit_interval, old.ratelimit_burst);
    manager_reopen_journals(m, &old);

    log_info!("Config file reloaded.");
    let _ = sd_notify(false, NOTIFY_READY_MESSAGE);
}

fn config_parse_storage(c: &ParseContext<'_>, data: &mut Option<Storage>) -> Result<bool> {
    config_parse_enum(c, data, |s| Storage::from_string(s).map(Some))
}

fn config_parse_split_mode(c: &ParseContext<'_>, data: &mut Option<SplitMode>) -> Result<bool> {
    config_parse_enum(c, data, |s| SplitMode::from_string(s).map(Some))
}

/// The empty string means `keep`, for compatibility.
fn config_parse_audit_set_mode(
    c: &ParseContext<'_>,
    data: &mut Option<AuditSetMode>,
) -> Result<bool> {
    let from_string =
        |s: &str| AuditSetMode::from_string_with_boolean(s, AuditSetMode::Yes).map(Some);
    config_parse_enum_with_default(c, data, from_string, Some(AuditSetMode::Keep))
}

fn config_parse_line_max(c: &ParseContext<'_>, sz: &mut usize) -> Result<bool> {
    if c.rvalue.is_empty() {
        *sz = DEFAULT_LINE_MAX;
        return Ok(true);
    }
    let v = match parse_size(c.rvalue, 1024) {
        Ok(v) => v,
        Err(e) => return c.parse_error(e),
    };
    // One less than what read() can return at most, to have room for a trailing NUL
    const MAX: usize = isize::MAX as usize - 1;
    *sz = if v < 79 {
        // Lines on a terminal traditionally have 80 characters: at least one before a natural line break
        log_syntax!(
            c.at(),
            LOG_WARNING,
            "LineMax= too small, clamping to 79: {}",
            c.rvalue
        );
        79
    } else if v > MAX as u64 {
        log_syntax!(
            c.at(),
            LOG_WARNING,
            "LineMax= too large, clamping to {MAX}: {}",
            c.rvalue
        );
        MAX
    } else {
        v as usize
    };
    Ok(true)
}

fn config_parse_compress(
    c: &ParseContext<'_>,
    compress: &mut JournalCompressOptions,
) -> Result<bool> {
    let set = |enabled| JournalCompressOptions {
        enabled,
        threshold_bytes: u64::MAX,
    };
    match c.rvalue {
        "" => *compress = set(None),
        "1" => {
            log_syntax!(
                c.at(),
                LOG_WARNING,
                "Compress= ambiguously specified as 1, enabling compression with default threshold."
            );
            *compress = set(Some(true));
        }
        "0" => {
            log_syntax!(
                c.at(),
                LOG_WARNING,
                "Compress= ambiguously specified as 0, disabling compression."
            );
            *compress = set(Some(false));
        }
        v => match parse_boolean(v) {
            Ok(b) => *compress = set(Some(b)),
            Err(_) => match parse_size(v, 1024) {
                Ok(threshold_bytes) => {
                    *compress = JournalCompressOptions {
                        enabled: Some(true),
                        threshold_bytes,
                    }
                }
                Err(e) => return c.parse_error(e),
            },
        },
    }
    Ok(true)
}

fn config_parse_forward_to_socket(
    c: &ParseContext<'_>,
    addr: &mut Option<SocketAddress>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *addr = None;
        return Ok(true);
    }
    match socket_address_parse(c.rvalue) {
        Ok(a) => *addr = Some(a),
        Err(e) => return c.parse_error(e),
    }
    Ok(true)
}

#[cfg(test)]
#[path = "tests/config.rs"]
mod tests;
