//! busctl: `src/busctl/busctl.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

mod busctl_introspect;
mod xml;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::process::ExitCode;

use busctl_introspect::{IntrospectOps, Member, parse_xml_introspect};
use sd_basic::capsule_util::capsule_name_is_valid;
use sd_basic::errno::errno_of;
use sd_basic::escape::cescape;
use sd_basic::fdset::FdSet;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hostname_util::machine_spec_valid;
use sd_basic::log::{LOG_DEBUG, LOG_INFO};
use sd_basic::os_util::parse_os_release;
use sd_basic::parse_util::*;
use sd_basic::path_util::path_startswith;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::time::{USEC_INFINITY, Usec, now, parse_sec};
use sd_basic::user_util::uid_to_name;
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_error_errno_field, log_full_errno,
    log_info,
};
use sd_bus::bus_creds::*;
use sd_bus::bus_dump::{bus_creds_dump, bus_pcap_header, format_g};
use sd_bus::bus_internal::*;
use sd_bus::bus_objects::*;
use sd_bus::bus_signature::signature_element_length;
use sd_bus::bus_type::*;
use sd_bus::bus_util::*;
use sd_bus::{Basic, Bus, DumpFlags, Error, MatchRule, Message, Processed};
use sd_shared::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_red, ansi_normal, terminal_is_dumb,
};
use sd_shared::build::PROJECT_VERSION_FULL;
use sd_shared::daemon_util::sd_notify;
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::*;
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::*;
use sd_varlink::json::{self, FormatFlags, parse_json_argument};

const INTROSPECTABLE: Option<&str> = Some("org.freedesktop.DBus.Introspectable");
const PROPERTIES: Option<&str> = Some("org.freedesktop.DBus.Properties");

struct Args {
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    legend: bool,
    full: bool,
    address: Option<String>,
    unique: bool,
    acquired: bool,
    activatable: bool,
    show_machine: bool,
    matches: Vec<String>,
    transport: BusTransport,
    host: String,
    runtime_scope: RuntimeScope,
    snaplen: usize,
    list: bool,
    quiet: bool,
    verbose: bool,
    xml_interface: bool,
    expect_reply: bool,
    auto_start: bool,
    allow_interactive_authorization: bool,
    augment_creds: bool,
    watch_bind: bool,
    /// Zero for the default of whatever is waited for.
    timeout: Usec,
    destination: Option<String>,
    limit_messages: u64,
    limit_signals: u64,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            legend: true,
            full: false,
            address: None,
            unique: false,
            acquired: false,
            activatable: false,
            show_machine: false,
            matches: Vec::new(),
            transport: BusTransport::Local,
            host: String::new(),
            runtime_scope: RuntimeScope::System,
            snaplen: 4096,
            list: false,
            quiet: false,
            verbose: false,
            xml_interface: false,
            expect_reply: true,
            auto_start: true,
            allow_interactive_authorization: true,
            augment_creds: true,
            watch_bind: false,
            timeout: 0,
            destination: None,
            limit_messages: u64::MAX,
            limit_signals: 1,
        }
    }
}

impl Args {
    fn creds_flags(&self) -> u64 {
        if self.augment_creds {
            SD_BUS_CREDS_AUGMENT
        } else {
            0
        }
    }

    /// Whether to say what is going on besides printing the messages themselves.
    fn chatty(&self) -> bool {
        !self.quiet && !self.json_format_flags.enabled()
    }
}

/// Sends what is queued before it goes away.
struct Connection(Bus);

impl Deref for Connection {
    type Target = Bus;

    fn deref(&self) -> &Bus {
        &self.0
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.flush_close();
    }
}

fn acquire_bus(args: &Args, set_monitor: bool) -> Result<Connection> {
    let bus = Bus::new();
    let _ = bus.set_description("busctl".into());

    if set_monitor {
        bus.set_monitor(true);
        bus.negotiate_creds(true, SD_BUS_CREDS_ALL)
            .map_err(|e| log_error_errno!(e, "Failed to enable credentials"))?;
        bus.negotiate_timestamp(true);
        bus.negotiate_fds(true)
            .map_err(|e| log_error_errno!(e, "Failed to enable fds"))?;
    }

    bus.set_bus_client(true)
        .map_err(|e| log_error_errno!(e, "Failed to set bus client"))?;
    bus.set_watch_bind(args.watch_bind).map_err(|e| {
        let b = if args.watch_bind { "yes" } else { "no" };
        log_error_errno!(e, "Failed to set watch-bind setting to '{b}'")
    })?;

    // Keeps the runtime directory of the capsule from being replaced until we are connected.
    let mut _pin_fd = None;
    match (&args.address, args.transport) {
        (Some(address), _) => bus.set_address(address.clone()),
        (None, BusTransport::Local) if args.runtime_scope == RuntimeScope::User => {
            bus.set_address_user()
        }
        (None, BusTransport::Local) => {
            bus.set_address_system();
            Ok(())
        }
        (None, BusTransport::Remote) => bus.set_address_system_remote(&args.host),
        (None, BusTransport::Machine) => bus.set_address_machine(args.runtime_scope, &args.host),
        (None, BusTransport::Capsule) => {
            bus_set_address_capsule_bus(&bus, &args.host).map(|fd| _pin_fd = Some(fd))
        }
    }
    .map_err(|e| bus_log_address_error(e, args.transport))?;

    bus.start()
        .map_err(|e| bus_log_connect_error(e, args.transport, args.runtime_scope))?;
    Ok(Connection(bus))
}

fn notify_bus_error(e: &Error) {
    sd_notify(&format!("BUSERROR={}", e.name));
}

