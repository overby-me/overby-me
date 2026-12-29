//! timedatectl: `src/timedate/timedatectl.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::{CStr, OsString};
use std::io::Write;
use std::net::IpAddr;
use std::process::ExitCode;

use sd_basic::ansi_color::terminal_is_dumb;
use sd_basic::constants::DAEMON_RELOAD_TIMEOUT_SEC;
use sd_basic::parse_util::{parse_boolean, parse_ifindex};
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::terminal_util::ANSI_HOME_CLEAR;
use sd_basic::time::{
    USEC_INFINITY, Usec, format_timespan, format_timestamp, localtime_or_gmtime_usec, now,
    parse_timestamp,
};
use sd_basic::{
    Errno, Result, log_error, log_error_errno, log_error_errno_field, log_warning,
    log_warning_errno,
};
use sd_bus::bus_type::SD_BUS_TYPE_STRUCT;
use sd_bus::bus_util::bus_error_is_unknown_service;
use sd_bus::{Bus, Error, Message, ObjectPath, Processed, RuntimeScope};
use sd_bus_shared::bus_locator::{
    BUS_NETWORK_MGR, BUS_TIMEDATE, bus_call_method, bus_message_new_method_call,
};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_print_properties::{
    BusPrintPropertyFlags, Property, bus_print_all_properties,
};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport_or_exit, bus_log_connect_error, bus_log_create_error,
    bus_log_parse_error, bus_maybe_exit_on_disconnect, is_disconnected,
};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, MACHINE, NO_ASK_PASSWORD, NO_PAGER, Opt, VERSION, option,
    option_long, option_short,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg, verb_group,
    verb_noarg,
};
use sd_varlink::json::FormatFlags;

struct Context {
    bus: Option<Bus>,
    pager_flags: PagerFlags,
    ask_password: bool,
    transport: BusTransport,
    host: Option<String>,
    adjust_system_clock: bool,
    monitor: bool,
    property: Option<Vec<String>>,
    print_flags: BusPrintPropertyFlags,
}

impl Context {
    #[expect(clippy::expect_used, reason = "an assertion in C, too")]
    fn bus(&self) -> &Bus {
        self.bus.as_ref().expect("connected before any verb runs")
    }

