//! systemd-timedated: `src/timedate/timedated.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

mod hwclock_util;

use std::ffi::OsString;
use std::io::BufReader;
use std::process::ExitCode;
use std::rc::Rc;

use sd_basic::clock_util::{TIME_EPOCH, clock_is_localtime, clock_set_timezone};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::config::ZONEINFO_DIR;
use sd_basic::const_concat;
use sd_basic::constants::{DEFAULT_EXIT_USEC, conf_paths};
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::env_util::{getenv, secure_getenv};
use sd_basic::errno::{errno_of, strerror};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{
    LONG_LINE_MAX, WriteStringFileFlags, read_full_file, read_stripped_line, write_string_file,
};
use sd_basic::fs_util::{SymlinkFlags, symlinkat_atomic_full};
use sd_basic::label_util::mac_init;
use sd_basic::log::{LOG_INFO, LogContext, LogPrefix};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::sd_messages::{SD_MESSAGE_TIME_CHANGE, SD_MESSAGE_TIMEZONE_CHANGE};
use sd_basic::time::{
    USEC_PER_SEC, Usec, etc_localtime, format_timestamp, get_timezone, get_timezones, get_tzname,
    localtime_or_gmtime_usec, mktime_or_timegm_usec, now, timespec_store, timezone_is_valid,
};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_info, log_struct, log_warning, log_warning_errno,
};
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE, SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::names::{
    BUS_ERROR_AUTOMATIC_TIME_SYNC_ENABLED, BUS_ERROR_NO_NTP_SUPPORT, SD_BUS_ERROR_INVALID_ARGS,
};
use sd_bus::{Bus, BusResult, Error, Message, ObjectPath, Vtable};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_util::bus_service_manager_reload;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_daemon_shared::bus_event::{
    BusSlot, bus_add_match_async, bus_attach_event, bus_emit_properties_changed,
    bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async_full;
use sd_daemon_shared::daemon::{
    bus_event_loop_with_idle, bus_set_exit_on_disconnect, set_signal_exit,
};
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{Daemon, application};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};

use hwclock_util::{hwclock_get, hwclock_set};

const PATH: &str = "/org/freedesktop/timedate1";
const INTERFACE: &str = "org.freedesktop.timedate1";

const SET_NTP_IN_FLIGHT_MAX: usize = 16;

/// A service that synchronizes the clock.
#[derive(Default)]
struct UnitStatusInfo {
    name: String,
    load_state: Option<String>,
    unit_file_state: Option<String>,
    active_state: Option<String>,
    /// The job that starts or stops it.
    path: Option<String>,
}

impl UnitStatusInfo {
    fn is_loaded(&self) -> bool {
        self.load_state.as_deref() == Some("loaded")
    }
}

struct Context {
    daemon: Daemon<Context>,
    zone: Option<String>,
    local_rtc: bool,
    /// The iteration of the event loop in which the state of the units was asked for, i.e. for which message: several
    /// properties are requested at once usually.
    updated: Option<u64>,
    /// Calls to reply to when all jobs are done.
    set_ntp_calls: Vec<Message>,
    /// Set as long as there are jobs.
    slot_job_removed: Option<BusSlot<Context>>,
    units: Vec<UnitStatusInfo>,
}

application!(Context, daemon);

/// Has everything logged about the unit, until the result is dropped.
fn log_context_push_unit(name: &str) -> (LogContext, LogPrefix) {
    (
        LogContext::push(vec![format!("UNIT={name}").into_bytes()]),
        LogPrefix::set(name),
    )
}

// The services for NTP

fn context_add_ntp_service(c: &mut Context, s: &str, source: &str) -> Result {
    if !unit_name_is_valid(s, UnitNameFlags::PLAIN) {
        return Err(Errno::EINVAL);
    }
    // None may be controlled twice.
    if c.units.iter().any(|u| u.name == s) {
        return Ok(());
    }
    let _context = log_context_push_unit(s);
    c.units.push(UnitStatusInfo {
        name: s.into(),
        ..Default::default()
    });
    log_debug!("added from {source}.");
    Ok(())
}