fn verb_list(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    const ACQUIRED: i64 = 1;
    const ACTIVATABLE: i64 = 2;

    const COLUMN_NAME: usize = 1;
    const COLUMN_PID: usize = 2;
    const COLUMN_MACHINE: usize = 9;

    if !args.unique && !args.acquired && !args.activatable {
        (args.unique, args.acquired, args.activatable) = (true, true, true);
    }

    let bus = acquire_bus(args, false)?;

    let list_error = |e: Error| log_error_errno!(e.errno(), "Failed to list names");
    let mut names = BTreeMap::new();
    if args.acquired || args.unique {
        names.extend(
            bus.list_names()
                .map_err(list_error)?
                .into_iter()
                .map(|n| (n, ACQUIRED)),
        );
    }
    if args.activatable {
        for name in bus.list_activatable_names().map_err(list_error)? {
            names.entry(name).or_insert(ACTIVATABLE);
        }
    }

    let mut table = Table::new(&[
        "activatable",
        "name",
        "pid",
        "process",
        "user",
        "connection",
        "unit",
        "session",
        "description",
        "machine",
    ]);
    if args.full {
        table.set_width(0);
    }
    table.set_align_percent(COLUMN_PID, 100);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_sort(&[COLUMN_NAME]);
    let n_displayed = COLUMN_MACHINE + args.show_machine as usize;
    table.set_display(&(COLUMN_NAME..n_displayed).collect::<Vec<_>>());

    for (name, how) in &names {
        if *how == ACTIVATABLE {
            table.add_many([
                Cell::int(*how),
                Cell::string(name),
                Cell::empty(),
                Cell::empty(),
                Cell::empty(),
                Cell::string("(activatable)").color(ansi_grey()),
            ]);
            table.fill_empty(0);
            continue;
        }

        if !(if name.starts_with(':') {
            args.unique
        } else {
            args.acquired
        }) {
            continue;
        }

        table.add_many([Cell::int(*how), Cell::string(name)]);

        let mask = args.creds_flags()
            | SD_BUS_CREDS_EUID
            | SD_BUS_CREDS_PID
            | SD_BUS_CREDS_COMM
            | SD_BUS_CREDS_UNIQUE_NAME
            | SD_BUS_CREDS_UNIT
            | SD_BUS_CREDS_SESSION
            | SD_BUS_CREDS_DESCRIPTION;
        match bus.get_name_creds(name, mask) {
            Err(e) => {
                log_debug_errno!(
                    e.errno(),
                    "Failed to acquire credentials of service {name}, ignoring"
                );
                table.fill_empty(COLUMN_MACHINE);
            }
            Ok(creds) => {
                match creds.pid() {
                    Ok(pid) => table.add_many([
                        Cell::new(CellData::Pid(pid)),
                        Cell::string(creds.comm().unwrap_or("n/a")),
                    ]),
                    Err(_) => table.add_many([Cell::empty(), Cell::empty()]),
                }
                table.add(Cell::opt_string(creds.euid().ok().map(uid_to_name)));
                table.add_many([
                    Cell::opt_string(creds.unique_name().ok()),
                    Cell::opt_string(creds.unit().ok()),
                    Cell::opt_string(creds.session().ok()),
                    Cell::opt_string(creds.description().ok()),
                ]);
            }
        }

        if args.show_machine {
            match bus.get_name_machine_id(name) {
                Ok(id) => {
                    table.add(Cell::new(CellData::Id128(id)));
                    continue;
                }
                Err(e) => {
                    log_debug_errno!(
                        e.errno(),
                        "Failed to acquire credentials of service {name}, ignoring"
                    );
                }
            }
        }
        table.fill_empty(0);
    }

    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}

/// `l` is sorted and starts with `path`, or with what is below it.
fn print_subtree(prefix: &str, path: &str, l: &[String]) {
    let mut l = &l[l.iter().take_while(|p| *p == path).count()..];

    while let Some(first) = l.first() {
        if path_startswith(first, path).is_none() {
            break;
        }
        let n = 1 + l[1..]
            .iter()
            .take_while(|p| path_startswith(p, first).is_some())
            .count();
        let has_more = l.get(n).is_some_and(|p| path_startswith(p, path).is_some());

        println!(
            "{prefix}{} {first}",
            glyph(if has_more {
                Glyph::TreeBranch
            } else {
                Glyph::TreeRight
            })
        );
        let below = glyph(if has_more {
            Glyph::TreeVertical
        } else {
            Glyph::TreeSpace
        });
        print_subtree(&format!("{prefix}{below}"), first, l);
        l = &l[n..];
    }
}

fn print_tree(args: &Args, l: &[String]) {
    if args.list {
        for path in l {
            println!("{path}");
        }
    } else if l.is_empty() {
        println!("No objects discovered.");
    } else if l == ["/"] {
        println!("Only root object discovered.");
    } else {
        print_subtree("", "/", l);
    }
}

struct Paths<'a>(&'a mut BTreeSet<String>);

impl IntrospectOps for Paths<'_> {
    fn on_path(&mut self, path: &str) -> Result {
        self.0.insert(path.into());
        Ok(())
    }
}

fn find_nodes(bus: &Bus, service: &str, path: &str, paths: &mut BTreeSet<String>) -> Result {
    let reply = bus
        .call_method(Some(service), path, INTROSPECTABLE, "Introspect", &())
        .map_err(|e| {
            notify_bus_error(&e);
            println!(
                "{}Failed to introspect object {path} of service {service}: {}{}",
                ansi_highlight_red(),
                e.bus_error_message(),
                ansi_normal()
            );
            e.errno()
        })?;
    let xml: &str = reply.read().map_err(bus_log_parse_error)?;
    parse_xml_introspect(path, xml, &mut Paths(paths))
}

fn tree_one(args: &Args, bus: &Bus, service: &str) -> Result {
    let mut paths = BTreeSet::from(["/".to_string()]);
    let (mut done, mut failed) = (BTreeSet::new(), BTreeSet::new());
    let mut r = Ok(());

    while let Some(p) = paths.pop_first() {
        if done.contains(&p) || failed.contains(&p) {
            continue;
        }
        let q = find_nodes(bus, service, &p, &mut paths);
        if q.is_ok() { &mut done } else { &mut failed }.insert(p);
        r = r.and(q);
    }

    pager_open(args.pager_flags);
    print_tree(args, &done.into_iter().collect::<Vec<_>>());
    let _ = sd_basic::stdio::stdout().flush();
    r
}

