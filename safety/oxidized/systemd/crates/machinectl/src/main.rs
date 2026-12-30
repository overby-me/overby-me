//! machinectl: the client of systemd-machined.

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::collections::HashMap;
use std::ffi::OsString;
use std::net::IpAddr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::ExitCode;
use std::rc::Rc;

use sd_basic::ansi_color::{
    ansi_highlight_red, ansi_normal, colors_enabled, on_tty, terminal_is_dumb,
};
use sd_basic::ask_password_agent::ask_password_agent_open_if_enabled;
use sd_basic::build_path::invoke_callout_binary;
use sd_basic::cgroup_util::cg_is_empty;
use sd_basic::config::BINDIR;
use sd_basic::const_concat;
use sd_basic::edit_util::{EditFileContext, do_edit_files_and_install, edit_files_add};
use sd_basic::env_util::strv_env_replace_passthrough;
use sd_basic::format_ifname::format_ifname;
use sd_basic::format_util::format_bytes;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::Id128;
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::label_util::mac_init;
use sd_basic::log::LOG_ERR;
use sd_basic::osc_context::{osc_context_close, osc_context_open_container, osc_context_print};
use sd_basic::parse_util::{parse_boolean, parse_size, safe_atou};
use sd_basic::path_lookup::runtime_directory_generic;
use sd_basic::path_util::{
    empty_or_root, filename_is_valid, path_is_absolute, path_is_safe, path_join,
    path_make_absolute_cwd, path_startswith,
};
use sd_basic::pidref::pidref_set_pid_and_pidfd_id;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::process_util::pidref_get_comm;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::strv::strv_find_prefix;
use sd_basic::terminal_util::columns;
use sd_basic::time::{
    USEC_INFINITY, Usec, format_timestamp, format_timestamp_relative, timestamp_is_set,
};
use sd_basic::unit_name::unit_name_build;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_full_errno_field, log_info, log_notice,
};
use sd_bus::bus_util::{
    BusTransport, bus_connect_transport, bus_log_connect_error, bus_log_parse_error,
};
use sd_bus::names::BUS_ERROR_NO_SUCH_IMAGE;
use sd_bus::{Bus, BusResult, EncodeArgs, Message, ObjectPath, UnixFd};
use sd_bus_shared::bus_event::{BusEvent, bus_attach_event, bus_detach_event};
use sd_bus_shared::bus_locator::{
    BUS_MACHINE_MGR, BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call,
};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties, bus_map_id128};
use sd_bus_shared::bus_message_util::bus_message_read_id128;
use sd_bus_shared::bus_print_properties::{BusPrintPropertyFlags, bus_print_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_procs::unit_show_processes;
use sd_bus_shared::bus_unit_util::{
    bus_deserialize_and_dump_unit_file_changes, bus_service_manager_reload,
};
use sd_bus_shared::bus_util::bus_log_create_error;
use sd_bus_shared::bus_wait_for_jobs::{
    WaitJobsFlags, bus_wait_for_jobs, bus_wait_for_jobs_add, bus_wait_for_jobs_new,
};
use sd_bus_shared::cgroup_show::{
    cgroup_show_flags, show_cgroup_and_extra, show_cgroup_get_unit_path_and_warn,
};
use sd_bus_shared::parse_argument::parse_signal_argument;
use sd_event::{EventLoop, HasEventLoop, PRIORITY_NORMAL};
use sd_journal::logs_show::{journal_browse_prepare, show_journal_by_unit};
use sd_journal::sd_journal::JournalFlags;
use sd_machine_shared::machine_util::{bind_volume_parse, machine_storage_name_split};
use sd_machine_shared::storage_util::storage_acquire_volume;
use sd_shared::event_util::{HasExit, event_exit, event_loop, event_set_signal_exit};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, MACHINE, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt,
    OptionParserMode, POSITIONAL, VERSION, option, option_long, option_positional, option_short,
};
use sd_shared::output_mode::{OutputFlags, OutputMode};
use sd_shared::pager::{PagerFlags, pager_have, pager_open};
use sd_shared::pretty_print::{CatFlags, cat_files};
use sd_shared::ptyfwd::{
    HasPtyForward, PtyForward, PtyForwardFlags, pty_forward_free, pty_forward_honor_vhangup,
    pty_forward_new, pty_forward_on_exit,
};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
    verb_group,
};
use sd_varlink::json::{Builder, FormatFlags, Kind, Value};
use sd_varlink::{Varlink, error_to_errno};

sd_basic::string_table! {
    enum MachineRunner { Nspawn = "nspawn", Vmspawn = "vmspawn" }
}

impl MachineRunner {
    fn unit_prefix(self) -> &'static str {
        match self {
            Self::Nspawn => "systemd-nspawn",
            Self::Vmspawn => "systemd-vmspawn",
        }
    }
}

sd_basic::string_table! {
    enum ImportVerify { No = "no", Checksum = "checksum", Signature = "signature" }
}

/// Public API of the methods `Copy*WithFlags()`.
const MACHINE_COPY_REPLACE: u64 = 1 << 0;

struct Context {
    bus: Option<Bus>,
    property: Vec<String>,
    all: bool,
    print_flags: BusPrintPropertyFlags,
    full: bool,
    pager_flags: PagerFlags,
    legend: bool,
    kill_whom: Option<String>,
    signal: i32,
    transport: BusTransport,
    host: Option<String>,
    read_only: bool,
    mkdir: bool,
    quiet: bool,
    ask_password: bool,
    lines: u32,
    output: OutputMode,
    now: bool,
    force: bool,
    verify: ImportVerify,
    runner: MachineRunner,
    format: Option<String>,
    uid: Option<String>,
    setenv: Vec<String>,
    max_addresses: u32,
    runtime_scope: RuntimeScope,
}

impl Context {
    fn new() -> Self {
        Self {
            bus: None,
            property: Vec::new(),
            all: false,
            print_flags: BusPrintPropertyFlags::empty(),
            full: false,
            pager_flags: PagerFlags::empty(),
            legend: true,
            kill_whom: None,
            signal: libc::SIGTERM,
            transport: BusTransport::Local,
            host: None,
            read_only: false,
            mkdir: false,
            quiet: false,
            ask_password: true,
            lines: 10,
            output: OutputMode::Short,
            now: false,
            force: false,
            verify: ImportVerify::Signature,
            runner: MachineRunner::Nspawn,
            format: None,
            uid: None,
            setenv: Vec::new(),
            max_addresses: 1,
            runtime_scope: RuntimeScope::System,
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "run() connects before it dispatches the verb"
    )]
    fn bus(&self) -> &Bus {
        self.bus
            .as_ref()
            .expect("connected before the verb is dispatched")
    }

    fn open_polkit_agent(&self) {
        let _ =
            polkit_agent_open_if_enabled(self.transport == BusTransport::Local, self.ask_password);
    }

    fn is_local(&self) -> bool {
        self.transport == BusTransport::Local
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
        flags.set(OutputFlags::WARN_CUTOFF, !self.quiet);
        flags
    }

    /// Calls a method of machined.
    fn call<T: EncodeArgs>(&self, member: &str, args: &T) -> BusResult<Message> {
        bus_call_method(self.bus(), &BUS_MACHINE_MGR, member, args)
    }

    /// The same without a limit for how long it may take.
    fn call_slow<T: EncodeArgs>(&self, member: &str, args: &T, what: &str) -> Result<Message> {
        let mut m = bus_message_new_method_call(self.bus(), &BUS_MACHINE_MGR, member)
            .map_err(bus_log_create_error)?;
        m.append_args(args).map_err(bus_log_create_error)?;
        self.bus().call(m, USEC_INFINITY).map_err(|e| {
            log_full_errno_field!(LOG_ERR, e.errno(), "{what}: {}", e.bus_error_message())
        })
    }
}

fn non_empty(s: &str) -> Option<&str> {
    Some(s).filter(|s| !s.is_empty())
}

// Queries

fn call_get_os_release(c: &Context, method: &str, name: &str) -> Result<HashMap<String, String>> {
    let reply = c.call(method, &(name,)).map_err(|e| {
        log_debug_errno_field!(e, "Failed to call '{method}()': {}", e.bus_error_message());
        e.errno()
    })?;
    reply.read().map_err(bus_log_parse_error)
}

