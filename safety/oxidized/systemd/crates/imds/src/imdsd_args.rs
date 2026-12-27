//! The arguments of systemd-imdsd, and where else it learns how to reach the server from. Whatever says something first
//! wins: the command line, the environment, the kernel command line, credentials, and the hardware database.

use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sd_basic::creds_util::read_credential;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_device_absent;
use sd_basic::in_addr_util::in_addr_from_string;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::parse_util::safe_atou;
use sd_basic::proc_cmdline::{
    ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse, proc_cmdline_value_missing,
};
use sd_basic::socket_util::{IfnameValidFlags, ifname_valid_full};
use sd_basic::string_util::string_has_cc;
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_SEC, Usec, format_timespan, parse_sec};
use sd_basic::web_util::{http_header_valid, http_url_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning_errno,
};
use sd_device::Device;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION, option, option_group, option_long, option_short,
};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;
use sd_varlink::{InvocationFlags, invocation};
use systemd_imds::imds_util::{
    IMDS_NETWORK_DEFAULT, IMDS_WELL_KNOWN_ALL, ImdsNetworkMode, ImdsWellKnown, imds_key_is_valid,
    imds_network_mode_from_string,
};

const FWMARK_DEFAULT: u32 = 0x7FFF_0815;
const REFRESH_USEC_DEFAULT: Usec = 15 * USEC_PER_MINUTE;
const REFRESH_USEC_MIN: Usec = USEC_PER_SEC;

/// Where the information about the server is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointSource {
    User,
    Environment,
    ProcCmdline,
    Credentials,
    Udev,
}

pub struct Args {
    pub ifname: Option<String>,
    pub refresh_usec: Usec,
    pub fwmark: Option<u32>,
    pub well_known: Option<ImdsWellKnown>,
    pub key: Option<String>,
    pub cache: bool,
    pub wait: bool,
    pub varlink: bool,
    pub network_mode: ImdsNetworkMode,
    pub setup_network: bool,