fn verb_tree(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let services = &argv[1..];
    if let Some(service) = services.iter().find(|s| !service_name_is_valid(s)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid bus service name: {service}"
        ));
    }

    if !args.unique && !args.acquired {
        args.acquired = true;
    }

    let bus = acquire_bus(args, false)?;

    // The first failure is what is returned, but does not keep us from looking at the others.
    let mut r = Ok(());
    if !services.is_empty() {
        for (i, service) in services.iter().enumerate() {
            if i > 0 {
                println!();
            }
            if services.len() > 1 {
                pager_open(args.pager_flags);
                println!("Service {}{service}{}:", ansi_highlight(), ansi_normal());
            }
            r = r.and(tree_one(args, &bus, service));
        }
    } else {
        let names = bus
            .list_names()
            .map_err(|e| log_error_errno!(e.errno(), "Failed to get name list"))?;
        pager_open(args.pager_flags);
        for (i, name) in names.iter().enumerate() {
            if name.starts_with(':') && !(args.unique && args.acquired) {
                continue;
            }
            if i > 0 {
                println!();
            }
            println!("Service {}{name}{}:", ansi_highlight(), ansi_normal());
            r = r.and(tree_one(args, &bus, name));
        }
    }
    r.map(|()| 0)
}

/// Appends the values in the form `message_append_cmdline()` takes them. Returns whether whatever
/// comes next has to be separated by a space.
fn format_cmdline(m: &Message, f: &mut String, mut needs_space: bool) -> Result<bool> {
    fn put(f: &mut String, needs_space: bool, s: &str) {
        if needs_space {
            f.push(' ');
        }
        f.push_str(s);
    }

    while let Some((type_, contents)) = m.peek_type()? {
        if bus_type_is_container(type_) {
            let contents = contents.as_deref();
            m.enter_container(type_, contents)?;

            if type_ == SD_BUS_TYPE_ARRAY {
                let mut n = 0;
                while m.skip(contents)? {
                    n += 1;
                }
                m.rewind(false)?;
                put(f, needs_space, &n.to_string());
                needs_space = true;
            } else if type_ == SD_BUS_TYPE_VARIANT {
                put(f, needs_space, contents.unwrap_or_default());
                needs_space = true;
            }

            needs_space = format_cmdline(m, f, needs_space)?;
            m.exit_container()?;
            continue;
        }

        let s = match m.read_basic(type_)?.ok_or(Errno::ENXIO)? {
            Basic::Byte(x) => x.to_string(),
            Basic::Boolean(x) => x.to_string(),
            Basic::Int16(x) => x.to_string(),
            Basic::Uint16(x) => x.to_string(),
            Basic::Int32(x) => x.to_string(),
            Basic::Uint32(x) => x.to_string(),
            Basic::Int64(x) => x.to_string(),
            Basic::Uint64(x) => x.to_string(),
            Basic::Double(x) => format_g(x),
            Basic::String(s) | Basic::ObjectPath(s) | Basic::Signature(s) => {
                format!("\"{}\"", cescape(s))
            }
            Basic::UnixFd(fd) => fd.as_raw_fd().to_string(),
        };
        put(f, needs_space, &s);
        needs_space = true;
    }
    Ok(needs_space)
}

/// Interface, type, name and signature. This is the order members are shown in.
type MemberKey = (String, &'static str, Option<String>, Option<String>);

#[derive(Default)]
struct MemberInfo {
    result: Option<String>,
    value: Option<String>,
    writable: bool,
    flags: u64,
}

#[derive(Default)]
struct Members(BTreeMap<MemberKey, MemberInfo>);

impl Members {
    fn insert(&mut self, type_: &'static str, interface: &str, m: &Member) -> Result {
        let key = (
            interface.into(),
            type_,
            Some(m.name.clone()),
            m.signature.clone(),
        );
        let info = MemberInfo {
            result: m.result.clone(),
            value: None,
            writable: m.writable,
            flags: m.flags,
        };
        if self.0.insert(key, info).is_some() {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Invalid introspection data: duplicate {type_} '{}' on interface '{interface}'.",
                m.name
            ));
        }
        Ok(())
    }
}

impl IntrospectOps for Members {
    fn on_interface(&mut self, interface: &str, flags: u64) -> Result {
        let info = MemberInfo {
            flags,
            ..Default::default()
        };
        if self
            .0
            .insert((interface.into(), "interface", None, None), info)
            .is_some()
        {
            return Err(log_error_synthetic!(
                Errno::EEXIST,
                "Invalid introspection data: duplicate interface '{interface}'."
            ));
        }
        Ok(())
    }

    fn on_method(&mut self, interface: &str, m: &Member) -> Result {
        self.insert("method", interface, m)
    }

    fn on_signal(&mut self, interface: &str, m: &Member) -> Result {
        self.insert("signal", interface, m)
    }

    fn on_property(&mut self, interface: &str, m: &Member) -> Result {
        self.insert("property", interface, m)
    }
}

fn members_flags_to_string(m: &MemberInfo) -> Option<String> {
    let map = [
        (m.flags & SD_BUS_VTABLE_DEPRECATED != 0, "deprecated"),
        (m.flags & SD_BUS_VTABLE_METHOD_NO_REPLY != 0, "no-reply"),
        (m.flags & SD_BUS_VTABLE_PROPERTY_CONST != 0, "const"),
        (
            m.flags & SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE != 0,
            "emits-change",
        ),
        (
            m.flags & SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION != 0,
            "emits-invalidation",
        ),
        (m.writable, "writable"),
    ];
    let l: Vec<&str> = map.iter().filter(|(b, _)| *b).map(|(_, s)| *s).collect();
    (!l.is_empty()).then(|| l.join(" "))
}

/// Sets the values of the properties that GetAll() returned.
fn read_property_values(reply: &Message, interface: &str, members: &mut Members) -> Result {
    reply.enter_container(SD_BUS_TYPE_ARRAY, Some("{sv}"))?;
    while reply.enter_container(SD_BUS_TYPE_DICT_ENTRY, Some("sv"))? {
        let name: &str = reply.read()?;
        let Some((SD_BUS_TYPE_VARIANT, Some(contents))) = reply.peek_type()? else {
            return Err(Errno::EINVAL);
        };
        reply.enter_container(SD_BUS_TYPE_VARIANT, Some(&contents))?;
        let mut value = String::new();
        format_cmdline(reply, &mut value, false)?;

        let key = (
            interface.to_string(),
            "property",
            Some(name.to_string()),
            Some(contents),
        );
        if let Some(m) = members.0.get_mut(&key) {
            m.value = Some(value);
        }
        reply.exit_container()?;
        reply.exit_container()?;
    }
    reply.exit_container()
}