/// The addresses as text between `prefix` and `prefix2`, and how many there are.
fn call_get_addresses(
    c: &Context,
    name: &str,
    ifi: i32,
    prefix: &str,
    prefix2: &str,
) -> Result<(String, usize)> {
    let reply = c.call("GetMachineAddresses", &(name,)).map_err(|e| {
        log_debug_errno_field!(e, "Could not get addresses: {}", e.bus_error_message());
        e.errno()
    })?;
    let list: Vec<(i32, &[u8])> = reply.read().map_err(bus_log_parse_error)?;
    let mut addresses = Vec::new();
    for (family, a) in &list {
        let mut s = match (*family, <[u8; 4]>::try_from(*a), <[u8; 16]>::try_from(*a)) {
            (libc::AF_INET, Ok(a), _) => in_addr_to_string(IpAddr::from(a)),
            (libc::AF_INET6, _, Ok(a)) => in_addr_to_string(IpAddr::from(a)),
            _ => return Err(bus_log_parse_error(Errno::EINVAL)),
        };
        if *family == libc::AF_INET6 && ifi > 0 {
            s += &format!("%{ifi}");
        }
        addresses.push(s);
    }
    Ok((format!("{prefix}{}", addresses.join(prefix2)), list.len()))
}

fn show_table(c: &Context, mut table: Table, word: &str) -> Result {
    if !table.is_empty() || c.output.is_json() {
        table.set_sort(&[0]);
        table.set_header(c.legend);
        let r = if c.output.is_json() {
            table.print_json(c.output.to_json_format_flags() | FormatFlags::COLOR_AUTO)
        } else {
            table.print()
        };
        r.map_err(|e| log_error_errno!(e, "Failed to print table"))?;
    }
    if c.legend {
        if table.is_empty() {
            println!("No {word}.");
        } else {
            println!("\n{} {word} listed.", table.rows() - 1);
        }
    }
    Ok(())
}

// Machine Commands

fn verb_list_machines(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    pager_open(c.pager_flags);
    let reply = c.call("ListMachines", &()).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Could not get machines: {}",
            e.bus_error_message()
        )
    })?;

    let mut headers = vec!["machine", "class", "service", "os", "version"];
    if c.max_addresses > 0 {
        headers.push("addresses");
    }
    let mut table = Table::new(&headers);
    table.set_ersatz_string(TableErsatz::Dash);
    if !c.full && c.max_addresses > 0 && c.max_addresses < u32::MAX {
        table.set_cell_height_max(c.max_addresses as usize);
    }
    if c.full {
        table.set_width(0);
    }

    let machines: Vec<(&str, &str, &str, ObjectPath)> =
        reply.read().map_err(bus_log_parse_error)?;
    for (name, class, service, _) in machines {
        if name.starts_with('.') && !c.all {
            continue;
        }
        let os = call_get_os_release(c, "GetMachineOSRelease", name).unwrap_or_default();
        table.add_many([
            Cell::opt_string(non_empty(name)),
            Cell::opt_string(non_empty(class)),
            Cell::opt_string(non_empty(service)),
            Cell::opt_string(os.get("ID").and_then(|s| non_empty(s))),
            Cell::opt_string(os.get("VERSION_ID").and_then(|s| non_empty(s))),
        ]);
        if c.max_addresses > 0 {
            let addresses = call_get_addresses(c, name, 0, "", "\n")
                .map(|(a, _)| a)
                .unwrap_or_default();
            table.add(Cell::opt_string(non_empty(&addresses)));
        }
    }
    show_table(c, table, "machines")?;
    Ok(0)
}

fn show_unit_cgroup(c: &Context, unit: &str, subgroup: Option<&str>, leader: u32) -> Result {
    let mut cgroup = show_cgroup_get_unit_path_and_warn(c.bus(), unit)?;
    if cgroup.is_empty() {
        return Ok(());
    }
    let mut extra_flags = OutputFlags::empty();
    if let Some(subgroup) = subgroup.filter(|s| !empty_or_root(Some(s))) {
        cgroup = path_join(&[&cgroup, subgroup]);
        // Hide the processes outside of it.
        extra_flags |= OutputFlags::HIDE_EXTRA;
    }

    const PREFIX: &str = "\t\t  ";
    let n_columns = (columns() as usize).saturating_sub(18).max(10);
    let flags = c.output_flags();
    match unit_show_processes(
        c.bus(),
        unit,
        Some(&cgroup),
        PREFIX,
        n_columns,
        flags | extra_flags,
    ) {
        Err(e) if e.errno() == Errno::EBADR => {
            if c.transport == BusTransport::Remote {
                return Ok(());
            }
            // Old versions do not have GetUnitProcesses(), so look into the file system.
            if cg_is_empty(&cgroup) != Ok(false) && leader == 0 {
                return Ok(());
            }
            let leader = leader as libc::pid_t;
            let extra = if leader > 0 {
                std::slice::from_ref(&leader)
            } else {
                &[]
            };
            let (out, flags) = (&mut sd_basic::stdio::stdout(), cgroup_show_flags(flags));
            let _ =
                show_cgroup_and_extra(out, &cgroup, Some(PREFIX), Some(n_columns), extra, flags);
            Ok(())
        }
        Err(e) => Err(log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Failed to dump process list: {}",
            e.bus_error_message()
        )),
        Ok(()) => Ok(()),
    }
}

fn print_os_release(c: &Context, method: &str, name: &str, prefix: &str) {
    if let Ok(os) = call_get_os_release(c, method, name)
        && let Some(pretty) = os.get("PRETTY_NAME")
    {
        println!("{prefix}{pretty}");
    }
}

fn print_uid_shift(c: &Context, name: &str) {
    match c.call("GetMachineUIDShift", &(name,)) {
        Err(e) => {
            log_debug_errno_field!(
                e,
                "Failed to query UID/GID shift: {}",
                e.bus_error_message()
            );
        }
        Ok(reply) => {
            // Trivial mappings are not shown.
            if let Ok(shift @ 1..) = reply.read::<u32>() {
                println!("\tID Shift: {shift}");
            }
        }
    }
}

#[derive(Default)]
struct MachineStatusInfo {
    name: Option<String>,
    id: Id128,
    class: Option<String>,
    service: Option<String>,
    unit: Option<String>,
    subgroup: Option<String>,
    root_directory: Option<String>,
    leader: u32,
    leader_pidfdid: u64,
    supervisor: u32,
    supervisor_pidfdid: u64,
    realtime: Usec,
    monotonic: Usec,
    netif: Vec<i32>,
    uid: u32,
}

fn print_process_info(field: &str, pid: u32, pidfdid: u64) {
    let pid = pid as libc::pid_t;
    if pid <= 0 {
        return;
    }
    let name = pidref_set_pid_and_pidfd_id(pid, pidfdid)
        .map_err(|e| log_debug_errno!(e, "Failed to acquire reference to process, ignoring"))
        .and_then(|pr| {
            pidref_get_comm(&pr)
                .map_err(|e| log_debug_errno!(e, "Failed to acquire name of process, ignoring"))
        });
    match name {
        Ok(name) => println!("{field}: {pid} ({name})"),
        Err(_) => println!("{field}: {pid}"),
    }
}

fn print_machine_status_info(c: &Context, i: &MachineStatusInfo) {
    let name = i.name.as_deref().unwrap_or("n/a");
    if i.id == Id128::NULL {
        println!("{name}");
    } else {
        println!("{name}({})", i.id);
    }

    let since = format_timestamp(i.realtime).unwrap_or_default();
    let relative = format_timestamp_relative(i.realtime).unwrap_or_default();
    if !relative.is_empty() {
        println!("\t   Since: {since}; {relative}");
    } else if !since.is_empty() {
        println!("\t   Since: {since}");
    }

    print_process_info("\t  Leader", i.leader, i.leader_pidfdid);
    print_process_info("\t Superv.", i.supervisor, i.supervisor_pidfdid);

    match (&i.service, &i.class) {
        (Some(service), Some(class)) => println!("\t Service: {service}; class {class}"),
        (Some(service), None) => println!("\t Service: {service}"),
        (None, Some(class)) => println!("\t   Class: {class}"),
        (None, None) => (),
    }
    if i.uid != 0 {
        println!("\t     UID: {}", i.uid);
    }
    if let Some(root) = &i.root_directory {
        println!("\t    Root: {root}");
    }

    // Only added to addresses if there is no doubt.
    let mut ifi = -1;
    if !i.netif.is_empty() {
        print!("\t   Iface:");
        for index in &i.netif {
            match format_ifname(*index) {
                Ok(name) => {
                    print!(" {name}");
                    ifi = if ifi < 0 { *index } else { 0 };
                }
                Err(_) => print!(" {index}"),
            }
        }
        println!();
    }
    if let Ok((addresses, 1..)) = call_get_addresses(c, name, ifi, "\t Address: ", "\n\t          ")
    {
        println!("{addresses}");
    }

    print_os_release(c, "GetMachineOSRelease", name, "\t      OS: ");
    print_uid_shift(c, name);

    let Some(unit) = &i.unit else { return };
    println!("\t    Unit: {unit}");
    if !empty_or_root(i.subgroup.as_deref()) {
        println!("\tSubgroup: {}", i.subgroup.as_deref().unwrap_or(""));
    }
    let _ = show_unit_cgroup(c, unit, i.subgroup.as_deref(), i.leader);

    if c.is_local() {
        let _ = show_journal_by_unit(
            &mut sd_basic::stdio::stdout(),
            unit,
            None,
            c.output,
            0,
            i.monotonic,
            c.lines,
            c.output_flags() | OutputFlags::BEGIN_NEWLINE,
            JournalFlags::LOCAL_ONLY,
            true,
            &mut false,
        );
    }
}

