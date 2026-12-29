//! systemd-hostnamed: `src/hostname/hostnamed.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::constants::DEFAULT_EXIT_USEC;
use sd_basic::daemon_util::NOTIFY_READY_MESSAGE;
use sd_basic::env_file::{
    WriteEnvFileFlags, load_env_file, load_env_file_pairs, parse_env_file, write_env_file,
};
use sd_basic::env_util::{env_name_is_valid, getenv_bool, strv_env_assign, strv_env_get_merged};
use sd_basic::errno::{errno_is_device_absent, errno_is_privilege};
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::hostname_setup::{
    GetHostnameFlags, HostnameSource, get_default_hostname_or_fallback, gethostname_full,
    gethostname_strict, hostname_matches_default, hostname_substitute_wildcards,
    hostname_update_source_hint, read_etc_hostname, sethostname_idempotent,
};
use sd_basic::hostname_util::{
    MACHINE_TAGS_MAX, ValidHostnameFlags, etc_hostname, etc_machine_info, hostname_is_valid,
    machine_tag_list_is_valid, machine_tags_from_string,
};
use sd_basic::id128::{Id128, id128_get_product, sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::label_util::mac_init;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::os_util::{
    load_os_release_pairs, os_release_pretty_name, os_release_support_ended, parse_os_release,
    unescape_fancy_name,
};
use sd_basic::parse_util::{
    SAFE_ATO_REFUSE_LEADING_WHITESPACE, SAFE_ATO_REFUSE_PLUS_MINUS, safe_atou_full,
};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::stat_util::{FileStat, stat_inode_unmodified};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::strv::strv_sort_uniq;
use sd_basic::time::{USEC_INFINITY, Usec, mktime_or_timegm_usec};
use sd_basic::virt::{Virtualization, detect_container, detect_virtualization};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_full_errno, log_info, log_warning, log_warning_errno,
};
use sd_bus::bus_objects::{
    Arg, SD_BUS_VTABLE_PROPERTY_CONST as CONST,
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::bus_polkit::PolkitFlags;
use sd_bus::bus_util::bus_open_system_watch_bind_with_description;
use sd_bus::names::{
    BUS_ERROR_FIELD_NOT_SET, BUS_ERROR_FILE_IS_PROTECTED, BUS_ERROR_NO_HARDWARE_SERIAL,
    BUS_ERROR_NO_PRODUCT_UUID, BUS_ERROR_READ_ONLY_FILESYSTEM, SD_BUS_ERROR_INVALID_ARGS,
};
use sd_bus::{Bus, BusResult, Error, Message, Vtable};
use sd_daemon_shared::bus_event::{
    bus_attach_event, bus_emit_properties_changed, bus_request_name_async,
};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::{BusObjectImplementation, bus_add_implementation};
use sd_daemon_shared::bus_polkit::{
    bus_verify_polkit_async_full, varlink_dispatch_polkit_only, varlink_verify_polkit_async,
    varlink_verify_polkit_async_full,
};
use sd_daemon_shared::daemon::{bus_event_loop_with_idle, set_signal_exit};
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_daemon_shared::{AttachedServer, Daemon, VarlinkLink, application};
use sd_device::{Device, log_device_debug, log_device_debug_errno};
use sd_hwdb::vsock_util::vsock_get_local_cid;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};
use sd_varlink::interfaces::varlink_io_systemd_hostname::VL_INTERFACE_IO_SYSTEMD_HOSTNAME;
use sd_varlink::interfaces::varlink_io_systemd_service::{
    VL_INTERFACE_IO_SYSTEMD_SERVICE, varlink_method_get_environment, varlink_method_get_log_level,
    varlink_method_ping, varlink_method_set_log_level,
};
use sd_varlink::json::{self, Builder, DispatchField, NULLABLE, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, MethodFn, ServerFlags, dispatch_table};

const PATH: &str = "/org/freedesktop/hostname1";
const INTERFACE: &str = "org.freedesktop.hostname1";

const POLKIT_SET_HOSTNAME: &str = "org.freedesktop.hostname1.set-hostname";
const POLKIT_SET_STATIC_HOSTNAME: &str = "org.freedesktop.hostname1.set-static-hostname";
const POLKIT_SET_MACHINE_INFO: &str = "org.freedesktop.hostname1.set-machine-info";
const POLKIT_GET_HARDWARE_SERIAL: &str = "org.freedesktop.hostname1.get-hardware-serial";

/// What is cached, all of it strings.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum Property {
    // From /etc/hostname
    StaticHostname,
    StaticHostnameSubstitutedWildcards,
    // From /etc/machine-info
    PrettyHostname,
    IconName,
    Chassis,
    Deployment,
    Location,
    Tags,
    HardwareVendor,
    HardwareModel,
    HardwareSku,
    HardwareVersion,
    // From /etc/os-release
    OsPrettyName,
    OsFancyName,
    OsCpeName,
    OsHomeUrl,
    OsSupportEnd,
    OsImageId,
    OsImageVersion,
}

const PROPERTY_MAX: usize = Property::OsImageVersion as usize + 1;

/// The fields of /etc/machine-info, of which the first ones can be set.
const MACHINE_INFO_FIELDS: [(&str, Property); 10] = [
    ("PRETTY_HOSTNAME", Property::PrettyHostname),
    ("ICON_NAME", Property::IconName),
    ("CHASSIS", Property::Chassis),
    ("DEPLOYMENT", Property::Deployment),
    ("LOCATION", Property::Location),
    ("TAGS", Property::Tags),
    ("HARDWARE_VENDOR", Property::HardwareVendor),
    ("HARDWARE_MODEL", Property::HardwareModel),
    ("HARDWARE_SKU", Property::HardwareSku),
    ("HARDWARE_VERSION", Property::HardwareVersion),
];
const N_MACHINE_INFO_SETTABLE: usize = 6;

struct Context {
    daemon: Daemon<Context>,
    data: [Option<String>; PROPERTY_MAX],
    hostname_source: Option<HostnameSource>,
    etc_hostname_stat: Option<FileStat>,
    etc_os_release_stat: Option<FileStat>,
    etc_machine_info_stat: Option<FileStat>,
    bus: Option<Bus>,
    varlink_server: Option<AttachedServer<Context>>,
    device_dmi: Option<Device>,
    device_acpi: Option<Device>,
    device_tree: Option<Device>,
}

application!(Context, daemon);

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

fn stat(path: &str) -> Option<FileStat> {
    nix::sys::stat::stat(path).ok()
}

fn is_unmodified(old: Option<&FileStat>, new: Option<&FileStat>) -> bool {
    old.zip(new)
        .is_some_and(|(old, new)| stat_inode_unmodified(old, new))
}

impl Context {
    fn get(&self, p: Property) -> Option<&str> {
        self.data[p as usize].as_deref()
    }

    /// The property unless it is empty.
    fn get_set(&self, p: Property) -> Option<&str> {
        non_empty(self.get(p))
    }

    fn set(&mut self, p: Property, value: Option<String>) {
        self.data[p as usize] = value;
    }

    #[expect(clippy::expect_used, reason = "an assertion in C, too")]
    fn bus(&self) -> Bus {
        self.bus.clone().expect("set before the loop runs")
    }
}

fn context_read_etc_hostname(c: &mut Context) {
    let current = stat(etc_hostname());
    if is_unmodified(c.etc_hostname_stat.as_ref(), current.as_ref()) {
        return;
    }

    c.set(Property::StaticHostname, None);
    c.set(Property::StaticHostnameSubstitutedWildcards, None);

    match read_etc_hostname(None, false) {
        Err(Errno::ENOENT) => (),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to read /etc/hostname, ignoring"
        )),
        Ok(name) => {
            match hostname_substitute_wildcards(&name) {
                Err(e) => {
                    log_warning_errno!(
                        e,
                        "Failed to substitute wildcards in /etc/hostname, ignoring"
                    );
                }
                Ok(s) if !hostname_is_valid(&s, ValidHostnameFlags::TRAILING_DOT) => {
                    log_warning!(
                        "Hostname '{s}' in /etc/hostname is invalid after expansion, ignoring."
                    );
                }
                Ok(s) => c.set(Property::StaticHostnameSubstitutedWildcards, Some(s)),
            }
            c.set(Property::StaticHostname, Some(name));
        }
    }
    c.etc_hostname_stat = current;
}

