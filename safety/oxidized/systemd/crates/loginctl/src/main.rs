//! loginctl: `src/login/loginctl.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

mod sysfs_show;

use sd_basic::stdio::stdout;
use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::ansi_color::{ansi_highlight, ansi_normal, colors_enabled, on_tty};
use sd_basic::cgroup_util::cg_is_empty;
use sd_basic::parse_util::safe_atou;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::process_util::pid_get_comm;
use sd_basic::string_util::yes_no;
use sd_basic::terminal_util::columns;
use sd_basic::time::{DualTimestamp, format_timestamp, format_timestamp_relative_monotonic};
use sd_basic::user_util::{UID_INVALID, UserCredsFlags, get_user_creds_uid, uid_is_valid};
use sd_basic::{Errno, Result, log_error, log_error_errno, log_error_errno_field};
use sd_bus::bus_type::{SD_BUS_TYPE_ARRAY, SD_BUS_TYPE_STRUCT};
use sd_bus::names::{SD_BUS_ERROR_UNKNOWN_METHOD, SD_BUS_ERROR_UNKNOWN_OBJECT};
use sd_bus::{Bus, Decode, EncodeArgs, Error, Message, ObjectPath, RuntimeScope};
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, bus_call_method};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_print_properties::{
    BusPrintPropertyFlags, Property, bus_print_all_properties,
};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_procs::unit_show_processes;
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport_or_exit, bus_log_connect_error, bus_log_parse_error,
};
use sd_bus_shared::cgroup_show::{
    cgroup_show_flags, show_cgroup_and_extra, show_cgroup_get_unit_path_and_warn,
};
use sd_bus_shared::parse_argument::{parse_machine_argument, parse_signal_argument};
use sd_journal::logs_show::{journal_browse_prepare, show_journal_by_unit};
use sd_journal::sd_journal::JournalFlags;
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_full_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, LOWERCASE_J, MACHINE, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER,
    Opt, VERSION, option, option_long, option_short,
};
use sd_shared::output_mode::{OutputFlags, OutputMode};
use sd_shared::pager::{PagerFlags, pager_have, pager_open};
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg, verb_group,
    verb_noarg,
};
use sd_varlink::json::FormatFlags;

use crate::sysfs_show::show_sysfs;

const LOGIN: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";

struct Context {
    bus: Option<Bus>,
    property: Option<Vec<String>>,
    print_flags: BusPrintPropertyFlags,
    full: bool,
    pager_flags: PagerFlags,
    legend: bool,
    json_format_flags: FormatFlags,
    kill_whom: Option<String>,
    signal: i32,
    transport: BusTransport,
    host: Option<String>,
    ask_password: bool,
    lines: u32,
    output: OutputMode,
}

impl Context {
    #[expect(clippy::expect_used, reason = "run() connects before it calls a verb")]
    fn bus(&self) -> &Bus {
        self.bus.as_ref().expect("connected before any verb runs")
    }

    fn open_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }

    /// Calls a method of the manager, where `what` is for "Failed to ...: ERROR".
    fn call<T: EncodeArgs>(&self, member: &str, args: &T, what: &str) -> Result<Message> {
        bus_call_method(self.bus(), &BUS_LOGIN_MGR, member, args).map_err(|e| failed(&e, what))
    }

    fn output_flags(&self) -> OutputFlags {
        let mut flags = OutputFlags::empty();
        flags.set(
            OutputFlags::SHOW_ALL,
            self.print_flags.contains(BusPrintPropertyFlags::SHOW_EMPTY),
        );
        flags.set(
            OutputFlags::FULL_WIDTH,
            self.full || !on_tty() || pager_have(),
        );
        flags.set(OutputFlags::COLOR, colors_enabled());
        flags
    }
}