fn verb_introspect(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (service, object, only) = (&argv[1], &argv[2], argv.get(3));

    let bus = acquire_bus(args, false)?;

    let reply_xml = bus
        .call_method(Some(service), object, INTROSPECTABLE, "Introspect", &())
        .map_err(|e| {
            notify_bus_error(&e);
            log_error_errno_field!(
                e,
                "Failed to introspect object {object} of service {service}: {}",
                e.bus_error_message()
            );
            e.errno()
        })?;
    let xml: &str = reply_xml.read().map_err(bus_log_parse_error)?;

    if args.xml_interface {
        pager_open(args.pager_flags);
        println!("{xml}");
        return Ok(0);
    }

    let mut members = Members::default();
    parse_xml_introspect(object, xml, &mut members)?;

    let properties: Vec<MemberKey> = members
        .0
        .keys()
        .filter(|(_, t, ..)| *t == "property")
        .cloned()
        .collect();
    for key in properties {
        let interface = &key.0;
        if members.0[&key].value.is_some() || only.is_some_and(|i| i != interface) {
            continue;
        }
        let reply = bus
            .call_method(
                Some(service),
                object,
                PROPERTIES,
                "GetAll",
                &(interface.as_str(),),
            )
            .map_err(|e| {
                notify_bus_error(&e);
                log_error_errno_field!(
                    e,
                    "Failed to get all properties on interface {interface}: {}",
                    e.bus_error_message()
                );
                e.errno()
            })?;
        read_property_values(&reply, interface, &mut members).map_err(bus_log_parse_error)?;
    }

    let mut table = Table::new(&["name", "type", "signature", "result/value", "flags"]);
    if args.full {
        table.set_width(0);
    }
    let value_header = table.header_cell(3);
    *value_header = value_header
        .clone()
        .maximum_width(if args.full { 100 } else { 40 });
    table.set_header(args.legend);
    table.set_ersatz_string(TableErsatz::Dash);

    for ((interface, type_, name, signature), m) in &members.0 {
        if only.is_some_and(|i| i != interface || *type_ == "interface") {
            continue;
        }
        table.add(match name {
            None => Cell::string(interface).color(ansi_highlight()),
            Some(name) => Cell::string(format!(".{name}")),
        });
        table.add_many([
            Cell::string(*type_),
            Cell::opt_string(signature.as_deref()),
            Cell::opt_string(m.value.as_deref().or(m.result.as_deref())),
            Cell::opt_string(members_flags_to_string(m)),
        ]);
    }

    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}

type DumpFunc = fn(&Args, &Message) -> Result<Vec<u8>>;

fn message_dump(_: &Args, m: &Message) -> Result<Vec<u8>> {
    m.dump(DumpFlags::WITH_HEADER)
        .map(String::into_bytes)
        .map_err(|e| log_error_errno!(e, "Failed to dump DBus message"))
}

fn message_pcap(args: &Args, m: &Message) -> Result<Vec<u8>> {
    Ok(m.pcap_frame(args.snaplen))
}

fn message_json(args: &Args, m: &Message) -> Result<Vec<u8>> {
    let v = m
        .dump_json(DumpFlags::WITH_HEADER)
        .map_err(|e| log_error_errno!(e, "Failed to build JSON object from DBus message"))?;
    let mut out = Vec::new();
    json::dump(Some(&v), args.json_format_flags, &mut out)
        .map_err(|e| log_error_errno!(e, "Failed to show JSON object"))?;
    Ok(out)
}

fn become_monitor(args: &Args, bus: &Bus, services: &[String]) -> Result {
    let mut message = bus
        .new_method_call(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus.Monitoring"),
            "BecomeMonitor",
        )
        .map_err(bus_log_create_error)?;

    let mut rules = Vec::new();
    for service in services {
        if !service_name_is_valid(service) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Invalid service name '{service}'"
            ));
        }
        rules.push(format!("sender='{service}'"));
        rules.push(format!("destination='{service}'"));
    }
    rules.extend(args.matches.iter().cloned());
    message
        .append_args(&(rules, 0u32))
        .map_err(bus_log_create_error)?;

    bus.call(message, args.timeout).map_err(|e| {
        notify_bus_error(&e);
        log_error_errno_field!(
            e,
            "Call to org.freedesktop.DBus.Monitoring.BecomeMonitor failed: {}",
            e.bus_error_message()
        );
        e.errno()
    })?;
    Ok(())
}

/// Returns the first error in writing the output, which only `capture` minds.
fn monitor(args: &mut Args, argv: &[String], dump: DumpFunc) -> Result<Result> {
    let bus = acquire_bus(args, true)?;
    let end = if args.timeout > 0 {
        now(libc::CLOCK_MONOTONIC).saturating_add(args.timeout)
    } else {
        USEC_INFINITY
    };

    become_monitor(args, &bus, &argv[1..])?;
    let unique_name = bus
        .get_unique_name()
        .map_err(|e| log_error_errno!(e, "Failed to get unique name"))?;

    if args.chatty() {
        log_info!("Monitoring bus message stream.");
    }
    sd_notify("READY=1");

    let mut is_monitor = false;
    let mut written = Ok(());
    loop {
        match bus
            .process()
            .map_err(|e| log_error_errno!(e, "Failed to process bus"))?
        {
            Processed::Message(m) if !is_monitor => {
                // What comes before the bus takes our name away still was addressed to us.
                if m.is_signal(Some("org.freedesktop.DBus"), Some("NameLost")) {
                    let name: &str = m.read().map_err(bus_log_parse_error)?;
                    is_monitor = name == unique_name;
                }
                continue;
            }
            Processed::Message(m) => {
                if let Ok(out) = dump(args, &m) {
                    let mut stdout = sd_basic::stdio::stdout();
                    let r = stdout.write_all(&out).and_then(|()| stdout.flush());
                    written = written.and(r.map_err(|e| errno_of(&e)));
                }

                if args.limit_messages != u64::MAX {
                    args.limit_messages -= 1;
                    if args.limit_messages == 0 {
                        if args.chatty() {
                            log_info!("Received requested maximum number of messages, exiting.");
                        }
                        return Ok(written);
                    }
                }

                if m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Disconnected")) {
                    if args.chatty() {
                        log_info!("Connection terminated, exiting.");
                    }
                    return Ok(written);
                }
                continue;
            }
            Processed::Progress => continue,
            Processed::Idle => (),
        }

        let left = match end {
            USEC_INFINITY => USEC_INFINITY,
            end => end.saturating_sub(now(libc::CLOCK_MONOTONIC)),
        };
        let r = bus
            .wait(left)
            .map_err(|e| log_error_errno!(e, "Failed to wait for bus"))?;
        if !r && args.timeout > 0 && now(libc::CLOCK_MONOTONIC) >= end {
            if args.chatty() {
                log_info!("Timed out waiting for messages, exiting.");
            }
            return Ok(written);
        }
    }
}