fn context_parse_ntp_services_from_environment(c: &mut Context) -> bool {
    let Some(env) = getenv("SYSTEMD_TIMEDATED_NTP_SERVICES") else {
        return false;
    };
    log_debug!(
        "Using list of ntp services from environment variable $SYSTEMD_TIMEDATED_NTP_SERVICES={env}."
    );

    let mut p = Some(env.as_str());
    loop {
        match extract_first_word(&mut p, Some(":"), ExtractFlags::empty()) {
            Ok(None) => break,
            Err(_) => {
                log_error!("Invalid syntax, ignoring: {env}");
                break;
            }
            Ok(Some(word)) => {
                if let Err(e) = context_add_ntp_service(c, &word, "$SYSTEMD_TIMEDATED_NTP_SERVICES")
                {
                    log_warning_errno!(e, "Failed to add NTP service \"{word}\", ignoring");
                }
            }
        }
    }
    true
}

fn context_parse_ntp_services_from_disk(c: &mut Context) -> Result {
    let flags = ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN;
    let files = conf_files_list_strv(
        Some(".list"),
        None,
        flags,
        &conf_paths("systemd/ntp-units.d"),
    )
    .map_err(|e| log_error_errno!(e, "Failed to enumerate .list files"))?;
    for f in files {
        log_debug!("Reading file '{f}'");
        let mut file = match std::fs::File::open(&f) {
            Ok(file) => BufReader::new(file),
            Err(e) => {
                log_error_errno!(errno_of(&e), "Failed to open {f}, ignoring");
                continue;
            }
        };
        loop {
            let line = match read_stripped_line(&mut file, LONG_LINE_MAX) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(e) => {
                    log_error_errno!(e, "Failed to read {f}, ignoring");
                    break;
                }
            };
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Err(e) = context_add_ntp_service(c, &line, &f) {
                log_warning_errno!(e, "Failed to add NTP service \"{line}\", ignoring");
            }
        }
    }
    Ok(())
}

fn context_ntp_service_is_active(c: &Context) -> bool {
    let is_active = |u: &UnitStatusInfo| {
        u.active_state
            .as_deref()
            .is_some_and(|s| !matches!(s, "inactive" | "failed"))
    };
    c.units.iter().any(is_active)
}

fn context_ntp_service_exists(c: &Context) -> bool {
    c.units.iter().any(UnitStatusInfo::is_loaded)
}

static UNIT_MAP: &[BusPropertiesMap<UnitStatusInfo>] = &[
    bus_property!("LoadState", "s", load_state),
    bus_property!("ActiveState", "s", active_state),
    bus_property!("UnitFileState", "s", unit_file_state),
];

/// Asks the service manager, but only once per message that we deal with.
fn context_update_ntp_status(c: &mut Context, bus: &Bus) -> Result {
    let iteration = c.daemon.event.iteration();
    if c.updated.replace(iteration) == Some(iteration) {
        return Ok(());
    }
    for u in &mut c.units {
        let _context = log_context_push_unit(&u.name);
        (u.load_state, u.unit_file_state, u.active_state) = (None, None, None);
        let path = unit_dbus_path_from_name(&u.name);
        bus_map_all_properties(bus, "org.freedesktop.systemd1", &path, UNIT_MAP, u).map_err(
            |e| {
                log_error_errno_field!(
                    e.errno(),
                    "Failed to get properties: {}",
                    e.bus_error_message()
                )
            },
        )?;
    }
    Ok(())
}

fn match_job_removed(c: &mut Context, m: &Message) -> bool {
    let (_, path, _, _): (u32, ObjectPath, &str, &str) = match m.read_args() {
        Ok(args) => args,
        Err(e) => {
            bus_log_parse_error(e);
            return false;
        }
    };
    for u in &mut c.units {
        if u.path.as_deref() == Some(path.as_str()) {
            u.path = None;
        }
    }
    if c.units.iter().any(|u| u.path.is_some()) {
        return false;
    }

    c.slot_job_removed = None;
    if let Some(bus) = m.bus() {
        bus_emit_properties_changed(c, &bus, PATH, INTERFACE, &["NTP"]);
    }
    for call in std::mem::take(&mut c.set_ntp_calls) {
        if let Err(e) = call.reply_method_return(&()) {
            log_debug_errno!(e, "Failed to reply to SetNTP method call, ignoring");
        }
    }
    false
}