fn map_netif(i: &mut MachineStatusInfo, _: &str, m: &Message) -> Result {
    i.netif = m.read()?;
    Ok(())
}

const MACHINE_STATUS_MAP: &[BusPropertiesMap<MachineStatusInfo>] = &[
    bus_property!("Name", "s", name),
    bus_property!("Class", "s", class),
    bus_property!("Service", "s", service),
    bus_property!("Unit", "s", unit),
    bus_property!("Subgroup", "s", subgroup),
    bus_property!("RootDirectory", "s", root_directory),
    bus_property!("Leader", "u", leader),
    bus_property!("LeaderPIDFDId", "t", leader_pidfdid),
    bus_property!("Supervisor", "u", supervisor),
    bus_property!("SupervisorPIDFDId", "t", supervisor_pidfdid),
    bus_property!("Timestamp", "t", realtime),
    bus_property!("TimestampMonotonic", "t", monotonic),
    bus_property!("Id", "ay", id, bus_map_id128),
    bus_property!("NetworkInterfaces", "ai", => map_netif),
    bus_property!("UID", "u", uid),
];

const DESTINATION: &str = "org.freedesktop.machine1";
const MANAGER_PATH: &str = "/org/freedesktop/machine1";

fn map_properties<T>(c: &Context, path: &str, map: &[BusPropertiesMap<T>], info: &mut T) -> Result {
    bus_map_all_properties(c.bus(), DESTINATION, path, map, info)
        .map(drop)
        .map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e.errno(),
                "Could not get properties: {}",
                e.bus_error_message()
            )
        })
}

/// An empty line between what is about different objects.
fn separate(new_line: &mut bool) {
    if std::mem::replace(new_line, true) {
        println!();
    }
}

fn show_machine_info(c: &Context, path: &str, new_line: &mut bool) -> Result {
    let mut info = MachineStatusInfo::default();
    map_properties(c, path, MACHINE_STATUS_MAP, &mut info)?;
    separate(new_line);
    print_machine_status_info(c, &info);
    Ok(())
}

/// Of machines as well as of images.
fn show_properties(c: &Context, path: &str, new_line: &mut bool) -> Result {
    separate(new_line);
    let filter = (!c.property.is_empty()).then_some(&c.property[..]);
    bus_print_all_properties(c.bus(), DESTINATION, path, None, filter, c.print_flags)
        .map_err(|e| log_error_errno!(e.errno(), "Could not get properties"))
}

fn get_path(c: &Context, method: &str, what: &str, name: &str) -> Result<String> {
    let reply = c.call(method, &(name,)).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Could not get path to {what}: {}",
            e.bus_error_message()
        )
    })?;
    Ok(reply
        .read::<ObjectPath>()
        .map_err(bus_log_parse_error)?
        .to_string())
}

fn verb_show_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let properties = !args[0].contains("status");
    pager_open(c.pager_flags);

    let mut new_line = false;
    if properties && args.len() <= 1 {
        show_properties(c, MANAGER_PATH, &mut new_line)?;
    }
    // As in C only the result of the last one matters.
    let mut r = Ok(());
    for name in &args[1..] {
        let path = get_path(c, "GetMachine", "machine", name)?;
        r = if properties {
            show_properties(c, &path, &mut new_line)
        } else {
            show_machine_info(c, &path, &mut new_line)
        };
    }
    r.map(|()| 0)
}

fn make_service_name(c: &Context, name: &str) -> Result<String> {
    if !hostname_is_valid(name, ValidHostnameFlags::empty()) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid machine name {name}."
        ));
    }
    unit_name_build(c.runner.unit_prefix(), Some(name), ".service")
        .map_err(|e| log_error_errno!(e, "Failed to build unit name"))
}

fn check_image_exists(c: &Context, name: &str) -> Result {
    match c.call("GetImage", &(name,)) {
        Ok(_) => Ok(()),
        Err(e) if e.has_name(BUS_ERROR_NO_SUCH_IMAGE) => Err(log_error_synthetic!(
            Errno::ENXIO,
            "Machine image '{name}' does not exist."
        )),
        Err(e) => Err(log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Failed to check whether image {name} exists: {}",
            e.bus_error_message()
        )),
    }
}

fn verb_start_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let _ = ask_password_agent_open_if_enabled(c.is_local(), c.ask_password);

    let mut w =
        bus_wait_for_jobs_new(c.bus()).map_err(|e| log_error_errno!(e, "Could not watch jobs"))?;
    for name in &args[1..] {
        let unit = make_service_name(c, name)?;
        check_image_exists(c, name)?;
        let reply = bus_call_method(
            c.bus(),
            &BUS_SYSTEMD_MGR,
            "StartUnit",
            &(unit.as_str(), "fail"),
        )
        .map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e.errno(),
                "Failed to start unit: {}",
                e.bus_error_message()
            )
        })?;
        let object: ObjectPath = reply.read().map_err(bus_log_parse_error)?;
        bus_wait_for_jobs_add(&mut w, &object);
    }
    // The wrong way round, as in C: a job that fails is only reported with --quiet.
    let flags = if c.quiet {
        WaitJobsFlags::LOG_ERROR
    } else {
        WaitJobsFlags::empty()
    };
    bus_wait_for_jobs(&mut w, flags, &[])?;
    Ok(0)
}

/// `USER@MACHINE`, which takes priority over the options.
fn parse_machine_uid<'a>(c: &Context, spec: Option<&'a str>) -> Result<(&'a str, String)> {
    let (uid, machine) =
        match spec.map(|s| s.split_once('@').map_or((None, s), |(u, m)| (Some(u), m))) {
            // The same as ssh does.
            Some((Some(""), _)) => return Err(Errno::EINVAL),
            Some((uid, machine)) => (uid, machine),
            None => (None, ""),
        };
    let uid = uid.or(c.uid.as_deref()).unwrap_or("");
    Ok((
        if machine.is_empty() { ".host" } else { machine },
        uid.to_owned(),
    ))
}

/// The state while a terminal is forwarded.
struct ForwardContext {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    forward: Option<PtyForward>,
    machine: String,
    /// The machine is gone, so the next vhangup() is the last one.
    vhangup_honored: bool,
}

impl HasEventLoop for ForwardContext {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for ForwardContext {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }

    fn on_exit(&mut self) {
        pty_forward_on_exit(self);
    }
}

impl HasPtyForward for ForwardContext {
    fn pty_forward(&mut self) -> &mut Option<PtyForward> {
        &mut self.forward
    }

    fn pty_forward_hangup(&mut self, r: Result) -> Result {
        event_exit(self, if r.is_err() { libc::EXIT_FAILURE } else { 0 });
        Ok(())
    }
}

impl ForwardContext {
    /// Has to be called before the pty is asked for, for no removal of the machine to be missed.
    fn new(c: &Context, machine: &str) -> Result<(Self, BusEvent<Self>)> {
        let event =
            EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get event loop"))?;
        let mut f = Self {
            event,
            exit_code: None,
            forward: None,
            machine: machine.to_owned(),
            vhangup_honored: false,
        };
        let handler = Rc::new(|f: &mut Self, _: &Bus, m: &Message| f.on_message(m));
        let attached = bus_attach_event(&mut f, c.bus(), PRIORITY_NORMAL, handler)
            .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
        let rule = format!(
            "type='signal',sender='org.freedesktop.machine1',path='/org/freedesktop/machine1',\
             interface='org.freedesktop.machine1.Manager',member='MachineRemoved',arg0='{machine}'"
        );
        c.bus()
            .add_match_async(&rule)
            .map_err(|e| log_error_errno!(e, "Failed to request machine removal match"))?;
        Ok((f, attached))
    }