    fn open_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["timedatectl"],
            abstract_: "Query or change system time and date settings.",
            man_pages: &["timedatectl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb_default_noarg(verb_status, "status", "Show current time settings"),
        verb_noarg(verb_show, "show", "Show properties of systemd-timedated"),
        verb(
            verb_set_time,
            "set-time",
            &["TIME"],
            2,
            2,
            NO_FLAGS,
            "Set system time",
        ),
        verb(
            verb_set_timezone,
            "set-timezone",
            &["ZONE"],
            2,
            2,
            NO_FLAGS,
            "Set system time zone",
        ),
        verb_noarg(
            verb_list_timezones,
            "list-timezones",
            "Show known time zones",
        ),
        verb(
            verb_set_local_rtc,
            "set-local-rtc",
            &["BOOL"],
            2,
            2,
            NO_FLAGS,
            "Control whether RTC is in local time",
        ),
        verb(
            verb_set_ntp,
            "set-ntp",
            &["BOOL"],
            2,
            2,
            NO_FLAGS,
            "Enable or disable network time synchronization",
        ),
        verb_group("systemd-timesyncd Commands"),
        verb_noarg(
            verb_timesync_status,
            "timesync-status",
            "Show status of systemd-timesyncd",
        ),
        verb_noarg(
            verb_show_timesync,
            "show-timesync",
            "Show properties of systemd-timesyncd",
        ),
        verb(
            verb_ntp_servers,
            "ntp-servers",
            &["INTERFACE SERVER…"],
            3,
            VERB_ANY,
            NO_FLAGS,
            "Set the interface specific NTP servers",
        ),
        verb(
            verb_revert,
            "revert",
            &["INTERFACE"],
            2,
            2,
            NO_FLAGS,
            "Revert the interface specific NTP servers",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_ASK_PASSWORD,
    HOST,
    MACHINE,
    option_long(
        "adjust-system-clock",
        "",
        "Adjust system clock when changing local RTC mode",
    ),
    option_long("monitor", "", "Monitor status of systemd-timesyncd"),
    option("p", "property", "NAME", "Show only properties by this name"),
    option_short("P", "NAME", "Equivalent to --value --property=NAME"),
    option_long("value", "", "When showing properties, only print the value"),
    option("a", "all", "", "Show all properties, including empty ones"),
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

/// Cells that are too long lose their end, not their middle.
fn status_table() -> Table {
    let mut table = Table::new_vertical();
    for column in 0..2 {
        if let Some(cell) = table.cell(0, column) {
            *cell = cell.clone().ellipsize_percent(100);
        }
    }
    table
}

fn timestamp_is_set(t: Usec) -> bool {
    t > 0 && t != USEC_INFINITY
}

// timedated

#[derive(Default)]
struct StatusInfo {
    time: Usec,
    timezone: Option<String>,
    rtc_time: Usec,
    rtc_local: bool,
    ntp_capable: bool,
    ntp_active: bool,
    ntp_synced: bool,
}

fn strftime(format: &CStr, tm: &libc::tm) -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is as large as said.
    let n = unsafe {
        libc::strftime(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            format.as_ptr(),
            tm,
        )
    };
    (n > 0).then(|| String::from_utf8_lossy(&buffer[..n]).into_owned())
}

/// `what` is for the message if that fails.
fn format_time(t: Usec, utc: bool, format: &CStr, what: &str) -> String {
    let text = timestamp_is_set(t)
        .then(|| localtime_or_gmtime_usec(t, utc))
        .and_then(|tm| match tm {
            Ok(tm) => strftime(format, &tm),
            Err(e) => {
                log_warning_errno!(e, "Failed to {what}, ignoring");
                None
            }
        });
    text.unwrap_or_else(|| "n/a".into())
}

/// Sets `$TZ`, or unsets it. We have a single thread, so nobody else reads the environment.
fn set_timezone(tz: Option<OsString>) {
    unsafe extern "C" {
        fn tzset();
    }
    match tz {
        // SAFETY: see above.
        Some(tz) => unsafe { std::env::set_var("TZ", tz) },
        // SAFETY: see above.
        None => unsafe { std::env::remove_var("TZ") },
    }
    // SAFETY: see above.
    unsafe { tzset() };
}

fn print_status_info(c: &Context, i: &StatusInfo) -> Result {
    let mut table = status_table();

    // Local time is that of the other machine.
    let old_timezone = std::env::var_os("TZ");
    set_timezone(Some(i.timezone.as_deref().unwrap_or("UTC").into()));

    let t = if timestamp_is_set(i.time) {
        i.time
    } else if matches!(c.transport, BusTransport::Local | BusTransport::Machine) {
        now(libc::CLOCK_REALTIME)
    } else {
        log_warning!("Could not get time from timedated and not operating locally, ignoring.");
        USEC_INFINITY
    };

    let local = format_time(
        t,
        false,
        c"%a %Y-%m-%d %H:%M:%S %Z",
        "convert system time to local time",
    );
    let universal = format_time(
        t,
        true,
        c"%a %Y-%m-%d %H:%M:%S UTC",
        "convert system time to universal time",
    );
    let rtc = format_time(
        i.rtc_time,
        true,
        c"%a %Y-%m-%d %H:%M:%S",
        "convert RTC time to universal time",
    );
    let offset = format_time(t, false, c"%Z, %z", "determine timezone from system time");
    set_timezone(old_timezone);

    let ntp = match (i.ntp_capable, i.ntp_active) {
        (true, true) => "active",
        (true, false) => "inactive",
        (false, _) => "n/a",
    };
    table.add_many([
        Cell::field("Local time"),
        Cell::string(local),
        Cell::field("Universal time"),
        Cell::string(universal),
        Cell::field("RTC time"),
        Cell::string(rtc),
        Cell::field("Time zone"),
        Cell::string(format!(
            "{} ({offset})",
            i.timezone.as_deref().unwrap_or("n/a")
        )),
        Cell::field("System clock synchronized"),
        Cell::boolean(i.ntp_synced),
        Cell::field("NTP service"),
        Cell::string(ntp),
        Cell::field("RTC in local TZ"),
        Cell::boolean(i.rtc_local),
    ]);
    table.print_or_warn()?;

    if i.rtc_local {
        let _ = sd_basic::stdio::stdout().flush();
        log_warning!(
            " \nWarning: The system is configured to read the RTC time in the local time zone.\n         This mode \
             cannot be fully supported. It will create various problems\n         with time zone changes and daylight \
             saving time adjustments. The RTC\n         time is never updated, it relies on external facilities to \
             maintain it.\n         If at all possible, use RTC in UTC by calling\n         'timedatectl \
             set-local-rtc 0'.\n"
        );
    }
    Ok(())
}

static STATUS_MAP: &[BusPropertiesMap<StatusInfo>] = &[
    bus_property!("Timezone", "s", timezone),
    bus_property!("LocalRTC", "b", rtc_local),
    bus_property!("NTP", "b", ntp_active),
    bus_property!("CanNTP", "b", ntp_capable),
    bus_property!("NTPSynchronized", "b", ntp_synced),
    bus_property!("TimeUSec", "t", time),
    bus_property!("RTCTimeUSec", "t", rtc_time),
];

fn verb_status(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let mut info = StatusInfo::default();
    let (name, path) = ("org.freedesktop.timedate1", "/org/freedesktop/timedate1");
    bus_map_all_properties(c.bus(), name, path, STATUS_MAP, &mut info).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to query server: {}",
            e.bus_error_message()
        )
    })?;
    print_status_info(c, &info)?;
    Ok(0)
}

