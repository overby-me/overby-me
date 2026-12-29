//! hostnamectl: `src/hostname/hostnamectl.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::ansi_color::{ansi_highlight_green, ansi_highlight_red, ansi_highlight_yellow};
use sd_basic::errno::errno_is_device_absent;
use sd_basic::hostname_setup::HostnameSource;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_cleanup, hostname_is_valid};
use sd_basic::id128::{Id128, sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::os_util::use_fancy_name;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MONTH, USEC_PER_YEAR, Usec, now};
use sd_basic::{
    Errno, Result, log_error_errno, log_error_errno_field, log_full_errno_field, log_info,
};
use sd_bus::names::{
    BUS_ERROR_FILE_IS_PROTECTED, BUS_ERROR_NO_HARDWARE_SERIAL, BUS_ERROR_NO_PRODUCT_UUID,
    BUS_ERROR_READ_ONLY_FILESYSTEM, SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED,
    SD_BUS_ERROR_UNKNOWN_METHOD, SD_BUS_ERROR_UNKNOWN_PROPERTY,
};
use sd_bus::{Bus, BusResult, Error, RuntimeScope};
use sd_bus_shared::bus_locator::{BUS_HOSTNAME, bus_call_method, bus_get_property_value};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties, bus_map_id128};
use sd_bus_shared::bus_message_util::bus_message_read_id128;
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_util::{
    BusTransport, bus_connect_transport, bus_log_connect_error, bus_log_parse_error,
};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, LOWERCASE_J, MACHINE, NO_ASK_PASSWORD, Opt, VERSION,
    option_long,
};
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
};
use sd_varlink::json::{self, FormatFlags, ParseFlags};

struct Context {
    bus: Option<Bus>,
    ask_password: bool,
    transport: BusTransport,
    host: Option<String>,
    transient: bool,
    pretty: bool,
    static_: bool,
    json_format_flags: FormatFlags,
}