    fn on_message(&mut self, m: &Message) {
        if !m.is_signal(
            Some("org.freedesktop.machine1.Manager"),
            Some("MachineRemoved"),
        ) || m.read::<&str>().ok() != Some(self.machine.as_str())
        {
            return;
        }
        // What might still be queued is shown before we end.
        self.vhangup_honored = true;
        if let Err(e) = pty_forward_honor_vhangup(self) {
            log_error_errno!(e, "Failed to make PTY forwarder honor vhangup()");
            event_exit(self, libc::EXIT_FAILURE);
        }
    }
}

struct OscContext(Id128);

impl Drop for OscContext {
    fn drop(&mut self) {
        if let Some(seq) = osc_context_close(self.0) {
            osc_context_print(&seq);
        }
    }
}

fn process_forward(
    c: &Context,
    mut f: ForwardContext,
    attached: BusEvent<ForwardContext>,
    master: &OwnedFd,
    flags: PtyForwardFlags,
) -> Result {
    let name = f.machine.clone();
    let host = name == ".host";
    if !c.quiet {
        if host {
            log_info!(
                "Connected to the local host. Press ^] three times within 1s to exit session."
            );
        } else {
            log_info!(
                "Connected to machine {name}. Press ^] three times within 1s to exit session."
            );
        }
    }

    let mut _osc_context = None;
    if !terminal_is_dumb() {
        let (seq, id) = osc_context_open_container(Some(&name));
        osc_context_print(&seq);
        _osc_context = Some(OscContext(id));
    }

    event_set_signal_exit(&mut f)
        .map_err(|e| log_error_errno!(e, "Failed to enable SIGINT/SITERM handling"))?;
    // SAFETY: the forwarder is freed below, before the master.
    unsafe { pty_forward_new(&mut f, master.as_raw_fd(), flags) }
        .map_err(|e| log_error_errno!(e, "Failed to create PTY forwarder"))?;
    let r = event_loop(&mut f);
    pty_forward_free(&mut f);
    bus_detach_event(&mut f, attached);
    r.map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;

    let machine_died = flags.contains(PtyForwardFlags::IGNORE_VHANGUP) && !f.vhangup_honored;
    if !c.quiet {
        if machine_died {
            log_info!("Machine {name} terminated.");
        } else if host {
            log_info!("Connection to the local host terminated.");
        } else {
            log_info!("Connection to machine {name} terminated.");
        }
    }
    Ok(())
}

fn check_transport(c: &Context, what: &str) -> Result {
    if matches!(c.transport, BusTransport::Local | BusTransport::Machine) {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EOPNOTSUPP,
        "{what} only supported on local machines."
    ))
}

fn verb_login_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if !c.setenv.is_empty() || c.uid.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--setenv= and --uid= are not supported for 'login'. Use 'shell' instead."
        ));
    }
    check_transport(c, "Login")?;
    c.open_polkit_agent();

    let machine = args.get(1).and_then(|m| non_empty(m)).unwrap_or(".host");
    let (f, attached) = ForwardContext::new(c, machine)?;
    let reply = c.call("OpenMachineLogin", &(machine,)).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Failed to get login PTY: {}",
            e.bus_error_message()
        )
    })?;
    let (UnixFd(master), _): (UnixFd, &str) = reply.read_args().map_err(bus_log_parse_error)?;
    process_forward(c, f, attached, &master, PtyForwardFlags::IGNORE_VHANGUP)?;
    Ok(0)
}

/// Terminals differ, so tell the shell about ours unless the user did.
fn extend_setenv(c: &mut Context) {
    if terminal_is_dumb() {
        // Otherwise there would be control sequences nobody wants.
        if strv_find_prefix(&c.setenv, "TERM=").is_none() {
            c.setenv.push("TERM=dumb".into());
        }
        return;
    }
    for name in ["TERM", "COLORTERM", "NO_COLOR"] {
        if strv_find_prefix(&c.setenv, &format!("{name}=")).is_none()
            && let Ok(value) = std::env::var(name)
        {
            c.setenv.push(format!("{name}={value}"));
        }
    }
}

fn verb_shell_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    check_transport(c, "Shell")?;
    extend_setenv(c);
    c.open_polkit_agent();

    let (machine, uid) = parse_machine_uid(c, args.get(1).map(String::as_str))
        .map_err(|e| log_error_errno!(e, "Failed to parse machine specification"))?;
    let (f, attached) = ForwardContext::new(c, machine)?;

    let mut m = bus_message_new_method_call(c.bus(), &BUS_MACHINE_MGR, "OpenMachineShell")
        .map_err(bus_log_create_error)?;
    let path = args.get(2).map_or("", String::as_str);
    let command = if args.len() <= 3 { &[] } else { &args[2..] };
    m.append_args(&(machine, uid, path, command.to_vec(), c.setenv.clone()))
        .map_err(bus_log_create_error)?;
    let reply = c.bus().call(m, 0).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Failed to get shell PTY: {}",
            e.bus_error_message()
        )
    })?;
    let (UnixFd(master), _): (UnixFd, &str) = reply.read_args().map_err(bus_log_parse_error)?;
    process_forward(c, f, attached, &master, PtyForwardFlags::empty())?;
    Ok(0)
}

fn verb_enable_machine(args: &[String], data: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let enable = args[0] == "enable";
    let method = if enable {
        "EnableUnitFiles"
    } else {
        "DisableUnitFiles"
    };

    let mut units = Vec::new();
    if enable {
        units.push("machines.target".to_owned());
    }
    for name in &args[1..] {
        let unit = make_service_name(c, name)?;
        check_image_exists(c, name)?;
        units.push(unit);
    }
    let reply = if enable {
        bus_call_method(c.bus(), &BUS_SYSTEMD_MGR, method, &(units, false, false))
    } else {
        bus_call_method(c.bus(), &BUS_SYSTEMD_MGR, method, &(units, false))
    }
    .map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Failed to enable or disable unit: {}",
            e.bus_error_message()
        )
    })?;
    if enable {
        reply.read::<bool>().map_err(bus_log_parse_error)?;
    }
    bus_deserialize_and_dump_unit_file_changes(&reply, c.quiet)?;
    bus_service_manager_reload(c.bus())?;

    if c.now {
        let mut new_args = args.to_vec();
        new_args[0] = if enable { "start" } else { "poweroff" }.into();
        return if enable {
            verb_start_machine(&new_args, data, c)
        } else {
            verb_poweroff_machine(&new_args, data, c)
        };
    }
    Ok(0)
}

/// Where the machine itself can be told what to do. `EOPNOTSUPP` if it has no such socket, which is not logged.
fn machine_get_control_address(c: &Context, machine_name: &str) -> Result<String> {
    if !c.is_local() {
        return Err(Errno::EOPNOTSUPP);
    }
    let p = runtime_directory_generic(c.runtime_scope, "systemd/machine/io.systemd.Machine")
        .map_err(|e| log_error_errno!(e, "Failed to determine Machine varlink socket path"))?;
    let mut vl = Varlink::connect_address(&p)
        .map_err(|e| log_error_errno!(e, "Failed to connect to machined varlink"))?;
    let reply = vl
        .call_full(
            "io.systemd.Machine.List",
            Builder::new().string("name", machine_name),
        )
        .map_err(|e| log_error_errno!(e, "Failed to list machine"))?;
    if let Some(error_id) = &reply.error_id {
        return Err(log_full_errno_field!(
            LOG_ERR,
            error_to_errno(error_id, &reply.parameters),
            "Failed to look up machine '{machine_name}': {error_id}"
        ));
    }
    match reply.parameters.get("controlAddress").map(Value::kind) {
        Some(Kind::String(address)) => Ok(address.clone()),
        _ => Err(Errno::EOPNOTSUPP),
    }
}

fn verb_machine_control_one(c: &Context, machine_name: &str, method: &str) -> Result {
    let address = machine_get_control_address(c, machine_name)?;
    let mut vl = Varlink::connect_address(&address)
        .map_err(|e| log_error_errno!(e, "Failed to connect to machine control socket"))?;
    let reply = vl
        .call_full(method, Builder::new())
        .map_err(|e| log_error_errno!(e, "Failed to call {method}"))?;
    match &reply.error_id {
        None => Ok(()),
        Some(error_id) => Err(log_full_errno_field!(
            LOG_ERR,
            error_to_errno(error_id, &reply.parameters),
            "Machine control call failed: {error_id}"
        )),
    }
}