fn context_read_machine_info(c: &mut Context) {
    let current = stat(etc_machine_info());
    if is_unmodified(c.etc_machine_info_stat.as_ref(), current.as_ref()) {
        return;
    }

    let values = match parse_env_file(
        etc_machine_info(),
        MACHINE_INFO_FIELDS.map(|(name, _)| name),
    ) {
        Ok(values) => values,
        Err(e) => {
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Failed to read /etc/machine-info, ignoring");
            }
            [const { None }; 10]
        }
    };
    for ((_, p), value) in MACHINE_INFO_FIELDS.into_iter().zip(values) {
        c.set(p, value);
    }
    c.etc_machine_info_stat = current;
}

fn context_read_os_release(c: &mut Context) {
    let current = stat("/etc/os-release").or_else(|| stat("/usr/lib/os-release"));
    if is_unmodified(c.etc_os_release_stat.as_ref(), current.as_ref()) {
        return;
    }

    let keys = [
        "PRETTY_NAME",
        "FANCY_NAME",
        "ANSI_COLOR",
        "NAME",
        "CPE_NAME",
        "HOME_URL",
        "SUPPORT_END",
        "IMAGE_ID",
        "IMAGE_VERSION",
    ];
    let [
        pretty_name,
        fancy_name,
        ansi_color,
        name,
        cpe_name,
        home_url,
        support_end,
        image_id,
        image_version,
    ] = parse_os_release(None, keys).unwrap_or_else(|e| {
        if e != Errno::ENOENT {
            log_warning_errno!(e, "Failed to read os-release file, ignoring");
        }
        [const { None }; 9]
    });

    let pretty_name = os_release_pretty_name(pretty_name.as_deref(), name.as_deref()).to_owned();
    let fancy_name = fancy_name
        .and_then(|n| unescape_fancy_name(&n))
        .filter(|n| !n.is_empty());
    let fancy_name = fancy_name.unwrap_or_else(|| match non_empty(ansi_color.as_deref()) {
        Some(color) => format!("\x1B[{color}m{pretty_name}"),
        None => pretty_name.clone(),
    });
    c.set(Property::OsPrettyName, Some(pretty_name));
    c.set(Property::OsFancyName, Some(fancy_name));
    c.set(Property::OsCpeName, cpe_name);
    c.set(Property::OsHomeUrl, home_url);
    c.set(Property::OsSupportEnd, support_end);
    c.set(Property::OsImageId, image_id);
    c.set(Property::OsImageVersion, image_version);
    c.etc_os_release_stat = current;
}

// Hardware

fn use_dmi_data() -> bool {
    match getenv_bool("SYSTEMD_HOSTNAME_FORCE_DMI") {
        Ok(b) => {
            log_debug!(
                "Honouring $SYSTEMD_HOSTNAME_FORCE_DMI override: {}",
                if b { "yes" } else { "no" }
            );
            return b;
        }
        Err(Errno::ENXIO) => (),
        Err(e) => drop(log_debug_errno!(
            e,
            "Failed to parse $SYSTEMD_HOSTNAME_FORCE_DMI, ignoring"
        )),
    }
    if detect_container().is_ok_and(|v| v != Virtualization::None) {
        log_debug!("Running in a container, not using DMI hardware data.");
        return false;
    }
    true
}

/// `None` if there is no such device.
fn acquire_device(path: &str, r: Result<Device>) -> Result<Option<Device>> {
    match r {
        Ok(device) => Ok(Some(device)),
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(e, "Failed to open {path} device, ignoring");
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to open {path} device")),
    }
}

const SAFE_FOR_BUS: StringSafeFlags = StringSafeFlags::ALLOW_EMPTY
    .union(StringSafeFlags::ALLOW_BACKSLASHES)
    .union(StringSafeFlags::ALLOW_QUOTES)
    .union(StringSafeFlags::ALLOW_GLOBS);

fn get_dmi_property(c: &Context, key: &str) -> Result<String> {
    let s = c
        .device_dmi
        .as_ref()
        .ok_or(Errno::ENODEV)?
        .property_value(key)?;
    if string_is_safe(&s, SAFE_FOR_BUS) {
        Ok(s)
    } else {
        Err(Errno::ENXIO)
    }
}

fn get_dmi_properties(c: &Context, keys: &[&str]) -> Result<String> {
    let mut r = Err(Errno::ENOENT);
    for key in keys {
        r = get_dmi_property(c, key);
        if !matches!(&r, Err(e) if errno_is_device_absent(*e)) {
            break;
        }
    }
    r
}

fn get_chassis_asset_tag(c: &Context) -> Result<String> {
    get_dmi_property(c, "ID_CHASSIS_ASSET_TAG")
}

fn get_hardware_vendor(c: &Context) -> Result<String> {
    get_dmi_properties(c, &["ID_VENDOR_FROM_DATABASE", "ID_VENDOR"])
}

fn get_hardware_model(c: &Context) -> Result<String> {
    get_dmi_properties(c, &["ID_MODEL_FROM_DATABASE", "ID_MODEL"])
}

/// ENOENT if it is the same as the model, which it is on various systems.
fn get_hardware_sku(c: &Context) -> Result<String> {
    let sku = get_dmi_property(c, "ID_SKU")?;
    match get_hardware_model(c) {
        Ok(model) if model == sku => Err(Errno::ENOENT),
        Ok(_) | Err(Errno::ENOENT) => Ok(sku),
        Err(e) => Err(e),
    }
}