impl Context {
    #[expect(clippy::expect_used, reason = "an assertion in C, too")]
    fn bus(&self) -> &Bus {
        self.bus.as_ref().expect("connected before any verb runs")
    }
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Context> = Cli {
    items: &[
        command(CommandDescription {
            names: &["hostnamectl"],
            abstract_: "Query or change system hostname.",
            man_pages: &["hostnamectl(1)"],
            ..CommandDescription::EMPTY
        }),
        verb_default_noarg(verb_show_status, "status", "Show current hostname settings"),
        verb(
            verb_get_or_set_hostname,
            "hostname",
            &["[NAME]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Get/set system hostname",
        ),
        verb(
            verb_get_or_set_hostname,
            "set-hostname",
            &["NAME"],
            2,
            2,
            NO_FLAGS,
            "",
        ),
        verb(
            verb_get_or_set_icon_name,
            "icon-name",
            &["[NAME]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Get/set icon name for host",
        ),
        verb(
            verb_get_or_set_icon_name,
            "set-icon-name",
            &["NAME"],
            2,
            2,
            NO_FLAGS,
            "",
        ),
        verb(
            verb_get_or_set_chassis,
            "chassis",
            &["[NAME]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Get/set chassis type for host",
        ),
        verb(
            verb_get_or_set_chassis,
            "set-chassis",
            &["NAME"],
            2,
            2,
            NO_FLAGS,
            "",
        ),
        verb(
            verb_get_or_set_deployment,
            "deployment",
            &["[NAME]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Get/set deployment environment for host",
        ),
        verb(
            verb_get_or_set_deployment,
            "set-deployment",
            &["NAME"],
            2,
            2,
            NO_FLAGS,
            "",
        ),
        verb(
            verb_get_or_set_location,
            "location",
            &["[NAME]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Get/set location for host",
        ),
        verb(
            verb_get_or_set_location,
            "set-location",
            &["NAME"],
            2,
            2,
            NO_FLAGS,
            "",
        ),
        verb(
            verb_get_or_set_tags,
            "tags",
            &["[TAG…]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Get/set machine tags for host",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
    ],
    options: OPTIONS,
};

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_ASK_PASSWORD,
    HOST,
    MACHINE,
    option_long("transient", "", "Only set transient hostname"),
    option_long("static", "", "Only set static hostname"),
    option_long("pretty", "", "Only set pretty hostname"),
    JSON,
    LOWERCASE_J,
    INTROSPECT_CLI,
];

fn verb_help(_: &[String], _: usize, _: &mut Context) -> Result<i32> {
    CLI.command_print_help(None)
}

struct StatusInfo {
    hostname: Option<String>,
    static_hostname: Option<String>,
    pretty_hostname: Option<String>,
    icon_name: Option<String>,
    chassis: Option<String>,
    chassis_asset_tag: Option<String>,
    deployment: Option<String>,
    location: Option<String>,
    tags: Vec<String>,
    kernel_name: Option<String>,
    kernel_release: Option<String>,
    os_pretty_name: Option<String>,
    os_fancy_name: Option<String>,
    os_cpe_name: Option<String>,
    os_support_end: Usec,
    os_image_id: Option<String>,
    os_image_version: Option<String>,
    virtualization: Option<String>,
    architecture: Option<String>,
    home_url: Option<String>,
    hardware_vendor: Option<String>,
    hardware_model: Option<String>,
    firmware_version: Option<String>,
    firmware_date: Usec,
    machine_id: Id128,
    boot_id: Id128,
    vsock_cid: u32,
    hardware_sku: Option<String>,
    hardware_version: Option<String>,
}

static HOSTNAME_MAP: &[BusPropertiesMap<StatusInfo>] = &[
    bus_property!("Hostname", "s", hostname),
    bus_property!("StaticHostname", "s", static_hostname),
    bus_property!("PrettyHostname", "s", pretty_hostname),
    bus_property!("IconName", "s", icon_name),
    bus_property!("Chassis", "s", chassis),
    bus_property!("ChassisAssetTag", "s", chassis_asset_tag),
    bus_property!("Deployment", "s", deployment),
    bus_property!("Location", "s", location),
    bus_property!("Tags", "as", tags),
    bus_property!("KernelName", "s", kernel_name),
    bus_property!("KernelRelease", "s", kernel_release),
    bus_property!("OperatingSystemPrettyName", "s", os_pretty_name),
    bus_property!("OperatingSystemFancyName", "s", os_fancy_name),
    bus_property!("OperatingSystemCPEName", "s", os_cpe_name),
    bus_property!("OperatingSystemSupportEnd", "t", os_support_end),
    bus_property!("OperatingSystemImageID", "s", os_image_id),
    bus_property!("OperatingSystemImageVersion", "s", os_image_version),
    bus_property!("HomeURL", "s", home_url),
    bus_property!("HardwareVendor", "s", hardware_vendor),
    bus_property!("HardwareModel", "s", hardware_model),
    bus_property!("HardwareSKU", "s", hardware_sku),
    bus_property!("HardwareVersion", "s", hardware_version),
    bus_property!("FirmwareVersion", "s", firmware_version),
    bus_property!("FirmwareDate", "t", firmware_date),
    bus_property!("MachineID", "ay", machine_id, bus_map_id128),
    bus_property!("BootID", "ay", boot_id, bus_map_id128),
    bus_property!("VSockCID", "u", vsock_cid),
];

static MANAGER_MAP: &[BusPropertiesMap<StatusInfo>] = &[
    bus_property!("Virtualization", "s", virtualization),
    bus_property!("Architecture", "s", architecture),
];

fn chassis_string_to_glyph(chassis: &str) -> Option<&'static str> {
    Some(match chassis {
        "laptop" => "💻",
        "desktop" => "🖥️",
        "server" => "🖳",
        "tablet" => "具",
        "watch" => "⌚",
        "handset" => "📱",
        "vm" => "💽",
        "container" => "📦",
        _ => return None,
    })
}

fn os_support_end_color(n: Usec, eol: Usec) -> Option<&'static str> {
    let left = eol.saturating_sub(n);
    if left == 0 {
        Some(ansi_highlight_red())
    } else if left < USEC_PER_MONTH {
        Some(ansi_highlight_yellow())
    } else if left > USEC_PER_YEAR {
        Some(ansi_highlight_green())
    } else {
        None
    }
}

fn colored(cell: Cell, color: Option<&'static str>) -> Cell {
    match color {
        Some(color) => cell.color(color),
        None => cell,
    }
}

fn timestamp_is_set(t: Usec) -> bool {
    t > 0 && t != USEC_INFINITY
}

fn print_status_info(i: &StatusInfo, product_uuid: Id128, hardware_serial: Option<&str>) -> Result {
    let mut table = Table::new_vertical();
    if let Some(cell) = table.cell(0, 0) {
        *cell = cell.clone().ellipsize_percent(100);
    }
    table.set_ersatz_string(TableErsatz::Unset);

    fn text(table: &mut Table, name: &str, value: Option<&str>) {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            table.add_many([Cell::field(name), Cell::string(value)]);
        }
    }
    fn id(table: &mut Table, name: &str, id: Id128, data: fn(Id128) -> CellData) {
        if id != Id128::NULL {
            table.add_many([Cell::field(name), Cell::new(data(id))]);
        }
    }

    let t = &mut table;
    let static_hostname = i.static_hostname.as_deref();
    let other = |name| Option::filter(name, |n| Some(*n) != static_hostname);
    text(t, "Transient hostname", other(i.hostname.as_deref()));
    t.add_many([
        Cell::field("Static hostname"),
        Cell::opt_string(static_hostname),
    ]);
    text(t, "Pretty hostname", other(i.pretty_hostname.as_deref()));
    text(t, "Icon name", i.icon_name.as_deref());
    if let Some(chassis) = &i.chassis {
        let glyph = chassis_string_to_glyph(chassis).map(|glyph| format!("{chassis} {glyph}"));
        text(t, "Chassis", Some(glyph.as_ref().unwrap_or(chassis)));
    }
    text(t, "Chassis Asset Tag", i.chassis_asset_tag.as_deref());
    text(t, "Deployment", i.deployment.as_deref());
    text(t, "Location", i.location.as_deref());
    text(t, "Tags", Some(&i.tags.join(":")));
    id(t, "Machine ID", i.machine_id, CellData::Id128);
    id(t, "Boot ID", i.boot_id, CellData::Id128);
    id(t, "Product UUID", product_uuid, CellData::Uuid);
    if i.vsock_cid != libc::VMADDR_CID_ANY {
        t.add_many([Cell::field("AF_VSOCK CID"), Cell::uint(i.vsock_cid)]);
    }
    text(t, "Virtualization", i.virtualization.as_deref());

    let os = match (&i.os_fancy_name, &i.os_pretty_name) {
        (Some(name), _) if use_fancy_name(Some(name)) => {
            Some(Cell::new(CellData::StringWithAnsi(name.clone())))
        }
        (_, Some(name)) => Some(Cell::string(name)),
        _ => None,
    };
    if let Some(os) = os {
        t.add_many([
            Cell::field("Operating System"),
            match &i.home_url {
                Some(url) => os.url(url),
                None => os,
            },
        ]);
    }
    text(t, "CPE OS Name", i.os_cpe_name.as_deref());
    if timestamp_is_set(i.os_support_end) {
        let n = now(libc::CLOCK_REALTIME);
        t.add_many([
            Cell::field("OS Support End"),
            Cell::new(CellData::TimestampDate(i.os_support_end)),
            Cell::field(if n < i.os_support_end {
                "OS Support Remaining"
            } else {
                "OS Support Expired"
            }),
            colored(
                Cell::new(CellData::TimespanDay(n.abs_diff(i.os_support_end))),
                os_support_end_color(n, i.os_support_end),
            ),
        ]);
    }
    text(t, "OS Image", i.os_image_id.as_deref());
    text(t, "OS Image Version", i.os_image_version.as_deref());
    if let (Some(name), Some(release)) = (&i.kernel_name, &i.kernel_release) {
        text(t, "Kernel", Some(&format!("{name} {release}")));
    }
    text(t, "Architecture", i.architecture.as_deref());
    text(t, "Hardware Vendor", i.hardware_vendor.as_deref());
    text(t, "Hardware Model", i.hardware_model.as_deref());
    text(t, "Hardware Serial", hardware_serial);
    text(t, "Hardware SKU", i.hardware_sku.as_deref());
    text(t, "Hardware Version", i.hardware_version.as_deref());
    text(t, "Firmware Version", i.firmware_version.as_deref());
    if timestamp_is_set(i.firmware_date) {
        let n = now(libc::CLOCK_REALTIME);
        t.add_many([
            Cell::field("Firmware Date"),
            Cell::new(CellData::TimestampDate(i.firmware_date)),
        ]);
        if i.firmware_date < n {
            let age = n - i.firmware_date;
            let color = (age > USEC_PER_YEAR * 2).then(ansi_highlight_yellow);
            t.add_many([
                Cell::field("Firmware Age"),
                colored(Cell::new(CellData::TimespanDay(age)), color),
            ]);
        }
    }
    table.print_or_warn()
}

fn get_one_name(bus: &Bus, attr: &str) -> Result<String> {
    bus_get_property_value(bus, &BUS_HOSTNAME, attr).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Could not get property: {}",
            e.bus_error_message()
        )
    })
}

fn print_one_name(bus: &Bus, attr: &str) -> Result<i32> {
    println!("{}", get_one_name(bus, attr)?);
    Ok(0)
}

fn query_failed(e: &Error) -> Errno {
    log_error_errno_field!(
        e.errno(),
        "Failed to query system properties: {}",
        e.bus_error_message()
    )
}

fn show_all_names(c: &Context) -> Result<i32> {
    let bus = c.bus();
    let mut info = StatusInfo {
        hostname: None,
        static_hostname: None,
        pretty_hostname: None,
        icon_name: None,
        chassis: None,
        chassis_asset_tag: None,
        deployment: None,
        location: None,
        tags: Vec::new(),
        kernel_name: None,
        kernel_release: None,
        os_pretty_name: None,
        os_fancy_name: None,
        os_cpe_name: None,
        os_support_end: USEC_INFINITY,
        os_image_id: None,
        os_image_version: None,
        virtualization: None,
        architecture: None,
        home_url: None,
        hardware_vendor: None,
        hardware_model: None,
        firmware_version: None,
        firmware_date: USEC_INFINITY,
        machine_id: Id128::NULL,
        boot_id: Id128::NULL,
        vsock_cid: libc::VMADDR_CID_ANY,
        hardware_sku: None,
        hardware_version: None,
    };
    let (name, path) = ("org.freedesktop.hostname1", "/org/freedesktop/hostname1");
    bus_map_all_properties(bus, name, path, HOSTNAME_MAP, &mut info)
        .map_err(|e| query_failed(&e))?;
    let (name, path) = ("org.freedesktop.systemd1", "/org/freedesktop/systemd1");
    bus_map_all_properties(bus, name, path, MANAGER_MAP, &mut info)
        .map_err(|e| query_failed(&e))?;

    let level = |quiet: bool| if quiet { LOG_DEBUG } else { LOG_WARNING };
    let product_uuid = match bus_call_method(bus, &BUS_HOSTNAME, "GetProductUUID", &(false,)) {
        Ok(reply) => bus_message_read_id128(&reply).map_err(bus_log_parse_error)?,
        Err(e) => {
            let quiet = e.has_names(&[
                BUS_ERROR_NO_PRODUCT_UUID,
                SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED,
                SD_BUS_ERROR_UNKNOWN_METHOD,
            ]);
            let message = e.bus_error_message();
            log_full_errno_field!(
                level(quiet),
                e.errno(),
                "Failed to query product UUID, ignoring: {message}"
            );
            Id128::NULL
        }
    };
    let hardware_serial = match bus_call_method(bus, &BUS_HOSTNAME, "GetHardwareSerial", &()) {
        Ok(reply) => Some(reply.read::<String>().map_err(bus_log_parse_error)?),
        Err(e) => {
            let quiet = e.has_names(&[
                BUS_ERROR_NO_HARDWARE_SERIAL,
                SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED,
                SD_BUS_ERROR_UNKNOWN_METHOD,
            ]) || errno_is_device_absent(e.errno());
            let message = e.bus_error_message();
            log_full_errno_field!(
                level(quiet),
                e.errno(),
                "Failed to query hardware serial, ignoring: {message}"
            );
            None
        }
    };

    // Older versions of hostnamed do not know them.
    if c.host.is_none() {
        if info.machine_id == Id128::NULL {
            info.machine_id = sd_id128_get_machine().unwrap_or(Id128::NULL);
        }
        if info.boot_id == Id128::NULL {
            info.boot_id = sd_id128_get_boot().unwrap_or(Id128::NULL);
        }
    }
    print_status_info(&info, product_uuid, hardware_serial.as_deref())?;
    Ok(0)
}

fn get_hostname_based_on_flag(c: &Context) -> Result<i32> {
    if [c.static_, c.pretty, c.transient]
        .into_iter()
        .filter(|b| *b)
        .count()
        > 1
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot query more than one name type at a time"
        ));
    }
    let attr = if c.pretty {
        "PrettyHostname"
    } else if c.static_ {
        "StaticHostname"
    } else {
        "Hostname"
    };
    print_one_name(c.bus(), attr)
}