fn verb_show(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let (name, path) = ("org.freedesktop.timedate1", "/org/freedesktop/timedate1");
    bus_print_all_properties(
        c.bus(),
        name,
        path,
        None,
        c.property.as_deref(),
        c.print_flags,
    )
    .map_err(|e| bus_log_parse_error(e.errno()))?;
    Ok(0)
}

/// The error of a call: "Failed to do something: ...".
fn failed(what: &str) -> impl Fn(Error) -> Errno {
    move |e| log_error_errno_field!(e.errno(), "Failed to {what}: {}", e.bus_error_message())
}

fn verb_set_time(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let t = parse_timestamp(&args[1])
        .map_err(|e| log_error_errno!(e, "Failed to parse time specification '{}'", args[1]))?;
    bus_call_method(
        c.bus(),
        &BUS_TIMEDATE,
        "SetTime",
        &(t as i64, false, c.ask_password),
    )
    .map_err(failed("set time"))?;
    Ok(0)
}

fn verb_set_timezone(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    bus_call_method(
        c.bus(),
        &BUS_TIMEDATE,
        "SetTimezone",
        &(args[1].as_str(), c.ask_password),
    )
    .map_err(failed("set time zone"))?;
    Ok(0)
}

fn verb_list_timezones(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let reply = bus_call_method(c.bus(), &BUS_TIMEDATE, "ListTimezones", &())
        .map_err(failed("request list of time zones"))?;
    let zones = reply.read_strv().map_err(bus_log_parse_error)?;
    pager_open(c.pager_flags);
    for zone in zones {
        println!("{zone}");
    }
    Ok(0)
}