fn unit_start_or_stop(u: &mut UnitStatusInfo, bus: &Bus, start: bool) -> BusResult {
    let _context = log_context_push_unit(&u.name);
    let (method, what) = if start {
        ("StartUnit", "Starting")
    } else {
        ("StopUnit", "Stopping")
    };
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, method, &(u.name.as_str(), "replace"))
        .inspect_err(|e| {
            log_warning_errno!(e.errno(), "{what} unit");
        })?;
    log_debug!("{what} unit.");
    let path: ObjectPath = reply.read().map_err(bus_log_parse_error)?;
    u.path = Some(path.as_str().into());
    Ok(())
}

fn unit_enable_or_disable(u: &UnitStatusInfo, bus: &Bus, enable: bool) -> BusResult {
    let _context = log_context_push_unit(&u.name);

    if (u.unit_file_state.as_deref() == Some("enabled")) == enable {
        log_debug!("already {}d.", if enable { "enable" } else { "disable" });
        return Ok(());
    }
    log_info!("{} unit.", if enable { "Enabling" } else { "Disabling" });

    let names = vec![u.name.as_str()];
    if enable {
        bus_call_method(
            bus,
            &BUS_SYSTEMD_MGR,
            "EnableUnitFiles",
            &(names, false, true),
        )?;
    } else {
        bus_call_method(bus, &BUS_SYSTEMD_MGR, "DisableUnitFiles", &(names, false))?;
    }
    Ok(bus_service_manager_reload(bus)?)
}

// Time zone and hardware clock

fn context_read_data(c: &mut Context) {
    c.zone = get_timezone()
        .map_err(|e| {
            if e == Errno::EINVAL {
                log_warning!(
                    "/etc/localtime should be a symbolic link to a time zone data file in {ZONEINFO_DIR}/."
                );
            } else {
                log_warning_errno!(e, "Failed to get target of /etc/localtime");
            }
        })
        .ok();
    c.local_rtc = clock_is_localtime(None).unwrap_or(false);
}