fn verb_show_status(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if c.json_format_flags.enabled() {
        let reply = bus_call_method(c.bus(), &BUS_HOSTNAME, "Describe", &()).map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Could not get description: {}",
                e.bus_error_message()
            )
        })?;
        let text: &str = reply.read().map_err(bus_log_parse_error)?;
        let v = json::parse(text, ParseFlags::MUST_BE_OBJECT)
            .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON"))?;
        let _ = json::dump(
            Some(&v),
            c.json_format_flags,
            &mut sd_basic::stdio::stdout(),
        );
        return Ok(0);
    }
    if c.pretty || c.static_ || c.transient {
        return get_hostname_based_on_flag(c);
    }
    show_all_names(c)
}

fn open_agent(c: &Context) {
    let _ = polkit_agent_open_if_enabled(c.transport == BusTransport::Local, c.ask_password);
}

/// The error was logged already.
fn set_simple_string_internal(c: &Context, target: &str, method: &str, value: &str) -> BusResult {
    open_agent(c);
    bus_call_method(c.bus(), &BUS_HOSTNAME, method, &(value, c.ask_password))
        .map(drop)
        .inspect_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Could not set {target}: {}",
                e.bus_error_message()
            );
        })
}

fn set_simple_string(c: &Context, target: &str, method: &str, value: &str) -> Result<i32> {
    set_simple_string_internal(c, target, method, value).map_err(|e| e.errno())?;
    Ok(0)
}