fn verb_set_local_rtc(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let b = parse_boolean(&args[1])
        .map_err(|e| log_error_errno!(e, "Failed to parse local RTC setting '{}'", args[1]))?;
    if b {
        log_warning!(
            "Warning: The system is now being configured to read the RTC time in the local time zone\n         This \
             mode cannot be fully supported. It will create various problems\n         with time zone changes and \
             daylight saving time adjustments. The RTC\n         time is never updated, it relies on external \
             facilities to maintain it.\n         If at all possible, use RTC in UTC"
        );
    }
    bus_call_method(
        c.bus(),
        &BUS_TIMEDATE,
        "SetLocalRTC",
        &(b, c.adjust_system_clock, c.ask_password),
    )
    .map_err(failed("set local RTC"))?;
    Ok(0)
}

fn verb_set_ntp(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let b = parse_boolean(&args[1])
        .map_err(|e| log_error_errno!(e, "Failed to parse NTP setting '{}'", args[1]))?;
    let mut m = bus_message_new_method_call(c.bus(), &BUS_TIMEDATE, "SetNTP")
        .map_err(bus_log_create_error)?;
    m.append_args(&(b, c.ask_password))
        .map_err(bus_log_create_error)?;
    // This includes a reload of the service manager.
    c.bus()
        .call(m, DAEMON_RELOAD_TIMEOUT_SEC)
        .map_err(failed("set ntp"))?;
    Ok(0)
}

// timesyncd

#[derive(Default)]
struct NtpStatusInfo {
    server_name: Option<String>,
    server_address: Option<String>,
    poll_interval: Usec,
    poll_max: Usec,
    poll_min: Usec,
    root_distance_max: Usec,

    leap: u32,
    version: u32,
    mode: u32,
    stratum: u32,
    precision: i32,
    root_delay: Usec,
    root_dispersion: Usec,
    reference: [u8; 4],
    origin: Usec,
    recv: Usec,
    trans: Usec,
    dest: Usec,

    spike: bool,
    packet_count: u64,
    jitter: Usec,
    freq: i64,
}

impl NtpStatusInfo {
    /// The name of a kind of clock for primary servers, else an address or hash.
    fn reference(&self, is_name: bool) -> String {
        if is_name {
            let n = self.reference.iter().position(|b| *b == 0).unwrap_or(4);
            String::from_utf8_lossy(&self.reference[..n]).into_owned()
        } else {
            format!("{:X}", u32::from_be_bytes(self.reference))
        }
    }
}

fn ntp_leap_to_string(leap: u32) -> Option<&'static str> {
    Some(match leap {
        0 => "normal",
        1 => "last minute of the day has 61 seconds",
        2 => "last minute of the day has 59 seconds",
        3 => "not synchronized",
        _ => return None,
    })
}

/// The accuracy of the clock is a power of two, in seconds.
fn precision_to_usec(precision: i32) -> Usec {
    ((f64::from(precision).exp2() * 1e9) as u64).div_ceil(1000)
}

/// The kernel counts in units of 2^-16 ppm. printf() knows the decimal separator of the locale.
#[expect(clippy::cast_precision_loss, reason = "three decimals are shown")]
fn format_frequency(freq: i64) -> String {
    let mut buffer = [0u8; 64];
    // SAFETY: the buffer is as large as said, and the argument is what the format asks for.
    let n = unsafe {
        libc::snprintf(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            c"%+.3f".as_ptr(),
            freq as f64 / 65536.0,
        )
    };
    String::from_utf8_lossy(&buffer[..n.clamp(0, 63) as usize]).into_owned()
}