/// ENOENT if it is the same as the model or the SKU.
fn get_hardware_version(c: &Context) -> Result<String> {
    let version = get_dmi_property(c, "ID_HARDWARE_VERSION")?;
    for getter in [get_hardware_model, get_hardware_sku] {
        match getter(c) {
            Ok(value) if value == version => return Err(Errno::ENOENT),
            Ok(_) | Err(Errno::ENOENT) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(version)
}

fn get_sysattr(device: Option<&Device>, key: &str) -> Result<Option<String>> {
    let device = device.ok_or(Errno::ENODEV)?;
    let s = device
        .sysattr_safe_string(key)
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to read '{key}' attribute"))?;
    if !string_is_safe(&s, SAFE_FOR_BUS) {
        log_device_debug!(
            device,
            "'{key}' attribute is not safe for exposing through DBus: {s}"
        );
        return Err(Errno::ENXIO);
    }
    Ok(Some(s).filter(|s| !s.is_empty()))
}

fn get_hardware_serial(c: &Context) -> Result<Option<String>> {
    for attr in ["product_serial", "board_serial"] {
        match get_sysattr(c.device_dmi.as_ref(), attr) {
            Err(e) if errno_is_device_absent(e) => (),
            r => return r,
        }
    }
    get_sysattr(c.device_tree.as_ref(), "serial-number")
}

fn get_firmware_version(c: &Context) -> Option<String> {
    get_sysattr(c.device_dmi.as_ref(), "bios_version").ok()?
}

fn get_firmware_vendor(c: &Context) -> Option<String> {
    get_sysattr(c.device_dmi.as_ref(), "bios_vendor").ok()?
}

/// Parses what is always written as month/day/year.
fn parse_firmware_date(date: &str) -> Result<Usec> {
    let mut p = Some(date);
    let [Some(month), Some(day), Some(year)] =
        extract_many_words(&mut p, Some("/"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    else {
        return Err(Errno::EINVAL);
    };
    if p.is_some_and(|p| !p.is_empty()) {
        return Err(Errno::EINVAL);
    }
    let number = |s: &str| {
        safe_atou_full(
            s,
            10 | SAFE_ATO_REFUSE_PLUS_MINUS | SAFE_ATO_REFUSE_LEADING_WHITESPACE,
        )
    };
    let m = number(&month)?;
    if !(1..=12).contains(&m) {
        return Err(Errno::EINVAL);
    }
    let d = number(&day)?;
    if !(1..=31).contains(&d) {
        return Err(Errno::EINVAL);
    }
    let y = number(&year)?;
    if !(1970..=i32::MAX as u32).contains(&y) {
        return Err(Errno::EINVAL);
    }

    // SAFETY: all zeros is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let wanted = (d as i32, m as i32 - 1, y as i32 - 1900);
    (tm.tm_mday, tm.tm_mon, tm.tm_year) = wanted;
    let v = mktime_or_timegm_usec(&mut tm, true)?;
    // Something like the 30th of February was turned into another day.
    if (tm.tm_mday, tm.tm_mon, tm.tm_year) != wanted {
        return Err(Errno::EINVAL);
    }
    Ok(v)
}

fn get_firmware_date(c: &Context) -> Usec {
    match get_sysattr(c.device_dmi.as_ref(), "bios_date") {
        Ok(Some(date)) => parse_firmware_date(&date).unwrap_or(USEC_INFINITY),
        _ => USEC_INFINITY,
    }
}

// Validation

const CHASSIS: [&str; 10] = [
    "vm",
    "container",
    "desktop",
    "laptop",
    "convertible",
    "server",
    "tablet",
    "handset",
    "watch",
    "embedded",
];

fn chassis_is_valid(chassis: &str) -> Option<&'static str> {
    CHASSIS.into_iter().find(|c| *c == chassis)
}

fn deployment_is_valid(deployment: &str) -> bool {
    !deployment.is_empty()
        && deployment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-.:".contains(&b))
}

fn text_is_valid(s: &str) -> bool {
    string_is_safe(s, SAFE_FOR_BUS - StringSafeFlags::ALLOW_EMPTY)
}

fn icon_name_is_valid(icon_name: &str) -> bool {
    string_is_safe(icon_name, StringSafeFlags::FILENAME)
}

/// What is special about a field of /etc/machine-info that can be set.
struct MachineInfoField {
    is_valid: fn(&str) -> bool,
    bus_property: &'static str,
    human_name: &'static str,
    polkit_action: &'static str,
}

fn machine_info_field(prop: Property) -> MachineInfoField {
    let (is_valid, bus_property, human_name): (fn(&str) -> bool, _, _) = match prop {
        Property::PrettyHostname => (text_is_valid, "PrettyHostname", "pretty hostname"),
        Property::IconName => (icon_name_is_valid, "IconName", "icon name"),
        Property::Chassis => (|c| chassis_is_valid(c).is_some(), "Chassis", "chassis"),
        Property::Deployment => (deployment_is_valid, "Deployment", "deployment"),
        Property::Location => (text_is_valid, "Location", "location"),
        #[expect(
            clippy::unreachable,
            reason = "only called for the fields above, an assertion in C, too"
        )]
        _ => unreachable!("cannot be set this way"),
    };
    // It could be mistaken for the static one.
    let polkit_action = if prop == Property::PrettyHostname {
        POLKIT_SET_STATIC_HOSTNAME
    } else {
        POLKIT_SET_MACHINE_INFO
    };
    MachineInfoField {
        is_valid,
        bus_property,
        human_name,
        polkit_action,
    }
}

// Chassis

fn fallback_chassis_by_virtualization() -> Option<&'static str> {
    let v = detect_virtualization()
        .map_err(|e| log_debug_errno!(e, "Failed to detect virtualization, ignoring"))
        .ok()?;
    if v.is_vm() {
        Some("vm")
    } else if v.is_container() {
        Some("container")
    } else {
        None
    }
}

/// Only the really obvious cases, since the data is not that reliable. The values are from the SMBIOS specification
/// 3.5.0, section 7.4.1.
fn chassis_by_dmi_type(t: u32) -> Option<&'static str> {
    match t {
        0x03 | 0x04 | 0x06 | 0x07 | 0x0D | 0x23 | 0x24 => Some("desktop"),
        0x08 | 0x09 | 0x0A | 0x0E => Some("laptop"),
        0x0B => Some("handset"),
        0x11 | 0x1C | 0x1D => Some("server"),
        0x1E => Some("tablet"),
        0x1F | 0x20 => Some("convertible"),
        0x21 | 0x22 => Some("embedded"),
        _ => {
            log_debug!("Unhandled DMI chassis type 0x{t:02x}, ignoring.");
            None
        }
    }
}

fn fallback_chassis_by_dmi(c: &Context) -> Option<&'static str> {
    let t = c.device_dmi.as_ref()?.sysattr_unsigned("chassis_type");
    chassis_by_dmi_type(
        t.map_err(|e| log_debug_errno!(e, "Failed to read/parse DMI chassis type, ignoring"))
            .ok()?,
    )
}

/// The values are from the ACPI specification 5.0, section 5.2.9.1.
fn chassis_by_acpi_profile(t: u32) -> Option<&'static str> {
    match t {
        1 | 3 | 6 => Some("desktop"),
        2 => Some("laptop"),
        4 | 5 | 7 => Some("server"),
        8 => Some("tablet"),
        _ => {
            log_debug!("Unhandled ACPI PM profile 0x{t:02x}, ignoring.");
            None
        }
    }
}

fn fallback_chassis_by_acpi(c: &Context) -> Option<&'static str> {
    let t = c.device_acpi.as_ref()?.sysattr_unsigned("pm_profile");
    chassis_by_acpi_profile(
        t.map_err(|e| log_debug_errno!(e, "Failed to read/parse ACPI PM profile, ignoring"))
            .ok()?,
    )
}

/// The specification of device trees uses the same words as we do.
fn fallback_chassis_by_device_tree(c: &Context) -> Option<&'static str> {
    let t = c
        .device_tree
        .as_ref()?
        .sysattr_safe_string("chassis-type")
        .map_err(|e| log_debug_errno!(e, "Failed to read device-tree chassis type, ignoring"))
        .ok()?;
    let chassis = chassis_is_valid(&t);
    if chassis.is_none() {
        log_debug!("Invalid device-tree chassis type \"{t}\", ignoring.");
    }
    chassis
}

fn context_get_chassis(c: &Context) -> Option<String> {
    if let Some(chassis) = c.get_set(Property::Chassis) {
        return Some(chassis.into());
    }
    if let Ok(chassis) = get_dmi_property(c, "ID_CHASSIS") {
        return Some(chassis);
    }
    fallback_chassis_by_virtualization()
        .or_else(|| fallback_chassis_by_dmi(c))
        .or_else(|| fallback_chassis_by_acpi(c))
        .or_else(|| fallback_chassis_by_device_tree(c))
        .map(Into::into)
}

fn context_get_icon_name(c: &Context) -> String {
    match (c.get_set(Property::IconName), context_get_chassis(c)) {
        (Some(name), _) => name.into(),
        (None, Some(chassis)) => format!("computer-{chassis}"),
        (None, None) => "computer".into(),
    }
}

// Setting

/// Returns whether anything was changed.
fn context_update_kernel_hostname(
    c: &mut Context,
    transient_hostname: Option<&str>,
) -> Result<bool> {
    // /etc/hostname comes first, then the transient one, e.g. from DHCP.
    let (hn, source) = match (
        c.get(Property::StaticHostnameSubstitutedWildcards),
        transient_hostname,
    ) {
        (Some(hn), _) => (hn.to_owned(), HostnameSource::Static),
        (None, Some(hn)) => (hn.to_owned(), HostnameSource::Transient),
        (None, None) => (get_default_hostname_or_fallback(), HostnameSource::Default),
    };

    let mut changed =
        sethostname_idempotent(&hn).map_err(|e| log_error_errno!(e, "Failed to set hostname"))?;
    if c.hostname_source != Some(source) {
        c.hostname_source = Some(source);
        changed = true;
    }
    if changed {
        log_info!("Hostname set to <{hn}> ({source})");
        hostname_update_source_hint(&hn, source);
    } else {
        log_debug!("Hostname was already set to <{hn}>.");
    }
    Ok(changed)
}