fn unlink(path: &str) -> Result {
    match nix::unistd::unlink(path) {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

fn context_write_data_timezone(c: &Context) -> Result {
    let zone = c.zone.as_deref().unwrap_or("");
    // Without the file, no link is the way to say UTC.
    const UTC: &str = const_concat!(ZONEINFO_DIR, "/UTC");
    let source = if matches!(zone, "" | "UTC") {
        if !std::path::Path::new(UTC).exists() {
            return unlink(etc_localtime());
        }
        UTC.to_owned()
    } else {
        format!("{ZONEINFO_DIR}/{zone}")
    };
    // Not next to it: ICU and others do not understand "zoneinfo/UTC".
    let relative =
        secure_getenv("SYSTEMD_ETC_LOCALTIME").is_none() && !ZONEINFO_DIR.starts_with("/etc/");
    let flags = if relative {
        SymlinkFlags::MAKE_RELATIVE
    } else {
        SymlinkFlags::empty()
    };
    symlinkat_atomic_full(&source, AT_FDCWD, etc_localtime(), flags)
}

fn etc_adjtime() -> String {
    secure_getenv("SYSTEMD_ETC_ADJTIME").unwrap_or_else(|| "/etc/adjtime".into())
}

const NULL_ADJTIME_UTC: &[u8] = b"0.0 0 0\n0\nUTC\n";
const NULL_ADJTIME_LOCAL: &[u8] = b"0.0 0 0\n0\nLOCAL\n";

/// Replaces the third line of /etc/adjtime, adding the ones before if they are missing. `None` is a file that says
/// nothing, and need not exist.
fn adjtime_set_local(s: &[u8], local: bool) -> Option<Vec<u8>> {
    let mode: &[u8] = if local { b"LOCAL" } else { b"UTC" };
    let line_end = |from: usize| s[from..].iter().position(|b| *b == b'\n').map(|i| from + i);

    let (start, prepend, rest): (usize, &[u8], &[u8]) = match line_end(0) {
        None => (s.len(), b"\n0\n", b"\n"),
        Some(first) if first + 1 == s.len() => (s.len(), b"0\n", b"\n"),
        Some(first) => match line_end(first + 1) {
            None => (s.len(), b"\n", b"\n"),
            Some(second) => (
                second + 1,
                b"",
                line_end(second + 1).map_or(b"\n", |third| &s[third..]),
            ),
        },
    };
    let w = [&s[..start], prepend, mode, rest].concat();
    (w != NULL_ADJTIME_UTC).then_some(w)
}

fn context_write_data_local_rtc(c: &Context) -> Result {
    let path = etc_adjtime();
    let w = match read_full_file(&path) {
        Err(Errno::ENOENT) if !c.local_rtc => return Ok(()),
        Err(Errno::ENOENT) => NULL_ADJTIME_LOCAL.to_vec(),
        Err(e) => return Err(e),
        Ok(s) => match adjtime_set_local(&s, c.local_rtc) {
            None => return unlink(&path),
            Some(w) => w,
        },
    };
    mac_init()?;
    let w = String::from_utf8(w).ok().ok_or(Errno::EINVAL)?;
    let flags =
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC | WriteStringFileFlags::LABEL;
    write_string_file(&path, &w, flags)
}

fn ntp_synced() -> bool {
    // SAFETY: plain integers, for which zero is a value.
    let mut txc: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes the structure; all zeros asks for the current state.
    let r = unsafe { libc::adjtimex(&raw mut txc) };
    // STA_UNSYNC does not count, it may have been set to keep the kernel from touching the hardware clock.
    r >= 0 && txc.maxerror < 16_000_000
}

// Properties

fn property_get_timezone(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    Ok(reply.append(c.zone.as_deref().unwrap_or(""))?)
}

fn property_get_local_rtc(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    Ok(reply.append(&c.local_rtc)?)
}

fn property_get_time(_: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    Ok(reply.append(&now(libc::CLOCK_REALTIME))?)
}

fn property_get_ntp_sync(_: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    Ok(reply.append(&ntp_synced())?)
}

fn property_get_rtc_time(_: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    let mut t: Usec = 0;
    match hwclock_get() {
        Err(Errno::EBUSY) => log_warning!(
            "/dev/rtc is busy. Is somebody keeping it open continuously? That's not a good idea... Returning a bogus \
             RTC timestamp."
        ),
        Err(Errno::ENOENT) => log_debug!("/dev/rtc not found."),
        Err(Errno::ENODATA) => {
            log_debug!("/dev/rtc has no valid time, power loss probably occurred?")
        }
        Err(e) => {
            return Err(Error::from_errno(
                e,
                format!("Failed to read RTC: {}", strerror(e)),
            ));
        }
        Ok(mut tm) => match mktime_or_timegm_usec(&mut tm, true) {
            Ok(usec) => t = usec,
            Err(e) => {
                log_warning_errno!(e, "Failed to convert RTC time to UNIX time, ignoring");
            }
        },
    }
    Ok(reply.append(&t)?)
}

/// `bus` for the properties that have to ask the service manager.
fn property_bus(c: &Context) -> Result<Bus> {
    c.daemon.bus().ok_or(Errno::ENOTCONN)
}

fn property_get_can_ntp(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    // What the service manager says can be out of date while there are jobs.
    let b = c.slot_job_removed.is_some() || {
        let bus = property_bus(c)?;
        context_update_ntp_status(c, &bus)?;
        context_ntp_service_exists(c)
    };
    Ok(reply.append(&b)?)
}

fn property_get_ntp(c: &mut Context, _: &(), reply: &mut Message) -> BusResult {
    let b = c.slot_job_removed.is_some() || {
        let bus = property_bus(c)?;
        context_update_ntp_status(c, &bus)?;
        context_ntp_service_is_active(c)
    };
    Ok(reply.append(&b)?)
}

// Methods

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// Logs the failure and turns it into the reply.
fn failed(e: Errno, what: &str) -> Error {
    log_error_errno!(e, "{what}");
    Error::from_errno(e, format!("{what}: {}", strerror(e)))
}

/// Returns whether the method may go on. If not the reply comes later.
fn verify(c: &mut Context, m: &Message, action: &str, interactive: bool) -> BusResult<bool> {
    let flags = if interactive {
        PolkitFlags::ALLOW_INTERACTIVE
    } else {
        PolkitFlags::empty()
    };
    Ok(bus_verify_polkit_async_full(c, m, action, &[], None, flags)?.is_some())
}

fn emit_changed(c: &mut Context, m: &Message, name: &str) {
    if let Some(bus) = m.bus() {
        bus_emit_properties_changed(c, &bus, PATH, INTERFACE, &[name]);
    }
}

fn kernel_set_timezone() {
    if let Err(e) = clock_set_timezone() {
        log_debug_errno!(e, "Failed to tell kernel about timezone, ignoring");
    }
}

fn sync_hwclock(time: Usec, utc: bool) {
    match localtime_or_gmtime_usec(time, utc) {
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to convert system time to calendar time, ignoring"
            );
        }
        Ok(tm) => {
            if let Err(e) = hwclock_set(&tm) {
                log_debug_errno!(e, "Failed to sync time to hardware clock, ignoring");
            }
        }
    }
}