/// Virtual machines have a socket for this, for everything else there is `fallback`.
fn control_or(
    args: &[String],
    c: &Context,
    method: &str,
    fallback: impl Fn(&str) -> std::result::Result<Message, (Errno, String)>,
) -> Result<i32> {
    c.open_polkit_agent();
    for name in &args[1..] {
        match verb_machine_control_one(c, name, method) {
            Err(Errno::EOPNOTSUPP) => (),
            r => {
                r?;
                continue;
            }
        }
        fallback(name).map_err(|(e, message)| log_full_errno_field!(LOG_ERR, e, "{message}"))?;
    }
    Ok(0)
}

fn verb_poweroff_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    control_or(args, c, "io.systemd.MachineInstance.PowerOff", |name| {
        c.call("KillMachine", &(name, "leader", libc::SIGRTMIN() + 4))
            .map_err(|e| {
                (
                    e.errno(),
                    format!("Could not kill machine: {}", e.bus_error_message()),
                )
            })
    })
}

fn verb_reboot_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    control_or(args, c, "io.systemd.MachineInstance.Reboot", |name| {
        c.call("KillMachine", &(name, "leader", libc::SIGINT))
            .map_err(|e| {
                (
                    e.errno(),
                    format!(
                        "Could not reboot machine '{name}': {}",
                        e.bus_error_message()
                    ),
                )
            })
    })
}

fn verb_vm_control(args: &[String], c: &Context, method: &str) -> Result<i32> {
    for name in &args[1..] {
        verb_machine_control_one(c, name, method).map_err(|e| log_no_control_socket(e, name))?;
    }
    Ok(0)
}

/// The other errors were logged already.
fn log_no_control_socket(e: Errno, name: &str) -> Errno {
    if e == Errno::EOPNOTSUPP {
        log_full_errno_field!(
            LOG_ERR,
            e,
            "Machine '{name}' does not expose a varlink control socket."
        );
    }
    e
}

fn verb_pause(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    verb_vm_control(args, c, "io.systemd.MachineInstance.Pause")
}

fn verb_resume(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    verb_vm_control(args, c, "io.systemd.MachineInstance.Resume")
}

fn verb_terminate_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    control_or(args, c, "io.systemd.MachineInstance.Terminate", |name| {
        c.call("TerminateMachine", &(name,)).map_err(|e| {
            (
                e.errno(),
                format!("Could not terminate machine: {}", e.bus_error_message()),
            )
        })
    })
}

fn verb_kill_machine(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let whom = c.kill_whom.as_deref().unwrap_or("all");
    for name in &args[1..] {
        c.call("KillMachine", &(name.as_str(), whom, c.signal))
            .map_err(|e| {
                log_full_errno_field!(
                    LOG_ERR,
                    e.errno(),
                    "Could not kill machine: {}",
                    e.bus_error_message()
                )
            })?;
    }
    Ok(0)
}

fn verb_copy_files(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let copy_from = args[0] == "copy-from";
    let dest = args.get(3).unwrap_or(&args[2]);
    let (host_path, container_path) = if copy_from {
        (dest, &args[2])
    } else {
        (&args[2], dest)
    };
    let host_path = if path_is_absolute(host_path) {
        host_path.clone()
    } else {
        path_make_absolute_cwd(host_path)
            .map_err(|e| log_error_errno!(e, "Failed to make path absolute"))?
    };
    let (src, dest) = if copy_from {
        (container_path, &host_path)
    } else {
        (&host_path, container_path)
    };
    let method = if copy_from {
        "CopyFromMachine"
    } else {
        "CopyToMachine"
    };
    if c.force {
        let args = (&args[1], src, dest, MACHINE_COPY_REPLACE);
        c.call_slow(&format!("{method}WithFlags"), &args, "Failed to copy")?;
    } else {
        c.call_slow(method, &(&args[1], src, dest), "Failed to copy")?;
    }
    Ok(0)
}

fn verb_bind_mount(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let dest = args.get(3).map_or("", String::as_str);
    c.call(
        "BindMountMachine",
        &(&args[1], &args[2], dest, c.read_only, c.mkdir),
    )
    .map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Failed to bind mount: {}",
            e.bus_error_message()
        )
    })?;
    Ok(0)
}

// Image Commands

fn verb_list_images(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    pager_open(c.pager_flags);
    let reply = c.call("ListImages", &()).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Could not get images: {}",
            e.bus_error_message()
        )
    })?;

    let mut table = Table::new(&["name", "type", "ro", "usage", "created", "modified"]);
    if c.full {
        table.set_width(0);
    }
    table.set_align_percent(3, 100);

    type ImageEntry<'a> = (&'a str, &'a str, bool, u64, u64, u64, ObjectPath<'a>);
    for (name, type_, ro, crtime, mtime, size, _) in reply
        .read::<Vec<ImageEntry>>()
        .map_err(bus_log_parse_error)?
    {
        if name.starts_with('.') && !c.all {
            continue;
        }
        let mut ro_cell = Cell::boolean(ro);
        if ro {
            ro_cell = ro_cell.color(ansi_highlight_red());
        }
        table.add_many([
            Cell::string(name),
            Cell::string(type_),
            ro_cell,
            Cell::new(CellData::Size(size)),
            Cell::new(CellData::Timestamp(crtime)),
            Cell::new(CellData::Timestamp(mtime)),
        ]);
    }
    show_table(c, table, "images")?;
    Ok(0)
}

fn print_image_hostname(c: &Context, name: &str) {
    if let Ok(reply) = c.call("GetImageHostname", &(name,))
        && let Ok(hn) = reply.read::<&str>()
        && !hn.is_empty()
    {
        println!("\tHostname: {hn}");
    }
}

fn print_image_machine_id(c: &Context, name: &str) {
    if let Ok(reply) = c.call("GetImageMachineID", &(name,))
        && let Ok(id) = bus_message_read_id128(&reply)
        && id != Id128::NULL
    {
        println!("      Machine ID: {id}");
    }
}

fn print_image_machine_info(c: &Context, name: &str) {
    if let Ok(reply) = c.call("GetImageMachineInfo", &(name,))
        && let Ok(info) = reply.read::<HashMap<String, String>>()
        && let Some(deployment) = info.get("DEPLOYMENT")
    {
        println!("      Deployment: {deployment}");
    }
}

#[derive(Default)]
struct ImageStatusInfo {
    name: Option<String>,
    path: Option<String>,
    type_: Option<String>,
    read_only: bool,
    crtime: Usec,
    mtime: Usec,
    usage: u64,
    limit: u64,
    usage_exclusive: u64,
    limit_exclusive: u64,
}

fn print_size(what: &str, size: u64, exclusive: u64) {
    if size == u64::MAX {
        return;
    }
    if exclusive != size && exclusive != u64::MAX {
        println!(
            "\t   {what}: {} (exclusive: {})",
            format_bytes(size),
            format_bytes(exclusive)
        );
    } else {
        println!("\t   {what}: {}", format_bytes(size));
    }
}

fn print_image_status_info(c: &Context, i: &ImageStatusInfo) {
    let name = i.name.as_deref().unwrap_or("");
    if i.name.is_some() {
        println!("{name}");
    }
    if let Some(type_) = &i.type_ {
        println!("\t    Type: {type_}");
    }
    if let Some(path) = &i.path {
        println!("\t    Path: {path}");
    }
    print_image_hostname(c, name);
    print_image_machine_id(c, name);
    print_image_machine_info(c, name);
    print_os_release(c, "GetImageOSRelease", name, "\t      OS: ");

    if i.read_only {
        println!(
            "\t      RO: {}read-only{}",
            ansi_highlight_red(),
            ansi_normal()
        );
    } else {
        println!("\t      RO: writable");
    }
    for (what, t) in [("\t Created", i.crtime), ("\tModified", i.mtime)] {
        if timestamp_is_set(t) {
            let (timestamp, relative) = (format_timestamp(t), format_timestamp_relative(t));
            println!(
                "{what}: {}; {}",
                timestamp.unwrap_or_default(),
                relative.unwrap_or_default()
            );
        }
    }
    print_size("Usage", i.usage, i.usage_exclusive);
    print_size("Limit", i.limit, i.limit_exclusive);
}