fn verb_monitor(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let dump = if args.json_format_flags.enabled() {
        message_json
    } else {
        message_dump
    };
    let _ = monitor(args, argv, dump)?;
    Ok(0)
}

fn verb_capture(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if isatty_safe(std::os::fd::AsFd::as_fd(&sd_basic::stdio::stdout())) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Refusing to write message data to console, please redirect output to a file."
        ));
    }

    let osname = match parse_os_release(None, ["PRETTY_NAME"]) {
        Ok([osname]) => osname,
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_INFO
            };
            log_full_errno!(level, e, "Failed to read os-release file, ignoring");
            None
        }
    };
    let info = format!("busctl (systemd) {PROJECT_VERSION_FULL} (Git {PROJECT_VERSION_FULL})");
    let header = bus_pcap_header(args.snaplen, osname.as_deref(), Some(&info));
    let header_written = sd_basic::stdio::stdout()
        .write_all(&header)
        .map_err(|e| errno_of(&e));

    monitor(args, argv, message_pcap)?
        .and(header_written)
        .and_then(|()| sd_basic::stdio::stdout().flush().map_err(|e| errno_of(&e)))
        .map_err(|e| log_error_errno!(e, "Couldn't write capture file"))?;
    Ok(0)
}

fn verb_status(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args, false)?;
    pager_open(args.pager_flags);

    let mask = args.creds_flags() | SD_BUS_CREDS_ALL;
    let creds = match argv.get(1).filter(|s| !s.is_empty()) {
        Some(service) => match parse_pid(service) {
            Ok(pid) => Creds::new_from_pid(pid, SD_BUS_CREDS_ALL),
            Err(_) => bus.get_name_creds(service, mask).map_err(|e| e.errno()),
        },
        None => {
            let (h, n) = (ansi_highlight(), ansi_normal());
            if let Some(address) = bus.address() {
                println!("BusAddress={h}{address}{n}");
            }
            if let Some(scope) = bus.scope() {
                println!("BusScope={h}{scope}{n}");
            }
            if let Ok(bus_id) = bus.bus_id() {
                println!("BusID={h}{bus_id}{n}");
            }
            bus.get_owner_creds(mask)
        }
    }
    .map_err(|e| log_error_errno!(e, "Failed to get credentials"))?;

    print!("{}", bus_creds_dump(&creds, false));
    Ok(0)
}

/// What is left of the command line, and the file descriptors we were started with.
struct Parameters<'a> {
    rest: &'a [String],
    passed_fdset: Option<FdSet>,
}

impl<'a> Parameters<'a> {
    fn new(rest: &'a [String]) -> Self {
        Self {
            rest,
            passed_fdset: None,
        }
    }

    fn check_end(&self) -> Result {
        if !self.rest.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Too many parameters for signature."
            ));
        }
        Ok(())
    }
}

fn message_append_cmdline(m: &mut Message, mut signature: &str, p: &mut Parameters<'_>) -> Result {
    fn parsed<T>(r: Result<T>, v: &str, what: &str) -> Result<T> {
        r.map_err(|e| log_error_errno!(e, "Failed to parse '{v}' as {what}"))
    }

    while let Some(&t) = signature.as_bytes().first() {
        let Some((v, rest)) = p.rest.split_first() else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Too few parameters for signature."
            ));
        };
        let v = v.as_str();

        if matches!(t, SD_BUS_TYPE_STRUCT_BEGIN | SD_BUS_TYPE_DICT_ENTRY_BEGIN) {
            let k = signature_element_length(signature)
                .and_then(|k| if k < 2 { Err(Errno::ERANGE) } else { Ok(k) })
                .map_err(|e| log_error_errno!(e, "Invalid struct/dict entry signature"))?;
            let s = &signature[1..k - 1];
            let type_ = if t == SD_BUS_TYPE_STRUCT_BEGIN {
                SD_BUS_TYPE_STRUCT
            } else {
                SD_BUS_TYPE_DICT_ENTRY
            };
            m.open_container(type_, s).map_err(bus_log_create_error)?;
            message_append_cmdline(m, s, p)?;
            m.close_container().map_err(bus_log_create_error)?;
            signature = &signature[k..];
            continue;
        }

        if !t.is_ascii() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown signature type {t}."
            ));
        }
        signature = &signature[1..];
        p.rest = rest;

        let basic = match t {
            SD_BUS_TYPE_BOOLEAN => Basic::Boolean(parsed(parse_boolean(v), v, "boolean")?),
            SD_BUS_TYPE_BYTE => {
                Basic::Byte(parsed(safe_atou8(v), v, "byte (unsigned 8-bit integer)")?)
            }
            SD_BUS_TYPE_INT16 => Basic::Int16(parsed(safe_atoi16(v), v, "signed 16-bit integer")?),
            SD_BUS_TYPE_UINT16 => {
                Basic::Uint16(parsed(safe_atou16(v), v, "unsigned 16-bit integer")?)
            }
            SD_BUS_TYPE_INT32 => Basic::Int32(parsed(safe_atoi(v), v, "signed 32-bit integer")?),
            SD_BUS_TYPE_UINT32 => {
                Basic::Uint32(parsed(safe_atou(v), v, "unsigned 32-bit integer")?)
            }
            SD_BUS_TYPE_INT64 => Basic::Int64(parsed(safe_atoi64(v), v, "signed 64-bit integer")?),
            SD_BUS_TYPE_UINT64 => {
                Basic::Uint64(parsed(safe_atou64(v), v, "unsigned 64-bit integer")?)
            }
            SD_BUS_TYPE_DOUBLE => {
                Basic::Double(parsed(safe_atod(v), v, "double precision floating point")?)
            }
            SD_BUS_TYPE_STRING => Basic::String(v),
            SD_BUS_TYPE_OBJECT_PATH => Basic::ObjectPath(v),
            SD_BUS_TYPE_SIGNATURE => Basic::Signature(v),

            SD_BUS_TYPE_ARRAY => {
                let n = safe_atou(v).map_err(|e| {
                    log_error_errno!(e, "Failed to parse '{v}' number of array entries")
                })?;
                let k = signature_element_length(signature)
                    .map_err(|e| log_error_errno!(e, "Invalid array signature"))?;
                let (s, rest) = signature.split_at(k);
                m.open_container(SD_BUS_TYPE_ARRAY, s)
                    .map_err(bus_log_create_error)?;
                for _ in 0..n {
                    message_append_cmdline(m, s, p)?;
                }
                m.close_container().map_err(bus_log_create_error)?;
                signature = rest;
                continue;
            }

            SD_BUS_TYPE_VARIANT => {
                m.open_container(SD_BUS_TYPE_VARIANT, v)
                    .map_err(bus_log_create_error)?;
                message_append_cmdline(m, v, p)?;
                m.close_container().map_err(bus_log_create_error)?;
                continue;
            }

            SD_BUS_TYPE_UNIX_FD => {
                let fd = parsed(parse_fd(v), v, "a file descriptor")?;
                let set = match &mut p.passed_fdset {
                    Some(set) => set,
                    none => none.insert(
                        FdSet::new_fill(Some(false))
                            .map_err(|e| log_error_errno!(e, "Failed to create fd set"))?,
                    ),
                };
                let fd = set.get(fd).ok_or_else(|| {
                    log_error_synthetic!(
                        Errno::EBADF,
                        "Failed to find file descriptor '{v}' among passed file descriptors."
                    )
                })?;
                m.append_basic(Basic::UnixFd(fd))
                    .map_err(bus_log_create_error)?;
                continue;
            }

            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Unknown signature type {}.",
                    t as char
                ));
            }
        };
        m.append_basic(basic).map_err(bus_log_create_error)?;
    }
    Ok(())
}