fn failed(e: &Error, what: &str) -> Errno {
    log_error_errno_field!(e.errno(), "{what}: {}", e.bus_error_message())
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["loginctl"],
            abstract_: "Send control commands to or query the login manager.",
            man_pages: &["loginctl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb_group("Session Commands"),
        verb_default_noarg(verb_list_sessions, "list-sessions", "List sessions"),
        verb(
            verb_show_session,
            "session-status",
            &["[ID…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show session status",
        ),
        verb(
            verb_show_session,
            "show-session",
            &["[ID…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show properties of sessions or the manager",
        ),
        verb(
            verb_activate,
            "activate",
            &["[ID]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Activate a session",
        ),
        verb(
            verb_activate,
            "lock-session",
            &["[ID…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Screen lock one or more sessions",
        ),
        verb(
            verb_activate,
            "unlock-session",
            &["[ID…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Screen unlock one or more sessions",
        ),
        verb_noarg(
            verb_lock_sessions,
            "lock-sessions",
            "Screen lock all current sessions",
        ),
        verb_noarg(
            verb_lock_sessions,
            "unlock-sessions",
            "Screen unlock all current sessions",
        ),
        verb(
            verb_activate,
            "terminate-session",
            &["ID…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Terminate one or more sessions",
        ),
        verb(
            verb_kill_session,
            "kill-session",
            &["ID…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Send signal to processes of a session",
        ),
        verb_group("User Commands"),
        verb_noarg(verb_list_users, "list-users", "List users"),
        verb(
            verb_show_user,
            "user-status",
            &["[USER…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show user status",
        ),
        verb(
            verb_show_user,
            "show-user",
            &["[USER…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show properties of users or the manager",
        ),
        verb(
            verb_enable_linger,
            "enable-linger",
            &["[USER…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Enable linger state of one or more users",
        ),
        verb(
            verb_enable_linger,
            "disable-linger",
            &["[USER…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Disable linger state of one or more users",
        ),
        verb(
            verb_terminate_user,
            "terminate-user",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Terminate all sessions of one or more users",
        ),
        verb(
            verb_kill_user,
            "kill-user",
            &["USER…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Send signal to processes of a user",
        ),
        verb_group("Seat Commands"),
        verb_noarg(verb_list_seats, "list-seats", "List seats"),
        verb(
            verb_show_seat,
            "seat-status",
            &["[NAME…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show seat status",
        ),
        verb(
            verb_show_seat,
            "show-seat",
            &["[NAME…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Show properties of seats or the manager",
        ),
        verb(
            verb_attach,
            "attach",
            &["NAME DEVICE…"],
            3,
            VERB_ANY,
            NO_FLAGS,
            "Attach one or more devices to a seat",
        ),
        verb_noarg(
            verb_flush_devices,
            "flush-devices",
            "Flush all device associations",
        ),
        verb(
            verb_terminate_seat,
            "terminate-seat",
            &["NAME…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Terminate all sessions on one or more seats",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    HOST,
    MACHINE,
    option("p", "property", "NAME", "Show only properties by this name"),
    option_short("P", "NAME", "Equivalent to --value --property=NAME"),
    option("a", "all", "", "Show all properties, including empty ones"),
    option_long("value", "", "When showing properties, only print the value"),
    option("l", "full", "", "Do not ellipsize output"),
    option_long("kill-whom", "WHOM", "Whom to send signal to"),
    option("s", "signal", "SIGNAL", "Which signal to send"),
    option("n", "lines", "INTEGER", "Number of journal entries to show"),
    JSON,
    LOWERCASE_J,
    option(
        "o",
        "output",
        "MODE",
        "Change journal output mode (short, short-precise, short-iso, short-iso-precise, short-full, short-monotonic, \
         short-unix, short-delta, json, json-pretty, json-sse, json-seq, cat, verbose, export, with-unit)",
    ),
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

#[derive(Default)]
struct SessionStatusInfo {
    id: Option<String>,
    uid: u32,
    name: Option<String>,
    timestamp: DualTimestamp,
    vtnr: u32,
    seat: Option<String>,
    tty: Option<String>,
    display: Option<String>,
    remote: bool,
    remote_host: Option<String>,
    remote_user: Option<String>,
    service: Option<String>,
    leader: u32,
    type_: Option<String>,
    class: Option<String>,
    state: Option<String>,
    scope: Option<String>,
    desktop: Option<String>,
    idle_hint: bool,
    idle_hint_timestamp: DualTimestamp,
}

#[derive(Default)]
struct UserStatusInfo {
    uid: u32,
    linger: bool,
    name: Option<String>,
    timestamp: DualTimestamp,
    state: Option<String>,
    sessions: Vec<String>,
    display: Option<String>,
    slice: Option<String>,
}

#[derive(Default)]
struct SeatStatusInfo {
    id: Option<String>,
    active_session: Option<String>,
    sessions: Vec<String>,
}

fn list_table_print(c: &Context, table: &mut Table, type_: &str) -> Result<i32> {
    table.set_sort(&[0]);
    table.print_with_pager(c.json_format_flags, c.pager_flags, c.legend)?;
    if c.legend {
        if table.is_empty() {
            println!("No {type_}.");
        } else {
            println!("\n{} {type_} listed.", table.rows() - 1);
        }
    }
    Ok(0)
}

fn non_empty(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

struct SessionRow<'a> {
    id: &'a str,
    uid: u32,
    user: &'a str,
    seat: &'a str,
    leader: u32,
    class: Option<&'a str>,
    tty: Option<&'a str>,
    idle: bool,
    idle_since: u64,
}

fn add_session_row(table: &mut Table, s: &SessionRow) {
    table.add_many([
        Cell::string(s.id),
        Cell::new(CellData::Uid(s.uid)),
        Cell::string(s.user),
        Cell::opt_string(non_empty(s.seat)),
        Cell::new(CellData::Pid(s.leader as i32)),
        Cell::opt_string(s.class),
        Cell::opt_string(s.tty.and_then(non_empty)),
        Cell::boolean(s.idle),
        if s.idle {
            Cell::new(CellData::TimestampRelativeMonotonic(s.idle_since))
        } else {
            Cell::empty()
        },
    ]);
}

fn list_sessions_table_add(table: &mut Table, reply: &Message) -> Result {
    type Row<'a> = (
        &'a str,
        u32,
        &'a str,
        &'a str,
        u32,
        &'a str,
        &'a str,
        bool,
        u64,
        ObjectPath<'a>,
    );
    let rows = reply.read::<Vec<Row>>().map_err(bus_log_parse_error)?;
    for (id, uid, user, seat, leader, class, tty, idle, idle_since, _) in rows {
        let (class, tty) = (Some(class), Some(tty));
        add_session_row(
            table,
            &SessionRow {
                id,
                uid,
                user,
                seat,
                leader,
                class,
                tty,
                idle,
                idle_since,
            },
        );
    }
    Ok(())
}

/// An object that is gone by now is no reason to complain.
fn log_no_properties(e: &Error, what: &str, name: &str) {
    let level = if e.has_name(SD_BUS_ERROR_UNKNOWN_OBJECT) {
        sd_basic::log::LOG_DEBUG
    } else {
        sd_basic::log::LOG_WARNING
    };
    log_full_synthetic!(
        level,
        e.errno(),
        "Failed to get properties of {what} {name}, ignoring: {}",
        e.bus_error_message()
    );
}

/// For a logind without ListSessionsEx().
fn list_sessions_table_add_fallback(table: &mut Table, reply: &Message, bus: &Bus) -> Result {
    static MAP: &[BusPropertiesMap<SessionStatusInfo>] = &[
        bus_property!("Leader", "u", leader),
        bus_property!("Class", "s", class),
        bus_property!("TTY", "s", tty),
        bus_property!("IdleHint", "b", idle_hint),
        bus_property!("IdleSinceHintMonotonic", "t", idle_hint_timestamp.monotonic),
    ];
    let rows = reply
        .read::<Vec<(&str, u32, &str, &str, ObjectPath)>>()
        .map_err(bus_log_parse_error)?;
    for (id, uid, user, seat, object) in rows {
        let mut i = SessionStatusInfo::default();
        if let Err(e) = bus_map_all_properties(bus, LOGIN, &object, MAP, &mut i) {
            log_no_properties(&e, "session", id);
            continue;
        }
        add_session_row(
            table,
            &SessionRow {
                id,
                uid,
                user,
                seat,
                leader: i.leader,
                class: i.class.as_deref(),
                tty: i.tty.as_deref(),
                idle: i.idle_hint,
                idle_since: i.idle_hint_timestamp.monotonic,
            },
        );
    }
    Ok(())
}

fn verb_list_sessions(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.bus();
    let mut use_ex = true;
    let reply = bus_call_method(bus, &BUS_LOGIN_MGR, "ListSessionsEx", &())
        .or_else(|e| {
            if !e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) {
                return Err(e);
            }
            use_ex = false;
            bus_call_method(bus, &BUS_LOGIN_MGR, "ListSessions", &())
        })
        .map_err(|e| failed(&e, "Failed to list sessions"))?;

    let mut table = Table::new(&[
        "session", "uid", "user", "seat", "leader", "class", "tty", "idle", "since",
    ]);
    // These are numbers.
    table.set_align_percent(0, 100);
    table.set_align_percent(1, 100);
    table.set_ersatz_string(TableErsatz::Dash);
    if use_ex {
        list_sessions_table_add(&mut table, &reply)?;
    } else {
        list_sessions_table_add_fallback(&mut table, &reply, bus)?;
    }
    list_table_print(c, &mut table, "sessions")
}

fn show_unit_cgroup(c: &Context, unit: &str, leader: u32, prefix: &str) -> Result {
    let cgroup = show_cgroup_get_unit_path_and_warn(c.bus(), unit)?;
    if cgroup.is_empty() {
        return Ok(());
    }
    let n = columns().saturating_sub(18).max(10) as usize;
    match unit_show_processes(c.bus(), unit, Some(&cgroup), prefix, n, c.output_flags()) {
        // Service managers that do not have GetUnitProcesses() yet.
        Err(e) if e.errno() == Errno::EBADR => {
            if c.transport == BusTransport::Remote
                || (cg_is_empty(&cgroup) != Ok(false) && leader == 0)
            {
                return Ok(());
            }
            let leader = leader as libc::pid_t;
            let extra = if leader > 0 {
                std::slice::from_ref(&leader)
            } else {
                &[]
            };
            let flags = cgroup_show_flags(c.output_flags());
            let _ =
                show_cgroup_and_extra(&mut stdout(), &cgroup, Some(prefix), Some(n), extra, flags);
            Ok(())
        }
        r => r.map_err(|e| failed(&e, "Failed to dump process list")),
    }
}

fn first_of_struct<'a, T: Decode<'a>>(m: &'a Message) -> Result<T> {
    m.read::<(T, ObjectPath)>().map(|(first, _)| first)
}

fn prop_map_first_string(s: &mut Option<String>, _: &str, m: &Message) -> Result {
    *s = Some(first_of_struct::<String>(m)?);
    Ok(())
}

fn prop_map_first_u32(u: &mut u32, _: &str, m: &Message) -> Result {
    *u = first_of_struct(m)?;
    Ok(())
}

fn prop_map_sessions_strv(l: &mut Vec<String>, _: &str, m: &Message) -> Result {
    l.extend(
        m.read::<Vec<(String, ObjectPath)>>()?
            .into_iter()
            .map(|(id, _)| id),
    );
    Ok(())
}

fn mark_session(sessions: &mut [String], target: Option<&str>) {
    if let Some(s) = sessions.iter_mut().find(|s| Some(s.as_str()) == target) {
        s.insert(0, '*');
    }
}

fn strna(s: Option<&str>) -> &str {
    s.unwrap_or("(null)")
}

fn timestamp_text(t: u64) -> String {
    format_timestamp(t).unwrap_or_else(|| "(null)".into())
}

fn timestamp_relative_monotonic_text(t: u64) -> String {
    format_timestamp_relative_monotonic(t).unwrap_or_else(|| "(null)".into())
}

fn status_table(timestamp: Option<&DualTimestamp>) -> Table {
    let mut table = Table::new_vertical();
    table.set_ersatz_string(TableErsatz::Na);
    if let Some(t) = timestamp.filter(|t| t.is_set()) {
        table.add_many([
            Cell::field("Since"),
            Cell::string(format!(
                "{}; {}",
                timestamp_text(t.realtime),
                timestamp_relative_monotonic_text(t.monotonic)
            )),
        ]);
    }
    table
}

fn add_field(table: &mut Table, name: &str, cell: Cell) {
    table.add_many([Cell::field(name), cell]);
}

/// The processes and the log of a unit, aligned with the table before. `field` is the widest one of that.
fn print_unit(c: &Context, unit: &str, leader: u32, field: &str, since: u64) {
    let _ = show_unit_cgroup(c, unit, leader, &" ".repeat(field.len() + 2));
    if c.transport == BusTransport::Local {
        let _ = show_journal_by_unit(
            &mut stdout(),
            unit,
            None,
            c.output,
            0,
            since,
            c.lines,
            c.output_flags() | OutputFlags::BEGIN_NEWLINE,
            JournalFlags::LOCAL_ONLY,
            true,
            &mut false,
        );
    }
}

static SESSION_MAP: &[BusPropertiesMap<SessionStatusInfo>] = &[
    bus_property!("Id", "s", id),
    bus_property!("Name", "s", name),
    bus_property!("TTY", "s", tty),
    bus_property!("Display", "s", display),
    bus_property!("RemoteHost", "s", remote_host),
    bus_property!("RemoteUser", "s", remote_user),
    bus_property!("Service", "s", service),
    bus_property!("Desktop", "s", desktop),
    bus_property!("Type", "s", type_),
    bus_property!("Class", "s", class),
    bus_property!("Scope", "s", scope),
    bus_property!("State", "s", state),
    bus_property!("VTNr", "u", vtnr),
    bus_property!("Leader", "u", leader),
    bus_property!("Remote", "b", remote),
    bus_property!("Timestamp", "t", timestamp.realtime),
    bus_property!("TimestampMonotonic", "t", timestamp.monotonic),
    bus_property!("IdleHint", "b", idle_hint),
    bus_property!("IdleSinceHint", "t", idle_hint_timestamp.realtime),
    bus_property!("IdleSinceHintMonotonic", "t", idle_hint_timestamp.monotonic),
    bus_property!("User", "(uo)", uid, prop_map_first_u32),
    bus_property!("Seat", "(so)", seat, prop_map_first_string),
];

fn print_session_status_info(c: &Context, path: &str) -> Result {
    let mut i = SessionStatusInfo::default();
    bus_map_all_properties(c.bus(), LOGIN, path, SESSION_MAP, &mut i)
        .map_err(|e| failed(&e, "Could not get properties"))?;

    let mut table = status_table(Some(&i.timestamp));
    add_field(&mut table, "State", Cell::opt_string(i.state.as_deref()));
    if i.leader > 0 {
        let name = pid_get_comm(i.leader as libc::pid_t)
            .ok()
            .filter(|n| !n.is_empty());
        let name = name.map(|n| format!(" ({n})")).unwrap_or_default();
        add_field(
            &mut table,
            "Leader",
            Cell::string(format!("{}{name}", i.leader)),
        );
    }
    if let Some(seat) = i.seat.as_deref().and_then(non_empty) {
        let vt = if i.vtnr > 0 {
            format!("; vc{}", i.vtnr)
        } else {
            String::new()
        };
        add_field(&mut table, "Seat", Cell::string(format!("{seat}{vt}")));
    }
    if let Some(tty) = &i.tty {
        add_field(&mut table, "TTY", Cell::string(tty.as_str()));
    } else if let Some(display) = &i.display {
        add_field(&mut table, "Display", Cell::string(display.as_str()));
    }
    let remote = match (&i.remote_user, &i.remote_host) {
        (Some(user), Some(host)) => Cell::string(format!("{user}@{host}")),
        (None, Some(host)) => Cell::string(host.as_str()),
        (Some(user), None) => Cell::string(format!("user {user}")),
        (None, None) => Cell::boolean(i.remote),
    };
    add_field(&mut table, "Remote", remote);
    for (name, value) in [
        ("Service", &i.service),
        ("Type", &i.type_),
        ("Class", &i.class),
        ("Desktop", &i.desktop),
    ] {
        if let Some(value) = value {
            add_field(&mut table, name, Cell::string(value.as_str()));
        }
    }
    let idle = if i.idle_hint && i.idle_hint_timestamp.is_set() {
        Cell::string(format!(
            "{} since {} ({})",
            yes_no(i.idle_hint),
            timestamp_text(i.idle_hint_timestamp.realtime),
            timestamp_relative_monotonic_text(i.idle_hint_timestamp.monotonic)
        ))
    } else {
        Cell::boolean(i.idle_hint)
    };
    add_field(&mut table, "Idle", idle);
    if let Some(scope) = &i.scope {
        table.add_many([
            Cell::field("Unit").minimum_width("Display".len()),
            Cell::string(scope.as_str()),
        ]);
    }

    // Not within the table, where it would make the column wider.
    println!(
        "{}{} - {} ({}){}",
        ansi_highlight(),
        strna(i.id.as_deref()),
        strna(i.name.as_deref()),
        i.uid,
        ansi_normal()
    );
    table.print_or_warn()?;
    if let Some(scope) = &i.scope {
        print_unit(c, scope, i.leader, "Display", i.timestamp.monotonic);
    }
    Ok(())
}

static USER_MAP: &[BusPropertiesMap<UserStatusInfo>] = &[
    bus_property!("Name", "s", name),
    bus_property!("Linger", "b", linger),
    bus_property!("Slice", "s", slice),
    bus_property!("State", "s", state),
    bus_property!("UID", "u", uid),
    bus_property!("Timestamp", "t", timestamp.realtime),
    bus_property!("TimestampMonotonic", "t", timestamp.monotonic),
    bus_property!("Display", "(so)", display, prop_map_first_string),
    bus_property!("Sessions", "a(so)", sessions, prop_map_sessions_strv),
];

fn print_user_status_info(c: &Context, path: &str) -> Result {
    let mut i = UserStatusInfo::default();
    bus_map_all_properties(c.bus(), LOGIN, path, USER_MAP, &mut i)
        .map_err(|e| failed(&e, "Could not get properties"))?;

    let mut table = status_table(Some(&i.timestamp));
    add_field(&mut table, "State", Cell::opt_string(i.state.as_deref()));
    if !i.sessions.is_empty() {
        mark_session(&mut i.sessions, i.display.as_deref());
        add_field(&mut table, "Sessions", Cell::strv_wrapped(i.sessions));
    }
    add_field(&mut table, "Linger", Cell::boolean(i.linger));
    if let Some(slice) = &i.slice {
        table.add_many([
            Cell::field("Unit").minimum_width("Sessions".len()),
            Cell::string(slice.as_str()),
        ]);
    }

    println!(
        "{}{} ({}){}",
        ansi_highlight(),
        strna(i.name.as_deref()),
        i.uid,
        ansi_normal()
    );
    table.print_or_warn()?;
    if let Some(slice) = &i.slice {
        print_unit(c, slice, 0, "Sessions", i.timestamp.monotonic);
    }
    Ok(())
}

static SEAT_MAP: &[BusPropertiesMap<SeatStatusInfo>] = &[
    bus_property!("Id", "s", id),
    bus_property!(
        "ActiveSession",
        "(so)",
        active_session,
        prop_map_first_string
    ),
    bus_property!("Sessions", "a(so)", sessions, prop_map_sessions_strv),
];

fn print_seat_status_info(c: &Context, path: &str) -> Result {
    let mut i = SeatStatusInfo::default();
    bus_map_all_properties(c.bus(), LOGIN, path, SEAT_MAP, &mut i)
        .map_err(|e| failed(&e, "Could not get properties"))?;

    let mut table = status_table(None);
    if !i.sessions.is_empty() {
        mark_session(&mut i.sessions, i.active_session.as_deref());
        add_field(&mut table, "Sessions", Cell::strv_wrapped(i.sessions));
    }
    let local = c.transport == BusTransport::Local;
    if local {
        table.add_many([
            Cell::field("Devices").minimum_width("Sessions".len()),
            Cell::empty(),
        ]);
    }

    println!(
        "{}{}{}",
        ansi_highlight(),
        strna(i.id.as_deref()),
        ansi_normal()
    );
    table.print_or_warn()?;
    if local {
        let n = columns().saturating_sub(21).max(10) as usize;
        let seat = i.id.as_deref().unwrap_or("seat0");
        let _ = show_sysfs(seat, &" ".repeat("Sessions:".len()), n, c.output_flags());
    }
    Ok(())
}

fn print_property(p: &Property, m: &Message) -> Result<bool> {
    let parse = |e| bus_log_parse_error(e);
    match (p.type_, p.name) {
        (SD_BUS_TYPE_STRUCT, "Display" | "Seat" | "ActiveSession")
            if p.contents.starts_with('s') =>
        {
            p.print(&first_of_struct::<String>(m).map_err(parse)?);
            Ok(true)
        }
        (SD_BUS_TYPE_STRUCT, "User") if p.contents.starts_with('u') => {
            let uid: u32 = first_of_struct(m).map_err(parse)?;
            if !uid_is_valid(uid) {
                log_error!("Invalid user ID: {uid}");
                return Err(Errno::EINVAL);
            }
            p.print(&uid.to_string());
            Ok(true)
        }
        (SD_BUS_TYPE_ARRAY, "Sessions") if p.contents.starts_with('(') => {
            let mut sessions = Vec::new();
            prop_map_sessions_strv(&mut sessions, p.name, m).map_err(parse)?;
            // An empty list is shown even without --all, but not as a value alone.
            if !sessions.is_empty() || !p.flags.contains(BusPrintPropertyFlags::ONLY_VALUE) {
                println!("{}{}", p.prefix(), sessions.join(" "));
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn show_properties(c: &Context, path: &str) -> Result {
    let mut print = print_property;
    bus_print_all_properties(
        c.bus(),
        LOGIN,
        path,
        Some(&mut print),
        c.property.as_deref(),
        c.print_flags,
    )
    .map_err(|e| bus_log_parse_error(e.errno()))
}

/// `type_` is "session" or "seat".
fn get_bus_path_by_id(c: &Context, type_: &str, method: &str, id: &str) -> Result<String> {
    let reply = c.call(
        method,
        &(id,),
        &format!("Failed to get path for {type_} '{id}'"),
    )?;
    Ok(reply
        .read::<ObjectPath>()
        .map_err(bus_log_parse_error)?
        .into())
}

/// Shows the manager if there is nothing in `args` and properties are wanted, or else the objects at the paths that
/// `path` finds for the arguments.
fn show_objects(
    args: &[String],
    c: &Context,
    default_path: impl Fn() -> Result<String>,
    path: impl Fn(&str) -> Result<String>,
    print_status: fn(&Context, &str) -> Result,
) -> Result<i32> {
    let properties = !args[0].contains("status");
    pager_open(c.pager_flags);

    if args.len() <= 1 {
        if properties {
            show_properties(c, MANAGER_PATH)?;
        } else {
            print_status(c, &default_path()?)?;
        }
        return Ok(0);
    }
    for (i, id) in args[1..].iter().enumerate() {
        let path = path(id)?;
        if i > 0 {
            println!();
        }
        if properties {
            show_properties(c, &path)
        } else {
            print_status(c, &path)
        }?;
    }
    Ok(0)
}

fn verb_show_session(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let path = |id: &str| get_bus_path_by_id(c, "session", "GetSession", id);
    show_objects(args, c, || path("auto"), path, print_session_status_info)
}

fn verb_activate(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let method = match args[0].as_str() {
        "lock-session" => "Lock",
        "unlock-session" => "Unlock",
        "terminate-session" => "Terminate",
        _ => "Activate",
    };
    if args.len() < 2 {
        c.bus()
            .call_method(
                Some(LOGIN),
                "/org/freedesktop/login1/session/auto",
                Some("org.freedesktop.login1.Session"),
                method,
                &(),
            )
            .map_err(|e| failed(&e, "Failed to issue method call"))?;
        return Ok(0);
    }
    for id in &args[1..] {
        c.call(
            &format!("{method}Session"),
            &(id.as_str(),),
            "Failed to issue method call",
        )?;
    }
    Ok(0)
}

fn verb_lock_sessions(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let method = if args[0] == "lock-sessions" {
        "LockSessions"
    } else {
        "UnlockSessions"
    };
    c.call(method, &(), "Could not lock sessions")?;
    Ok(0)
}

fn verb_kill_session(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let whom = c.kill_whom.as_deref().unwrap_or("all");
    for id in &args[1..] {
        c.call(
            "KillSession",
            &(id.as_str(), whom, c.signal),
            "Could not kill session",
        )?;
    }
    Ok(0)
}

fn verb_list_users(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    static MAP: &[BusPropertiesMap<UserStatusInfo>] = &[
        bus_property!("Linger", "b", linger),
        bus_property!("State", "s", state),
    ];

    let reply = c.call("ListUsers", &(), "Failed to list users")?;
    let mut table = Table::new(&["uid", "user", "linger", "state"]);
    table.set_align_percent(0, 100);
    table.set_ersatz_string(TableErsatz::Dash);
    for (uid, user, object) in reply
        .read::<Vec<(u32, &str, ObjectPath)>>()
        .map_err(bus_log_parse_error)?
    {
        let mut info = UserStatusInfo::default();
        if let Err(e) = bus_map_all_properties(c.bus(), LOGIN, &object, MAP, &mut info) {
            log_no_properties(&e, "user", user);
            continue;
        }
        table.add_many([
            Cell::new(CellData::Uid(uid)),
            Cell::string(user),
            Cell::boolean(info.linger),
            Cell::opt_string(info.state),
        ]);
    }
    list_table_print(c, &mut table, "users")
}

fn look_up_user(user: &str) -> Result<u32> {
    get_user_creds_uid(user, UserCredsFlags::empty())
        .map(|(_, uid)| uid)
        .map_err(|e| log_error_errno!(e, "Failed to look up user {user}"))
}

fn verb_show_user(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let path = |user: &str| {
        let reply = c.call("GetUser", &(look_up_user(user)?,), "Failed to get user")?;
        Ok(reply
            .read::<ObjectPath>()
            .map_err(bus_log_parse_error)?
            .into())
    };
    show_objects(
        args,
        c,
        || Ok("/org/freedesktop/login1/user/self".into()),
        path,
        print_user_status_info,
    )
}

fn verb_enable_linger(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    let b = args[0] == "enable-linger";
    // Without a name logind takes the caller.
    let nobody = [String::new()];
    let users = if args.len() < 2 {
        &nobody[..]
    } else {
        &args[1..]
    };
    for user in users {
        let uid = if user.is_empty() {
            UID_INVALID
        } else {
            look_up_user(user)?
        };
        c.call("SetUserLinger", &(uid, b, true), "Could not enable linger")?;
    }
    Ok(0)
}

fn look_up_user_or_self(user: &str) -> Result<u32> {
    if user.is_empty() {
        // SAFETY: cannot fail.
        return Ok(unsafe { libc::getuid() });
    }
    look_up_user(user)
}

fn verb_terminate_user(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    for user in &args[1..] {
        c.call(
            "TerminateUser",
            &(look_up_user_or_self(user)?,),
            "Could not terminate user",
        )?;
    }
    Ok(0)
}

fn verb_kill_user(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    for user in &args[1..] {
        c.call(
            "KillUser",
            &(look_up_user_or_self(user)?, c.signal),
            "Could not kill user",
        )?;
    }
    Ok(0)
}

fn verb_list_seats(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let reply = c.call("ListSeats", &(), "Failed to list seats")?;
    let mut table = Table::new(&["seat"]);
    table.set_ersatz_string(TableErsatz::Dash);
    for (seat, _) in reply
        .read::<Vec<(&str, ObjectPath)>>()
        .map_err(bus_log_parse_error)?
    {
        table.add(Cell::string(seat));
    }
    list_table_print(c, &mut table, "seats")
}

fn verb_show_seat(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let path = |id: &str| get_bus_path_by_id(c, "seat", "GetSeat", id);
    show_objects(args, c, || path("auto"), path, print_seat_status_info)
}

fn verb_attach(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    for device in &args[2..] {
        c.call(
            "AttachDevice",
            &(args[1].as_str(), device.as_str(), true),
            "Could not attach device",
        )?;
    }
    Ok(0)
}

fn verb_flush_devices(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    c.call("FlushDevices", &(true,), "Could not flush devices")?;
    Ok(0)
}

fn verb_terminate_seat(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_agent();
    for seat in &args[1..] {
        c.call(
            "TerminateSeat",
            &(seat.as_str(),),
            "Could not terminate seat",
        )?;
    }
    Ok(0)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context {
        bus: None,
        property: None,
        print_flags: BusPrintPropertyFlags::empty(),
        full: false,
        pager_flags: PagerFlags::empty(),
        legend: true,
        json_format_flags: FormatFlags::OFF,
        kill_whom: None,
        signal: libc::SIGTERM,
        transport: BusTransport::Local,
        host: None,
        ask_password: true,
        lines: 10,
        output: OutputMode::Short,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(Some(c.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(opts.arg().into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(opts.arg())?);
                c.transport = BusTransport::Machine;
            }
            "property" | "P" => {
                c.property.get_or_insert_default().push(opts.arg().into());
                // Whoever asks for a property wants to know if it is empty.
                c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY;
                if option == "P" {
                    c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE;
                }
            }
            "all" => c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY,
            "value" => c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE,
            "full" => c.full = true,
            "kill-whom" => c.kill_whom = Some(opts.arg().into()),
            "signal" => match parse_signal_argument(opts.arg())? {
                Some(signal) => c.signal = signal,
                None => return Ok(None),
            },
            "lines" => match safe_atou(opts.arg()) {
                Ok(lines) => c.lines = lines,
                Err(_) => {
                    log_error!("Failed to parse lines '{}'", opts.arg());
                    return Err(Errno::EINVAL);
                }
            },
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => {
                    c.json_format_flags = flags;
                    c.legend &= !flags.enabled();
                }
                None => return Ok(None),
            },
            "j" => {
                c.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO;
                c.legend = false;
            }
            "output" => {
                if opts.arg() == "help" {
                    OutputMode::ALL.iter().for_each(|m| println!("{m}"));
                    return Ok(None);
                }
                c.output = OutputMode::from_string(opts.arg()).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Unknown output '{}'.", opts.arg());
                    Errno::EINVAL
                })?;
            }
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => c.legend = false,
            "no-ask-password" => c.ask_password = false,
            "introspect-cli" => return CLI.introspect_cli(c.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only the options of CLI"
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
    journal_browse_prepare();
    let bus = bus_connect_transport_or_exit(c.transport, c.host.as_deref(), RuntimeScope::System)
        .map_err(|e| bus_log_connect_error(e, c.transport, RuntimeScope::System))?;
    bus.set_allow_interactive_authorization(c.ask_password);
    c.bus = Some(bus);
    CLI.dispatch_verb(&args, &mut c)
}

fn main() -> ExitCode {
    main_function(run)
}