const IMAGE_STATUS_MAP: &[BusPropertiesMap<ImageStatusInfo>] = &[
    bus_property!("Name", "s", name),
    bus_property!("Path", "s", path),
    bus_property!("Type", "s", type_),
    bus_property!("ReadOnly", "b", read_only),
    bus_property!("CreationTimestamp", "t", crtime),
    bus_property!("ModificationTimestamp", "t", mtime),
    bus_property!("Usage", "t", usage),
    bus_property!("Limit", "t", limit),
    bus_property!("UsageExclusive", "t", usage_exclusive),
    bus_property!("LimitExclusive", "t", limit_exclusive),
];

fn show_image_info(c: &Context, path: &str, new_line: &mut bool) -> Result {
    let mut info = ImageStatusInfo::default();
    map_properties(c, path, IMAGE_STATUS_MAP, &mut info)?;
    separate(new_line);
    print_image_status_info(c, &info);
    Ok(())
}

struct PoolStatusInfo {
    path: Option<String>,
    usage: u64,
    limit: u64,
}

const POOL_STATUS_MAP: &[BusPropertiesMap<PoolStatusInfo>] = &[
    bus_property!("PoolPath", "s", path),
    bus_property!("PoolUsage", "t", usage),
    bus_property!("PoolLimit", "t", limit),
];

fn show_pool_info(c: &Context) -> Result {
    let mut info = PoolStatusInfo {
        path: None,
        usage: u64::MAX,
        limit: u64::MAX,
    };
    map_properties(c, MANAGER_PATH, POOL_STATUS_MAP, &mut info)?;
    if let Some(path) = &info.path {
        println!("\t    Path: {path}");
    }
    print_size("Usage", info.usage, u64::MAX);
    print_size("Limit", info.limit, u64::MAX);
    Ok(())
}

fn verb_show_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let properties = !args[0].contains("status");
    pager_open(c.pager_flags);

    let mut new_line = false;
    if args.len() <= 1 {
        if properties {
            show_properties(c, MANAGER_PATH, &mut new_line)?;
        } else {
            show_pool_info(c)?;
        }
    }
    let mut r = Ok(());
    for name in &args[1..] {
        let path = get_path(c, "GetImage", "image", name)?;
        r = if properties {
            show_properties(c, &path, &mut new_line)
        } else {
            show_image_info(c, &path, &mut new_line)
        };
    }
    r.map(|()| 0)
}

fn normalize_nspawn_filename(name: &str) -> Result<String> {
    let file = if name.ends_with(".nspawn") {
        name.to_owned()
    } else {
        format!("{name}.nspawn")
    };
    if !filename_is_valid(&file) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid settings file name '{file}'."
        ));
    }
    Ok(file)
}

fn get_settings_path(name: &str) -> Option<String> {
    [
        "/etc/systemd/nspawn",
        "/run/systemd/nspawn",
        "/var/lib/machines",
    ]
    .iter()
    .map(|d| path_join(&[d, name]))
    .find(|p| std::fs::metadata(p).is_ok())
}

/// What `edit` and `cat` have in common.
fn check_settings(c: &Context, what: &str) -> Result {
    if !c.is_local() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "{what} is only supported on the host machine."
        ));
    }
    if c.runner == MachineRunner::Vmspawn {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "{what} is only supported for --runner=nspawn"
        ));
    }
    Ok(())
}

fn check_settings_path(name: &str) -> Result {
    if !path_is_safe(name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid settings file path '{name}'."
        ));
    }
    Ok(())
}

fn verb_edit_settings(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if !on_tty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot edit machine settings if not on a tty."
        ));
    }
    check_settings(c, "Edit")?;
    mac_init()?;

    let mut context = EditFileContext::default();
    for name in &args[1..] {
        if path_is_absolute(name) {
            check_settings_path(name)?;
            edit_files_add(&mut context, name, None, None);
            continue;
        }
        let file = normalize_nspawn_filename(name)?;
        let new_path = path_join(&["/etc/systemd/nspawn", &file]);
        match get_settings_path(&file) {
            None => {
                log_debug!(
                    "No existing settings file for machine '{name}' found, creating a new file."
                );
                edit_files_add(&mut context, &new_path, None, None);
            }
            Some(path) if path_startswith(&path, "/var/lib/machines").is_some() => {
                edit_files_add(&mut context, &new_path, Some(&path), None);
            }
            Some(path) => {
                edit_files_add(&mut context, &path, None, None);
            }
        }
    }
    do_edit_files_and_install(&mut context)?;
    Ok(0)
}

fn verb_cat_settings(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    check_settings(c, "Cat")?;
    pager_open(c.pager_flags);

    let mut r = Ok(());
    for name in &args[1..] {
        let q = (|| {
            let path = if path_is_absolute(name) {
                check_settings_path(name)?;
                name.clone()
            } else {
                match get_settings_path(&normalize_nspawn_filename(name)?) {
                    Some(path) => path,
                    None => return Ok(false),
                }
            };
            cat_files(Some(&path), &[], CatFlags::FORMAT_HAS_SECTIONS).map(|()| true)
        })();
        match q {
            Ok(true) => (),
            Ok(false) => {
                log_full_errno_field!(
                    LOG_ERR,
                    Errno::ENOENT,
                    "No settings file found for machine '{name}'."
                );
                r = r.and(Err(Errno::ENOENT));
            }
            Err(e) => return r.and(Err(e)),
        }
    }
    r.map(|()| 0)
}

fn verb_clone_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    c.call_slow(
        "CloneImage",
        &(&args[1], &args[2], c.read_only),
        "Could not clone image",
    )?;
    Ok(0)
}

fn verb_rename_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    c.call("RenameImage", &(&args[1], &args[2])).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Could not rename image: {}",
            e.bus_error_message()
        )
    })?;
    Ok(0)
}

fn verb_read_only_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let b = match args.get(2) {
        None => true,
        Some(b) => parse_boolean(b).map_err(|_not_a_boolean| {
            log_error_synthetic!(Errno::EINVAL, "Failed to parse boolean argument: {b}")
        })?,
    };
    c.open_polkit_agent();
    c.call("MarkImageReadOnly", &(&args[1], b)).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Could not mark image read-only: {}",
            e.bus_error_message()
        )
    })?;
    Ok(0)
}

fn verb_remove_image(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    for name in &args[1..] {
        c.call_slow("RemoveImage", &(name,), "Could not remove image")?;
    }
    Ok(0)
}

fn verb_set_limit(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let bytes = &args[args.len() - 1];
    let limit = match bytes.as_str() {
        "-" | "none" | "infinity" => u64::MAX,
        _ => match parse_size(bytes, 1024) {
            Ok(limit) => limit,
            Err(e) => {
                return Err(log_full_errno_field!(
                    LOG_ERR,
                    e,
                    "Failed to parse size: {bytes}"
                ));
            }
        },
    };
    if args.len() > 2 {
        c.call("SetImageLimit", &(&args[1], limit))
    } else {
        c.call("SetPoolLimit", &(limit,))
    }
    .map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e.errno(),
            "Could not set limit: {}",
            e.bus_error_message()
        )
    })?;
    Ok(0)
}

fn verb_clean_images(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.open_polkit_agent();
    let mode = if c.all { "all" } else { "hidden" };
    let reply = c.call_slow("CleanPool", &(mode,), "Could not clean pool")?;
    let removed: Vec<(&str, u64)> = reply.read().map_err(bus_log_parse_error)?;
    let mut total = 0;
    for (name, usage) in &removed {
        if *usage == u64::MAX {
            log_info!("Removed image '{name}'");
            total = u64::MAX;
        } else {
            log_info!(
                "Removed image '{name}'. Freed exclusive disk space: {}",
                format_bytes(*usage)
            );
            if total != u64::MAX {
                total += usage;
            }
        }
    }
    if total == u64::MAX {
        log_info!("Removed {} images in total.", removed.len());
    } else {
        let (n, total) = (removed.len(), format_bytes(total));
        log_info!("Removed {n} images in total. Total freed exclusive disk space: {total}.");
    }
    Ok(0)
}

fn check_volume_transport(c: &Context, verb: &str) -> Result {
    if c.is_local() {
        return Ok(());
    }
    Err(log_error_synthetic!(
        Errno::EOPNOTSUPP,
        "{verb} is only supported on the local transport."
    ))
}

/// Connects to the socket of a machine.
fn connect_control(c: &Context, name: &str) -> Result<Varlink> {
    let address =
        machine_get_control_address(c, name).map_err(|e| log_no_control_socket(e, name))?;
    Varlink::connect_address(&address)
        .map_err(|e| log_error_errno!(e, "Failed to connect to machine control socket {address}"))
}