fn verb_set_hostname(name: &str, c: &mut Context) -> Result<i32> {
    let implicit = !c.pretty && !c.static_ && !c.transient;
    if implicit {
        (c.pretty, c.static_, c.transient) = (true, true, true);
    }

    if !implicit && !c.static_ && c.transient {
        let source = get_one_name(c.bus(), "HostnameSource")?;
        if source == HostnameSource::Static.as_str() {
            log_info!(
                "Hint: static hostname is already set, so the specified transient hostname will not be used."
            );
        }
    }

    // Files that cannot be changed do not keep us from setting at least the transient hostname.
    let tolerable = |e: &Error| {
        implicit && e.has_names(&[BUS_ERROR_FILE_IS_PROTECTED, BUS_ERROR_READ_ONLY_FILESYSTEM])
    };
    let mut ret = Ok(0);
    let mut hostname = name.to_owned();

    if c.pretty {
        // What is a valid hostname already needs no other form.
        let flags = ValidHostnameFlags::TRAILING_DOT | ValidHostnameFlags::QUESTION_MARK;
        let p = if implicit && hostname_is_valid(name, flags) {
            ""
        } else {
            name
        };
        match set_simple_string_internal(c, "pretty hostname", "SetPrettyHostname", p) {
            Err(e) if tolerable(&e) => ret = Err(e.errno()),
            r => r.map_err(|e| e.errno())?,
        }
        hostname = hostname_cleanup(name);
    }
    if c.static_ {
        match set_simple_string_internal(c, "static hostname", "SetStaticHostname", &hostname) {
            Err(e) if tolerable(&e) => ret = Err(e.errno()),
            r => r.map_err(|e| e.errno())?,
        }
    }
    if c.transient {
        set_simple_string(c, "transient hostname", "SetHostname", &hostname)?;
    }
    if ret.is_err() {
        log_info!(
            "Hint: use --transient option when /etc/machine-info or /etc/hostname cannot be modified (e.g. located in \
             read-only filesystem)."
        );
    }
    ret
}