fn method_set_timezone(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let (z, interactive): (&str, bool) = m.read_args()?;
    if !timezone_is_valid(z) {
        return Err(invalid_args(format!(
            "Invalid or not installed time zone '{z}'"
        )));
    }
    if c.zone.as_deref() == Some(z) {
        return Ok(m.reply_method_return(&())?);
    }
    if !verify(c, m, "org.freedesktop.timedate1.set-timezone", interactive)? {
        return Ok(());
    }

    // 1. The files
    let old_zone = c.zone.replace(z.into());
    if let Err(e) = context_write_data_timezone(c) {
        c.zone = old_zone;
        return Err(failed(e, "Failed to set time zone"));
    }

    // 2. Our own idea of the time zone, which get_tzname() reads again, and the kernel's
    let _ = get_tzname(false);
    kernel_set_timezone();

    // 3. The hardware clock, if it depends on that
    if c.local_rtc {
        sync_hwclock(now(libc::CLOCK_REALTIME), false);
    }

    let has_dst = has_daylight_saving_time();
    let short = get_tzname(has_dst).unwrap_or_default();
    log_struct!(
        LOG_INFO,
        [
            "MESSAGE_ID" => SD_MESSAGE_TIMEZONE_CHANGE,
            "TIMEZONE" => z,
            "TIMEZONE_SHORTNAME" => short,
            "DAYLIGHT" => i32::from(has_dst),
        ],
        "Changed time zone to '{z}' ({short})."
    );
    emit_changed(c, m, "Timezone");
    Ok(m.reply_method_return(&())?)
}

/// Whether the local time zone has such a time at all, not whether it is in force.
fn has_daylight_saving_time() -> bool {
    unsafe extern "C" {
        fn tzset();
        static daylight: libc::c_int;
    }
    // SAFETY: tzset() sets the variable. We have a single thread.
    unsafe {
        tzset();
        daylight != 0
    }
}

fn clock_settime(t: Usec) -> Result {
    // SAFETY: the kernel only reads the structure.
    Errno::result(unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &timespec_store(t)) })
        .map(drop)
}