fn unlink(path: &str) -> Result {
    match nix::unistd::unlink(path) {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

/// After a failure the cached values are not those of the file, so that they are read again.
fn context_write_data_static_hostname(c: &mut Context) -> Result {
    let stat = c.etc_hostname_stat.take();

    let path = etc_hostname();
    match c.get_set(Property::StaticHostname) {
        None => unlink(path).map_err(|e| log_error_errno!(e, "Failed to remove '{path}'"))?,
        Some(name) => {
            let flags = WriteStringFileFlags::CREATE
                | WriteStringFileFlags::ATOMIC
                | WriteStringFileFlags::LABEL;
            write_string_file(path, name, flags)
                .map_err(|e| log_error_errno!(e, "Failed to write '{path}'"))?;
        }
    }
    c.etc_hostname_stat = stat;
    Ok(())
}

/// The same about failures.
fn context_write_data_machine_info(c: &mut Context) -> Result {
    let stat = c.etc_machine_info_stat.take();

    let path = etc_machine_info();
    let mut l = match load_env_file(path) {
        Ok(l) => l,
        Err(Errno::ENOENT) => Vec::new(),
        Err(e) => return Err(log_error_errno!(e, "Failed to read '{path}'")),
    };
    for (name, p) in &MACHINE_INFO_FIELDS[..N_MACHINE_INFO_SETTABLE] {
        strv_env_assign(&mut l, name, c.get_set(*p))?;
    }
    if l.is_empty() {
        unlink(path).map_err(|e| log_error_errno!(e, "Failed to unlink '{path}'"))?;
    } else {
        write_env_file::<&str, _>(
            sd_basic::fd_util::AT_FDCWD,
            path,
            &[],
            &l,
            WriteEnvFileFlags::LABEL,
        )
        .map_err(|e| log_error_errno!(e, "Failed to write '{path}'"))?;
    }
    c.etc_machine_info_stat = stat;
    Ok(())
}

fn context_determine_hostname_source(c: &mut Context) {
    if c.hostname_source.is_some() {
        return;
    }
    let hostname = gethostname_full(GetHostnameFlags::ALLOW_LOCALHOST).ok();
    if hostname.as_deref() == c.get(Property::StaticHostnameSubstitutedWildcards) {
        c.hostname_source = Some(HostnameSource::Static);
        return;
    }
    // Somebody else may have set another one since the default was recorded.
    let is_default = hostname_matches_default(hostname.as_deref()).unwrap_or_else(|e| {
        log_warning_errno!(
            e,
            "Failed to check whether hostname is the recorded default, assuming not"
        );
        false
    });
    c.hostname_source = Some(if is_default {
        HostnameSource::Default
    } else {
        HostnameSource::Transient
    });
}

// Properties

type Reply<'a> = &'a mut Message;

fn append_string(reply: Reply<'_>, s: Option<&str>) -> BusResult {
    Ok(reply.append(s.unwrap_or(""))?)
}

macro_rules! hardware_property {
    ($name:ident, $property:ident, $getter:ident) => {
        fn $name(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
            context_read_machine_info(c);
            match c.get_set(Property::$property) {
                Some(s) => append_string(reply, Some(s)),
                None => append_string(reply, $getter(c).ok().as_deref()),
            }
        }
    };
}
hardware_property!(
    property_get_hardware_vendor,
    HardwareVendor,
    get_hardware_vendor
);
hardware_property!(
    property_get_hardware_model,
    HardwareModel,
    get_hardware_model
);
hardware_property!(property_get_hardware_sku, HardwareSku, get_hardware_sku);
hardware_property!(
    property_get_hardware_version,
    HardwareVersion,
    get_hardware_version
);

fn property_get_firmware_version(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, get_firmware_version(c).as_deref())
}

fn property_get_firmware_vendor(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, get_firmware_vendor(c).as_deref())
}

fn property_get_firmware_date(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    Ok(reply.append(&get_firmware_date(c))?)
}

fn property_get_chassis_asset_tag(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, get_chassis_asset_tag(c).ok().as_deref())
}

fn property_get_hostname(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    let hn = match gethostname_strict() {
        Err(Errno::ENXIO) => get_default_hostname_or_fallback(),
        r => r?,
    };
    append_string(reply, Some(&hn))
}

fn property_get_static_hostname(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    context_read_etc_hostname(c);
    append_string(reply, c.get(Property::StaticHostnameSubstitutedWildcards))
}

fn property_get_default_hostname(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, Some(&get_default_hostname_or_fallback()))
}

fn property_get_hostname_source(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    context_read_etc_hostname(c);
    context_determine_hostname_source(c);
    append_string(reply, c.hostname_source.map(HostnameSource::as_str))
}

fn property_get_machine_info_field<const P: usize>(
    c: &mut Context,
    _: &(),
    reply: Reply<'_>,
) -> BusResult {
    context_read_machine_info(c);
    append_string(reply, c.data[P].as_deref())
}

fn current_tags(c: &Context) -> Result<Vec<String>> {
    machine_tags_from_string(c.get(Property::Tags).unwrap_or(""), true)
}

fn current_tags_or_warn(c: &Context) -> Vec<String> {
    current_tags(c).unwrap_or_else(|e| {
        let tags = c.get(Property::Tags).unwrap_or("(null)");
        log_warning_errno!(e, "Failed to parse machine tags '{tags}', ignoring");
        Vec::new()
    })
}

fn property_get_tags(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    context_read_machine_info(c);
    Ok(reply.append(&current_tags_or_warn(c))?)
}

fn property_get_os_release_field<const P: usize>(
    c: &mut Context,
    _: &(),
    reply: Reply<'_>,
) -> BusResult {
    context_read_os_release(c);
    append_string(reply, c.data[P].as_deref())
}

fn get_os_support_end(c: &Context) -> Usec {
    let end = c
        .get(Property::OsSupportEnd)
        .map(|s| os_release_support_ended(Some(s), false));
    end.and_then(Result::ok)
        .map_or(USEC_INFINITY, |(_, eol)| eol)
}

fn property_get_os_support_end(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    context_read_os_release(c);
    Ok(reply.append(&get_os_support_end(c))?)
}

fn property_get_icon_name(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    context_read_machine_info(c);
    append_string(reply, Some(&context_get_icon_name(c)))
}

fn property_get_chassis(c: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    context_read_machine_info(c);
    append_string(reply, context_get_chassis(c).as_deref())
}

struct Uname {
    sysname: String,
    release: String,
    version: String,
}

fn uname() -> Result<Uname> {
    let u = nix::sys::utsname::uname()?;
    let text = |s: &std::ffi::OsStr| s.to_string_lossy().into_owned();
    Ok(Uname {
        sysname: text(u.sysname()),
        release: text(u.release()),
        version: text(u.version()),
    })
}

fn property_get_kernel_name(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, Some(&uname()?.sysname))
}

fn property_get_kernel_release(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, Some(&uname()?.release))
}

fn property_get_kernel_version(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_string(reply, Some(&uname()?.version))
}

fn append_id128(reply: Reply<'_>, id: Id128) -> BusResult {
    Ok(reply.append(&id.bytes[..])?)
}

fn property_get_machine_id(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_id128(reply, sd_id128_get_machine()?)
}

fn property_get_boot_id(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    append_id128(reply, sd_id128_get_boot()?)
}

fn property_get_vsock_cid(_: &mut Context, _: &(), reply: Reply<'_>) -> BusResult {
    Ok(reply.append(&vsock_get_local_cid().unwrap_or(libc::VMADDR_CID_ANY))?)
}

// Methods

/// EUCLEAN if the name is not valid.
fn validate_and_substitute_hostname(name: Option<&str>) -> Result<Option<String>> {
    let Some(name) = name else { return Ok(None) };
    let s = hostname_substitute_wildcards(name)
        .map_err(|e| log_error_errno!(e, "Failed to substitute wildcards in hostname"))?;
    if hostname_is_valid(&s, ValidHostnameFlags::empty()) {
        Ok(Some(s))
    } else {
        Err(Errno::EUCLEAN)
    }
}

fn invalid_args(message: String) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn bus_validate_and_substitute_hostname(name: Option<&str>) -> BusResult<Option<String>> {
    validate_and_substitute_hostname(name).map_err(|e| match (e, name) {
        (Errno::EUCLEAN, Some(name)) => invalid_args(format!("Invalid hostname '{name}'")),
        _ => e.into(),
    })
}