fn print_ntp_status_info(i: &NtpStatusInfo) -> Result {
    let na = |s: &Option<String>| s.as_deref().unwrap_or("n/a").to_owned();
    let span = |t| format_timespan(t, 0);

    let mut table = status_table();
    table.add_many([
        Cell::field("Server"),
        Cell::string(format!(
            "{} ({})",
            na(&i.server_address),
            na(&i.server_name)
        )),
        Cell::field("Poll interval"),
        Cell::string(format!(
            "{} (min: {}; max {})",
            span(i.poll_interval),
            span(i.poll_min),
            span(i.poll_max)
        )),
    ]);
    if i.packet_count == 0 {
        table.add_many([Cell::field("Packet count"), Cell::string("0")]);
        return table.print_or_warn();
    }
    if i.dest < i.origin || i.trans < i.recv || i.dest - i.origin < i.trans - i.recv {
        log_error!("Invalid NTP response");
        return table.print_or_warn();
    }

    // As in RFC 5905: how long the packets were under way, and how far the clocks are apart.
    let delay = (i.dest - i.origin) - (i.trans - i.recv);
    let (t14, t23) = (i.origin + i.dest, i.recv + i.trans);
    let offset = t23.abs_diff(t14) / 2;
    let root_distance = i.root_delay / 2 + i.root_dispersion;

    table.add_many([
        Cell::field("Leap"),
        Cell::opt_string(ntp_leap_to_string(i.leap)),
        Cell::field("Version"),
        Cell::uint(i.version),
        Cell::field("Stratum"),
        Cell::uint(i.stratum),
        Cell::field("Reference"),
        Cell::string(i.reference(i.stratum <= 1)),
        Cell::field("Precision"),
        Cell::string(format!(
            "{} ({})",
            span(precision_to_usec(i.precision)),
            i.precision
        )),
        Cell::field("Root distance"),
        Cell::string(format!(
            "{} (max: {})",
            span(root_distance),
            span(i.root_distance_max)
        )),
        Cell::field("Offset"),
        Cell::string(format!(
            "{}{}",
            if t14 < t23 { "+" } else { "-" },
            span(offset)
        )),
        Cell::field("Delay"),
        Cell::string(span(delay)),
        Cell::field("Jitter"),
        Cell::string(span(i.jitter)),
        Cell::field("Packet count"),
        Cell::uint(i.packet_count),
    ]);
    if !i.spike {
        table.add_many([
            Cell::field("Frequency"),
            Cell::string(format!("{}ppm", format_frequency(i.freq))),
        ]);
    }
    table.print_or_warn()
}

fn map_server_address(p: &mut Option<String>, _: &str, m: &Message) -> Result {
    let (family, address): (i32, Vec<u8>) = m.read()?;
    if address.is_empty() && family == libc::AF_UNSPEC {
        *p = None;
        return Ok(());
    }
    let ip: Option<IpAddr> = match family {
        libc::AF_INET => <[u8; 4]>::try_from(address).ok().map(Into::into),
        libc::AF_INET6 => <[u8; 16]>::try_from(address).ok().map(Into::into),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown address family {family}"
            ));
        }
    };
    let ip = ip.ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Invalid address size"))?;
    *p = Some(ip.to_string());
    Ok(())
}

fn map_ntp_message(p: &mut NtpStatusInfo, _: &str, m: &Message) -> Result {
    if !m.enter_container(SD_BUS_TYPE_STRUCT, Some("uuuuittayttttbtt"))? {
        return Err(Errno::ENXIO);
    }
    (
        p.leap,
        p.version,
        p.mode,
        p.stratum,
        p.precision,
        p.root_delay,
        p.root_dispersion,
    ) = m.read_args()?;
    let reference: Vec<u8> = m.read()?;
    (
        p.origin,
        p.recv,
        p.trans,
        p.dest,
        p.spike,
        p.packet_count,
        p.jitter,
    ) = m.read_args()?;
    m.exit_container()?;
    p.reference = reference.try_into().ok().ok_or(Errno::EINVAL)?;
    Ok(())
}

static TIMESYNC_MAP: &[BusPropertiesMap<NtpStatusInfo>] = &[
    bus_property!("ServerName", "s", server_name),
    bus_property!("ServerAddress", "(iay)", server_address, map_server_address),
    bus_property!("PollIntervalUSec", "t", poll_interval),
    bus_property!("PollIntervalMinUSec", "t", poll_min),
    bus_property!("PollIntervalMaxUSec", "t", poll_max),
    bus_property!("RootDistanceMaxUSec", "t", root_distance_max),
    bus_property!("NTPMessage", "(uuuuittayttttbtt)", => map_ntp_message),
    bus_property!("Frequency", "x", freq),
];