/// Sets the system clock to what the hardware clock means now.
fn system_clock_from_hwclock(utc: bool) {
    let mut tm = match hwclock_get() {
        Ok(tm) => tm,
        Err(e) => {
            log_debug_errno!(e, "Failed to get hardware clock, ignoring");
            return;
        }
    };
    match mktime_or_timegm_usec(&mut tm, utc) {
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to convert calendar time to system time, ignoring"
            );
        }
        Ok(t) => {
            // The hardware clock only has seconds.
            let t = t / USEC_PER_SEC * USEC_PER_SEC + now(libc::CLOCK_REALTIME) % USEC_PER_SEC;
            if let Err(e) = clock_settime(t) {
                log_debug_errno!(e, "Failed to update system clock, ignoring");
            }
        }
    }
}

fn method_set_local_rtc(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let (lrtc, fix_system, interactive): (bool, bool, bool) = m.read_args()?;
    if lrtc == c.local_rtc && !fix_system {
        return Ok(m.reply_method_return(&())?);
    }
    if !verify(c, m, "org.freedesktop.timedate1.set-local-rtc", interactive)? {
        return Ok(());
    }

    // 1. The file
    if lrtc != c.local_rtc {
        let old = std::mem::replace(&mut c.local_rtc, lrtc);
        if let Err(e) = context_write_data_local_rtc(c) {
            c.local_rtc = old;
            return Err(failed(
                e,
                &format!(
                    "Failed to set RTC to {}",
                    if lrtc { "local" } else { "UTC" }
                ),
            ));
        }
    }

    // 2. The kernel
    kernel_set_timezone();

    // 3. One clock from the other
    if fix_system {
        system_clock_from_hwclock(!c.local_rtc);
    } else {
        sync_hwclock(now(libc::CLOCK_REALTIME), !c.local_rtc);
    }

    log_info!(
        "RTC configured to {} time.",
        if c.local_rtc { "local" } else { "UTC" }
    );
    emit_changed(c, m, "LocalRTC");
    Ok(m.reply_method_return(&())?)
}

fn method_set_time(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let bus = m.bus().ok_or(Errno::ENOTCONN)?;
    if c.slot_job_removed.is_some() {
        return Err(Error::new(
            BUS_ERROR_AUTOMATIC_TIME_SYNC_ENABLED,
            "Previous request is not finished, refusing.",
        ));
    }
    context_update_ntp_status(c, &bus)
        .map_err(|e| Error::from_errno(e, format!("Failed to update context: {}", strerror(e))))?;
    if context_ntp_service_is_active(c) {
        return Err(Error::new(
            BUS_ERROR_AUTOMATIC_TIME_SYNC_ENABLED,
            "Automatic time synchronization is enabled",
        ));
    }

    // Better than nothing if the message has no time stamp.
    let start = now(libc::CLOCK_MONOTONIC);
    let (utc, relative, interactive): (i64, bool, bool) = m.read_args()?;
    if !relative && utc <= 0 {
        return Err(invalid_args("Invalid absolute time"));
    }
    if relative && utc == 0 {
        return Ok(m.reply_method_return(&())?);
    }
    let time = if relative {
        now(libc::CLOCK_REALTIME)
            .checked_add_signed(utc)
            .ok_or_else(|| invalid_args("Time value overflow"))?
    } else {
        utc as Usec
    };
    if time / USEC_PER_SEC < TIME_EPOCH {
        return Err(invalid_args(
            "Requested to set the clock to time before build time, refusing.",
        ));
    }

    if !verify(c, m, "org.freedesktop.timedate1.set-time", interactive)? {
        return Ok(());
    }

    // It may have taken the user a while to authenticate.
    let start = m.monotonic_usec().unwrap_or(start);
    let time = time + now(libc::CLOCK_MONOTONIC).saturating_sub(start);
    clock_settime(time).map_err(|e| failed(e, "Failed to set local time"))?;
    sync_hwclock(time, !c.local_rtc);

    log_struct!(
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_TIME_CHANGE, "REALTIME" => time],
        "Changed local time to {}",
        format_timestamp(time).as_deref().unwrap_or("(null)")
    );
    Ok(m.reply_method_return(&())?)
}