fn failed(what: &str) -> impl Fn(Errno) -> Error {
    move |e| Error::from_errno(e, format!("{what}: {}", sd_basic::errno::strerror(e)))
}

/// An error from writing `file`. `what` is the message for everything that has no name of its own.
fn write_error(e: Errno, file: &str, what: &str) -> Error {
    if errno_is_privilege(e) {
        Error::new(
            BUS_ERROR_FILE_IS_PROTECTED,
            format!("Not allowed to update {file}."),
        )
    } else if e == Errno::EROFS {
        Error::new(
            BUS_ERROR_READ_ONLY_FILESYSTEM,
            format!("{file} is in a read-only filesystem."),
        )
    } else {
        failed(what)(e)
    }
}

/// Returns whether the method may go on. If not the reply comes later.
fn bus_verify(c: &mut Context, m: &Message, action: &str, interactive: bool) -> BusResult<bool> {
    let flags = if interactive {
        PolkitFlags::ALLOW_INTERACTIVE
    } else {
        PolkitFlags::empty()
    };
    Ok(bus_verify_polkit_async_full(c, m, action, &[], None, flags)?.is_some())
}

fn emit_changed(c: &mut Context, names: &[&str]) {
    let bus = c.bus();
    bus_emit_properties_changed(c, &bus, PATH, INTERFACE, names);
}

fn method_set_hostname(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let (name, interactive): (&str, bool) = m.read_args()?;
    let name = bus_validate_and_substitute_hostname(non_empty(Some(name)))?;

    if !bus_verify(c, m, POLKIT_SET_HOSTNAME, interactive)? {
        return Ok(());
    }

    context_read_etc_hostname(c);
    if context_update_kernel_hostname(c, name.as_deref())
        .map_err(failed("Failed to set hostname"))?
    {
        emit_changed(c, &["Hostname", "HostnameSource"]);
    }
    Ok(m.reply_method_return(&())?)
}

fn method_set_static_hostname(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let (name, interactive): (&str, bool) = m.read_args()?;
    let name = non_empty(Some(name));

    context_read_etc_hostname(c);
    if name == c.get(Property::StaticHostname) {
        return Ok(m.reply_method_return(&())?);
    }
    let substituted = bus_validate_and_substitute_hostname(name)?;

    if !bus_verify(c, m, POLKIT_SET_STATIC_HOSTNAME, interactive)? {
        return Ok(());
    }

    c.set(Property::StaticHostname, name.map(Into::into));
    c.set(Property::StaticHostnameSubstitutedWildcards, substituted);
    context_write_data_static_hostname(c)
        .map_err(|e| write_error(e, "/etc/hostname", "Failed to set static hostname"))?;
    context_update_kernel_hostname(c, None).map_err(failed("Failed to set hostname"))?;

    emit_changed(c, &["StaticHostname", "Hostname", "HostnameSource"]);
    Ok(m.reply_method_return(&())?)
}

fn context_set_machine_info(
    c: &mut Context,
    prop: Property,
    field: &MachineInfoField,
    name: Option<&str>,
) -> Result {
    c.set(prop, name.map(Into::into));
    context_write_data_machine_info(c)?;
    log_info!(
        "Changed {} to '{}'",
        field.human_name,
        name.unwrap_or("n/a")
    );
    emit_changed(c, &[field.bus_property]);
    Ok(())
}

fn set_machine_info(c: &mut Context, m: &Message, prop: Property) -> BusResult {
    let (name, interactive): (&str, bool) = m.read_args()?;
    let name = non_empty(Some(name));
    let field = machine_info_field(prop);

    context_read_machine_info(c);
    if name == c.get(prop) {
        return Ok(m.reply_method_return(&())?);
    }
    if let Some(name) = name.filter(|n| !(field.is_valid)(n)) {
        return Err(invalid_args(format!(
            "Invalid {} '{name}'",
            field.human_name
        )));
    }
    if !bus_verify(c, m, field.polkit_action, interactive)? {
        return Ok(());
    }

    context_set_machine_info(c, prop, &field, name)
        .map_err(|e| write_error(e, "/etc/machine-info", "Failed to write machine info"))?;
    Ok(m.reply_method_return(&())?)
}

fn method_set_pretty_hostname(c: &mut Context, _: &(), m: &Message) -> BusResult {
    set_machine_info(c, m, Property::PrettyHostname)
}

fn method_set_icon_name(c: &mut Context, _: &(), m: &Message) -> BusResult {
    set_machine_info(c, m, Property::IconName)
}

fn method_set_chassis(c: &mut Context, _: &(), m: &Message) -> BusResult {
    set_machine_info(c, m, Property::Chassis)
}

fn method_set_deployment(c: &mut Context, _: &(), m: &Message) -> BusResult {
    set_machine_info(c, m, Property::Deployment)
}

fn method_set_location(c: &mut Context, _: &(), m: &Message) -> BusResult {
    set_machine_info(c, m, Property::Location)
}

fn context_store_tags(c: &mut Context, tags: &[String]) -> Result {
    c.set(
        Property::Tags,
        Some(tags.join(":")).filter(|t| !t.is_empty()),
    );
    context_write_data_machine_info(c)?;
    log_info!("Changed tags to '{}'", c.get(Property::Tags).unwrap_or(""));
    emit_changed(c, &["Tags"]);
    Ok(())
}

fn bus_store_tags(c: &mut Context, m: &Message, tags: &[String]) -> BusResult {
    if !bus_verify(c, m, POLKIT_SET_MACHINE_INFO, false)? {
        return Ok(());
    }
    context_store_tags(c, tags).map_err(|e| {
        log_error_errno!(e, "Failed to write machine info");
        write_error(e, "/etc/machine-info", "Failed to write machine info")
    })?;
    Ok(m.reply_method_return(&())?)
}

fn too_many_tags() -> Error {
    invalid_args("Too many machine tags specified.".into())
}

fn method_set_tags(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let mut tags: Vec<String> = m.read_strv()?.into_iter().map(Into::into).collect();
    strv_sort_uniq(&mut tags);
    if tags.len() > MACHINE_TAGS_MAX {
        return Err(too_many_tags());
    }
    if !machine_tag_list_is_valid(&tags) {
        return Err(invalid_args(format!("Invalid tags '{}'", tags.join(":"))));
    }

    context_read_machine_info(c);
    let current =
        current_tags(c).map_err(|e| log_error_errno!(e, "Failed to parse current machine tags"))?;
    if current == tags {
        return Ok(m.reply_method_return(&())?);
    }
    bus_store_tags(c, m, &tags)
}

/// E2BIG if there are too many. `remove` wins over `add`.
fn machine_tags_add_remove(
    base: &[String],
    add: &[String],
    remove: &[String],
) -> Result<Vec<String>> {
    let mut tags: Vec<String> = base
        .iter()
        .chain(add)
        .filter(|t| !remove.contains(t))
        .cloned()
        .collect();
    strv_sort_uniq(&mut tags);
    if tags.len() > MACHINE_TAGS_MAX {
        Err(Errno::E2BIG)
    } else {
        Ok(tags)
    }
}

fn method_add_and_remove_tags(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let read =
        || -> Result<Vec<String>> { Ok(m.read_strv()?.into_iter().map(Into::into).collect()) };
    let (add, remove) = (read()?, read()?);
    if !machine_tag_list_is_valid(&add) {
        return Err(invalid_args(format!(
            "Invalid tags to add '{}'",
            add.join(":")
        )));
    }
    if !machine_tag_list_is_valid(&remove) {
        return Err(invalid_args(format!(
            "Invalid tags to remove '{}'",
            remove.join(":")
        )));
    }

    context_read_machine_info(c);
    let current =
        current_tags(c).map_err(|e| log_error_errno!(e, "Failed to parse current machine tags"))?;
    let tags = machine_tags_add_remove(&current, &add, &remove)
        .ok()
        .ok_or_else(too_many_tags)?;
    if current == tags {
        return Ok(m.reply_method_return(&())?);
    }
    bus_store_tags(c, m, &tags)
}