/// `otherwise` is for errors other than that the service is not there.
fn timesyncd_failed(e: &Error, otherwise: impl FnOnce() -> Errno) -> Errno {
    if bus_error_is_unknown_service(e) {
        return log_error_errno_field!(
            e.errno(),
            "Command requires systemd-timesyncd.service, but it is not available: {}",
            e.bus_error_message()
        );
    }
    otherwise()
}

fn show_timesync_status_once(c: &Context) -> Result {
    let mut info = NtpStatusInfo::default();
    let (name, path) = ("org.freedesktop.timesync1", "/org/freedesktop/timesync1");
    bus_map_all_properties(c.bus(), name, path, TIMESYNC_MAP, &mut info)
        .map_err(|e| timesyncd_failed(&e, || failed("query server")(e.clone())))?;
    if c.monitor && !terminal_is_dumb() {
        print!("{ANSI_HOME_CLEAR}");
    }
    let _ = print_ntp_status_info(&info);
    let _ = sd_basic::stdio::stdout().flush();
    Ok(())
}

fn on_properties_changed(c: &Context, m: &Message) {
    match m.read::<&str>() {
        Err(e) => drop(bus_log_parse_error(e)),
        Ok("org.freedesktop.timesync1.Manager") => drop(show_timesync_status_once(c)),
        Ok(_) => (),
    }
}

fn verb_timesync_status(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    show_timesync_status_once(c)?;
    if !c.monitor {
        return Ok(0);
    }

    let bus = c.bus();
    let rule = "type='signal',sender='org.freedesktop.timesync1',path='/org/freedesktop/timesync1',\
                interface='org.freedesktop.DBus.Properties',member='PropertiesChanged'";
    bus.add_match(rule).map_err(|e| {
        log_error_errno!(
            e.errno(),
            "Failed to request match for PropertiesChanged signal"
        )
    })?;
    loop {
        let r = bus.process().and_then(|step| match step {
            Processed::Idle => bus.wait(USEC_INFINITY).map(|_| None),
            Processed::Progress => Ok(None),
            Processed::Message(m) => Ok(Some(m)),
        });
        match r.map_err(|e| log_error_errno!(e, "Failed to run event loop"))? {
            Some(m) if is_disconnected(&m) => bus_maybe_exit_on_disconnect(bus),
            Some(m)
                if m.is_signal(
                    Some("org.freedesktop.DBus.Properties"),
                    Some("PropertiesChanged"),
                ) =>
            {
                on_properties_changed(c, &m);
            }
            _ => (),
        }
    }
}