/// Enables and starts the first service that works, and turns off the others. Returns its name. It is an error if the
/// last one could not be started or stopped.
fn enable_ntp(units: &mut [UnitStatusInfo], bus: &Bus) -> BusResult<Option<String>> {
    let mut selected: Option<String> = None;
    let mut r = Ok(());
    for u in units.iter_mut().filter(|u| u.is_loaded()) {
        let _context = log_context_push_unit(&u.name);
        let enable = selected.is_none() && unit_enable_or_disable(u, bus, true).is_ok();
        if selected.is_some() {
            let _ = unit_enable_or_disable(u, bus, false);
        }
        r = unit_start_or_stop(u, bus, enable);
        if let Err(e) = &r {
            let (what, state) = if enable {
                ("start", "enable")
            } else {
                ("stop", "disable")
            };
            log_warning_errno!(e.errno(), "Failed to {what} {state}d NTP unit, ignoring");
        }
        if enable {
            selected = Some(u.name.clone());
        }
    }
    r.map(|()| selected)
}

/// Goes on after an error, and returns the last one.
fn disable_ntp(units: &mut [UnitStatusInfo], bus: &Bus) -> BusResult {
    let mut r = Ok(());
    for u in units.iter_mut().filter(|u| u.is_loaded()) {
        if let Err(e) = unit_enable_or_disable(u, bus, false) {
            r = Err(e);
        }
        if let Err(e) = unit_start_or_stop(u, bus, false) {
            r = Err(e);
        }
    }
    r
}

fn method_set_ntp(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let bus = m.bus().ok_or(Errno::ENOTCONN)?;
    let (enable, interactive): (bool, bool) = m.read_args()?;
    context_update_ntp_status(c, &bus)?;
    if !context_ntp_service_exists(c) {
        return Err(Error::new(BUS_ERROR_NO_NTP_SUPPORT, "NTP not supported"));
    }
    if !verify(c, m, "org.freedesktop.timedate1.set-ntp", interactive)? {
        return Ok(());
    }

    // From now on wait for other jobs than those of a previous call.
    for u in &mut c.units {
        u.path = None;
    }
    if c.set_ntp_calls.len() >= SET_NTP_IN_FLIGHT_MAX {
        return Err(Error::from_errno(
            Errno::EAGAIN,
            "Too many calls in flight.",
        ));
    }
    let slot = if c.slot_job_removed.is_none() {
        let rule = "type='signal',sender='org.freedesktop.systemd1',path='/org/freedesktop/systemd1',\
                    interface='org.freedesktop.systemd1.Manager',member='JobRemoved'";
        Some(bus_add_match_async(
            c,
            &bus,
            rule,
            Rc::new(match_job_removed),
            None,
        )?)
    } else {
        None
    };

    if enable {
        let selected = enable_ntp(&mut c.units, &bus)?.ok_or_else(|| {
            log_error_synthetic!(Errno::ENOENT, "No NTP service found to enable.")
        })?;
        log_info!("Set NTP to be enabled ({selected}).");
    } else {
        disable_ntp(&mut c.units, &bus)?;
        log_info!("Set NTP to be disabled.");
    }

    if slot.is_some() {
        c.slot_job_removed = slot;
    }
    c.set_ntp_calls.push(m.clone());
    Ok(())
}

fn method_list_timezones(_: &mut Context, _: &(), m: &Message) -> BusResult {
    let zones = get_timezones().map_err(|e| {
        Error::from_errno(
            e,
            format!("Failed to read list of time zones: {}", strerror(e)),
        )
    })?;
    Ok(m.reply_method_return(&(zones,))?)
}