fn call_storage_method(
    vl: &mut Varlink,
    member: &str,
    parameters: Builder,
    name: &str,
) -> Result<i32> {
    let method = format!("io.systemd.MachineInstance.{member}");
    let reply = vl
        .call_full(&method, parameters)
        .map_err(|e| log_error_errno!(e, "Failed to call {method}"))?;
    match &reply.error_id {
        None => Ok(0),
        Some(error_id) => Err(log_full_errno_field!(
            LOG_ERR,
            error_to_errno(error_id, &reply.parameters),
            "{member} failed for '{name}': {error_id}"
        )),
    }
}

fn verb_bind_volume(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    check_volume_transport(c, "bind-volume")?;
    let bv = bind_volume_parse(&args[2])
        .map_err(|e| log_error_errno!(e, "Failed to parse bind-volume argument '{}'", args[2]))?;
    c.open_polkit_agent();

    // Before the volume is acquired, which can create it.
    let mut vl = connect_control(c, &args[1])?;
    vl.set_allow_fd_passing_output(true)
        .map_err(|e| log_error_errno!(e, "Failed to enable fd passing on varlink connection"))?;

    let name = format!("{}:{}", bv.provider, bv.volume);
    let volume =
        storage_acquire_volume(c.runtime_scope, &bv, c.ask_password).map_err(|(e, error_id)| {
            match error_id {
                Some(id) => log_full_errno_field!(
                    LOG_ERR,
                    e,
                    "Failed to acquire storage volume '{name}' from provider: {id}"
                ),
                None => {
                    log_error_errno!(e, "Failed to acquire storage volume '{name}' from provider")
                }
            }
        })?;
    let fd_index = vl
        .push_fd(volume.fd)
        .map_err(|e| log_error_errno!(e, "Failed to push storage fd onto varlink connection"))?;

    let parameters = Builder::new()
        .unsigned("fileDescriptorIndex", fd_index as u64)
        .string("name", name.as_str())
        .string_non_empty("config", bv.config.as_deref());
    call_storage_method(&mut vl, "AddStorage", parameters, &name)
}

fn verb_unbind_volume(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    check_volume_transport(c, "unbind-volume")?;
    let name = &args[2];
    machine_storage_name_split(name).map_err(|_not_a_name| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Invalid unbind-volume name '{name}', expected '<provider>:<volume>'."
        )
    })?;
    c.open_polkit_agent();
    let mut vl = connect_control(c, &args[1])?;
    call_storage_method(
        &mut vl,
        "RemoveStorage",
        Builder::new().string("name", name.as_str()),
        name,
    )
}

fn chainload_importctl(c: &Context, args: &[String]) -> Errno {
    if !c.quiet {
        log_notice!(
            "The 'machinectl {0}' command has been replaced by 'importctl -m {0}'. Redirecting invocation.",
            args[0]
        );
    }
    let mut l = vec!["importctl", "--class=machine"];
    for (set, option) in [
        (c.pager_flags.contains(PagerFlags::DISABLE), "--no-pager"),
        (!c.legend, "--no-legend"),
        (c.read_only, "--read-only"),
        (c.force, "--force"),
        (c.quiet, "--quiet"),
        (!c.ask_password, "--no-ask-password"),
    ] {
        if set {
            l.push(option);
        }
    }
    l.extend(["--verify", c.verify.as_str()]);
    if let Some(format) = &c.format {
        l.extend(["--format", format]);
    }
    let argv: Vec<String> = l
        .into_iter()
        .map(String::from)
        .chain(args.iter().cloned())
        .collect();
    log_debug!("Chainloading: {}", argv.join(" "));

    let e = invoke_callout_binary(const_concat!(BINDIR, "/importctl"), &argv);
    log_error_errno!(e, "Failed to invoke 'importctl'")
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help(Some(c.pager_flags))
}