fn verb_get_or_set_hostname(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    match args.get(1) {
        None => get_hostname_based_on_flag(c),
        Some(name) => verb_set_hostname(name, c),
    }
}

fn get_or_set(
    args: &[String],
    c: &Context,
    property: &str,
    target: &str,
    method: &str,
) -> Result<i32> {
    match args.get(1) {
        None => print_one_name(c.bus(), property),
        Some(value) => set_simple_string(c, target, method, value),
    }
}

fn verb_get_or_set_icon_name(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    get_or_set(args, c, "IconName", "icon", "SetIconName")
}

fn verb_get_or_set_chassis(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    get_or_set(args, c, "Chassis", "chassis", "SetChassis")
}

fn verb_get_or_set_deployment(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    get_or_set(args, c, "Deployment", "deployment", "SetDeployment")
}

fn verb_get_or_set_location(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    get_or_set(args, c, "Location", "location", "SetLocation")
}

fn show_tags(c: &Context) -> Result<i32> {
    let tags = match bus_get_property_value::<Vec<String>>(c.bus(), &BUS_HOSTNAME, "Tags") {
        // Older versions of hostnamed have none.
        Err(e) if e.has_name(SD_BUS_ERROR_UNKNOWN_PROPERTY) => String::new(),
        Err(e) => {
            return Err(log_error_errno_field!(
                e.errno(),
                "Could not get property: {}",
                e.bus_error_message()
            ));
        }
        Ok(tags) => tags.join(":"),
    };
    println!("{tags}");
    Ok(0)
}