static TIMEDATE_VTABLE: Vtable<Context, ()> = Vtable::new(
    0,
    &[
        Vtable::property("Timezone", "s", property_get_timezone, EMITS_CHANGE),
        Vtable::property("LocalRTC", "b", property_get_local_rtc, EMITS_CHANGE),
        Vtable::property("CanNTP", "b", property_get_can_ntp, 0),
        Vtable::property("NTP", "b", property_get_ntp, EMITS_CHANGE),
        Vtable::property("NTPSynchronized", "b", property_get_ntp_sync, 0),
        Vtable::property("TimeUSec", "t", property_get_time, 0),
        Vtable::property("RTCTimeUSec", "t", property_get_rtc_time, 0),
        Vtable::method(
            "SetTime",
            &[("x", "usec_utc"), ("b", "relative"), ("b", "interactive")],
            &[],
            method_set_time,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetTimezone",
            &[("s", "timezone"), ("b", "interactive")],
            &[],
            method_set_timezone,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLocalRTC",
            &[
                ("b", "local_rtc"),
                ("b", "fix_system"),
                ("b", "interactive"),
            ],
            &[],
            method_set_local_rtc,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetNTP",
            &[("b", "use_ntp"), ("b", "interactive")],
            &[],
            method_set_ntp,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "ListTimezones",
            &[],
            &[("as", "timezones")],
            method_list_timezones,
            UNPRIVILEGED,
        ),
    ],
);

static BUS_OBJECTS: [BusObjectImplementation<Context, ()>; 2] = [
    BusObjectImplementation {
        vtables: &[&TIMEDATE_VTABLE],
        ..BusObjectImplementation::new(PATH, INTERFACE)
    },
    log_control_object(),
];

fn connect_bus(c: &mut Context) -> Result<Bus> {
    let bus = Bus::open_system()
        .map_err(|e| log_error_errno!(e, "Failed to get system bus connection"))?;
    let objects = c.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &()))?;
    // How long it took until we got a message matters for setting the time.
    bus.negotiate_timestamp(true);
    bus_attach_event(c, &bus, 0)
        .and_then(|()| bus_set_exit_on_disconnect(c, &bus))
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(c, &bus, INTERFACE, 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))?;
    Ok(bus)
}

fn context_check_idle(c: &mut Context) -> bool {
    c.daemon.bus_event.polkit_registry.is_empty()
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-timedated"],
    "Manage the system clock and timezone and NTP enablement.",
    &["systemd-timedated.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };

    let mut daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    daemon.set_watchdog();
    let mut c = Context {
        daemon,
        zone: None,
        local_rtc: false,
        updated: None,
        set_ntp_calls: Vec::new(),
        slot_job_removed: None,
        units: Vec::new(),
    };
    set_signal_exit(&mut c)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGINT/SIGTERM handlers"))?;

    let bus = connect_bus(&mut c)?;
    context_read_data(&mut c);
    if !context_parse_ntp_services_from_environment(&mut c) {
        context_parse_ntp_services_from_disk(&mut c)?;
    }

    if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
    bus_event_loop_with_idle(
        &mut c,
        &bus,
        INTERFACE,
        DEFAULT_EXIT_USEC,
        context_check_idle,
    )
    .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files of TEST-45-TIMEDATE.
    #[test]
    fn adjtime() {
        let set = |s: &str, local| {
            adjtime_set_local(s.as_bytes(), local)
                .map(|w| String::from_utf8(w).expect("no other bytes were added"))
        };
        for s in [
            "0.0 0 0\n0\nLOCAL\n",
            "0.0 0 0\n0\nUTC",
            "0.0 0 0\n",
            "0.0 0 0",
            "0.0 0 0\n0\n",
            "0.0 0 0\n0",
            "0.0 0 0\n0\nFOO\n",
        ] {
            assert_eq!(set(s, false), None, "{s:?}");
            assert_eq!(
                set(s, true).as_deref(),
                Some("0.0 0 0\n0\nLOCAL\n"),
                "{s:?}"
            );
        }
        assert_eq!(
            set("0.1 123 0\n0\nLOCAL\n", false).as_deref(),
            Some("0.1 123 0\n0\nUTC\n")
        );
        let four_lines = "0.0 0 0\n0\nLOCAL\nsomethingelse\n";
        assert_eq!(
            set(four_lines, false).as_deref(),
            Some("0.0 0 0\n0\nUTC\nsomethingelse\n")
        );
        assert_eq!(set(four_lines, true).as_deref(), Some(four_lines));
    }
}