fn print_timesync_property(property: &Property, m: &Message) -> Result<bool> {
    if property.type_ != SD_BUS_TYPE_STRUCT {
        return Ok(false);
    }
    match property.name {
        "NTPMessage" => {
            let mut i = NtpStatusInfo::default();
            map_ntp_message(&mut i, property.name, m)?;
            if i.packet_count == 0 {
                return Ok(true);
            }
            let time = |t| format_timestamp(t).unwrap_or_else(|| "(null)".into());
            println!(
                "{}{{ Leap={}, Version={}, Mode={}, Stratum={}, Precision={}, RootDelay={}, RootDispersion={}, \
                 Reference={}, OriginateTimestamp={}, ReceiveTimestamp={}, TransmitTimestamp={}, \
                 DestinationTimestamp={}, Ignored={}, PacketCount={}, Jitter={} }}",
                property.prefix(),
                i.leap,
                i.version,
                i.mode,
                i.stratum,
                i.precision,
                format_timespan(i.root_delay, 0),
                format_timespan(i.root_dispersion, 0),
                i.reference(i.stratum == 1),
                time(i.origin),
                time(i.recv),
                time(i.trans),
                time(i.dest),
                if i.spike { "yes" } else { "no" },
                i.packet_count,
                format_timespan(i.jitter, 0)
            );
            Ok(true)
        }
        "ServerAddress" => {
            let mut address = None;
            map_server_address(&mut address, property.name, m)?;
            property.print_opt(address.as_deref());
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn verb_show_timesync(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let (name, path) = ("org.freedesktop.timesync1", "/org/freedesktop/timesync1");
    let mut print = print_timesync_property;
    bus_print_all_properties(
        c.bus(),
        name,
        path,
        Some(&mut print),
        c.property.as_deref(),
        c.print_flags,
    )
    .map_err(|e| timesyncd_failed(&e, || bus_log_parse_error(e.errno())))?;
    Ok(0)
}

fn parse_ifindex_bus(bus: &Bus, s: &str) -> Result<i32> {
    if let Ok(ifindex) = parse_ifindex(s) {
        return Ok(ifindex);
    }
    let reply = bus_call_method(bus, &BUS_NETWORK_MGR, "GetLinkByName", &(s,))
        .map_err(failed(&format!("get ifindex of interfaces {s}")))?;
    let (ifindex, _): (i32, ObjectPath) = reply.read_args().map_err(bus_log_create_error)?;
    Ok(ifindex)
}

fn verb_ntp_servers(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let ifindex = parse_ifindex_bus(c.bus(), &args[1])?;
    c.open_agent();
    bus_call_method(
        c.bus(),
        &BUS_NETWORK_MGR,
        "SetLinkNTP",
        &(ifindex, args[2..].to_vec()),
    )
    .map_err(failed("set NTP servers"))?;
    Ok(0)
}

fn verb_revert(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let ifindex = parse_ifindex_bus(c.bus(), &args[1])?;
    c.open_agent();
    bus_call_method(c.bus(), &BUS_NETWORK_MGR, "RevertLinkNTP", &(ifindex,))
        .map_err(failed("revert interface configuration"))?;
    Ok(0)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context {
        bus: None,
        pager_flags: PagerFlags::empty(),
        ask_password: true,
        transport: BusTransport::Local,
        host: None,
        adjust_system_clock: false,
        monitor: false,
        property: None,
        print_flags: BusPrintPropertyFlags::empty(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(c.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-ask-password" => c.ask_password = false,
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(opts.arg().into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(opts.arg())?);
                c.transport = BusTransport::Machine;
            }
            "adjust-system-clock" => c.adjust_system_clock = true,
            "monitor" => c.monitor = true,
            "property" | "P" => {
                c.property.get_or_insert_default().push(opts.arg().into());
                // Whoever asks for a property wants to know if it is empty.
                c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY;
                if option == "P" {
                    c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE;
                }
            }
            "value" => c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE,
            "all" => c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    Ok(Some((c, opts.args())))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: we have a single thread.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();

    let Some((mut c, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    let bus = bus_connect_transport_or_exit(c.transport, c.host.as_deref(), RuntimeScope::System)
        .map_err(|e| bus_log_connect_error(e, c.transport, RuntimeScope::System))?;
    bus.set_allow_interactive_authorization(c.ask_password);
    c.bus = Some(bus);
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precision() {
        assert_eq!(precision_to_usec(-23), 1);
        assert_eq!(precision_to_usec(-10), 977);
        assert_eq!(precision_to_usec(0), 1_000_000);
    }

    #[test]
    fn reference() {
        let i = NtpStatusInfo {
            reference: *b"GPS\0",
            ..Default::default()
        };
        assert_eq!(i.reference(true), "GPS");
        assert_eq!(i.reference(false), "47505300");
        let i = NtpStatusInfo {
            reference: [0, 1, 2, 0xab],
            ..Default::default()
        };
        assert_eq!(i.reference(false), "102AB");
    }
}