const ITEMS: &[Item<Context>] = &[
    command(CommandDescription {
        names: &["machinectl"],
        abstract_: "Send control commands to or query the virtual machine and container registration manager.",
        man_pages: &["machinectl(1)"],
        ..CommandDescription::EMPTY
    }),
    verb_group("Machine Commands"),
    verb_default_noarg(
        verb_list_machines,
        "list",
        "List running VMs and containers",
    ),
    verb(
        verb_show_machine,
        "status",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Show VM/container details",
    ),
    verb(
        verb_show_machine,
        "show",
        &["[NAME…]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Show properties of one or more VMs/containers",
    ),
    verb(
        verb_start_machine,
        "start",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Start container as a service",
    ),
    verb(
        verb_login_machine,
        "login",
        &["[NAME]"],
        VERB_ANY,
        2,
        NO_FLAGS,
        "Get a login prompt in a container or on the local host",
    ),
    verb(
        verb_shell_machine,
        "shell",
        &["[[USER@]NAME [COMMAND…]]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Invoke a shell (or other command) in a container or on the local host",
    ),
    verb(
        verb_enable_machine,
        "enable",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Enable automatic container start at boot",
    ),
    verb(
        verb_enable_machine,
        "disable",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Disable automatic container start at boot",
    ),
    verb(
        verb_poweroff_machine,
        "poweroff",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Power off one or more machines",
    ),
    verb(
        verb_poweroff_machine,
        "stop",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "",
    ),
    verb(
        verb_reboot_machine,
        "reboot",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Reboot one or more machines",
    ),
    verb(
        verb_reboot_machine,
        "restart",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "",
    ),
    verb(
        verb_pause,
        "pause",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Pause one or more machines",
    ),
    verb(
        verb_resume,
        "resume",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Resume one or more paused machines",
    ),
    verb(
        verb_terminate_machine,
        "terminate",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Terminate one or more machines",
    ),
    verb(
        verb_kill_machine,
        "kill",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Send signal to processes of a machine",
    ),
    verb(
        verb_copy_files,
        "copy-to",
        &["NAME PATH [PATH]"],
        3,
        4,
        NO_FLAGS,
        "Copy files from the host to a container",
    ),
    verb(
        verb_copy_files,
        "copy-from",
        &["NAME PATH [PATH]"],
        3,
        4,
        NO_FLAGS,
        "Copy files from a container to the host",
    ),
    verb(
        verb_bind_mount,
        "bind",
        &["NAME PATH [PATH]"],
        3,
        4,
        NO_FLAGS,
        "Bind mount a path from the host into a container",
    ),
    verb_group("Image Commands"),
    verb(
        verb_list_images,
        "list-images",
        &[],
        VERB_ANY,
        1,
        NO_FLAGS,
        "Show available container and VM images",
    ),
    verb(
        verb_show_image,
        "image-status",
        &["[NAME…]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Show image details",
    ),
    verb(
        verb_show_image,
        "show-image",
        &["[NAME…]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Show properties of image",
    ),
    verb(
        verb_edit_settings,
        "edit",
        &["NAME|FILE…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Edit settings of one or more VMs/containers",
    ),
    verb(
        verb_cat_settings,
        "cat",
        &["NAME|FILE…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Show settings of one or more VMs/containers",
    ),
    verb(
        verb_clone_image,
        "clone",
        &["NAME NAME"],
        3,
        3,
        NO_FLAGS,
        "Clone an image",
    ),
    verb(
        verb_rename_image,
        "rename",
        &["NAME NAME"],
        3,
        3,
        NO_FLAGS,
        "Rename an image",
    ),
    verb(
        verb_read_only_image,
        "read-only",
        &["NAME [BOOL]"],
        2,
        3,
        NO_FLAGS,
        "Mark or unmark image read-only",
    ),
    verb(
        verb_remove_image,
        "remove",
        &["NAME…"],
        2,
        VERB_ANY,
        NO_FLAGS,
        "Remove an image",
    ),
    verb(
        verb_set_limit,
        "set-limit",
        &["[NAME] BYTES"],
        2,
        3,
        NO_FLAGS,
        "Set image or pool size limit (disk quota)",
    ),
    verb(
        verb_clean_images,
        "clean",
        &[],
        VERB_ANY,
        1,
        NO_FLAGS,
        "Remove hidden (or all) images",
    ),
    verb(
        verb_bind_volume,
        "bind-volume",
        &["MACHINE PROVIDER:VOLUME[:…]"],
        3,
        3,
        NO_FLAGS,
        "Attach a volume to a running machine",
    ),
    verb(
        verb_unbind_volume,
        "unbind-volume",
        &["MACHINE PROVIDER:VOLUME"],
        3,
        3,
        NO_FLAGS,
        "Detach a volume from a running machine",
    ),
    verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
];

const OPTIONS: &[Opt] = &[
    option_positional(),
    HELP,
    VERSION,
    HOST,
    MACHINE,
    option_long("system", "", "Connect to system machine manager"),
    option_long("user", "", "Connect to user machine manager"),
    option_long("value", "", "When showing properties, only print the value"),
    option("p", "property", "NAME", "Show only properties by this name"),
    option_short("P", "NAME", "Equivalent to --value --property=NAME"),
    option("a", "all", "", "Show all properties, including empty ones"),
    option("l", "full", "", "Do not ellipsize output"),
    option_long("kill-whom", "WHOM", "Whom to send signal to"),
    option("s", "signal", "SIGNAL", "Which signal to send"),
    option_long("uid", "USER", "Specify user ID to invoke shell as"),
    option(
        "E",
        "setenv",
        "VAR[=VALUE]",
        "Add an environment variable for shell",
    ),
    option_long("read-only", "", "Create read-only bind mount or clone"),
    option_long(
        "mkdir",
        "",
        "Create directory before bind mounting, if missing",
    ),
    option("n", "lines", "INTEGER", "Number of journal entries to show"),
    option_long(
        "max-addresses",
        "INTEGER",
        "Number of internet addresses to show at most",
    ),
    option(
        "o",
        "output",
        "STRING",
        "Change journal output mode (short, short-precise, short-iso, \
         short-iso-precise, short-full, short-monotonic, short-unix, short-delta, \
         json, json-pretty, json-sse, json-seq, cat, verbose, export, with-unit)",
    ),
    option_long(
        "force",
        "",
        "Replace target file when copying, if necessary",
    ),
    option_long(
        "now",
        "",
        "Start or power off container after enabling or disabling it",
    ),
    option_long(
        "runner",
        "RUNNER",
        "Select between nspawn and vmspawn as the runner",
    ),
    option_short("V", "", "Short for --runner=vmspawn"),
    option_long("verify", "MODE", ""),
    option_long("format", "FORMAT", ""),
    NO_PAGER,
    NO_LEGEND,
    NO_ASK_PASSWORD,
    option("q", "quiet", "", "Suppress output"),
    INTROSPECT_CLI,
];

static CLI: Cli<Context> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// `DUMP_STRING_TABLE()`
fn dump_names<T: Copy>(all: &[T], name: fn(T) -> &'static str) {
    for v in all {
        println!("{}", name(*v));
    }
}

/// `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    macro_rules! invalid {
        ($($arg:tt)*) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)*)) };
    }
    macro_rules! unknown {
        ($($arg:tt)*) => { return Err(log_full_errno_field!(LOG_ERR, Errno::EINVAL, $($arg)*)) };
    }
    let mut c = Context::new();
    let mut args: Vec<String> = Vec::new();

    // Options after the command for "shell" are meant for the command. So look at what the verb is first, and at one more
    // argument if it is that one.
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::ReturnPositionalArgs);
    while let Some(name) = opts.option_parse()? {
        match name {
            POSITIONAL => {
                let arg = opts.arg().to_owned();
                if args.is_empty() && arg != "shell" {
                    opts.set_mode(OptionParserMode::Normal);
                } else if !args.is_empty() {
                    opts.set_mode(OptionParserMode::StopAtFirstNonoption);
                }
                args.push(arg);
            }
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
                c.host = Some(opts.arg().into());
                c.transport = BusTransport::Machine;
            }
            "system" => c.runtime_scope = RuntimeScope::System,
            "user" => c.runtime_scope = RuntimeScope::User,
            "value" => c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE,
            "property" | "P" => {
                c.property.push(opts.arg().into());
                // Whoever asks for a property wants to see it, even if it is empty.
                c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY;
                if name == "P" {
                    c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE;
                }
            }
            "all" => {
                c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY;
                c.all = true;
            }
            "full" => c.full = true,
            "kill-whom" => c.kill_whom = Some(opts.arg().into()),
            "signal" => match parse_signal_argument(opts.arg())? {
                Some(signal) => c.signal = signal,
                None => return Ok(None),
            },
            "uid" => c.uid = Some(opts.arg().into()),
            "setenv" => {
                strv_env_replace_passthrough(&mut c.setenv, opts.arg()).map_err(|e| {
                    log_error_errno!(e, "Cannot assign environment variable {}", opts.arg())
                })?;
            }
            "read-only" => c.read_only = true,
            "mkdir" => c.mkdir = true,
            "lines" => match safe_atou(opts.arg()) {
                Ok(lines) => c.lines = lines,
                Err(_) => invalid!("Failed to parse lines '{}'", opts.arg()),
            },
            "max-addresses" => match safe_atou(opts.arg()) {
                _ if opts.arg() == "all" => c.max_addresses = u32::MAX,
                Ok(n) => c.max_addresses = n,
                Err(_) => invalid!("Invalid number of addresses: {}", opts.arg()),
            },
            "output" => {
                if opts.arg() == "help" {
                    dump_names(OutputMode::ALL, OutputMode::as_str);
                    return Ok(None);
                }
                match OutputMode::from_string(opts.arg()) {
                    Some(mode) => c.output = mode,
                    None => unknown!("Unknown output '{}'.", opts.arg()),
                }
                if c.output.is_json() {
                    c.legend = false;
                }
            }
            "force" => c.force = true,
            "now" => c.now = true,
            "runner" => match MachineRunner::from_string(opts.arg()) {
                Some(runner) => c.runner = runner,
                None => unknown!("Failed to parse --runner= setting: {}", opts.arg()),
            },
            "V" => c.runner = MachineRunner::Vmspawn,
            "verify" => {
                if opts.arg() == "help" {
                    dump_names(ImportVerify::ALL, ImportVerify::as_str);
                    return Ok(None);
                }
                match ImportVerify::from_string(opts.arg()) {
                    Some(verify) => c.verify = verify,
                    None => unknown!("Failed to parse --verify= setting: {}", opts.arg()),
                }
            }
            "format" => {
                if !matches!(
                    opts.arg(),
                    "uncompressed" | "xz" | "gzip" | "bzip2" | "zstd"
                ) {
                    invalid!("Unknown format: {}", opts.arg());
                }
                c.format = Some(opts.arg().into());
            }
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => c.legend = false,
            "no-ask-password" => c.ask_password = false,
            "quiet" => c.quiet = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!("the option {name} is not handled"),
        }
    }
    args.extend(opts.args());
    Ok(Some((c, args)))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: we have a single thread.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();

    let Some((mut c, args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    journal_browse_prepare();

    if let Some(verb) = args.first()
        && matches!(
            verb.as_str(),
            "import-tar"
                | "import-raw"
                | "import-fs"
                | "export-tar"
                | "export-raw"
                | "pull-tar"
                | "pull-raw"
                | "list-transfers"
                | "cancel-transfer"
        )
    {
        return Err(chainload_importctl(&c, &args));
    }

    let bus = bus_connect_transport(c.transport, c.host.as_deref(), c.runtime_scope)
        .map_err(|e| bus_log_connect_error(e, c.transport, c.runtime_scope))?;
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
    fn machine_specifications() {
        let mut c = Context::new();
        let parse = |c: &Context, s| parse_machine_uid(c, s).map(|(m, u)| format!("{u}@{m}"));
        assert_eq!(parse(&c, None).unwrap(), "@.host");
        assert_eq!(parse(&c, Some("foo")).unwrap(), "@foo");
        assert_eq!(parse(&c, Some("root@")).unwrap(), "root@.host");
        assert_eq!(parse(&c, Some("@foo")), Err(Errno::EINVAL));
        c.uid = Some("1000".into());
        assert_eq!(parse(&c, Some("foo")).unwrap(), "1000@foo");
        assert_eq!(parse(&c, Some("a@foo")).unwrap(), "a@foo");
    }

    #[test]
    fn options_after_the_command() {
        let parse = |s: &str| {
            let argv = std::iter::once("machinectl")
                .chain(s.split(' '))
                .map(OsString::from)
                .collect();
            parse_argv(argv)
                .unwrap()
                .map(|(c, args)| (c.quiet, args.join(" ")))
                .unwrap()
        };
        assert_eq!(
            parse("shell a@b -q /bin/ls -q x"),
            (true, "shell a@b /bin/ls -q x".into())
        );
        assert_eq!(
            parse("shell a@b /bin/ls -q"),
            (false, "shell a@b /bin/ls -q".into())
        );
        assert_eq!(parse("status a -q b"), (true, "status a b".into()));
    }
}