fn bus_message_dump(args: &Args, m: &Message, flags: DumpFlags) -> Result {
    let subtree_only = flags.contains(DumpFlags::SUBTREE_ONLY);
    m.rewind(!subtree_only)
        .map_err(|e| log_error_errno!(e, "Failed to rewind"))?;

    let contents = if subtree_only {
        let (_, contents) = m
            .peek_type()
            .map_err(bus_log_parse_error)?
            .unwrap_or_default();
        m.enter_container(SD_BUS_TYPE_VARIANT, contents.as_deref())
            .map_err(bus_log_parse_error)?;
        contents.unwrap_or_default()
    } else {
        if m.is_empty() || args.quiet {
            return Ok(());
        }
        m.signature(true)
    };

    if args.json_format_flags.enabled() {
        if args
            .json_format_flags
            .intersects(FormatFlags::PRETTY | FormatFlags::PRETTY_AUTO)
        {
            pager_open(args.pager_flags);
        }
        let v = m
            .dump_json(flags)
            .map_err(|e| log_error_errno!(e, "Failed to dump DBus message to JSON object"))?;
        json::dump_stdout(Some(&v), args.json_format_flags)
            .map_err(|e| log_error_errno!(e, "Failed to dump JSON object"))?;
    } else if args.verbose {
        pager_open(args.pager_flags);
        let s = m
            .dump(flags)
            .map_err(|e| log_error_errno!(e, "Failed to dump DBus message"))?;
        print!("{s}");
    } else {
        let mut s = String::new();
        format_cmdline(m, &mut s, false).map_err(bus_log_parse_error)?;
        println!("{contents} {s}");
    }

    if subtree_only {
        m.exit_container().map_err(bus_log_parse_error)?;
    }
    Ok(())
}

fn check_object(
    service: Option<&str>,
    path: &str,
    interface: &str,
    member: Option<&str>,
) -> Result {
    let (what, name) = if let Some(service) = service.filter(|s| !service_name_is_valid(s)) {
        ("service name", service)
    } else if !object_path_is_valid(path) {
        ("object path", path)
    } else if !interface_name_is_valid(interface) {
        ("interface name", interface)
    } else if let Some(member) = member.filter(|m| !member_name_is_valid(m)) {
        ("member name", member)
    } else {
        return Ok(());
    };
    Err(log_error_synthetic!(
        Errno::EINVAL,
        "Invalid {what}: {name}"
    ))
}

/// The optional signature at the start of `argv`, and the values for it.
fn append_optional_arguments(m: &mut Message, argv: &[String]) -> Result {
    match argv.split_first() {
        Some((signature, values)) if !signature.is_empty() => {
            let mut p = Parameters::new(values);
            message_append_cmdline(m, signature, &mut p)?;
            p.check_end()
        }
        _ => Ok(()),
    }
}

fn verb_call(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args, false)?;

    let (service, path, interface, member) = (&argv[1], &argv[2], &argv[3], &argv[4]);
    check_object(Some(service), path, interface, Some(member))?;

    let mut m = bus
        .new_method_call(Some(service), path, Some(interface), member)
        .and_then(|mut m| {
            m.set_expect_reply(args.expect_reply)?;
            m.set_auto_start(args.auto_start)?;
            m.set_allow_interactive_authorization(args.allow_interactive_authorization)?;
            Ok(m)
        })
        .map_err(bus_log_create_error)?;
    append_optional_arguments(&mut m, &argv[5..])?;

    if !args.expect_reply {
        bus.send(m)
            .map_err(|e| log_error_errno!(e, "Failed to send message"))?;
        return Ok(0);
    }

    let reply = bus.call(m, args.timeout).map_err(|e| {
        notify_bus_error(&e);
        log_error_errno_field!(e, "Call failed: {}", e.bus_error_message());
        e.errno()
    })?;
    bus_message_dump(args, &reply, DumpFlags::empty())?;
    Ok(0)
}

fn verb_emit(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args, false)?;

    let mut m = bus
        .new_signal(&argv[1], &argv[2], &argv[3])
        .and_then(|mut m| {
            if let Some(destination) = &args.destination {
                m.set_destination(destination)?;
            }
            m.set_auto_start(args.auto_start)?;
            Ok(m)
        })
        .map_err(bus_log_create_error)?;
    append_optional_arguments(&mut m, &argv[4..])?;

    bus.send(m)
        .map_err(|e| log_error_errno!(e, "Failed to send signal"))?;
    Ok(0)
}