    pub endpoint_source: Option<EndpointSource>,
    pub vendor: Option<String>,
    pub token_url: Option<String>,
    pub refresh_header_name: Option<String>,
    pub data_url: Option<String>,
    pub data_url_suffix: Option<String>,
    pub token_header_name: Option<String>,
    pub extra_header: Vec<String>,
    pub address_ipv4: Ipv4Addr,
    pub address_ipv6: Ipv6Addr,
    /// By `ImdsWellKnown`
    pub well_known_key: [Option<String>; IMDS_WELL_KNOWN_ALL.len()],
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-imdsd"],
    abstract_: "Low-level IMDS data acquisition.",
    argspec: &["KEY"],
    man_pages: &["systemd-imdsd@.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("i", "interface", "INTERFACE", "Use the specified interface"),
    option_long("refresh", "SEC", "Set token refresh time"),
    option_long("fwmark", "INTEGER", "Choose firewall mark for HTTP traffic"),
    option_long("cache", "BOOL", "Enable/disable cache use"),
    option_long("wait", "BOOL", "Whether to wait for connectivity"),
    option_short("w", "", "Same as --wait=yes"),
    option("K", "well-known", "KEY", "Select well-known key"),
    option_long("setup-network", "", "Generate .network and .rr files"),
    option_group("Manual Endpoint Configuration"),
    option_long("vendor", "VENDOR", "Specify IMDS vendor literally"),
    option_long("token-url", "URL", "URL for acquiring token"),
    option_long(
        "refresh-header-name",
        "NAME",
        "Header name for passing refresh time",
    ),
    option_long("data-url", "URL", "Base URL for acquiring data"),
    option_long("data-url-suffix", "STRING", "Suffix to append to data URL"),
    option_long(
        "token-header-name",
        "NAME",
        "Header name for passing token string",
    ),
    option_long(
        "extra-header",
        "NAME: VALUE",
        "Additional header to pass to data transfer",
    ),
    option_long(
        "address-ipv4",
        "ADDRESS",
        "Configure IPv4 address of the IMDS server",
    ),
    option_long(
        "address-ipv6",
        "ADDRESS",
        "Configure IPv6 address of the IMDS server",
    ),
    option_long(
        "well-known-key",
        "NAME:KEY",
        "Configure the location of well-known keys",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn http_header_name_valid(a: &str) -> bool {
    is_plain_ascii(a) && !a.contains(':')
}

fn is_plain_ascii(a: &str) -> bool {
    a.is_ascii() && !string_has_cc(a, "")
}

fn ipv4_from_string(s: &str) -> Result<Ipv4Addr> {
    match in_addr_from_string(libc::AF_INET, s)? {
        IpAddr::V4(a) => Ok(a),
        IpAddr::V6(_) => Err(Errno::EINVAL),
    }
}

fn ipv6_from_string(s: &str) -> Result<Ipv6Addr> {
    match in_addr_from_string(libc::AF_INET6, s)? {
        IpAddr::V6(a) => Ok(a),
        IpAddr::V4(_) => Err(Errno::EINVAL),
    }
}

/// None for an empty string, which clears the option, an error for one that is not `valid`.
fn text(arg: &str, what: &str, valid: fn(&str) -> bool) -> Result<Option<String>> {
    if arg.is_empty() {
        return Ok(None);
    }
    if !valid(arg) {
        return Err(log_error_synthetic!(Errno::EINVAL, "Invalid {what}: {arg}"));
    }
    Ok(Some(arg.into()))
}

fn parse_refresh(arg: &str) -> Result<Usec> {
    if arg.is_empty() {
        return Ok(REFRESH_USEC_DEFAULT);
    }
    let t = parse_sec(arg)
        .map_err(|e| log_full_errno_field!(LOG_ERR, e, "Failed to parse refresh timeout: {arg}"))?;
    if t < REFRESH_USEC_MIN {
        log_info!(
            "Increasing specified refresh time to {}, lower values are not supported.",
            format_timespan(REFRESH_USEC_MIN, 0)
        );
        return Ok(REFRESH_USEC_MIN);
    }
    Ok(t)
}

fn parse_fwmark(arg: &str) -> Result<Option<u32>> {
    match arg {
        "" => Ok(None),
        "default" => Ok(Some(FWMARK_DEFAULT)),
        _ => safe_atou(arg).map(Some).map_err(|_e| {
            log_error_synthetic!(Errno::EINVAL, "Failed to parse --fwmark= parameter: {arg}")
        }),
    }
}

fn parse_interface(arg: &str) -> Result<Option<String>> {
    if arg.is_empty() {
        return Ok(None);
    }
    if !ifname_valid_full(
        arg,
        IfnameValidFlags::ALTERNATIVE | IfnameValidFlags::NUMERIC,
    ) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Interface name '{arg}' is not valid."
        ));
    }
    Ok(Some(arg.into()))
}

fn parse_well_known_key(args: &mut Args, arg: &str) -> Result {
    if arg.is_empty() {
        args.well_known_key = Default::default();
        return Ok(());
    }
    let Some((name, key)) = arg.split_once(':') else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--well-known-key= expects colon separated name and key pairs."
        ));
    };
    let wk = ImdsWellKnown::from_string(name).ok_or_else(|| {
        log_error_errno!(Errno::EINVAL, "Failed to parse --well-known-key= argument")
    })?;
    if !imds_key_is_valid(key) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Well known key '{key}' is not valid."
        ));
    }
    args.well_known_key[wk as usize] = Some(key.into());
    Ok(())
}