fn split_tags(l: &mut Vec<String>, tags: &str) {
    for tag in tags.split(':').filter(|t| !t.is_empty()) {
        if !l.iter().any(|t| t == tag) {
            l.push(tag.into());
        }
    }
}

fn verb_get_or_set_tags(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if args.len() == 1 {
        return show_tags(c);
    }

    let (mut plain, mut add, mut remove) = (Vec::new(), Vec::new(), Vec::new());
    let (mut prefixed, mut unprefixed) = (false, false);
    for arg in &args[1..] {
        if let Some(tags) = arg.strip_prefix('+') {
            split_tags(&mut add, tags);
            prefixed = true;
        } else if let Some(tags) = arg.strip_prefix('-') {
            split_tags(&mut remove, tags);
            prefixed = true;
        } else {
            split_tags(&mut plain, arg);
            unprefixed = true;
        }
    }
    if prefixed && unprefixed {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Plain tags may not be combined with '+'/'-' prefixed tags."
        ));
    }

    open_agent(c);
    for l in [&mut plain, &mut add, &mut remove] {
        l.sort();
    }
    let r = if prefixed {
        bus_call_method(c.bus(), &BUS_HOSTNAME, "AddAndRemoveTags", &(add, remove))
    } else {
        bus_call_method(c.bus(), &BUS_HOSTNAME, "SetTags", &(plain,))
    };
    r.map_err(|e| {
        log_error_errno_field!(e.errno(), "Could not set tags: {}", e.bus_error_message())
    })?;
    Ok(0)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Context, Vec<String>)>> {
    let mut c = Context {
        bus: None,
        ask_password: true,
        transport: BusTransport::Local,
        host: None,
        transient: false,
        pretty: false,
        static_: false,
        json_format_flags: FormatFlags::OFF,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-ask-password" => c.ask_password = false,
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(opts.arg().into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(opts.arg())?);
                c.transport = BusTransport::Machine;
            }
            "transient" => c.transient = true,
            "static" => c.static_ = true,
            "pretty" => c.pretty = true,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => c.json_format_flags = flags,
                None => return Ok(None),
            },
            "j" => c.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "introspect-cli" => return CLI.introspect_cli(c.json_format_flags).map(|_| None),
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
    let bus = bus_connect_transport(c.transport, c.host.as_deref(), RuntimeScope::System)
        .map_err(|e| bus_log_connect_error(e, c.transport, RuntimeScope::System))?;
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
    fn tags_are_split_without_duplicates() {
        let mut l = Vec::new();
        split_tags(&mut l, "b:a::b");
        split_tags(&mut l, "");
        split_tags(&mut l, "c:a");
        assert_eq!(l, ["b", "a", "c"]);
    }
}