fn verb_get_property(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (service, path, interface) = (&argv[1], &argv[2], argv[3].as_str());
    check_object(Some(service), path, interface, None)?;

    let bus = acquire_bus(args, false)?;

    for property in &argv[4..] {
        let reply = bus
            .call_method(
                Some(service),
                path,
                PROPERTIES,
                "Get",
                &(interface, property.as_str()),
            )
            .map_err(|e| {
                notify_bus_error(&e);
                log_error_errno_field!(
                    e,
                    "Failed to get property {property} on interface {interface}: {}",
                    e.bus_error_message()
                );
                e.errno()
            })?;
        bus_message_dump(args, &reply, DumpFlags::SUBTREE_ONLY)?;
    }
    Ok(0)
}

fn verb_wait(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let sender = (argv.len() == 5).then(|| argv[1].as_str());
    let [path, interface, member] = &argv[argv.len() - 3..] else {
        return Err(Errno::EINVAL);
    };
    check_object(sender, path, interface, Some(member))?;

    let bus = acquire_bus(args, false)?;

    let rule = MatchRule::signal(sender, Some(path), Some(interface), Some(member))
        .map_err(Error::from)
        .and_then(|rule| bus.add_match(&rule.to_string()).map(|()| rule))
        .map_err(|e| {
            log_error_errno!(
                e.errno(),
                "Failed to match signal {member} on interface {interface}"
            )
        })?;

    let end = if args.timeout > 0 {
        now(libc::CLOCK_MONOTONIC).saturating_add(args.timeout)
    } else {
        USEC_INFINITY
    };
    sd_notify("READY=1");

    loop {
        match bus
            .process()
            .map_err(|e| log_error_errno!(e, "Failed to process bus"))?
        {
            Processed::Message(m) => {
                if m.is_signal(Some("org.freedesktop.DBus.Local"), Some("Disconnected")) {
                    // Nothing can come anymore, but we were asked to wait.
                    sleep_until(end);
                    return Ok(0);
                }
                if !rule.matches(&m) {
                    bus.process_unhandled(&m)
                        .map_err(|e| log_error_errno!(e, "Failed to process bus"))?;
                    continue;
                }
                bus_message_dump(args, &m, DumpFlags::empty())?;
                if args.limit_signals != u64::MAX {
                    args.limit_signals -= 1;
                    if args.limit_signals == 0 {
                        if args.chatty() {
                            log_info!("Received requested maximum number of signals, exiting.");
                        }
                        return Ok(0);
                    }
                }
                continue;
            }
            Processed::Progress => continue,
            Processed::Idle => (),
        }

        let left = match end {
            USEC_INFINITY => USEC_INFINITY,
            end => end.saturating_sub(now(libc::CLOCK_MONOTONIC)),
        };
        if left == 0 {
            return Ok(0);
        }
        bus.wait(left)
            .map_err(|e| log_error_errno!(e, "Failed to wait for bus"))?;
    }
}

fn sleep_until(end: Usec) {
    loop {
        let left = end.saturating_sub(now(libc::CLOCK_MONOTONIC));
        if left == 0 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_micros(left));
    }
}