/// The options about the server. Returns false if it is another one.
fn parse_endpoint_option(args: &mut Args, name: &str, arg: &str) -> Result<bool> {
    match name {
        "vendor" => args.vendor = text(arg, "", |_| true)?,
        "token-url" => args.token_url = text(arg, "URL", http_url_is_valid)?,
        "refresh-header-name" => {
            args.refresh_header_name = text(arg, "HTTP header name", http_header_name_valid)?;
        }
        "data-url" => args.data_url = text(arg, "URL", http_url_is_valid)?,
        "data-url-suffix" => args.data_url_suffix = text(arg, "URL suffix", is_plain_ascii)?,
        "token-header-name" => {
            args.token_header_name = text(arg, "HTTP header name", http_header_name_valid)?;
        }
        "extra-header" => match text(arg, "HTTP header", http_header_valid)? {
            Some(h) => args.extra_header.push(h),
            None => args.extra_header.clear(),
        },
        "address-ipv4" => {
            args.address_ipv4 = if arg.is_empty() {
                Ipv4Addr::UNSPECIFIED
            } else {
                ipv4_from_string(arg).map_err(|e| {
                    log_full_errno_field!(LOG_ERR, e, "Failed to parse IPv4 address: {arg}")
                })?
            };
        }
        "address-ipv6" => {
            args.address_ipv6 = if arg.is_empty() {
                Ipv6Addr::UNSPECIFIED
            } else {
                ipv6_from_string(arg).map_err(|e| {
                    log_full_errno_field!(LOG_ERR, e, "Failed to parse IPv6 address: {arg}")
                })?
            };
        }
        "well-known-key" => parse_well_known_key(args, arg)?,
        _ => return Ok(false),
    }
    Ok(true)
}

/// None if there is nothing left to do.
pub fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        ifname: None,
        refresh_usec: REFRESH_USEC_DEFAULT,
        fwmark: Some(FWMARK_DEFAULT),
        well_known: None,
        key: None,
        cache: true,
        wait: false,
        varlink: false,
        network_mode: IMDS_NETWORK_DEFAULT,
        setup_network: false,
        endpoint_source: None,
        vendor: None,
        token_url: None,
        refresh_header_name: None,
        data_url: None,
        data_url_suffix: None,
        token_header_name: None,
        extra_header: Vec::new(),
        address_ipv4: Ipv4Addr::UNSPECIFIED,
        address_ipv6: Ipv6Addr::UNSPECIFIED,
        well_known_key: Default::default(),
    };

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "interface" => args.ifname = parse_interface(arg)?,
            "refresh" => args.refresh_usec = parse_refresh(arg)?,
            "fwmark" => args.fwmark = parse_fwmark(arg)?,
            "cache" => args.cache = parse_boolean_argument("--cache", Some(arg))?,
            "wait" => args.wait = parse_boolean_argument("--wait", Some(arg))?,
            "w" => args.wait = true,
            "well-known" if arg.is_empty() => args.well_known = None,
            "well-known" => {
                let wk = ImdsWellKnown::from_string(arg).ok_or_else(|| {
                    log_error_errno!(Errno::EINVAL, "Failed to parse --well-known= parameter")
                })?;
                args.well_known = Some(wk);
            }
            "setup-network" => args.setup_network = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ if !parse_endpoint_option(&mut args, c, arg)? => unreachable!(),
            _ => (),
        }
    }

    if args.vendor.is_some()
        || args.token_url.is_some()
        || args.refresh_header_name.is_some()
        || args.data_url.is_some()
        || args.data_url_suffix.is_some()
        || args.token_header_name.is_some()
        || !args.extra_header.is_empty()
    {
        args.endpoint_source = Some(EndpointSource::User);
    }

    args.varlink = invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if !args.varlink {
        args.key = parse_key(&args, opts.args())?;
    }
    Ok(Some(args))
}

fn parse_key(args: &Args, mut positional: Vec<String>) -> Result<Option<String>> {
    let n = positional.len();
    let message = if args.setup_network {
        (n != 0).then_some("No argument expected.")
    } else if args.well_known.is_none() {
        (n != 1).then_some("A single argument expected.")
    } else {
        (n > 1).then_some("At most a single argument expected.")
    };
    if let Some(message) = message {
        return Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    }

    let key = positional.pop();
    if let Some(key) = &key
        && !imds_key_is_valid(key)
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Specified IMDS key is not valid, refusing: {key}"
        ));
    }
    Ok(key)
}

/// The names of the well-known keys all start the same, except for the base, which cannot be configured there.
fn well_known_names(prefix: &str) -> impl Iterator<Item = (ImdsWellKnown, String)> {
    IMDS_WELL_KNOWN_ALL
        .into_iter()
        .filter(|wk| *wk != ImdsWellKnown::Base)
        .map(move |wk| (wk, format!("{prefix}{}", wk.as_str().replace('-', "_"))))
}