fn method_get_product_uuid(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let interactive: bool = m.read()?;
    if !bus_verify(
        c,
        m,
        "org.freedesktop.hostname1.get-product-uuid",
        interactive,
    )? {
        return Ok(());
    }
    let uuid = id128_get_product().map_err(|e| {
        if e == Errno::EADDRNOTAVAIL {
            log_debug_errno_field!(
                Errno::EADDRNOTAVAIL,
                "DMI product UUID is all 0x00 or all 0xFF, ignoring."
            );
        } else {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to read product UUID, ignoring");
        }
        Error::new(
            BUS_ERROR_NO_PRODUCT_UUID,
            "Failed to read product UUID from firmware.",
        )
    })?;
    Ok(m.reply_method_return(&(&uuid.bytes[..],))?)
}

fn method_get_hardware_serial(c: &mut Context, _: &(), m: &Message) -> BusResult {
    if !bus_verify(c, m, POLKIT_GET_HARDWARE_SERIAL, false)? {
        return Ok(());
    }
    let serial = get_hardware_serial(c).ok().ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_HARDWARE_SERIAL,
            "Failed to read hardware serial from firmware.",
        )
    })?;
    Ok(m.reply_method_return(&(serial.as_deref().unwrap_or(""),))?)
}

fn method_get_machine_info(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let field: &str = m.read()?;
    if field.is_empty() {
        return Err(invalid_args("Field name must not be empty.".into()));
    }
    if !env_name_is_valid(field) {
        return Err(invalid_args(format!("Invalid field name '{field}'.")));
    }

    let value = match MACHINE_INFO_FIELDS.iter().find(|(name, _)| *name == field) {
        Some((_, p)) => {
            context_read_machine_info(c);
            c.get(*p).map(Into::into)
        }
        None => match parse_env_file(etc_machine_info(), [field]) {
            Ok([value]) => value,
            Err(Errno::ENOENT) => None,
            Err(e) => return Err(failed("Failed to read /etc/machine-info")(e)),
        },
    };
    let value = value.filter(|v: &String| !v.is_empty()).ok_or_else(|| {
        let message = format!("Field '{field}' is not set or empty in /etc/machine-info.");
        Error::new(BUS_ERROR_FIELD_NOT_SET, message)
    })?;
    Ok(m.reply_method_return(&(value.as_str(),))?)
}

fn build_describe_response(c: &mut Context, privileged: bool) -> Result<Value> {
    context_read_etc_hostname(c);
    context_read_machine_info(c);
    context_read_os_release(c);
    context_determine_hostname_source(c);

    let dhn = get_default_hostname_or_fallback();
    let hn = match gethostname_strict() {
        Ok(hn) => hn,
        Err(Errno::ENXIO) => dhn.clone(),
        Err(e) => return Err(log_error_errno!(e, "Failed to read local host name")),
    };
    let u = uname()?;

    let hardware = |p, getter: fn(&Context) -> Result<String>| match c.get_set(p) {
        Some(s) => Some(s.to_owned()),
        None => getter(c).ok().or_else(|| c.get(p).map(Into::into)),
    };
    let vendor = hardware(Property::HardwareVendor, get_hardware_vendor);
    let model = hardware(Property::HardwareModel, get_hardware_model);
    let sku = hardware(Property::HardwareSku, get_hardware_sku);
    let version = hardware(Property::HardwareVersion, get_hardware_version);

    // Both are only for root to read in /sys.
    let product_uuid = if privileged {
        id128_get_product().unwrap_or(Id128::NULL)
    } else {
        Id128::NULL
    };
    let serial = if privileged {
        get_hardware_serial(c).unwrap_or(None)
    } else {
        None
    };

    let machine_id =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to get machine ID"))?;
    let boot_id = sd_id128_get_boot().map_err(|e| log_error_errno!(e, "Failed to get boot ID"))?;
    let local_cid = vsock_get_local_cid()
        .ok()
        .filter(|cid| *cid != libc::VMADDR_CID_ANY);
    let os_release = load_os_release_pairs(None).unwrap_or_default();
    let machine_info = load_env_file_pairs(etc_machine_info()).unwrap_or_default();

    let v = Builder::new()
        .string("Hostname", hn.as_str())
        .string(
            "StaticHostname",
            c.get(Property::StaticHostnameSubstitutedWildcards),
        )
        .string("PrettyHostname", c.get(Property::PrettyHostname))
        .string("DefaultHostname", dhn.as_str())
        .string(
            "HostnameSource",
            c.hostname_source.map(HostnameSource::as_str),
        )
        .string("IconName", context_get_icon_name(c).as_str())
        .string("Chassis", context_get_chassis(c).as_deref())
        .string("ChassisAssetTag", get_chassis_asset_tag(c).ok().as_deref())
        .string("Deployment", c.get(Property::Deployment))
        .string("Location", c.get(Property::Location))
        .string("KernelName", u.sysname.as_str())
        .string("KernelRelease", u.release.as_str())
        .string("KernelVersion", u.version.as_str())
        .string("OperatingSystemPrettyName", c.get(Property::OsPrettyName))
        .string("OperatingSystemFancyName", c.get(Property::OsFancyName))
        .string("OperatingSystemCPEName", c.get(Property::OsCpeName))
        .string("OperatingSystemHomeURL", c.get(Property::OsHomeUrl))
        .finite_usec("OperatingSystemSupportEnd", get_os_support_end(c))
        .strv(
            "OperatingSystemReleaseData",
            strv_env_get_merged(&os_release),
        )
        .string("OperatingSystemImageID", c.get(Property::OsImageId))
        .string(
            "OperatingSystemImageVersion",
            c.get(Property::OsImageVersion),
        )
        .strv("MachineInformationData", strv_env_get_merged(&machine_info))
        .strv("MachineTags", current_tags_or_warn(c))
        .string("HardwareVendor", vendor.as_deref())
        .string("HardwareModel", model.as_deref())
        .string("HardwareSerial", serial.as_deref())
        .string("HardwareSKU", sku.as_deref())
        .string("HardwareVersion", version.as_deref())
        .string("FirmwareVersion", get_firmware_version(c).as_deref())
        .string("FirmwareVendor", get_firmware_vendor(c).as_deref())
        .finite_usec("FirmwareDate", get_firmware_date(c))
        .id128("MachineID", &machine_id.bytes)
        .id128("BootID", &boot_id.bytes)
        .pair(
            "ProductUUID",
            if product_uuid == Id128::NULL {
                Value::NULL
            } else {
                json::id128(&product_uuid.bytes)
            },
        )
        .pair("VSockCID", local_cid.map_or(Value::NULL, Into::into));
    Ok(v.build())
}