fn verb_set_property(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let (service, path, interface, property) =
        (&argv[1], &argv[2], argv[3].as_str(), argv[4].as_str());
    let signature = argv[5].as_str();
    check_object(Some(service), path, interface, None)?;

    let bus = acquire_bus(args, false)?;

    let mut m = bus
        .new_method_call(Some(service), path, PROPERTIES, "Set")
        .and_then(|mut m| {
            m.append_args(&(interface, property))?;
            m.open_container(SD_BUS_TYPE_VARIANT, signature)?;
            Ok(m)
        })
        .map_err(bus_log_create_error)?;
    let mut p = Parameters::new(&argv[6..]);
    message_append_cmdline(&mut m, signature, &mut p)?;
    m.close_container().map_err(bus_log_create_error)?;
    p.check_end()?;

    bus.call(m, args.timeout).map_err(|e| {
        notify_bus_error(&e);
        log_error_errno_field!(
            e,
            "Failed to set property {property} on interface {interface}: {}",
            e.bus_error_message()
        );
        e.errno()
    })?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["busctl"],
        abstract_: "Introspect the D-Bus IPC bus.",
        man_pages: &["busctl(1)"],
        // The verb table is very wide.
        flags: CommandFlags::HELP_SEPARATE,
        ..CommandDescription::EMPTY
    }),
    verb_default_noarg(verb_list, "list", "List bus names"),
    verb(
        verb_tree,
        "tree",
        &["[SERVICE…]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Show object tree of service",
    ),
    verb(
        verb_introspect,
        "introspect",
        &["SERVICE OBJECT [INTERFACE]"],
        3,
        4,
        NO_FLAGS,
        "Introspect an object",
    ),
    verb(
        verb_monitor,
        "monitor",
        &["[SERVICE…]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Show bus traffic",
    ),
    verb(
        verb_capture,
        "capture",
        &["[SERVICE…]"],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Capture bus traffic as pcap",
    ),
    verb(
        verb_status,
        "status",
        &["[SERVICE]"],
        VERB_ANY,
        2,
        NO_FLAGS,
        "Show bus service, process, or bus owner credentials",
    ),
    verb(
        verb_call,
        "call",
        &["SERVICE OBJECT INTERFACE METHOD [SIGNATURE [ARGUMENT…]]"],
        5,
        VERB_ANY,
        NO_FLAGS,
        "Call a method",
    ),
    verb(
        verb_emit,
        "emit",
        &["OBJECT INTERFACE SIGNAL [SIGNATURE [ARGUMENT…]]"],
        4,
        VERB_ANY,
        NO_FLAGS,
        "Emit a signal",
    ),
    verb(
        verb_get_property,
        "get-property",
        &["SERVICE OBJECT INTERFACE PROPERTY…"],
        5,
        VERB_ANY,
        NO_FLAGS,
        "Get property value",
    ),
    verb(
        verb_wait,
        "wait",
        &["[SERVICE] OBJECT INTERFACE SIGNAL"],
        4,
        5,
        NO_FLAGS,
        "Wait for a signal",
    ),
    verb(
        verb_set_property,
        "set-property",
        &["SERVICE OBJECT INTERFACE PROPERTY SIGNATURE ARGUMENT…"],
        6,
        VERB_ANY,
        NO_FLAGS,
        "Set property value",
    ),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        NO_FLAGS,
        "Show this help",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    option("l", "full", "", "Do not ellipsize output"),
    option_long("system", "", "Connect to system bus"),
    option_long("user", "", "Connect to user bus"),
    HOST,
    MACHINE,
    option("C", "capsule", "NAME", "Operate on capsule"),
    option_long("address", "ADDRESS", "Connect to bus specified by address"),
    option_long("show-machine", "", "Show machine ID column in list"),
    option_long("unique", "", "Only show unique names"),
    option_long("acquired", "", "Only show acquired names"),
    option_long("activatable", "", "Only show activatable names"),
    option_long("match", "MATCH", "Only show matching messages"),
    option_long("size", "SIZE", "Maximum length of captured packet"),
    option_long("list", "", "Don't show tree, but simple object path list"),
    option("q", "quiet", "", "Don't show method call reply"),
    option_long("verbose", "", "Show result values in long format"),
    JSON,
    LOWERCASE_J,
    option_long(
        "xml-interface",
        "",
        "Dump the XML description in introspect command",
    ),
    option_long("expect-reply", "BOOL", "Expect a method call reply"),
    option_long("auto-start", "BOOL", "Auto-start destination service"),
    option_long(
        "allow-interactive-authorization",
        "",
        "Allow interactive authorization for operation",
    )
    .flags(OptionFlags::UNNAMED_ARG),
    option_long(
        "timeout",
        "SECS",
        "Maximum time to wait for method call completion",
    ),
    option_long(
        "augment-creds",
        "BOOL",
        "Extend credential data with data read from /proc/$PID",
    ),
    option_long(
        "watch-bind",
        "BOOL",
        "Wait for bus AF_UNIX socket to be bound in the file system",
    ),
    option_long("destination", "SERVICE", "Destination service of a signal"),
    option(
        "N",
        "limit-messages",
        "NUMBER",
        "Stop monitoring after receiving the specified number of messages",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// An argument that is not valid UTF-8 must not be sent with something else in its place. So this puts a
/// character there that messages refuse as well.
fn arg_to_string(arg: &OsStr) -> String {
    match arg.to_str() {
        Some(s) => s.into(),
        None => arg
            .to_string_lossy()
            .replace(char::REPLACEMENT_CHARACTER, "\u{fffe}"),
    }
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<String>)>> {
    let mut args = Args::default();
    let mut full = None;
    let mut opts = CLI.option_parser(argv);

    while let Some(c) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "full" => full = Some(true),
            "system" => args.runtime_scope = RuntimeScope::System,
            "user" => args.runtime_scope = RuntimeScope::User,
            "host" => {
                args.transport = BusTransport::Remote;
                args.host = arg.into();
            }
            "machine" => {
                if !machine_spec_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid --machine= specified: {arg}"
                    ));
                }
                args.transport = BusTransport::Machine;
                args.host = arg.into();
            }
            "capsule" => {
                if !capsule_name_is_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid capsule name: {arg}"
                    ));
                }
                args.transport = BusTransport::Capsule;
                args.host = arg.into();
            }
            "address" => args.address = Some(arg.into()),
            "show-machine" => args.show_machine = true,
            "unique" => args.unique = true,
            "acquired" => args.acquired = true,
            "activatable" => args.activatable = true,
            "match" => args.matches.push(arg_to_string(opts.arg_os())),
            "size" => {
                let size = parse_size(arg, 1024)
                    .map_err(|e| log_error_errno!(e, "Failed to parse size '{arg}'"))?;
                args.snaplen = usize::try_from(size)
                    .ok()
                    .ok_or_else(|| log_error_synthetic!(Errno::E2BIG, "Size out of range."))?;
            }
            "list" => args.list = true,
            "quiet" => args.quiet = true,
            "verbose" => args.verbose = true,
            "json" => match parse_json_argument(arg) {
                Ok(Some(flags)) => args.json_format_flags = flags,
                Ok(None) => {
                    println!("pretty\nshort\noff");
                    return Ok(None);
                }
                Err(e) => {
                    return Err(log_error_synthetic!(
                        e,
                        "Unknown argument to --json= switch: {arg}"
                    ));
                }
            },
            "j" => args.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "xml-interface" => args.xml_interface = true,
            "expect-reply" => {
                args.expect_reply = parse_boolean_argument("--expect-reply=", Some(arg))?
            }
            "auto-start" => args.auto_start = parse_boolean_argument("--auto-start=", Some(arg))?,
            "allow-interactive-authorization" => {
                args.allow_interactive_authorization =
                    parse_boolean_argument("--allow-interactive-authorization=", Some(arg))?;
            }
            "timeout" => {
                args.timeout = match arg {
                    "" => 0,
                    _ => parse_sec(arg).map_err(|e| {
                        log_error_errno!(e, "Failed to parse --timeout= parameter '{arg}'")
                    })?,
                };
            }
            "augment-creds" => {
                args.augment_creds = parse_boolean_argument("--augment-creds=", Some(arg))?
            }
            "watch-bind" => args.watch_bind = parse_boolean_argument("--watch-bind=", Some(arg))?,
            "destination" => args.destination = Some(arg.into()),
            "limit-messages" => {
                (args.limit_messages, args.limit_signals) = match arg {
                    "" => (u64::MAX, 1),
                    "infinity" => (u64::MAX, u64::MAX),
                    _ => {
                        let n = safe_atou64(arg).map_err(|e| {
                            log_error_errno_field!(
                                e,
                                "Failed to parse --limit-messages= parameter: {arg}"
                            )
                        })?;
                        if n == 0 {
                            return Err(log_error_synthetic!(
                                Errno::EINVAL,
                                "--limit-messages= parameter cannot be 0"
                            ));
                        }
                        (n, n)
                    }
                };
            }
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns nothing but what is in OPTIONS"
            )]
            _ => unreachable!("option {c}"),
        }
    }

    args.full = full.unwrap_or_else(terminal_is_dumb);
    Ok(Some((
        args,
        opts.args_os().iter().map(|a| arg_to_string(a)).collect(),
    )))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some((mut args, argv)) = parse_argv(argv)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&argv, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