fn variables(args: &mut Args) -> [&mut Option<String>; 6] {
    [
        &mut args.vendor,
        &mut args.token_url,
        &mut args.refresh_header_name,
        &mut args.data_url,
        &mut args.data_url_suffix,
        &mut args.token_header_name,
    ]
}

fn numbered(name: &str, u: usize) -> String {
    if u > 1 {
        format!("{name}{u}")
    } else {
        name.into()
    }
}

fn device_property(d: &Device, name: &str) -> Result<Option<String>> {
    match d.property_value(name) {
        Err(Errno::ENOENT) => Ok(None),
        r => r.map(Some),
    }
}

/// What udev has found in the hardware database for this machine.
pub fn smbios_server_info(args: &mut Args) -> Result {
    if args.endpoint_source.is_some() {
        return Ok(());
    }

    let d = match Device::new_from_syspath("/sys/class/dmi/id/") {
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(e, "Failed to open /sys/class/dmi/id/ device, ignoring");
            return Ok(());
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to open /sys/class/dmi/id/ device"))?,
    };

    let vendor = match d.property_value("IMDS_VENDOR") {
        Err(Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                Errno::ENOENT,
                "IMDS_VENDOR= property not set on DMI device, skipping."
            );
            return Ok(());
        }
        r => r.map_err(|e| {
            log_error_errno!(e, "Failed to read IMDS_VENDOR= property of DMI device")
        })?,
    };
    log_debug!("Detected IMDS vendor support '{vendor}'.");

    let get = |name: &str| {
        device_property(&d, name)
            .map_err(|e| log_error_errno!(e, "Failed to read property '{name}' of DMI"))
    };
    args.token_url = get("IMDS_TOKEN_URL")?;
    args.refresh_header_name = get("IMDS_REFRESH_HEADER_NAME")?;
    args.data_url = get("IMDS_DATA_URL")?;
    args.data_url_suffix = get("IMDS_DATA_URL_SUFFIX")?;
    args.token_header_name = get("IMDS_TOKEN_HEADER_NAME")?;
    args.vendor = Some(vendor);
    for i in 1..=64 {
        args.extra_header
            .extend(get(&numbered("IMDS_EXTRA_HEADER", i))?);
    }

    let address = |name: &str, r: Result<Option<IpAddr>>| {
        r.map_err(|e| log_error_errno!(e, "Failed to read property '{name}' of DMI"))
    };
    let parse = |name: &str, family| {
        address(
            name,
            device_property(&d, name)
                .and_then(|v| v.map(|v| in_addr_from_string(family, &v)).transpose()),
        )
    };
    if let Some(IpAddr::V4(a)) = parse("IMDS_ADDRESS_IPV4", libc::AF_INET)? {
        args.address_ipv4 = a;
    }
    if let Some(IpAddr::V6(a)) = parse("IMDS_ADDRESS_IPV6", libc::AF_INET6)? {
        args.address_ipv6 = a;
    }

    for (wk, name) in well_known_names("IMDS_KEY_") {
        args.well_known_key[wk as usize] = get(&name.to_uppercase())?;
    }

    log_debug!("IMDS endpoint data set from SMBIOS device.");
    args.endpoint_source = Some(EndpointSource::Udev);
    Ok(())
}