fn method_describe(c: &mut Context, _: &(), m: &Message) -> BusResult {
    let r = bus_verify_polkit_async_full(
        c,
        m,
        "org.freedesktop.hostname1.get-description",
        &[],
        None,
        PolkitFlags::empty(),
    );
    // Who is not allowed gets the rest.
    let privileged = match r {
        Ok(None) => return Ok(()),
        r => r.is_ok(),
    };
    let v = build_describe_response(c, privileged)?;
    let text = json::format(&v, json::FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format JSON data"))?;
    Ok(m.reply_method_return(&(text.as_str(),))?)
}

const NAME_ARGS: &[Arg] = &[("s", "hostname"), ("b", "interactive")];

static HOSTNAME_VTABLE: Vtable<Context, ()> = Vtable::new(
    0,
    &[
        Vtable::property("Hostname", "s", property_get_hostname, EMITS_CHANGE),
        Vtable::property(
            "StaticHostname",
            "s",
            property_get_static_hostname,
            EMITS_CHANGE,
        ),
        Vtable::property(
            "PrettyHostname",
            "s",
            property_get_machine_info_field::<{ Property::PrettyHostname as usize }>,
            EMITS_CHANGE,
        ),
        Vtable::property("DefaultHostname", "s", property_get_default_hostname, CONST),
        Vtable::property(
            "HostnameSource",
            "s",
            property_get_hostname_source,
            EMITS_CHANGE,
        ),
        Vtable::property("IconName", "s", property_get_icon_name, EMITS_CHANGE),
        Vtable::property("Chassis", "s", property_get_chassis, EMITS_CHANGE),
        Vtable::property(
            "Deployment",
            "s",
            property_get_machine_info_field::<{ Property::Deployment as usize }>,
            EMITS_CHANGE,
        ),
        Vtable::property(
            "Location",
            "s",
            property_get_machine_info_field::<{ Property::Location as usize }>,
            EMITS_CHANGE,
        ),
        Vtable::property("Tags", "as", property_get_tags, EMITS_CHANGE),
        Vtable::property("KernelName", "s", property_get_kernel_name, CONST),
        Vtable::property("KernelRelease", "s", property_get_kernel_release, CONST),
        Vtable::property("KernelVersion", "s", property_get_kernel_version, CONST),
        Vtable::property(
            "OperatingSystemPrettyName",
            "s",
            property_get_os_release_field::<{ Property::OsPrettyName as usize }>,
            CONST,
        ),
        Vtable::property(
            "OperatingSystemFancyName",
            "s",
            property_get_os_release_field::<{ Property::OsFancyName as usize }>,
            CONST,
        ),
        Vtable::property(
            "OperatingSystemCPEName",
            "s",
            property_get_os_release_field::<{ Property::OsCpeName as usize }>,
            CONST,
        ),
        Vtable::property(
            "OperatingSystemSupportEnd",
            "t",
            property_get_os_support_end,
            CONST,
        ),
        Vtable::property(
            "HomeURL",
            "s",
            property_get_os_release_field::<{ Property::OsHomeUrl as usize }>,
            CONST,
        ),
        Vtable::property(
            "OperatingSystemImageID",
            "s",
            property_get_os_release_field::<{ Property::OsImageId as usize }>,
            CONST,
        ),
        Vtable::property(
            "OperatingSystemImageVersion",
            "s",
            property_get_os_release_field::<{ Property::OsImageVersion as usize }>,
            CONST,
        ),
        Vtable::property("HardwareVendor", "s", property_get_hardware_vendor, CONST),
        Vtable::property("HardwareModel", "s", property_get_hardware_model, CONST),
        Vtable::property("HardwareSKU", "s", property_get_hardware_sku, CONST),
        Vtable::property("HardwareVersion", "s", property_get_hardware_version, CONST),
        Vtable::property("FirmwareVersion", "s", property_get_firmware_version, CONST),
        Vtable::property("FirmwareVendor", "s", property_get_firmware_vendor, CONST),
        Vtable::property("FirmwareDate", "t", property_get_firmware_date, CONST),
        Vtable::property("MachineID", "ay", property_get_machine_id, CONST),
        Vtable::property("BootID", "ay", property_get_boot_id, CONST),
        Vtable::property("VSockCID", "u", property_get_vsock_cid, CONST),
        Vtable::property(
            "ChassisAssetTag",
            "s",
            property_get_chassis_asset_tag,
            CONST,
        ),
        Vtable::method(
            "SetHostname",
            NAME_ARGS,
            &[],
            method_set_hostname,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetStaticHostname",
            NAME_ARGS,
            &[],
            method_set_static_hostname,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetPrettyHostname",
            NAME_ARGS,
            &[],
            method_set_pretty_hostname,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetIconName",
            &[("s", "icon"), ("b", "interactive")],
            &[],
            method_set_icon_name,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetChassis",
            &[("s", "chassis"), ("b", "interactive")],
            &[],
            method_set_chassis,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetDeployment",
            &[("s", "deployment"), ("b", "interactive")],
            &[],
            method_set_deployment,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetLocation",
            &[("s", "location"), ("b", "interactive")],
            &[],
            method_set_location,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "SetTags",
            &[("as", "tags")],
            &[],
            method_set_tags,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "AddAndRemoveTags",
            &[("as", "add"), ("as", "remove")],
            &[],
            method_add_and_remove_tags,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetProductUUID",
            &[("b", "interactive")],
            &[("ay", "uuid")],
            method_get_product_uuid,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetHardwareSerial",
            &[],
            &[("s", "serial")],
            method_get_hardware_serial,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "Describe",
            &[],
            &[("s", "json")],
            method_describe,
            UNPRIVILEGED,
        ),
        Vtable::method(
            "GetMachineInfo",
            &[("s", "field")],
            &[("s", "value")],
            method_get_machine_info,
            UNPRIVILEGED,
        ),
    ],
);

static BUS_OBJECTS: [BusObjectImplementation<Context, ()>; 2] = [
    BusObjectImplementation {
        vtables: &[&HOSTNAME_VTABLE],
        ..BusObjectImplementation::new(PATH, INTERFACE)
    },
    log_control_object(),
];

fn connect_bus(c: &mut Context) -> Result {
    let bus = bus_open_system_watch_bind_with_description(Some("bus-api-hostname"))
        .map_err(|e| log_error_errno!(e, "Failed to get system bus connection"))?;
    c.bus = Some(bus.clone());
    let objects = c.daemon.bus_event.objects.clone();
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &()))?;
    bus_attach_event(c, &bus, 0)
        .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
    bus_request_name_async(c, &bus, INTERFACE, 0)
        .map_err(|e| log_error_errno!(e, "Failed to request name"))
}

// Varlink

type Link = VarlinkLink<Context>;

fn vl_method_describe(c: &mut Context, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    varlink_dispatch_polkit_only(link, parameters)?;
    let bus = c.bus();
    let r = varlink_verify_polkit_async_full(
        c,
        link,
        Some(&bus),
        POLKIT_GET_HARDWARE_SERIAL,
        &[],
        None,
        PolkitFlags::DONT_REPLY,
    );
    let privileged = match r {
        Ok(None) => return Ok(()),
        r => r.is_ok(),
    };
    link.reply(build_describe_response(c, privileged)?)
}

#[derive(Default)]
struct NewValue {
    new_value: Option<String>,
}

const NEW_VALUE_TABLE: &[DispatchField<NewValue>] = dispatch_table! { NewValue;
    "newValue", VariantType::String, json::dispatch_string, new_value, NULLABLE;
    "allowInteractiveAuthentication", VariantType::Boolean;
};

/// `None` for null and for the empty string.
fn dispatch_new_value(link: &Link, parameters: &Value) -> Result<Option<String>> {
    let mut p = NewValue::default();
    link.dispatch(parameters, NEW_VALUE_TABLE, &mut p)?;
    Ok(p.new_value.filter(|s| !s.is_empty()))
}

fn vl_verify(c: &mut Context, link: &Link, action: &str) -> Result<bool> {
    let bus = c.bus();
    varlink_verify_polkit_async(c, link, Some(&bus), action, &[])
}

fn vl_validate_and_substitute_hostname(link: &Link, name: Option<&str>) -> Result<Option<String>> {
    match validate_and_substitute_hostname(name) {
        Err(Errno::EUCLEAN) => link.error_invalid_parameter_name("newValue").map(|()| None),
        r => r,
    }
}

fn vl_method_set_hostname(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let name = dispatch_new_value(link, parameters)?;
    let name = vl_validate_and_substitute_hostname(link, name.as_deref())?;

    if !vl_verify(c, link, POLKIT_SET_HOSTNAME)? {
        return Ok(());
    }

    context_read_etc_hostname(c);
    if context_update_kernel_hostname(c, name.as_deref())? {
        emit_changed(c, &["Hostname", "HostnameSource"]);
    }
    link.reply(())
}

fn vl_method_set_static_hostname(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    let name = dispatch_new_value(link, parameters)?;

    context_read_etc_hostname(c);
    if name.as_deref() == c.get(Property::StaticHostname) {
        return link.reply(());
    }
    let substituted = vl_validate_and_substitute_hostname(link, name.as_deref())?;

    if !vl_verify(c, link, POLKIT_SET_STATIC_HOSTNAME)? {
        return Ok(());
    }

    c.set(Property::StaticHostname, name);
    c.set(Property::StaticHostnameSubstitutedWildcards, substituted);
    context_write_data_static_hostname(c)?;
    context_update_kernel_hostname(c, None)?;

    emit_changed(c, &["StaticHostname", "Hostname", "HostnameSource"]);
    link.reply(())
}