pub fn environment_server_info(args: &mut Args) -> Result {
    if args.endpoint_source.is_some() {
        return Ok(());
    }
    let mut found = false;

    let names = [
        "VENDOR",
        "TOKEN_URL",
        "REFRESH_HEADER_NAME",
        "DATA_URL",
        "DATA_URL_SUFFIX",
        "TOKEN_HEADER_NAME",
    ];
    for (name, variable) in names.into_iter().zip(variables(args)) {
        if let Some(e) = secure_getenv(&format!("SYSTEMD_IMDS_{name}")) {
            *variable = Some(e);
            found = true;
        }
    }

    for u in 1..64 {
        let Some(e) = secure_getenv(&numbered("SYSTEMD_IMDS_EXTRA_HEADER", u)) else {
            break;
        };
        args.extra_header.push(e);
        found = true;
    }

    if let Some(e) = secure_getenv("SYSTEMD_IMDS_ADDRESS_IPV4") {
        args.address_ipv4 = ipv4_from_string(&e).map_err(|e| {
            log_error_errno!(
                e,
                "Failed read IPv4 address from environment variable 'SYSTEMD_IMDS_ADDRESS_IPV4'"
            )
        })?;
        found = true;
    }
    if let Some(e) = secure_getenv("SYSTEMD_IMDS_ADDRESS_IPV6") {
        args.address_ipv6 = ipv6_from_string(&e).map_err(|e| {
            log_error_errno!(
                e,
                "Failed read IPv6 address from environment variable 'SYSTEMD_IMDS_ADDRESS_IPV6'"
            )
        })?;
        found = true;
    }

    for (wk, name) in well_known_names("SYSTEMD_IMDS_KEY_") {
        if let Some(e) = secure_getenv(&name.to_uppercase()) {
            args.well_known_key[wk as usize] = Some(e);
            found = true;
        }
    }

    if found {
        args.endpoint_source = Some(EndpointSource::Environment);
        log_debug!("IMDS endpoint data set from environment.");
    }
    Ok(())
}

/// None if there is none, or, with a warning, if it cannot be read.
fn credential(name: &str) -> Option<String> {
    match read_credential(name) {
        Ok(s) => Some(String::from_utf8_lossy(&s).into_owned()),
        Err(Errno::ENOENT | Errno::ENXIO) => None,
        Err(e) => {
            log_warning_errno!(e, "Failed to read credential '{name}', ignoring");
            None
        }
    }
}

pub fn credential_server_info(args: &mut Args) {
    if args.endpoint_source.is_some() {
        return;
    }
    let mut found = false;

    let names = [
        "imds.vendor",
        "imds.vendor_token",
        "imds.refresh_header_name",
        "imds.data_url",
        "imds.data_url_suffix",
        "imds.token_header_name",
    ];
    for (name, variable) in names.into_iter().zip(variables(args)) {
        if let Some(s) = credential(name) {
            *variable = Some(s);
            found = true;
        }
    }

    for u in 1..64 {
        if let Some(s) = credential(&numbered("imds.extra_header", u)) {
            args.extra_header.push(s);
            found = true;
        }
    }

    let address = |name: &str, family| {
        read_credential(name)
            .and_then(|s| in_addr_from_string(family, &String::from_utf8_lossy(&s)))
    };
    match address("imds.address_ipv4", libc::AF_INET) {
        Ok(IpAddr::V4(a)) => {
            args.address_ipv4 = a;
            found = true;
        }
        Ok(_) | Err(Errno::ENOENT | Errno::ENXIO) => (),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed read IPv4 address from credential 'imds.address_ipv4', ignoring"
        )),
    }
    match address("imds.address_ipv6", libc::AF_INET6) {
        Ok(IpAddr::V6(a)) => {
            args.address_ipv6 = a;
            found = true;
        }
        Ok(_) | Err(Errno::ENOENT | Errno::ENXIO) => (),
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed read IPv6 address from credential 'imds.address_ipv6', ignoring"
        )),
    }

    for (wk, name) in well_known_names("imds.key_") {
        if let Some(s) = credential(&name) {
            args.well_known_key[wk as usize] = Some(s);
            found = true;
        }
    }

    if found {
        args.endpoint_source = Some(EndpointSource::Credentials);
        log_debug!("IMDS endpoint data set from credentials.");
    }
}

fn parse_proc_cmdline_item(args: &mut Args, key: &str, value: Option<&str>) -> Result {
    let is = |name: &str| proc_cmdline_key_streq(key, name);

    if is("systemd.imds.network") {
        if proc_cmdline_value_missing(key, value) {
            return Ok(());
        }
        args.network_mode =
            imds_network_mode_from_string(value.unwrap_or_default()).ok_or_else(|| {
                log_warning_errno!(Errno::EINVAL, "Failed to parse systemd.imds.network= value")
            })?;
        return Ok(());
    }

    // The others are about the server, and somebody might have told us about that already.
    if args
        .endpoint_source
        .is_some_and(|s| s != EndpointSource::ProcCmdline)
    {
        return Ok(());
    }

    let names = [
        "vendor",
        "token_url",
        "refresh_header_name",
        "data_url",
        "data_url_suffix",
        "token_header_name",
    ];
    let position = names
        .iter()
        .position(|name| is(&format!("systemd.imds.{name}")));
    if let Some(i) = position {
        if proc_cmdline_value_missing(key, value) {
            return Ok(());
        }
        *variables(args)[i] = value.map(Into::into);
        args.endpoint_source = Some(EndpointSource::ProcCmdline);
        return Ok(());
    }

    if is("systemd.imds.extra_header") {
        if proc_cmdline_value_missing(key, value) {
            return Ok(());
        }
        match value.filter(|v| !v.is_empty()) {
            Some(v) => args.extra_header.push(v.into()),
            None => args.extra_header.clear(),
        }
    } else if is("systemd.imds.address_ipv4") {
        if proc_cmdline_value_missing(key, value) {
            return Ok(());
        }
        let value = value.unwrap_or_default();
        args.address_ipv4 = ipv4_from_string(value).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Failed to parse 'systemd.imds.address_ipv4=' parameter: {value}"
            )
        })?;
    } else if is("systemd.imds.address_ipv6") {
        if proc_cmdline_value_missing(key, value) {
            return Ok(());
        }
        let value = value.unwrap_or_default();
        args.address_ipv6 = ipv6_from_string(value).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e,
                "Failed to parse 'systemd.imds.address_ipv6=' parameter: {value}"
            )
        })?;
    } else if let Some((wk, _)) = well_known_names("systemd.imds.key.").find(|(_, name)| is(name)) {
        args.well_known_key[wk as usize] = value.map(Into::into);
    } else {
        return Ok(());
    }
    args.endpoint_source = Some(EndpointSource::ProcCmdline);
    Ok(())
}

pub fn parse_proc_cmdline(args: &mut Args) {
    let r = proc_cmdline_parse(
        |key, value| parse_proc_cmdline_item(args, key, value),
        ProcCmdlineFlags::STRIP_RD_PREFIX,
    );
    if let Err(e) = r {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments() -> Args {
        parse_argv(["systemd-imdsd", "/foo"].map(OsString::from).into())
            .unwrap()
            .unwrap()
    }

    #[test]
    fn names_of_well_known_keys() {
        let names: Vec<_> = well_known_names("imds.key_").map(|(_, n)| n).collect();
        assert_eq!(
            names,
            [
                "imds.key_hostname",
                "imds.key_region",
                "imds.key_zone",
                "imds.key_ipv4_public",
                "imds.key_ipv6_public",
                "imds.key_ssh_key",
                "imds.key_userdata",
                "imds.key_userdata_base",
                "imds.key_userdata_base64",
            ]
        );
    }

    #[test]
    fn kernel_command_line() {
        let mut args = arguments();
        for (key, value) in [
            ("systemd.imds.network", "no"),
            ("systemd.imds.vendor", "foo"),
            ("systemd.imds.data_url", "http://x"),
            ("systemd.imds.extra_header", "A: b"),
            ("systemd.imds.address_ipv4", "1.2.3.4"),
            ("systemd.imds.key.ssh_key", "/ssh"),
            ("systemd.imds.waldo", "x"),
        ] {
            parse_proc_cmdline_item(&mut args, key, Some(value)).unwrap();
        }
        assert_eq!(args.network_mode, ImdsNetworkMode::Off);
        assert_eq!(args.vendor.as_deref(), Some("foo"));
        assert_eq!(args.data_url.as_deref(), Some("http://x"));
        assert_eq!(args.extra_header, ["A: b"]);
        assert_eq!(args.address_ipv4, Ipv4Addr::new(1, 2, 3, 4));
        assert_eq!(
            args.well_known_key[ImdsWellKnown::SshKey as usize].as_deref(),
            Some("/ssh")
        );
        assert_eq!(args.endpoint_source, Some(EndpointSource::ProcCmdline));

        args.endpoint_source = Some(EndpointSource::User);
        parse_proc_cmdline_item(&mut args, "systemd.imds.vendor", Some("bar")).unwrap();
        assert_eq!(args.vendor.as_deref(), Some("foo"));
    }
}