fn vl_set_machine_info(c: &mut Context, link: &Link, parameters: &Value, prop: Property) -> Result {
    let name = dispatch_new_value(link, parameters)?;
    let field = machine_info_field(prop);
    if name.as_deref().is_some_and(|n| !(field.is_valid)(n)) {
        return link.error_invalid_parameter_name("newValue");
    }

    context_read_machine_info(c);
    if name.as_deref() == c.get(prop) {
        return link.reply(());
    }
    if !vl_verify(c, link, field.polkit_action)? {
        return Ok(());
    }
    context_set_machine_info(c, prop, &field, name.as_deref())?;
    link.reply(())
}

fn vl_method_set_pretty_hostname(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_set_machine_info(c, link, parameters, Property::PrettyHostname)
}

fn vl_method_set_icon_name(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_set_machine_info(c, link, parameters, Property::IconName)
}

fn vl_method_set_chassis(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_set_machine_info(c, link, parameters, Property::Chassis)
}

fn vl_method_set_deployment(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_set_machine_info(c, link, parameters, Property::Deployment)
}

fn vl_method_set_location(
    c: &mut Context,
    link: &Link,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    vl_set_machine_info(c, link, parameters, Property::Location)
}

fn vl_method_set_tags(c: &mut Context, link: &Link, parameters: &Value, _: MethodFlags) -> Result {
    #[derive(Default)]
    struct Parameters {
        set: Vec<String>,
        add: Vec<String>,
        remove: Vec<String>,
    }
    const TABLE: &[DispatchField<Parameters>] = dispatch_table! { Parameters;
        "set", VariantType::Array, json::dispatch_strv, set, NULLABLE;
        "add", VariantType::Array, json::dispatch_strv, add, NULLABLE;
        "remove", VariantType::Array, json::dispatch_strv, remove, NULLABLE;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = Parameters::default();
    link.dispatch(parameters, TABLE, &mut p)?;

    // Even an empty or null list takes the place of the current one.
    let reset = parameters.get("set").is_some();
    for (name, list, check) in [
        ("set", &p.set, reset),
        ("add", &p.add, true),
        ("remove", &p.remove, true),
    ] {
        if check && !machine_tag_list_is_valid(list) {
            return link.error_invalid_parameter_name(name);
        }
    }

    context_read_machine_info(c);
    let current = current_tags(c)?;
    let tags =
        match machine_tags_add_remove(if reset { &p.set } else { &current }, &p.add, &p.remove) {
            Err(Errno::E2BIG) => return link.error_invalid_parameter_name("add"),
            r => r?,
        };
    if tags == current {
        return link.reply(());
    }
    if !vl_verify(c, link, POLKIT_SET_MACHINE_INFO)? {
        return Ok(());
    }
    context_store_tags(c, &tags)?;
    link.reply(())
}

const VARLINK_METHODS: &[(&str, MethodFn<Context, sd_daemon_shared::LinkState<()>>)] = &[
    ("io.systemd.Hostname.Describe", vl_method_describe),
    ("io.systemd.Hostname.SetHostname", vl_method_set_hostname),
    (
        "io.systemd.Hostname.SetStaticHostname",
        vl_method_set_static_hostname,
    ),
    (
        "io.systemd.Hostname.SetPrettyHostname",
        vl_method_set_pretty_hostname,
    ),
    ("io.systemd.Hostname.SetIconName", vl_method_set_icon_name),
    ("io.systemd.Hostname.SetChassis", vl_method_set_chassis),
    (
        "io.systemd.Hostname.SetDeployment",
        vl_method_set_deployment,
    ),
    ("io.systemd.Hostname.SetLocation", vl_method_set_location),
    ("io.systemd.Hostname.SetTags", vl_method_set_tags),
    ("io.systemd.service.Ping", varlink_method_ping),
    (
        "io.systemd.service.SetLogLevel",
        varlink_method_set_log_level,
    ),
    (
        "io.systemd.service.GetLogLevel",
        varlink_method_get_log_level,
    ),
    (
        "io.systemd.service.GetEnvironment",
        varlink_method_get_environment,
    ),
];

fn connect_varlink(c: &mut Context) -> Result {
    let server = varlink_server_new(ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA);
    server
        .add_interface_many(&[
            &VL_INTERFACE_IO_SYSTEMD_HOSTNAME,
            &VL_INTERFACE_IO_SYSTEMD_SERVICE,
        ])
        .map_err(|e| log_error_errno!(e, "Failed to add Hostname interface to Varlink server"))?;
    server
        .bind_method_many(VARLINK_METHODS)
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink method calls"))?;
    let n = server
        .listen_auto()
        .map_err(|e| log_error_errno!(e, "Failed to bind to passed Varlink sockets"))?;
    if n == 0 {
        server
            .listen_address("/run/systemd/io.systemd.Hostname", 0o666)
            .map_err(|e| log_error_errno!(e, "Failed to bind to Varlink socket"))?;
    }
    let mut attached = AttachedServer::new(server, 0, None);
    attached
        .watch_sockets(&mut c.daemon.event)
        .and_then(|()| attached.attach_connections(c))
        .map_err(|e| log_error_errno!(e, "Failed to attach Varlink server to event loop"))?;
    c.varlink_server = Some(attached);
    Ok(())
}

fn context_check_idle(c: &mut Context) -> bool {
    c.varlink_server
        .as_ref()
        .is_none_or(|s| s.server.current_connections() == 0)
        && c.daemon.bus_event.polkit_registry.is_empty()
}

const ITEMS: &[Item<()>] = &[service_command(
    &["systemd-hostnamed"],
    "Manage the system hostname and related metadata.",
    &["systemd-hostnamed.service(8)"],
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
    mac_init()?;

    const DMI: &str = "/sys/class/dmi/id/";
    let device_dmi = if use_dmi_data() {
        acquire_device(DMI, Device::new_from_syspath(DMI))?
    } else {
        None
    };
    const ACPI: &str = "/sys/firmware/acpi/";
    let device_acpi = acquire_device(ACPI, Device::new_from_syspath(ACPI))?;
    const DEVICE_TREE: &str = "/proc/device-tree/";
    let device_tree = acquire_device(DEVICE_TREE, Device::new_from_path(DEVICE_TREE))?;

    let mut daemon =
        Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    daemon.set_watchdog();
    let mut c = Context {
        daemon,
        data: [const { None }; PROPERTY_MAX],
        hostname_source: None,
        etc_hostname_stat: None,
        etc_os_release_stat: None,
        etc_machine_info_stat: None,
        bus: None,
        varlink_server: None,
        device_dmi,
        device_acpi,
        device_tree,
    };
    set_signal_exit(&mut c)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGINT/SIGTERM handlers"))?;
    add_sigrtmin18(&mut c.daemon.event)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGRTMIN+18 handler"))?;
    if let Err(e) = add_memory_pressure(&mut c.daemon.event) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }

    connect_bus(&mut c)?;
    connect_varlink(&mut c)?;

    if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }

    let bus = c.bus();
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

    #[test]
    fn firmware_date() {
        assert_eq!(parse_firmware_date("09/08/2000"), Ok(968_371_200_000_000));
        for bad in [
            "2022",
            "garbage",
            "02/30/2000",
            "13/01/2000",
            "01/01/1969",
            "1/2/3/4",
            "+1/01/2000",
            "",
        ] {
            assert!(parse_firmware_date(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn values_that_can_be_set() {
        assert!(chassis_is_valid("vm").is_some() && chassis_is_valid("hoge").is_none());
        assert!(
            deployment_is_valid("a-b.c:1")
                && !deployment_is_valid("a b")
                && !deployment_is_valid("")
        );
        assert!(icon_name_is_valid("computer-vl") && !icon_name_is_valid("in/valid"));
        assert!(text_is_valid("Rack \"7\" \\ *") && !text_is_valid("a\nb"));
    }

    #[test]
    fn tags_are_added_before_others_are_removed() {
        let l = |s: &str| {
            s.split(' ')
                .filter(|t| !t.is_empty())
                .map(String::from)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            machine_tags_add_remove(&l("x y"), &l("z"), &l("x")),
            Ok(l("y z"))
        );
        assert_eq!(
            machine_tags_add_remove(&l("b a"), &l("a c"), &l("c")),
            Ok(l("a b"))
        );
    }
}
