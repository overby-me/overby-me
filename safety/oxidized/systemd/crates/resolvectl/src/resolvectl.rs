//! resolvectl: `src/resolve/resolvectl.c`. It is systemd-resolve and resolvconf as well, if it is called like that.

#[macro_use(eprintln, print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libidn2.so.0";
    suggested: "libcrypto.so.4";
}

mod resolvconf_compat;
mod verb_log_control;

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::Write;
use std::net::IpAddr;
use std::process::ExitCode;
use std::rc::Rc;

use libsystemd_network::dns_configuration::{DnsConfiguration, DnsServer, SearchDomain};
use sd_basic::af_list::af_to_name;
use sd_basic::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
    ansi_underline, on_tty,
};
use sd_basic::errno::{errno_is_device_absent, errno_to_name};
use sd_basic::format_ifname::format_ifname;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::hostname_util::{
    is_dns_proxy_stub_hostname, is_dns_stub_hostname, is_gateway_hostname, is_localhost,
    is_outbound_hostname,
};
use sd_basic::in_addr_util::{in_addr_ifindex_to_string, in_addr_port_ifindex_name_to_string};
use sd_basic::parse_util::{parse_boolean, parse_ip_port};
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::socket_netlink::{
    in_addr_ifindex_from_string_auto, in_addr_port_ifindex_name_from_string_auto,
};
use sd_basic::string_util::{empty_to_null, plus_minus, startswith_no_case, strna, yes_no};
use sd_basic::terminal_util::columns;
use sd_basic::time::{USEC_INFINITY, Usec, format_timespan, now};
use sd_basic::utf8::utf8_console_width;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_info, log_notice, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_bus::names::{BUS_ERROR_LINK_BUSY, BUS_ERROR_NO_SUCH_LINK, SD_BUS_ERROR_UNKNOWN_METHOD};
use sd_bus::{Bus, BusResult};
use sd_bus_shared::bus_locator::{
    BUS_NETWORK_MGR, BUS_RESOLVE_MGR, BusLocator, bus_call_method, bus_get_property_value,
};
use sd_dns::dns_domain::{
    DnsLabelFlags, dns_name_apply_idna, dns_name_concat, dns_name_dot_suffixed,
    dns_name_is_single_label, dns_name_is_valid,
};
use sd_dns::dns_packet::{
    DNS_RCODE_NXDOMAIN, dns_rcode_to_string, format_dns_ede_rcode, format_dns_rcode,
};
use sd_dns::dns_rr::{
    DnsResourceRecord, dns_resource_key_from_json, dns_resource_record_new_from_raw,
    dns_resource_record_payload, dns_resource_record_to_json,
};
use sd_dns::dns_type::*;
use sd_dns::resolve_util::{ResolveSupport, resolve_support_from_string};
use sd_dns::resolve_varlink_util::*;
use sd_dns::resolved_def::*;
use sd_event::{EventLoop, Fired, HasEventLoop};
use sd_netlink::netlink_util::{rtnl_resolve_interface, rtnl_resolve_interface_or_warn};
use sd_shared::ansi_color::{ansi_highlight_cyan, ansi_highlight_green, ansi_highlight_grey};
use sd_shared::build::version;
use sd_shared::crypto_util::{string_hashsum_sha224, string_hashsum_sha256};
use sd_shared::daemon_util::sd_notify;
use sd_shared::event_util::{HasExit, event_exit, event_set_signal_exit};
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, LOWERCASE_J, NO_ASK_PASSWORD, NO_PAGER, Opt, OptionParser, VERSION,
    option, option_long, option_namespace, option_short,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, VERB_ANY, VerbFlags, command, invoked_as, verb, verb_noarg,
};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, Kind, MANDATORY, RELAX, Value,
    VariantType,
};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{ERROR_DISCONNECTED, Reply, Step, Varlink, dispatch_table, error_to_errno};

const RESOLVE_ADDRESS: &str = "/run/systemd/resolve/io.systemd.Resolve";
const MONITOR_ADDRESS: &str = "/run/systemd/resolve/io.systemd.Resolve.Monitor";

const LOOPBACK_IFINDEX: i32 = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RawType {
    None,
    Payload,
    Packet,
}

/// What the options of systemd-resolve and resolvconf say is to be done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutionMode {
    ResolveHost,
    ResolveRecord,
    ResolveService,
    ResolveOpenpgp,
    ResolveTlsa,
    Statistics,
    ResetStatistics,
    FlushCaches,
    ResetServerFeatures,
    Status,
    SetLink,
    RevertLink,
}

struct Context {
    family: i32,
    ifindex: i32,
    ifname: Option<String>,
    type_: u16,
    class: u16,
    legend: bool,
    flags: u64,
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    /// An interface that does not exist is not an error.
    ifindex_permissive: bool,
    service_family: Option<String>,
    service_txt_set: bool,
    ask_password: bool,
    raw: RawType,

    // Those below are for systemd-resolve and resolvconf.
    mode: ExecutionMode,
    set_dns: Vec<String>,
    set_domain: Vec<String>,
    disable_default_route: bool,
    set_llmnr: Option<String>,
    set_mdns: Option<String>,
    set_dns_over_tls: Option<String>,
    set_dnssec: Option<String>,
    set_nta: Vec<String>,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            family: libc::AF_UNSPEC,
            ifindex: 0,
            ifname: None,
            type_: 0,
            class: 0,
            legend: true,
            flags: 0,
            json_format_flags: FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            ifindex_permissive: false,
            service_family: None,
            service_txt_set: false,
            ask_password: true,
            raw: RawType::None,
            mode: ExecutionMode::ResolveHost,
            set_dns: Vec::new(),
            set_domain: Vec::new(),
            disable_default_route: false,
            set_llmnr: None,
            set_mdns: None,
            set_dns_over_tls: None,
            set_dnssec: None,
            set_nta: Vec::new(),
        }
    }
}

impl Context {
    fn polkit_agent_open(&self) {
        let _ = polkit_agent_open_if_enabled(true, self.ask_password);
    }

    /// For messages.
    fn ifname(&self) -> &str {
        match self.ifname.as_deref() {
            None | Some("") => "*",
            Some(ifname) => ifname,
        }
    }

    fn family_name(&self) -> &'static str {
        af_to_name(self.family).unwrap_or("*")
    }

    fn ifname_mangle(&mut self, s: &str) -> Result<bool> {
        self.ifname_mangle_full(s, false)
    }

    /// Makes this the interface for whatever is done. False if there is no such interface, and that shall be ignored.
    fn ifname_mangle_full(&mut self, s: &str, drop_protocol_specifier: bool) -> Result<bool> {
        let mut rtnl = None;
        let mut found: Vec<&str> = Vec::new();
        let r = if drop_protocol_specifier {
            // As resolvconf we get names like eth0.dhcp, so from the end on components are dropped.
            let mut ifindex_longest_name = Err(Errno::ENODEV);
            let mut buf = s;
            loop {
                if let Ok(ifindex) = rtnl_resolve_interface(&mut rtnl, buf) {
                    ifindex_longest_name = ifindex_longest_name.or(Ok(ifindex));
                    found.push(buf);
                }
                let Some(dot) = buf.rfind('.') else { break };
                buf = &buf[..dot];
            }

            if let Ok(ifindex) = ifindex_longest_name {
                let proto = &s[found[0].len()..];
                if found.len() > 1 {
                    log_warning!(
                        "Found multiple interfaces ({}) matching with '{s}'. Using '{}' (ifindex={ifindex}).",
                        found.join(", "),
                        found[0]
                    );
                } else if !proto.is_empty() {
                    log_info!(
                        "Dropped protocol specifier '{proto}' from '{s}'. Using '{}' (ifindex={ifindex}).",
                        found[0]
                    );
                }
            }
            ifindex_longest_name
        } else {
            rtnl_resolve_interface(&mut rtnl, s)
        };
        let ifindex = match r {
            Ok(ifindex) => ifindex,
            Err(e) if errno_is_device_absent(e) && self.ifindex_permissive => {
                log_debug_errno!(e, "Interface '{s}' not found, but -f specified, ignoring");
                return Ok(false);
            }
            Err(e) => {
                return Err(log_error_errno!(e, "Failed to resolve interface \"{s}\""));
            }
        };

        if self.ifindex > 0 && self.ifindex != ifindex {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Specified multiple different interfaces. Refusing."
            ));
        }
        self.ifindex = ifindex;
        self.ifname = Some(found.first().unwrap_or(&s).to_string());
        Ok(true)
    }

    /// `print_source()`
    fn print_source(&self, flags: u64, rtt: Usec) {
        if !self.legend || self.json_format_flags.enabled() || flags == 0 {
            return;
        }
        let names = |table: &[(u64, &str)]| {
            table
                .iter()
                .filter(|(flag, _)| flags & flag != 0)
                .map(|(_, name)| format!(" {name}"))
                .collect::<String>()
        };
        let protocols = names(&[
            (SD_RESOLVED_DNS, "DNS"),
            (SD_RESOLVED_LLMNR_IPV4, "LLMNR/IPv4"),
            (SD_RESOLVED_LLMNR_IPV6, "LLMNR/IPv6"),
            (SD_RESOLVED_MDNS_IPV4, "mDNS/IPv4"),
            (SD_RESOLVED_MDNS_IPV6, "mDNS/IPv6"),
        ]);
        let (grey, normal) = (ansi_grey(), ansi_normal());
        println!(
            "\n{grey}-- Information acquired via protocol{protocols} in {}.{normal}\n\
             {grey}-- Data is authenticated: {}; Data was acquired via local or encrypted transport: {}{normal}",
            format_timespan(rtt, 100),
            yes_no(flags & SD_RESOLVED_AUTHENTICATED != 0),
            yes_no(flags & SD_RESOLVED_CONFIDENTIAL != 0),
        );
        if flags & (SD_RESOLVED_FROM_MASK | SD_RESOLVED_SYNTHETIC) != 0 {
            println!(
                "{grey}-- Data from:{}{normal}",
                names(&[
                    (SD_RESOLVED_SYNTHETIC, "synthetic"),
                    (SD_RESOLVED_FROM_CACHE, "cache"),
                    (SD_RESOLVED_FROM_ZONE, "zone"),
                    (SD_RESOLVED_FROM_TRUST_ANCHOR, "trust-anchor"),
                    (SD_RESOLVED_FROM_NETWORK, "network"),
                    (SD_RESOLVED_FROM_HOOK, "hook"),
                ])
            );
        }
    }

    fn dump_json(&self, v: Option<&Value>) -> Result {
        json::dump_stdout(v, self.json_format_flags)
    }
}

/// `%*s`, which counts bytes: right-aligned.
fn pad(s: &str, width: usize) -> String {
    " ".repeat(width.saturating_sub(s.len())) + s
}

/// Behind a line of which `printed_so_far` bytes are there already.
fn print_ifindex_comment(printed_so_far: usize, ifindex: i32) {
    if ifindex <= 0 {
        return;
    }
    match format_ifname(ifindex) {
        // Aligned to the 60th column.
        Ok(ifname) => print!(
            "{}{}-- link: {ifname}{}",
            pad(" ", 60usize.saturating_sub(printed_so_far)),
            ansi_grey(),
            ansi_normal()
        ),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to resolve interface name for index {ifindex}, ignoring"
            );
        }
    }
}

/// The first error is the result, but the rest is done as well.
fn gather(ret: &mut Result, r: Result) {
    *ret = std::mem::replace(ret, Ok(())).and(r);
}

fn acquire_bus(c: &Context) -> Result<Connection> {
    let bus = Bus::open_system().map_err(|e| log_error_errno!(e, "sd_bus_open_system"))?;
    bus.set_allow_interactive_authorization(c.ask_password);
    Ok(Connection(bus))
}

/// Flushed and closed when it is dropped.
struct Connection(Bus);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.flush_close();
    }
}

/// Logs what went wrong, and returns it.
fn varlink_log_resolve_error(
    c: &Context,
    name: &str,
    error_id: &str,
    reply: &Value,
    warn_missing: bool,
) -> Errno {
    let ret = error_to_errno(error_id, reply);
    let mut error = ResolveError::default();
    if let Err(e) = dispatch_resolve_error("", reply, DispatchFlags::LOG, &mut error) {
        log_debug_errno!(e, "Failed to dispatch error JSON, ignoring");
        error = ResolveError::default();
    }
    let nxdomain = error.rcode == Some(DNS_RCODE_NXDOMAIN);
    if nxdomain && !warn_missing {
        return Errno::ENXIO;
    }

    if c.json_format_flags.enabled() {
        let more = Builder::new()
            .string("name", name)
            .string("error", error_id)
            .build();
        let mut j = reply.clone();
        return match json::merge_object(&mut j, &more).and_then(|()| c.dump_json(Some(&j))) {
            Err(e) => e,
            Ok(()) if nxdomain => Errno::ENXIO,
            Ok(()) => ret,
        };
    }

    let msg = match error_id {
        "io.systemd.Resolve.NoNameServers" => {
            "No appropriate name servers or networks for name found"
        }
        "io.systemd.Resolve.QueryTimedOut" => "Query timed out",
        "io.systemd.Resolve.MaxAttemptsReached" => {
            "All attempts to contact name servers or networks failed"
        }
        "io.systemd.Resolve.InvalidReply" => "Received invalid reply",
        "io.systemd.Resolve.QueryAborted" => "Query aborted",
        "io.systemd.Resolve.QueryRefused" => "DNS query type refused",
        "io.systemd.Resolve.NoTrustAnchor" => "No suitable trust anchor known",
        "io.systemd.Resolve.ResourceRecordTypeUnsupported" => {
            "Server does not support requested resource record type"
        }
        "io.systemd.Resolve.NetworkDown" => "Network is down",
        "io.systemd.Resolve.NoSource" => "All suitable resolution sources turned off",
        "io.systemd.Resolve.StubLoop" => "Configured DNS server loops back to us",
        "io.systemd.Resolve.ZoneTransfersNotPermitted" => {
            "Zone transfers not permitted via this programming interface"
        }
        "io.systemd.Resolve.NoSuchResourceRecord" => {
            &format!("'{name}' does not have any RR of the requested type")
        }
        "io.systemd.Resolve.CNAMELoop" => {
            &format!("CNAME loop detected, or CNAME resolving disabled on '{name}'")
        }
        "io.systemd.Resolve.ServiceNotProvided" => {
            &format!("'{name}' does not provide the requested service")
        }
        "io.systemd.Resolve.InconsistentServiceRecords" => {
            &format!("'{name}' does not provide a consistent set of service resource records")
        }
        _ => "",
    };
    if !msg.is_empty() {
        return log_error_errno_field!(ret, "{name}: resolve call failed: {msg}");
    }

    let msg_extended = match error.ede_rcode {
        Some(ede_rcode) if ede_rcode >= 0 => {
            let ede_msg = error.ede_msg.as_deref().unwrap_or("");
            let colon = if ede_msg.is_empty() { "" } else { ": " };
            format!(" ({}{colon}{ede_msg})", format_dns_ede_rcode(ede_rcode))
        }
        _ => String::new(),
    };

    if error_id == "io.systemd.Resolve.DNSSECValidationFailed" {
        return log_error_errno_field!(
            ret,
            "{name}: resolve call failed: DNSSEC validation failed: {}{msg_extended}",
            error.result.as_deref().unwrap_or("(null)")
        );
    }

    let query_string = error.query_string.as_deref().unwrap_or(name);
    match error.rcode {
        Some(DNS_RCODE_NXDOMAIN) => log_error_synthetic!(
            Errno::ENXIO,
            "{name}: resolve call failed: Name '{query_string}' not found{}{msg_extended}",
            if msg_extended.is_empty() { "" } else { ":" }
        ),
        Some(rcode) => log_error_errno_field!(
            ret,
            "{name}: resolve call failed: Could not resolve '{query_string}', server or network returned error: {}{msg_extended}",
            format_dns_rcode(rcode)
        ),
        None => log_error_errno_field!(ret, "{name}: resolve call failed: {error_id}"),
    }
}

fn varlink_connect_with_query_timeout() -> Result<Varlink> {
    let mut vl = Varlink::connect_address(RESOLVE_ADDRESS)
        .map_err(|e| log_error_errno!(e, "Failed to connect to service {RESOLVE_ADDRESS}"))?;
    vl.set_relative_timeout(SD_RESOLVED_QUERY_TIMEOUT_USEC);
    Ok(vl)
}

/// The reply, which can be an error, and how long that took.
fn varlink_query(method: &str, parameters: Builder) -> Result<(Reply, Usec)> {
    let mut vl = varlink_connect_with_query_timeout()?;
    let ts = now(libc::CLOCK_MONOTONIC);
    let reply = vl
        .call_full(method, parameters)
        .map_err(|e| log_error_errno!(e, "Failed to issue varlink call"))?;
    Ok((reply, now(libc::CLOCK_MONOTONIC) - ts))
}

/// None if there is no error.
fn error_id(reply: &Reply) -> Option<&str> {
    reply.error_id.as_deref().filter(|id| !id.is_empty())
}

fn resolve_host(c: &Context, name: &str) -> Result {
    if c.json_format_flags.enabled() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Use --json=pretty with --type=A or --type=AAAA to acquire address record information in JSON format."
        ));
    }

    log_debug!(
        "Resolving {name} (family {}, interface {}).",
        c.family_name(),
        c.ifname()
    );

    let (v, ts) = varlink_query(
        "io.systemd.Resolve.ResolveHostname",
        Builder::new()
            .string("name", name)
            .pair_condition(c.ifindex > 0, "ifindex", c.ifindex)
            .pair_condition(c.family != libc::AF_UNSPEC, "family", c.family)
            .unsigned_non_zero("flags", c.flags),
    )?;
    if let Some(id) = error_id(&v) {
        return Err(varlink_log_resolve_error(c, name, id, &v.parameters, true));
    }

    let mut reply = ResolveHostnameReply::default();
    dispatch_resolve_hostname_reply("", &v.parameters, DispatchFlags::LOG, &mut reply)?;

    for (i, address) in reply.addresses.iter().enumerate() {
        let (shown, colon) = if i == 0 { (name, ":") } else { ("", " ") };
        let line = format!(
            "{}{colon} {}{}{}",
            pad(shown, name.len()),
            ansi_highlight(),
            in_addr_ifindex_to_string(address.address, address.ifindex),
            ansi_normal()
        );
        print!("{line}");
        print_ifindex_comment(line.len(), address.ifindex);
        println!();
    }

    if name != reply.name {
        let (shown, colon) = if reply.addresses.is_empty() {
            (name, ":")
        } else {
            ("", " ")
        };
        println!("{}{colon} ({})", pad(shown, name.len()), reply.name);
    }

    if reply.addresses.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ESRCH,
            "{name}: no addresses found"
        ));
    }

    c.print_source(reply.flags, ts);
    Ok(())
}

fn resolve_address(c: &Context, address: IpAddr, ifindex: i32) -> Result {
    if c.json_format_flags.enabled() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Use --json=pretty with --type= to acquire resource record information in JSON format."
        ));
    }

    let ifindex = if ifindex <= 0 { c.ifindex } else { ifindex };
    let pretty = in_addr_ifindex_to_string(address, ifindex);
    log_debug!("Resolving {pretty}.");

    let (family, bytes) = match address {
        IpAddr::V4(a) => (libc::AF_INET, a.octets().to_vec()),
        IpAddr::V6(a) => (libc::AF_INET6, a.octets().to_vec()),
    };
    let (v, ts) = varlink_query(
        "io.systemd.Resolve.ResolveAddress",
        Builder::new()
            .byte_array("address", &bytes)
            .integer("family", family)
            .pair_condition(ifindex > 0, "ifindex", ifindex)
            .unsigned_non_zero("flags", c.flags),
    )?;
    if let Some(id) = error_id(&v) {
        return Err(varlink_log_resolve_error(
            c,
            &pretty,
            id,
            &v.parameters,
            true,
        ));
    }

    let mut reply = ResolveAddressReply::default();
    dispatch_resolve_address_reply("", &v.parameters, DispatchFlags::LOG, &mut reply)?;

    for (i, name) in reply.names.iter().enumerate() {
        let (shown, colon) = if i == 0 { (&*pretty, ":") } else { ("", " ") };
        let line = format!(
            "{}{colon} {}{}{}",
            pad(shown, pretty.len()),
            ansi_highlight(),
            name.name,
            ansi_normal()
        );
        print!("{line}");
        print_ifindex_comment(line.len(), name.ifindex);
        println!();
    }

    if reply.names.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ESRCH,
            "{pretty}: no names found"
        ));
    }

    c.print_source(reply.flags, ts);
    Ok(())
}

fn write_stdout(data: &[u8]) {
    let _ = sd_basic::stdio::stdout().write_all(data);
}

fn output_rr_packet(c: &Context, rr: &DnsResourceRecord, ifindex: i32) -> Result {
    let type_ = rr.key.type_;
    let type_name = dns_type_to_string(type_).unwrap_or("(null)");
    if c.json_format_flags.enabled() {
        let j = dns_resource_record_to_json(rr);
        if j.is_null() {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "JSON formatting for records of type {type_name} ({type_}) not available."
            ));
        }
        c.dump_json(Some(&j))?;
    } else if c.raw == RawType::Payload {
        let data = dns_resource_record_payload(rr).map_err(|e| match e {
            Errno::EINVAL => log_error_errno_field!(
                e,
                "Dumping of binary payload not available for RRs of this type: {type_name}"
            ),
            e => log_error_errno!(e, "Cannot dump RR"),
        })?;
        write_stdout(&data);
    } else {
        let s = rr.to_string();
        print!("{s}");
        print_ifindex_comment(s.len(), ifindex);
        println!();
    }
    Ok(())
}

/// What the name would be translated to, if that is something else.
fn idna_candidate(name: &str) -> Result<Option<String>> {
    dns_name_apply_idna(name)
        .map(|idnafied| idnafied.filter(|s| s != name))
        .map_err(|e| log_error_errno!(e, "Failed to apply IDNA to name '{name}'"))
}

fn single_label_nonsynthetic(name: &str) -> bool {
    if !dns_name_is_single_label(name)
        || is_localhost(name)
        || is_gateway_hostname(name)
        || is_outbound_hostname(name)
        || is_dns_stub_hostname(name)
        || is_dns_proxy_stub_hostname(name)
    {
        return false;
    }
    match resolved::util::resolve_system_hostname() {
        Ok((_, first_label)) => name != first_label,
        Err(e) => {
            log_warning_errno!(e, "Failed to determine the hostname");
            false
        }
    }
}

fn resolve_record(c: &Context, name: &str, class: u16, type_: u16, warn_missing: bool) -> Result {
    log_debug!(
        "Resolving {name} {} {} (interface {}).",
        dns_class_to_string(class).unwrap_or("(null)"),
        dns_type_to_string(type_).unwrap_or("(null)"),
        c.ifname()
    );

    if dns_name_dot_suffixed(name) == Ok(false) && single_label_nonsynthetic(name) {
        log_notice!(
            "(Note that search domains are not appended when --type= is specified. \
             Please specify fully qualified domain names, or remove --type= switch from invocation in order to request regular hostname resolution.)"
        );
    }

    if let Some(idnafied) = idna_candidate(name)? {
        log_notice!(
            "(Note that IDNA translation is not applied when --type= is specified. \
             Please specify translated domain names \u{2014} i.e. '{idnafied}' \u{2014} when resolving raw records, or remove --type= switch from invocation in order to request regular hostname resolution."
        );
    }

    let (v, ts) = varlink_query(
        "io.systemd.Resolve.ResolveRecord",
        Builder::new()
            .string("name", name)
            .unsigned("type", type_)
            .pair_condition(c.ifindex > 0, "ifindex", c.ifindex)
            .unsigned_non_zero("class", class)
            .unsigned_non_zero("flags", c.flags),
    )?;
    match error_id(&v) {
        None => {}
        Some("io.systemd.Resolve.ResourceRecordTypeInvalidForQuery") => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Specified resource record type {type_} may not be used in a query"
            ));
        }
        Some("io.systemd.Resolve.ResourceRecordTypeObsolete") => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Specified DNS resource record type {type_} is obsolete"
            ));
        }
        Some(id) => {
            return Err(varlink_log_resolve_error(
                c,
                name,
                id,
                &v.parameters,
                warn_missing,
            ));
        }
    }

    let mut reply = ResolveRecordReply::default();
    dispatch_resolve_record_reply("", &v.parameters, DispatchFlags::LOG, &mut reply)?;

    if reply.records.is_empty() {
        if warn_missing {
            log_error!("{name}: no records found");
        }
        return Err(Errno::ESRCH);
    }

    let authenticated = reply.flags & SD_RESOLVED_AUTHENTICATED != 0;
    let mut needs_authentication = false;
    let mut rrs = Vec::new();
    for record in &reply.records {
        let rr = dns_resource_record_new_from_raw(&record.raw)
            .map_err(|e| log_error_errno!(e, "Failed to parse RR"))?;
        if dns_type_needs_authentication(rr.key.type_) {
            needs_authentication = true;
            if c.json_format_flags.enabled() && !authenticated {
                return Err(log_error_synthetic!(
                    Errno::EKEYREJECTED,
                    "Refusing to output unauthenticated DNS records that require \
                     authentication in JSON format."
                ));
            }
        }
        rrs.push(rr);
    }

    for (record, rr) in reply.records.iter().zip(&rrs) {
        if c.raw == RawType::Packet {
            write_stdout(&(record.raw.len() as u64).to_le_bytes());
            write_stdout(&record.raw);
        } else {
            output_rr_packet(c, rr, record.ifindex)?;
        }
    }

    c.print_source(reply.flags, ts);

    if !authenticated && needs_authentication {
        let _ = sd_basic::stdio::stdout().flush();
        eprintln!(
            "\n{}WARNING: The resources shown contain cryptographic key data which could not be\n\
             \x20        authenticated. It is not suitable to authenticate any communication.\n\
             \x20        This is usually indication that DNSSEC authentication was not enabled\n\
             \x20        or is not available for the selected protocol or DNS servers.{}",
            ansi_highlight_red(),
            ansi_normal()
        );
    }
    Ok(())
}

/// A dns: URI of RFC 4501.
fn resolve_rfc4501(c: &Context, name: &str) -> Result {
    let invalid = || log_error_synthetic!(Errno::EINVAL, "Invalid DNS URI: {name}");
    let mut p = &name["dns:".len()..];
    if p.starts_with('/') {
        let authority = p.strip_prefix("//").ok_or_else(invalid)?;
        let (authority, rest) = authority.split_once('/').ok_or_else(invalid)?;
        if !authority.is_empty() {
            log_warning!(
                "DNS authority specification not supported; ignoring specified authority."
            );
        }
        p = rest;
    }

    let (mut class, mut type_) = (0, 0);
    let (n, mut query) = match p.split_once('?') {
        Some((n, q)) => (n, Some(q)),
        None => (p, None),
    };
    while let Some(q) = query {
        let (field, rest) = match q.split_once(';') {
            Some((field, rest)) => (field, Some(rest)),
            None => (q, None),
        };
        if let Some(t) = startswith_no_case(field, "class=") {
            if class != 0 {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "DNS class specified twice."
                ));
            }
            class = dns_class_from_string(t)
                .ok_or_else(|| log_error_errno_field!(Errno::EINVAL, "Unknown DNS class {t}."))?;
        } else if let Some(t) = startswith_no_case(field, "type=") {
            if type_ != 0 {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "DNS type specified twice."
                ));
            }
            type_ = dns_type_from_string(t)
                .ok_or_else(|| log_error_errno!(Errno::EINVAL, "Unknown DNS type {t}"))?;
        } else {
            return Err(invalid());
        }
        query = rest;
    }

    let first = |values: [u16; 3]| values.into_iter().find(|v| *v != 0).unwrap_or(0);
    let class = first([class, c.class, DNS_CLASS_IN]);
    let type_ = first([type_, c.type_, DNS_TYPE_A]);
    resolve_record(c, n, class, type_, true)
}

fn verb_query(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let mut ret = Ok(());
    for p in &args[1..] {
        let r = if c.type_ != 0 {
            resolve_record(c, p, c.class, c.type_, true)
        } else if p.starts_with("dns:") {
            resolve_rfc4501(c, p)
        } else if c.raw != RawType::None {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--raw may only be combined with --type= or dns: URIs."
            ));
        } else {
            match in_addr_ifindex_from_string_auto(p) {
                Ok((address, ifindex)) => resolve_address(c, address, ifindex),
                Err(_) => resolve_host(c, p),
            }
        };
        gather(&mut ret, r);
    }
    ret.map(|()| 0)
}

fn resolve_service(
    c: &Context,
    name: Option<&str>,
    type_: Option<&str>,
    domain: &str,
    flags: u64,
) -> Result {
    let name = empty_to_null(name);
    let type_ = empty_to_null(type_);

    let what = match (name, type_) {
        (Some(name), _) => format!(
            "\"{name}\" of type {} in {domain}",
            type_.unwrap_or("(null)")
        ),
        (None, Some(type_)) => format!("type {type_} of {domain}"),
        (None, None) => format!("type {domain}"),
    };
    log_debug!(
        "Resolving service {what} (family {}, interface {}).",
        c.family_name(),
        c.ifname()
    );

    let (v, ts) = varlink_query(
        "io.systemd.Resolve.ResolveService",
        Builder::new()
            .string("domain", domain)
            .string_non_empty("name", name)
            .string_non_empty("type", type_)
            .pair_condition(c.ifindex > 0, "ifindex", c.ifindex)
            .pair_condition(c.family != libc::AF_UNSPEC, "family", c.family)
            .unsigned_non_zero("flags", flags),
    )?;
    if let Some(id) = error_id(&v) {
        return Err(varlink_log_resolve_error(
            c,
            domain,
            id,
            &v.parameters,
            true,
        ));
    }

    let mut reply = ResolveServiceReply::default();
    dispatch_resolve_service_reply("", &v.parameters, DispatchFlags::LOG, &mut reply)?;

    let prefix: usize = [name, type_].iter().flatten().map(|s| s.len() + 1).sum();
    let indent = " ".repeat(prefix + domain.len() + 2);

    for (i, service) in reply.services.iter().enumerate() {
        let part = |s: &str, end| {
            if i == 0 {
                format!("{s}{end}")
            } else {
                " ".repeat(s.len() + 1)
            }
        };
        for s in [name, type_].into_iter().flatten() {
            print!("{}", part(s, "/"));
        }
        println!(
            "{} {}:{} [priority={}, weight={}]",
            part(domain, ":"),
            service.hostname,
            service.port,
            service.priority,
            service.weight
        );

        for address in &service.addresses {
            let line = format!(
                "{indent}{}",
                in_addr_ifindex_to_string(address.address, address.ifindex)
            );
            print!("{line}");
            print_ifindex_comment(line.len(), address.ifindex);
            println!();
        }

        if let Some(canonical_name) = &service.canonical_name
            && *canonical_name != service.hostname
        {
            println!("{indent}({canonical_name})");
        }
    }

    for p in &reply.txt {
        println!("{indent}{p}");
    }

    let canonical_name = empty_to_null(reply.canonical.name.as_deref());
    let canonical_type = empty_to_null(Some(&reply.canonical.type_));
    let canonical_domain = &reply.canonical.domain;
    if name != canonical_name || type_ != canonical_type || domain != canonical_domain {
        print!("{indent}(");
        for s in [canonical_name, canonical_type].into_iter().flatten() {
            print!("{s}/");
        }
        println!("{canonical_domain})");
    }

    c.print_source(reply.flags, ts);
    Ok(())
}

fn verb_service(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if c.json_format_flags.enabled() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Use --json=pretty with --type= to acquire resource record information in JSON format."
        ));
    }

    let mut flags = c.flags;
    if args.len() < 4 && !c.service_txt_set {
        flags |= SD_RESOLVED_NO_TXT;
    }
    match &args[1..] {
        [domain] => resolve_service(c, None, None, domain, flags),
        [type_, domain] => resolve_service(c, None, Some(type_), domain, flags),
        [name, type_, domain, ..] => resolve_service(c, Some(name), Some(type_), domain, flags),
        [] => Err(Errno::EINVAL),
    }
    .map(|()| 0)
}

fn resolve_openpgp(c: &Context, address: &str) -> Result {
    let Some((local, domain)) = address.rsplit_once('@') else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Address does not contain '@': \"{address}\""
        ));
    };
    if local.is_empty() || domain.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Address starts or ends with '@': \"{address}\""
        ));
    }

    let suffix = dns_name_concat(Some("_openpgpkey"), Some(domain), DnsLabelFlags::empty());
    let lookup = |hashed: Result<String>, warn_missing| {
        let mut hashed = hashed.map_err(|e| log_error_errno!(e, "Hashing failed"))?;
        hashed.truncate(56);
        let suffix = suffix
            .as_deref()
            .map_err(|e| log_error_errno!(*e, "Failed to join DNS suffix"))?;
        let full = dns_name_concat(Some(&hashed), Some(suffix), DnsLabelFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to join OPENPGPKEY name"))?;
        log_debug!("Looking up \"{full}\".");
        let class = if c.class != 0 { c.class } else { DNS_CLASS_IN };
        let type_ = if c.type_ != 0 {
            c.type_
        } else {
            DNS_TYPE_OPENPGPKEY
        };
        resolve_record(c, &full, class, type_, warn_missing)
    };

    match lookup(string_hashsum_sha256(local), false) {
        // Neither the name nor a record, so there may be one with the hash of an earlier draft.
        Err(Errno::ENXIO | Errno::ESRCH) => lookup(string_hashsum_sha224(local), true),
        r => r,
    }
}

fn verb_openpgp(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if !matches!(c.type_, 0 | DNS_TYPE_OPENPGPKEY) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The openpgp command may only be combined with --type=OPENPGPKEY."
        ));
    }
    let mut ret = Ok(());
    for p in &args[1..] {
        gather(&mut ret, resolve_openpgp(c, p));
    }
    ret.map(|()| 0)
}

fn resolve_tlsa(c: &Context, family: &str, address: &str) -> Result {
    let mut port_num = 443;
    let mut address = address;
    if let Some((host, port)) = address.rsplit_once(':') {
        port_num = parse_ip_port(port).inspect_err(|e| {
            log_error_errno_field!(e, "Invalid port \"{port}\".");
        })?;
        address = host;
    }
    let full = format!("_{port_num}._{family}.{address}");
    log_debug!("Looking up \"{full}\".");
    let class = if c.class != 0 { c.class } else { DNS_CLASS_IN };
    let type_ = if c.type_ != 0 { c.type_ } else { DNS_TYPE_TLSA };
    resolve_record(c, &full, class, type_, true)
}

fn service_family_is_valid(s: &str) -> bool {
    matches!(s, "tcp" | "udp" | "sctp")
}

fn verb_tlsa(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if !matches!(c.type_, 0 | DNS_TYPE_TLSA) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The tlsa command may only be combined with --type=TLSA."
        ));
    }
    let (family, domains) = match &args[1..] {
        [family, domains @ ..] if service_family_is_valid(family) => (family.as_str(), domains),
        domains => ("tcp", domains),
    };
    if domains.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The tlsa command requires at least one domain."
        ));
    }
    let mut ret = Ok(());
    for p in domains {
        gather(&mut ret, resolve_tlsa(c, family, p));
    }
    ret.map(|()| 0)
}

/// What to show of the configuration.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusMode {
    All,
    Dns,
    Domain,
    DefaultRoute,
    Llmnr,
    Mdns,
    DnsOverTls,
    Dnssec,
    Nta,
}

impl StatusMode {
    fn json_field(self) -> Option<&'static str> {
        Some(match self {
            Self::All => return None,
            Self::Dns => "servers",
            Self::Domain => "searchDomains",
            Self::DefaultRoute => "defaultRoute",
            Self::Llmnr => "llmnr",
            Self::Mdns => "mDNS",
            Self::DnsOverTls => "dnsOverTLS",
            Self::Dnssec => "dnssec",
            Self::Nta => "negativeTrustAnchors",
        })
    }
}

/// The objects of the system, all interfaces and all delegates.
fn varlink_dump_dns_configuration() -> Result<Vec<Value>> {
    let mut vl = Varlink::connect_address(RESOLVE_ADDRESS)
        .map_err(|e| log_error_errno!(e, "Failed to connect to service {RESOLVE_ADDRESS}"))?;
    let mut reply = varlink_call_and_log(
        &mut vl,
        "io.systemd.Resolve.DumpDNSConfiguration",
        Value::NULL,
    )?;
    match reply
        .get_mut("configuration")
        .map(Value::take)
        .map(Value::into_kind)
    {
        Some(Kind::Array(v)) => Ok(v),
        _ => Err(log_error_synthetic!(
            Errno::ENODATA,
            "DumpDNSConfiguration() response missing 'configuration' key."
        )),
    }
}

/// Those of the interfaces, or if there are none all but the loopback interface.
fn status_json_filter_links(configuration: &mut Vec<Value>, links: &[String]) -> Result {
    let mut links_by_index = Vec::new();
    for ifname in links {
        links_by_index.push(rtnl_resolve_interface_or_warn(&mut None, ifname)?);
    }
    configuration.retain(|w| {
        let ifindex = w.get("ifindex").and_then(json::unsigned).unwrap_or(0) as i32;
        if links_by_index.is_empty() {
            ifindex != LOOPBACK_IFINDEX
        } else {
            // It is most likely 0 if it is not that of an interface.
            ifindex > 0 && links_by_index.contains(&ifindex)
        }
    });
    Ok(())
}

/// Only one field, and what says whose configuration it is.
fn status_json_filter_fields(configuration: &mut [Value], mode: StatusMode) {
    let Some(field) = mode.json_field() else {
        return;
    };
    for w in configuration {
        let get = |name| w.get(name).cloned().unwrap_or_default();
        *w = Builder::new()
            .non_null("ifname", get("ifname"))
            .non_null("ifindex", get("ifindex"))
            .non_null("delegate", get("delegate"))
            .pair(field, get(field))
            .build();
    }
}

fn is_global(configuration: &DnsConfiguration) -> bool {
    configuration.ifindex <= 0 && configuration.delegate.is_none()
}

/// None for one of an interface that is not to be shown as one of the system.
fn format_dns_server_one(configuration: &DnsConfiguration, s: &DnsServer) -> Option<String> {
    if is_global(configuration) && s.ifindex > 0 && s.ifindex != LOOPBACK_IFINDEX {
        return None;
    }
    let port = if s.port == 53 { 0 } else { s.port };
    s.address
        .map(|a| in_addr_port_ifindex_name_to_string(a, port, s.ifindex, s.server_name.as_deref()))
}

fn format_dns_servers(configuration: &DnsConfiguration, servers: &[DnsServer]) -> Vec<String> {
    servers
        .iter()
        .filter_map(|s| format_dns_server_one(configuration, s))
        .collect()
}

fn format_search_domains(
    configuration: &DnsConfiguration,
    domains: &[SearchDomain],
) -> Vec<String> {
    domains
        .iter()
        .filter(|d| !(is_global(configuration) && d.ifindex > 0))
        .map(|d| format!("{}{}", if d.route_only { "~" } else { "" }, d.name))
        .collect()
}

fn extended_bool(name: &str, value: Option<&str>) -> String {
    match value.map(parse_boolean) {
        Some(Ok(b)) => format!("{}{name}", plus_minus(b)),
        _ => format!("{name}={}", value.unwrap_or("???")),
    }
}

fn format_protocol_status(configuration: &DnsConfiguration) -> Vec<String> {
    let mut s = Vec::new();
    if configuration.ifindex > 0 {
        s.push(format!(
            "{}DefaultRoute",
            plus_minus(configuration.default_route)
        ));
    }
    for (name, value) in [
        ("LLMNR", &configuration.llmnr_mode_str),
        ("mDNS", &configuration.mdns_mode_str),
        ("DNSOverTLS", &configuration.dns_over_tls_mode_str),
    ] {
        s.push(extended_bool(name, value.as_deref()));
    }
    s.push(format!(
        "DNSSEC={}/{}",
        configuration.dnssec_mode_str.as_deref().unwrap_or("???"),
        if configuration.dnssec_supported {
            "supported"
        } else {
            "unsupported"
        }
    ));
    s
}

fn format_scopes_string(configuration: &DnsConfiguration) -> Option<String> {
    if configuration.dns_scopes.is_empty() {
        return None;
    }
    let has = |protocol: &str, v4: Option<bool>| {
        configuration.dns_scopes.iter().any(|s| {
            s.protocol.as_deref() == Some(protocol)
                && v4.is_none_or(|v4| v4 == (s.family == libc::AF_INET))
        })
    };
    let names: Vec<&str> = [
        ("DNS", has("dns", None)),
        ("LLMNR/IPv4", has("llmnr", Some(true))),
        ("LLMNR/IPv6", has("llmnr", Some(false))),
        ("mDNS/IPv4", has("mdns", Some(true))),
        ("mDNS/IPv6", has("mdns", Some(false))),
    ]
    .into_iter()
    .filter_map(|(name, b)| b.then_some(name))
    .collect();
    Some(names.join(" "))
}

fn status_name(c: &DnsConfiguration) -> String {
    match (&c.ifname, &c.delegate) {
        (Some(ifname), _) => format!("Link {} ({ifname})", c.ifindex),
        (None, Some(delegate)) => format!("Delegate {delegate}"),
        (None, None) => "Global".into(),
    }
}

fn status_print_header(c: &DnsConfiguration) {
    println!("{}{}{}", ansi_highlight(), status_name(c), ansi_normal());
}

fn status_print_string(c: &DnsConfiguration, p: &str) {
    println!(
        "{}{}{}: {p}",
        ansi_highlight(),
        status_name(c),
        ansi_normal()
    );
}

fn status_print_strv(c: &DnsConfiguration, p: &[String]) {
    // The same everywhere.
    let indent = "Global: ".len();
    let name = status_name(c);
    print!("{}{name}{}:", ansi_highlight(), ansi_normal());

    let cols = columns() as usize;
    let mut position = name.len() + 2;
    for i in p {
        let our_len = utf8_console_width(i).unwrap_or(usize::MAX);
        let end = position.saturating_add(1).saturating_add(our_len);
        if position <= indent || end < cols {
            print!(" {i}");
            position = end;
        } else {
            print!("\n{}{i}", " ".repeat(indent));
            position = our_len.saturating_add(indent);
        }
    }
    println!();
}

fn dump_list(table: &mut Table, field: &str, l: Vec<String>) {
    if !l.is_empty() {
        table.add_many([Cell::field(field), Cell::strv_wrapped(l)]);
    }
}

fn print_configuration(
    c: &Context,
    configuration: &DnsConfiguration,
    mode: StatusMode,
    empty_line: &mut bool,
) -> Result {
    pager_open(c.pager_flags);

    let global = is_global(configuration);
    let not_delegate = configuration.delegate.is_none();
    match mode {
        StatusMode::All => {}
        StatusMode::Dns => {
            status_print_strv(
                configuration,
                &format_dns_servers(configuration, &configuration.dns_servers),
            );
            return Ok(());
        }
        StatusMode::Domain => {
            status_print_strv(
                configuration,
                &format_search_domains(configuration, &configuration.search_domains),
            );
            return Ok(());
        }
        StatusMode::Nta => {
            if not_delegate {
                status_print_strv(configuration, &configuration.negative_trust_anchors);
            }
            return Ok(());
        }
        StatusMode::DefaultRoute => {
            if !global {
                status_print_string(configuration, yes_no(configuration.default_route));
            }
            return Ok(());
        }
        StatusMode::Llmnr | StatusMode::Mdns | StatusMode::DnsOverTls | StatusMode::Dnssec => {
            let value = match mode {
                StatusMode::Llmnr => &configuration.llmnr_mode_str,
                StatusMode::Mdns => &configuration.mdns_mode_str,
                StatusMode::DnsOverTls => &configuration.dns_over_tls_mode_str,
                _ => &configuration.dnssec_mode_str,
            };
            if not_delegate {
                status_print_string(configuration, strna(value.as_deref()));
            }
            return Ok(());
        }
    }

    if *empty_line {
        println!();
    }
    status_print_header(configuration);

    let mut table = Table::new_vertical();
    if configuration.ifindex > 0 {
        let scopes = format_scopes_string(configuration);
        table.add_many([
            Cell::field("Current Scopes").minimum_width(19),
            Cell::string(scopes.as_deref().unwrap_or("none")),
        ]);
    }
    if not_delegate {
        table.add_many([
            Cell::field("Protocols"),
            Cell::strv_wrapped(format_protocol_status(configuration)),
        ]);
    }
    if let Some(mode) = &configuration.resolv_conf_mode_str {
        table.add_many([Cell::field("resolv.conf mode"), Cell::string(mode)]);
    }
    if let Some(server) = &configuration.current_dns_server {
        table.add_many([
            Cell::field("Current DNS Server"),
            Cell::opt_string(format_dns_server_one(configuration, server)),
        ]);
    }
    dump_list(
        &mut table,
        "DNS Servers",
        format_dns_servers(configuration, &configuration.dns_servers),
    );
    if global {
        dump_list(
            &mut table,
            "Fallback DNS Servers",
            format_dns_servers(configuration, &configuration.fallback_dns_servers),
        );
    }
    dump_list(
        &mut table,
        "DNS Domain",
        format_search_domains(configuration, &configuration.search_domains),
    );
    if !global {
        table.add_many([
            Cell::field("Default Route"),
            Cell::boolean(configuration.default_route),
        ]);
    }
    table.print_or_warn()?;

    *empty_line = true;
    Ok(())
}

#[expect(clippy::panic_in_result_fn, reason = "C asserts this as well")]
fn status_full(c: &Context, mode: StatusMode, links: &[String]) -> Result<i32> {
    let mut v = varlink_dump_dns_configuration()?;
    status_json_filter_links(&mut v, links)
        .map_err(|e| log_error_errno!(e, "Failed to filter configuration JSON links"))?;

    if c.json_format_flags.enabled() {
        status_json_filter_fields(&mut v, mode);
        c.dump_json((!v.is_empty()).then_some(&v.into()))?;
        return Ok(0);
    }

    let (mut global, mut link_configs, mut delegate_configs) = (None, Vec::new(), Vec::new());
    for w in &v {
        let configuration = DnsConfiguration::from_json(w)?;
        if configuration.ifindex > 0 {
            link_configs.push(configuration);
        } else if configuration.delegate.is_some() {
            delegate_configs.push(configuration);
        } else {
            assert!(global.is_none(), "a second global configuration");
            global = Some(configuration);
        }
    }

    let mut empty_line = false;
    for configuration in global.iter().chain(&link_configs).chain(&delegate_configs) {
        print_configuration(c, configuration, mode, &mut empty_line)?;
    }
    Ok(0)
}

fn status_all(c: &Context, mode: StatusMode) -> Result<i32> {
    status_full(c, mode, &[])
}

fn status_ifindex(c: &Context, mode: StatusMode) -> Result<i32> {
    let ifname = format_ifname(c.ifindex)
        .map_err(|e| log_error_errno!(e, "Failed to resolve interface name for {}", c.ifindex))?;
    status_full(c, mode, &[ifname])
}

fn verb_status(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    status_full(c, StatusMode::All, &args[1.min(args.len())..])
}

fn connect_monitor(what: &str) -> Result<Varlink> {
    Varlink::connect_address(MONITOR_ADDRESS)
        .map_err(|e| log_error_errno!(e, "Failed to connect to {what}{MONITOR_ADDRESS}"))
}

/// Calls one of the methods that need privileges.
fn call_monitor(c: &Context, what: &str, method: &str) -> Result<Value> {
    c.polkit_agent_open();
    let mut vl = connect_monitor(what)?;
    varlink_call_and_log(
        &mut vl,
        method,
        Builder::new().boolean("allowInteractiveAuthentication", c.ask_password),
    )
}

const MONITORING_SERVICE: &str = "query monitoring service ";

fn verb_show_statistics(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let reply = call_monitor(
        c,
        MONITORING_SERVICE,
        "io.systemd.Resolve.Monitor.DumpStatistics",
    )?;
    if c.json_format_flags.enabled() {
        return c.dump_json(Some(&reply)).map(|()| 0);
    }

    #[derive(Default)]
    struct Statistics {
        transactions: Value,
        cache: Value,
        dnssec: Value,
    }
    const STATISTICS: &[DispatchField<Statistics>] = dispatch_table! { Statistics;
        "transactions", VariantType::Object, json::dispatch_variant, transactions, MANDATORY;
        "cache",        VariantType::Object, json::dispatch_variant, cache,        MANDATORY;
        "dnssec",       VariantType::Object, json::dispatch_variant, dnssec,       MANDATORY;
    };
    let mut statistics = Statistics::default();
    json::dispatch(&reply, STATISTICS, DispatchFlags::LOG, &mut statistics)?;

    #[derive(Default)]
    struct Transactions {
        current: u64,
        total: u64,
        timeouts: u64,
        timeouts_served_stale: u64,
        failure_responses: u64,
        failure_responses_served_stale: u64,
    }
    const TRANSACTIONS: &[DispatchField<Transactions>] = dispatch_table! { Transactions;
        "currentTransactions",             _, json::dispatch_uint64, current,                        MANDATORY;
        "totalTransactions",               _, json::dispatch_uint64, total,                          MANDATORY;
        "totalTimeouts",                   _, json::dispatch_uint64, timeouts,                       MANDATORY;
        "totalTimeoutsServedStale",        _, json::dispatch_uint64, timeouts_served_stale,          MANDATORY;
        "totalFailedResponses",            _, json::dispatch_uint64, failure_responses,              MANDATORY;
        "totalFailedResponsesServedStale", _, json::dispatch_uint64, failure_responses_served_stale, MANDATORY;
    };
    let mut transactions = Transactions::default();
    json::dispatch(
        &statistics.transactions,
        TRANSACTIONS,
        DispatchFlags::LOG,
        &mut transactions,
    )?;

    #[derive(Default)]
    struct Cache {
        size: u64,
        hits: u64,
        misses: u64,
    }
    const CACHE: &[DispatchField<Cache>] = dispatch_table! { Cache;
        "size",   _, json::dispatch_uint64, size,   MANDATORY;
        "hits",   _, json::dispatch_uint64, hits,   MANDATORY;
        "misses", _, json::dispatch_uint64, misses, MANDATORY;
    };
    let mut cache = Cache::default();
    json::dispatch(&statistics.cache, CACHE, DispatchFlags::LOG, &mut cache)?;

    #[derive(Default)]
    struct Dnssec {
        secure: u64,
        insecure: u64,
        bogus: u64,
        indeterminate: u64,
    }
    const DNSSEC: &[DispatchField<Dnssec>] = dispatch_table! { Dnssec;
        "secure",        _, json::dispatch_uint64, secure,        MANDATORY;
        "insecure",      _, json::dispatch_uint64, insecure,      MANDATORY;
        "bogus",         _, json::dispatch_uint64, bogus,         MANDATORY;
        "indeterminate", _, json::dispatch_uint64, indeterminate, MANDATORY;
    };
    let mut dnssec = Dnssec::default();
    json::dispatch(&statistics.dnssec, DNSSEC, DispatchFlags::LOG, &mut dnssec)?;

    let mut table = Table::new_vertical();
    let sections: [(&str, &[(&str, u64)]); 4] = [
        (
            "Transactions",
            &[
                ("Current Transactions", transactions.current),
                ("Total Transactions", transactions.total),
            ],
        ),
        (
            "Cache",
            &[
                ("Current Cache Size", cache.size),
                ("Cache Hits", cache.hits),
                ("Cache Misses", cache.misses),
            ],
        ),
        (
            "Failure Transactions",
            &[
                ("Total Timeouts", transactions.timeouts),
                (
                    "Total Timeouts (Stale Data Served)",
                    transactions.timeouts_served_stale,
                ),
                ("Total Failure Responses", transactions.failure_responses),
                (
                    "Total Failure Responses (Stale Data Served)",
                    transactions.failure_responses_served_stale,
                ),
            ],
        ),
        (
            "DNSSEC Verdicts",
            &[
                ("Secure", dnssec.secure),
                ("Insecure", dnssec.insecure),
                ("Bogus", dnssec.bogus),
                ("Indeterminate", dnssec.indeterminate),
            ],
        ),
    ];
    for (i, (title, values)) in sections.into_iter().enumerate() {
        if i > 0 {
            table.add_many([Cell::empty(), Cell::empty()]);
        }
        table.add_many([
            Cell::string(title).color(ansi_highlight()).align_percent(0),
            Cell::empty(),
        ]);
        for (field, value) in values {
            table.add_many([
                Cell::field(*field).align_percent(100),
                Cell::uint(*value).align_percent(100),
            ]);
        }
    }
    table.print_or_warn().map(|()| 0)
}

fn verb_reset_statistics(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let reply = call_monitor(
        c,
        MONITORING_SERVICE,
        "io.systemd.Resolve.Monitor.ResetStatistics",
    )?;
    if c.json_format_flags.enabled() {
        c.dump_json(Some(&reply))?;
    }
    Ok(0)
}

fn verb_flush_caches(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    call_monitor(c, "", "io.systemd.Resolve.Monitor.FlushCaches").map(|_| 0)
}

fn verb_reset_server_features(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    call_monitor(c, "", "io.systemd.Resolve.Monitor.ResetServerFeatures").map(|_| 0)
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn print_question(prefix: char, color: &str, question: &Value) {
    for q in array(question) {
        match dns_resource_key_from_json(q) {
            Ok(key) => println!(
                "{color}{} {prefix}{}: {key}",
                glyph(Glyph::ArrowRight),
                ansi_normal()
            ),
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Received monitor message with invalid question key, ignoring"
                );
            }
        }
    }
}

fn unbase64(v: &Value) -> Result<Vec<u8>> {
    v.as_str().ok_or(Errno::EINVAL).and_then(unbase64mem)
}

fn print_answer(answer: &Value) {
    for a in array(answer) {
        let Some(jraw) = a.get("raw") else {
            log_warning!("Received monitor answer lacking valid raw data, ignoring.");
            continue;
        };
        let d = match unbase64(jraw) {
            Ok(v) => v,
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Failed to undo base64 encoding of monitor answer raw data, ignoring."
                );
                continue;
            }
        };
        match dns_resource_record_new_from_raw(&d) {
            Ok(rr) => println!(
                "{}{} A{}: {rr}",
                ansi_highlight_yellow(),
                glyph(Glyph::ArrowLeft),
                ansi_normal()
            ),
            Err(e) => {
                log_warning_errno!(e, "Failed to parse monitor answer RR, ignoring");
            }
        }
    }
}

struct MonitorQueryParams {
    question: Value,
    answer: Value,
    collected_questions: Value,
    rcode: i32,
    error: i32,
    ede_code: i32,
    state: Option<String>,
    result: Option<String>,
    ede_msg: Option<String>,
}

fn monitor_query_dump(v: &Value) {
    const TABLE: &[DispatchField<MonitorQueryParams>] = dispatch_table! { MonitorQueryParams;
        "question",                VariantType::Array,  json::dispatch_variant, question,            MANDATORY;
        "answer",                  VariantType::Array,  json::dispatch_variant, answer,              0;
        "collectedQuestions",      VariantType::Array,  json::dispatch_variant, collected_questions, 0;
        "state",                   VariantType::String, json::dispatch_string,  state,               MANDATORY;
        "result",                  VariantType::String, json::dispatch_string,  result,              0;
        "rcode",                   _,                   json::dispatch_int32,   rcode,               0;
        "errno",                   _,                   json::dispatch_int32,   error,               0;
        "extendedDNSErrorCode",    _,                   json::dispatch_int32,   ede_code,            0;
        "extendedDNSErrorMessage", VariantType::String, json::dispatch_string,  ede_msg,             0;
    };
    let mut p = MonitorQueryParams {
        question: Value::NULL,
        answer: Value::NULL,
        collected_questions: Value::NULL,
        rcode: -1,
        error: 0,
        ede_code: -1,
        state: None,
        result: None,
        ede_msg: None,
    };
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    if json::dispatch(v, TABLE, flags, &mut p).is_err() {
        return;
    }

    print_question('Q', ansi_highlight_cyan(), &p.question);
    // If there was a CNAME these are what led to the current question.
    print_question('C', ansi_highlight_grey(), &p.collected_questions);

    let state = p.state.as_deref();
    print!(
        "{}{} S{}: {}",
        if state == Some("success") {
            ansi_highlight_green()
        } else {
            ansi_highlight_red()
        },
        glyph(Glyph::ArrowLeft),
        ansi_normal(),
        match state {
            Some("errno") =>
                errno_to_name(p.error).map_or_else(|| p.error.to_string(), str::to_owned),
            Some("rcode-failure") => strna(dns_rcode_to_string(p.rcode)).to_owned(),
            _ => strna(state).to_owned(),
        }
    );
    if let Some(result) = empty_to_null(p.result.as_deref()) {
        print!(": {result}");
    }
    if p.ede_code >= 0 {
        let ede_msg = p.ede_msg.as_deref().unwrap_or("");
        let colon = if ede_msg.is_empty() { "" } else { ": " };
        print!(" ({}{colon}{ede_msg})", format_dns_ede_rcode(p.ede_code));
    }
    println!();

    print_answer(&p.answer);
}

struct Monitor {
    event: EventLoop<Monitor>,
    exit_code: Option<i32>,
    vl: Rc<RefCell<Varlink>>,
    json_format_flags: FormatFlags,
}

impl HasEventLoop for Monitor {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for Monitor {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }
}

fn monitor_reply(m: &mut Monitor, reply: &Reply) {
    if let Some(error_id) = &reply.error_id {
        let disconnect = error_id == ERROR_DISCONNECTED;
        if disconnect {
            log_info!("Disconnected.");
        } else {
            log_error!("Varlink error: {error_id}");
        }
        event_exit(m, if disconnect { 0 } else { 1 });
        return;
    }

    if reply.parameters.get("ready").is_some() {
        // The subscription is in place, so whoever waits for this will not miss a query.
        sd_notify("READY=1");
        return;
    }

    if m.json_format_flags.enabled() {
        let _ = json::dump_stdout(Some(&reply.parameters), m.json_format_flags);
    } else {
        monitor_query_dump(&reply.parameters);
        println!();
    }
    let _ = sd_basic::stdio::stdout().flush();
}

/// `sd_event_loop()`, with the connection as its only source beside the signals.
fn monitor_loop(m: &mut Monitor) -> Result<i32> {
    let vl = m.vl.clone();
    let revents = vl.clone();
    let (fd, events) = (vl.borrow().fd()?, vl.borrow().events()?);
    let source = m.event.add_io(
        fd,
        events as u32,
        Rc::new(move |_, _, fired| {
            if let Fired::Io { revents: r, .. } = fired {
                revents.borrow_mut().handle_revents(r as i16);
            }
            Ok(())
        }),
    )?;
    loop {
        while m.exit_code.is_none() {
            let step = vl.borrow_mut().process();
            match step {
                Ok(Step::Idle) => break,
                Ok(Step::Progress) => {}
                Ok(Step::Reply(reply)) => monitor_reply(m, &reply),
                // The connection is lost, which the next step reports.
                Err(Errno::ENOTCONN) => return Err(Errno::ENOTCONN),
                Err(_) => {}
            }
        }
        if let Some(code) = m.exit_code {
            return Ok(code);
        }
        let events = vl.borrow().events()?;
        m.event.set_io_events(source, events as u32)?;
        sd_event::run(m, USEC_INFINITY)?;
    }
}

fn verb_monitor(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.polkit_agent_open();

    let event = EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get event loop"))?;
    let mut vl = connect_monitor(MONITORING_SERVICE)?;
    vl.set_relative_timeout(USEC_INFINITY);
    let mut m = Monitor {
        event,
        exit_code: None,
        vl: Rc::new(RefCell::new(vl)),
        json_format_flags: c.json_format_flags,
    };
    event_set_signal_exit(&mut m)
        .map_err(|e| log_error_errno!(e, "Failed to enable exit on SIGINT/SIGTERM"))?;

    m.vl.borrow_mut()
        .observe(
            "io.systemd.Resolve.Monitor.SubscribeQueryResults",
            Builder::new().boolean("allowInteractiveAuthentication", c.ask_password),
        )
        .map_err(|e| log_error_errno!(e, "Failed to issue SubscribeQueryResults() varlink call"))?;

    monitor_loop(&mut m).map_err(|e| log_error_errno!(e, "Failed to run event loop"))
}

/// Returns the number of records.
fn dump_cache_item(item: &Value) -> Result<usize> {
    #[derive(Default)]
    struct ItemInfo {
        key: Value,
        rrs: Value,
        type_: Option<String>,
        until: u64,
    }
    const TABLE: &[DispatchField<ItemInfo>] = dispatch_table! { ItemInfo;
        "key",   VariantType::Object, json::dispatch_variant, key,   MANDATORY;
        "rrs",   VariantType::Array,  json::dispatch_variant, rrs,   0;
        "type",  VariantType::String, json::dispatch_string,  type_, 0;
        "until", _,                   json::dispatch_uint64,  until, 0;
    };
    let mut item_info = ItemInfo::default();
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    json::dispatch(item, TABLE, flags, &mut item_info)?;

    let k = dns_resource_key_from_json(&item_info.key)
        .map_err(|e| log_error_errno!(e, "Failed to turn JSON data to resource key"))?;

    if let Some(type_) = &item_info.type_ {
        println!("{k} {}{type_}{}", ansi_highlight_red(), ansi_normal());
        return Ok(0);
    }

    for i in array(&item_info.rrs) {
        let raw = i.get("raw").ok_or_else(|| {
            log_error_synthetic!(
                Errno::ENOTRECOVERABLE,
                "raw field missing from RR JSON data."
            )
        })?;
        let data =
            unbase64(raw).map_err(|e| log_error_errno!(e, "Unable to decode raw RR JSON data"))?;
        let rr = dns_resource_record_new_from_raw(&data)
            .map_err(|e| log_error_errno!(e, "Failed to parse DNS data"))?;
        println!("{rr}");
    }
    Ok(array(&item_info.rrs).len())
}

fn dump_cache_scope(scope: &Value) -> Result {
    #[derive(Default)]
    struct ScopeInfo {
        protocol: Option<String>,
        family: i32,
        ifindex: i32,
        ifname: Option<String>,
        cache: Value,
        dnssec_mode: Option<String>,
        dns_over_tls_mode: Option<String>,
    }
    const TABLE: &[DispatchField<ScopeInfo>] = dispatch_table! { ScopeInfo;
        "protocol",   VariantType::String, json::dispatch_string,         protocol,          MANDATORY;
        "family",     _,                   json::dispatch_address_family, family,            RELAX;
        "ifindex",    _,                   json::dispatch_ifindex,        ifindex,           RELAX;
        "ifname",     VariantType::String, json::dispatch_string,         ifname,            0;
        "cache",      VariantType::Array,  json::dispatch_variant,        cache,             MANDATORY;
        "dnssec",     VariantType::String, json::dispatch_string,         dnssec_mode,       0;
        "dnsOverTLS", VariantType::String, json::dispatch_string,         dns_over_tls_mode, 0;
    };
    let mut scope_info = ScopeInfo::default();
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    json::dispatch(scope, TABLE, flags, &mut scope_info)?;

    let protocol = scope_info.protocol.as_deref().unwrap_or("(null)");
    print!("{}Scope protocol={protocol}", ansi_underline());
    if scope_info.family != libc::AF_UNSPEC {
        print!(
            " family={}",
            af_to_name(scope_info.family).unwrap_or("(null)")
        );
    }
    if scope_info.ifindex > 0 {
        print!(" ifindex={}", scope_info.ifindex);
    }
    if let Some(ifname) = &scope_info.ifname {
        print!(" ifname={ifname}");
    }
    if protocol == "dns" {
        if let Some(mode) = &scope_info.dnssec_mode {
            print!(" DNSSEC={mode}");
        }
        if let Some(mode) = &scope_info.dns_over_tls_mode {
            print!(" DNSOverTLS={mode}");
        }
    }
    println!("{}", ansi_normal());

    let mut n = 0;
    for i in array(&scope_info.cache) {
        n += dump_cache_item(i)?;
    }
    if n == 0 {
        println!("{}No entries.{}", ansi_grey(), ansi_normal());
    }
    println!();
    Ok(())
}

/// Shows each element of the "dump" array of a reply, or all of it as JSON.
fn show_dump(c: &Context, method: &str, show: fn(&Value) -> Result) -> Result<i32> {
    let reply = call_monitor(c, MONITORING_SERVICE, method)?;
    let d = reply.get("dump").ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "DumpCache() response is missing 'dump' key."
        )
    })?;
    if !d.is_array() {
        return Err(log_error_synthetic!(
            Errno::ENOTRECOVERABLE,
            "DumpCache() response 'dump' field not an array"
        ));
    }
    if c.json_format_flags.enabled() {
        c.dump_json(Some(d))?;
    } else {
        array(d).iter().try_for_each(show)?;
    }
    Ok(0)
}

fn verb_show_cache(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    show_dump(c, "io.systemd.Resolve.Monitor.DumpCache", dump_cache_scope)
}

fn dump_server_state(server: &Value) -> Result {
    struct ServerState {
        server_name: Option<String>,
        type_: Option<String>,
        ifname: Option<String>,
        ifindex: i32,
        verified_feature_level: Option<String>,
        possible_feature_level: Option<String>,
        dnssec_mode: Option<String>,
        dnssec_supported: bool,
        received_udp_fragment_max: u64,
        n_failed_udp: u64,
        n_failed_tcp: u64,
        packet_truncated: bool,
        packet_bad_opt: bool,
        packet_rrsig_missing: bool,
        packet_invalid: bool,
        packet_do_off: bool,
    }
    const TABLE: &[DispatchField<ServerState>] = dispatch_table! { ServerState;
        "Server",                 VariantType::String,  json::dispatch_string,  server_name,               MANDATORY;
        "Type",                   VariantType::String,  json::dispatch_string,  type_,                     MANDATORY;
        "Interface",              VariantType::String,  json::dispatch_string,  ifname,                    0;
        "InterfaceIndex",         _,                    json::dispatch_ifindex, ifindex,                   RELAX;
        "VerifiedFeatureLevel",   VariantType::String,  json::dispatch_string,  verified_feature_level,    0;
        "PossibleFeatureLevel",   VariantType::String,  json::dispatch_string,  possible_feature_level,    0;
        "DNSSECMode",             VariantType::String,  json::dispatch_string,  dnssec_mode,               MANDATORY;
        "DNSSECSupported",        VariantType::Boolean, json::dispatch_bool,    dnssec_supported,          MANDATORY;
        "ReceivedUDPFragmentMax", _,                    json::dispatch_uint64,  received_udp_fragment_max, MANDATORY;
        "FailedUDPAttempts",      _,                    json::dispatch_uint64,  n_failed_udp,              MANDATORY;
        "FailedTCPAttempts",      _,                    json::dispatch_uint64,  n_failed_tcp,              MANDATORY;
        "PacketTruncated",        VariantType::Boolean, json::dispatch_bool,    packet_truncated,          MANDATORY;
        "PacketBadOpt",           VariantType::Boolean, json::dispatch_bool,    packet_bad_opt,            MANDATORY;
        "PacketRRSIGMissing",     VariantType::Boolean, json::dispatch_bool,    packet_rrsig_missing,      MANDATORY;
        "PacketInvalid",          VariantType::Boolean, json::dispatch_bool,    packet_invalid,            MANDATORY;
        "PacketDoOff",            VariantType::Boolean, json::dispatch_bool,    packet_do_off,             MANDATORY;
    };
    let mut s = ServerState {
        server_name: None,
        type_: None,
        ifname: None,
        ifindex: -1,
        verified_feature_level: None,
        possible_feature_level: None,
        dnssec_mode: None,
        dnssec_supported: false,
        received_udp_fragment_max: 0,
        n_failed_udp: 0,
        n_failed_tcp: 0,
        packet_truncated: false,
        packet_bad_opt: false,
        packet_rrsig_missing: false,
        packet_invalid: false,
        packet_do_off: false,
    };
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    json::dispatch(server, TABLE, flags, &mut s)?;

    let server_name = s.server_name.as_deref().unwrap_or("(null)");
    let mut table = Table::new_vertical();
    table.add_many([
        Cell::string(format!("Server: {server_name}"))
            .ellipsize_percent(100)
            .align_percent(0),
        Cell::empty(),
        Cell::field("Type").align_percent(100),
        Cell::opt_string(s.type_),
    ]);
    if let Some(ifname) = s.ifname {
        table.add_many([Cell::field("Interface"), Cell::string(ifname)]);
    }
    if s.ifindex >= 0 {
        table.add_many([Cell::field("Interface Index"), Cell::int(s.ifindex)]);
    }
    if let Some(level) = s.verified_feature_level {
        table.add_many([Cell::field("Verified feature level"), Cell::string(level)]);
    }
    if let Some(level) = s.possible_feature_level {
        table.add_many([Cell::field("Possible feature level"), Cell::string(level)]);
    }
    let yes_no = |b| Cell::string(yes_no(b));
    table.add_many([
        Cell::field("DNSSEC Mode"),
        Cell::opt_string(s.dnssec_mode),
        Cell::field("DNSSEC Supported"),
        yes_no(s.dnssec_supported),
        Cell::field("Maximum UDP fragment size received"),
        Cell::uint(s.received_udp_fragment_max),
        Cell::field("Failed UDP attempts"),
        Cell::uint(s.n_failed_udp),
        Cell::field("Failed TCP attempts"),
        Cell::uint(s.n_failed_tcp),
        Cell::field("Seen truncated packet"),
        yes_no(s.packet_truncated),
        Cell::field("Seen OPT RR getting lost"),
        yes_no(s.packet_bad_opt),
        Cell::field("Seen RRSIG RR missing"),
        yes_no(s.packet_rrsig_missing),
        Cell::field("Seen invalid packet"),
        yes_no(s.packet_invalid),
        Cell::field("Server dropped DO flag"),
        yes_no(s.packet_do_off).align_percent(0),
        Cell::empty(),
        Cell::empty(),
    ]);
    table.print_or_warn()
}

fn verb_show_server_state(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    show_dump(
        c,
        "io.systemd.Resolve.Monitor.DumpServerState",
        dump_server_state,
    )
}

/// Calls resolved, or networkd if resolved says that the interface is managed by that. Whatever goes wrong is logged.
fn set_link(c: &Context, what: &str, call: impl Fn(&BusLocator) -> BusResult) -> Result<i32> {
    let mut r = call(&BUS_RESOLVE_MGR);
    if r.as_ref().is_err_and(|e| e.has_name(BUS_ERROR_LINK_BUSY)) {
        r = call(&BUS_NETWORK_MGR);
    }
    match r {
        Err(e) if !(c.ifindex_permissive && e.has_name(BUS_ERROR_NO_SUCH_LINK)) => {
            Err(log_error_errno_field!(e.errno(), "Failed to {what}: {e}"))
        }
        _ => Ok(0),
    }
}

/// With an empty string as the only argument the list is cleared.
fn arguments_or_clear(args: &[String]) -> &[String] {
    match args {
        [arg] if arg.is_empty() => &[],
        args => args,
    }
}

/// The interface can be the first argument of the verb. Returns the other arguments, None if there are none and so the
/// configuration is to be shown.
fn parse_link_args<'a>(c: &mut Context, args: &'a [String]) -> Result<Option<&'a [String]>> {
    if let Some(ifname) = args.get(1) {
        c.ifname_mangle(ifname)?;
    }
    Ok((c.ifindex > 0 && args.len() >= 3).then(|| &args[2..]))
}

fn show_link_or_all(c: &Context, mode: StatusMode) -> Result<i32> {
    if c.ifindex <= 0 {
        status_all(c, mode)
    } else {
        status_ifindex(c, mode)
    }
}

fn call_dns(c: &Context, bus: &Bus, dns: &[String], locator: &BusLocator) -> BusResult {
    c.polkit_agent_open();

    let mut servers = Vec::new();
    for p in arguments_or_clear(dns) {
        let a = in_addr_port_ifindex_name_from_string_auto(p).inspect_err(|e| {
            log_error_errno_field!(e, "Failed to parse DNS server address: {p}");
        })?;
        if a.ifindex != 0 && a.ifindex != c.ifindex {
            return Err(
                log_error_synthetic!(Errno::EINVAL, "Invalid ifindex: {}", a.ifindex).into(),
            );
        }
        let (family, bytes) = match a.address {
            IpAddr::V4(a) => (libc::AF_INET, a.octets().to_vec()),
            IpAddr::V6(a) => (libc::AF_INET6, a.octets().to_vec()),
        };
        servers.push((family, bytes, a.port, a.server_name.unwrap_or_default()));
    }

    let extended: Vec<_> = servers
        .iter()
        .map(|(family, bytes, port, name)| (*family, bytes.as_slice(), *port, name.as_str()))
        .collect();
    let args = (c.ifindex, extended);
    match bus_call_method(bus, locator, "SetLinkDNSEx", &args) {
        // It is an old one.
        Err(e) if e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) => {
            let simple: Vec<_> = servers
                .iter()
                .map(|(family, bytes, ..)| (*family, bytes.as_slice()))
                .collect();
            bus_call_method(bus, locator, "SetLinkDNS", &(c.ifindex, simple))
        }
        r => r,
    }
    .map(drop)
}

fn verb_dns(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    let Some(args) = parse_link_args(c, args)? else {
        return show_link_or_all(c, StatusMode::Dns);
    };
    set_link(c, "set DNS configuration", |locator| {
        call_dns(c, &bus.0, args, locator)
    })
}

fn check_domain(n: &str) -> Result {
    if dns_name_is_valid(n) {
        Ok(())
    } else {
        Err(log_error_synthetic!(Errno::EINVAL, "Domain not valid: {n}"))
    }
}

fn call_domain(c: &Context, bus: &Bus, domain: &[String], locator: &BusLocator) -> BusResult {
    c.polkit_agent_open();

    let mut domains = Vec::new();
    for p in arguments_or_clear(domain) {
        let n = p.strip_prefix('~');
        let route_only = n.is_some();
        let n = n.unwrap_or(p);
        check_domain(n)?;
        domains.push((n, route_only));
    }
    bus_call_method(bus, locator, "SetLinkDomains", &(c.ifindex, domains)).map(drop)
}

fn verb_domain(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    let Some(args) = parse_link_args(c, args)? else {
        return show_link_or_all(c, StatusMode::Domain);
    };
    set_link(c, "set domain configuration", |locator| {
        call_domain(c, &bus.0, args, locator)
    })
}

fn verb_default_route(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    let Some(args) = parse_link_args(c, args)? else {
        return show_link_or_all(c, StatusMode::DefaultRoute);
    };
    let b = parse_boolean(&args[0]).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse boolean argument: {}", args[0]);
    })?;

    c.polkit_agent_open();
    set_link(c, "set default route configuration", |locator| {
        bus_call_method(&bus.0, locator, "SetLinkDefaultRoute", &(c.ifindex, b)).map(drop)
    })
}

/// LLMNR and mDNS, which need the support of the whole system as well.
fn set_support(
    c: &Context,
    bus: &Bus,
    mode: &str,
    name: &str,
    long_name: &str,
    property: &str,
) -> Result<i32> {
    let support: ResolveSupport = resolve_support_from_string(mode)
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Invalid {name} setting: {mode}"))?;

    let global_str =
        bus_get_property_value::<String>(bus, &BUS_RESOLVE_MGR, property).map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Failed to get the global {name} support state: {e}"
            )
        })?;
    let global = resolve_support_from_string(&global_str).ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Received invalid global {name} setting: {global_str}"
        )
    })?;
    if global < support {
        log_warning!(
            "Setting {name} support level \"{mode}\" for \"{}\", but the global support level is \"{global_str}\".",
            c.ifname.as_deref().unwrap_or("(null)")
        );
    }

    set_link_string(c, bus, mode, long_name, &format!("SetLink{property}"))
}

fn set_link_string(c: &Context, bus: &Bus, mode: &str, name: &str, method: &str) -> Result<i32> {
    c.polkit_agent_open();
    set_link(c, &format!("set {name} configuration"), |locator| {
        bus_call_method(bus, locator, method, &(c.ifindex, mode)).map(drop)
    })
}

fn verb_llmnr(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    match parse_link_args(c, args)? {
        None => show_link_or_all(c, StatusMode::Llmnr),
        Some(args) => set_support(c, &bus.0, &args[0], "LLMNR", "LLMNR", "LLMNR"),
    }
}

fn verb_mdns(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    match parse_link_args(c, args)? {
        None => show_link_or_all(c, StatusMode::Mdns),
        Some(args) => set_support(c, &bus.0, &args[0], "mDNS", "MulticastDNS", "MulticastDNS"),
    }
}

fn verb_dns_over_tls(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    match parse_link_args(c, args)? {
        None => show_link_or_all(c, StatusMode::DnsOverTls),
        Some(args) => set_link_string(c, &bus.0, &args[0], "DNSOverTLS", "SetLinkDNSOverTLS"),
    }
}

fn verb_dnssec(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    match parse_link_args(c, args)? {
        None => show_link_or_all(c, StatusMode::Dnssec),
        Some(args) => set_link_string(c, &bus.0, &args[0], "DNSSEC", "SetLinkDNSSEC"),
    }
}

fn verb_nta(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    let Some(args) = parse_link_args(c, args)? else {
        return show_link_or_all(c, StatusMode::Nta);
    };

    c.polkit_agent_open();
    let nta = arguments_or_clear(args);
    nta.iter().try_for_each(|p| check_domain(p))?;
    set_link(c, "set DNSSEC NTA configuration", |locator| {
        let args = (c.ifindex, nta);
        bus_call_method(&bus.0, locator, "SetLinkDNSSECNegativeTrustAnchors", &args).map(drop)
    })
}

fn verb_revert_link(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = acquire_bus(c)?;
    parse_link_args(c, args)?;
    if c.ifindex <= 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Interface argument required."
        ));
    }

    c.polkit_agent_open();
    set_link(c, "revert interface configuration", |locator| {
        let method = if locator.destination == BUS_NETWORK_MGR.destination {
            "RevertLinkDNS"
        } else {
            "RevertLink"
        };
        bus_call_method(&bus.0, locator, method, &(c.ifindex,)).map(drop)
    })
}

fn verb_log_level(args: &[String], _: usize, _: &mut Context) -> Result<i32> {
    let mut vl = Varlink::connect_address(RESOLVE_ADDRESS)
        .map_err(|e| log_error_errno!(e, "Failed to connect to {RESOLVE_ADDRESS}"))?;
    match args.get(1) {
        None => println!(
            "{}",
            verb_log_control::varlink_get_log_level_string(&mut vl)?
        ),
        Some(level) => verb_log_control::varlink_set_log_level_string(&mut vl, level)?,
    }
    Ok(0)
}

fn verb_help(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    CLI.command_print_help_name("resolvectl", Some(c.pager_flags))
}

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<Context> = Cli {
    items: &[
        command(resolvconf_compat::COMMAND),
        command(CommandDescription {
            names: &["resolvectl"],
            abstract_: "Send control commands to the network name resolution manager, or \
                resolve domain names, IPv4 and IPv6 addresses, DNS records, and services.",
            man_pages: &["resolvectl(1)"],
            option_namespace: Some("resolvectl"),
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_query,
            "query",
            &["HOSTNAME|ADDRESS…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Resolve domain names, IPv4 and IPv6 addresses",
        ),
        verb(
            verb_service,
            "service",
            &["[[NAME] TYPE] DOMAIN"],
            2,
            4,
            NO_FLAGS,
            "Resolve service (SRV)",
        ),
        verb(
            verb_openpgp,
            "openpgp",
            &["EMAIL@DOMAIN…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Query OpenPGP public key",
        ),
        verb(
            verb_tlsa,
            "tlsa",
            &["DOMAIN[:PORT]…"],
            2,
            VERB_ANY,
            NO_FLAGS,
            "Query TLS public key",
        ),
        verb(
            verb_status,
            "status",
            &["[LINK…]"],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::DEFAULT,
            "Show link and server status",
        ),
        verb_noarg(
            verb_show_statistics,
            "statistics",
            "Show resolver statistics",
        ),
        verb_noarg(
            verb_reset_statistics,
            "reset-statistics",
            "Reset resolver statistics",
        ),
        verb_noarg(
            verb_flush_caches,
            "flush-caches",
            "Flush all local DNS caches",
        ),
        verb_noarg(
            verb_reset_server_features,
            "reset-server-features",
            "Forget learnt DNS server feature levels",
        ),
        verb_noarg(verb_monitor, "monitor", "Monitor DNS queries"),
        verb_noarg(verb_show_cache, "show-cache", "Show cache contents"),
        verb_noarg(
            verb_show_server_state,
            "show-server-state",
            "Show servers state",
        ),
        verb(
            verb_dns,
            "dns",
            &["[LINK [SERVER…]]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Get/set per-interface DNS server address",
        ),
        verb(
            verb_domain,
            "domain",
            &["[LINK [DOMAIN…]]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Get/set per-interface search domain",
        ),
        verb(
            verb_default_route,
            "default-route",
            &["[LINK [BOOL]]"],
            VERB_ANY,
            3,
            NO_FLAGS,
            "Get/set per-interface default route flag",
        ),
        verb(
            verb_llmnr,
            "llmnr",
            &["[LINK [MODE]]"],
            VERB_ANY,
            3,
            NO_FLAGS,
            "Get/set per-interface LLMNR mode",
        ),
        verb(
            verb_mdns,
            "mdns",
            &["[LINK [MODE]]"],
            VERB_ANY,
            3,
            NO_FLAGS,
            "Get/set per-interface MulticastDNS mode",
        ),
        verb(
            verb_dns_over_tls,
            "dnsovertls",
            &["[LINK [MODE]]"],
            VERB_ANY,
            3,
            NO_FLAGS,
            "Get/set per-interface DNS-over-TLS mode",
        ),
        verb(
            verb_dnssec,
            "dnssec",
            &["[LINK [MODE]]"],
            VERB_ANY,
            3,
            NO_FLAGS,
            "Get/set per-interface DNSSEC mode",
        ),
        verb(
            verb_nta,
            "nta",
            &["[LINK [DOMAIN…]]"],
            VERB_ANY,
            VERB_ANY,
            NO_FLAGS,
            "Get/set per-interface DNSSEC NTA",
        ),
        verb(
            verb_revert_link,
            "revert",
            &["LINK"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Revert per-interface configuration",
        ),
        verb(
            verb_log_level,
            "log-level",
            &["[LEVEL]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Get/set logging threshold for systemd-resolved",
        ),
        verb(verb_help, "help", &[], VERB_ANY, VERB_ANY, NO_FLAGS, ""),
        command(CommandDescription {
            names: &["systemd-resolve"],
            abstract_: "This command is deprecated. Use resolvectl.1 instead.",
            man_pages: &["resolvectl(1)"],
            option_namespace: Some("systemd-resolve"),
            ..CommandDescription::EMPTY
        }),
    ],
    options: &OPTIONS,
};

const IPV4: Opt = option_short("4", "", "Resolve IPv4 addresses");
const IPV6: Opt = option_short("6", "", "Resolve IPv6 addresses");
const INTERFACE: Opt = option("i", "interface", "INTERFACE", "Look on interface");
const PROTOCOL: Opt = option("p", "protocol", "PROTO|help", "Look via protocol");
const TYPE: Opt = option("t", "type", "TYPE|help", "Query RR with DNS type");
const CLASS: Opt = option("c", "class", "CLASS|help", "Query RR with DNS class");
const SERVICE_ADDRESS: Opt = option_long(
    "service-address",
    "BOOL",
    "Resolve address for services (default: yes)",
);
const SERVICE_TXT: Opt = option_long(
    "service-txt",
    "BOOL",
    "Resolve TXT records for services (default: yes)",
);
const CNAME: Opt = option_long("cname", "BOOL", "Follow CNAME redirects (default: yes)");
const SEARCH: Opt = option_long(
    "search",
    "BOOL",
    "Use search domains for single-label names (default: yes)",
);
const RAW: Opt =
    option_long("raw", "payload|packet", "Dump the answer as binary data").optional_arg();
const LEGEND: Opt = option_long(
    "legend",
    "BOOL",
    "Print headers and additional info (default: yes)",
);

const COMPAT_OPTIONS: &[Opt] = &[
    option_namespace("systemd-resolve"),
    HELP,
    VERSION,
    IPV4,
    IPV6,
    INTERFACE,
    PROTOCOL,
    TYPE,
    CLASS,
    option_long("service", "", "Resolve service (SRV)"),
    SERVICE_ADDRESS,
    SERVICE_TXT,
    option_long("openpgp", "", "Query OpenPGP public key"),
    option_long("tlsa", "FAMILY", "Query TLS public key").optional_arg(),
    CNAME,
    SEARCH,
    option_long("statistics", "", "Show resolver statistics"),
    option_long("reset-statistics", "", "Reset resolver statistics"),
    option_long("status", "", "Show link and server status"),
    option_long("flush-caches", "", "Flush all local DNS caches"),
    option_long(
        "reset-server-features",
        "",
        "Forget learnt DNS server feature levels",
    ),
    option_long("set-dns", "SERVER", "Set per-interface DNS server address"),
    option_long("set-domain", "DOMAIN", "Set per-interface search domain"),
    option_long("set-llmnr", "MODE", "Set per-interface LLMNR mode"),
    option_long("set-mdns", "MODE", "Set per-interface MulticastDNS mode"),
    option_long(
        "set-dnsovertls",
        "MODE",
        "Set per-interface DNS-over-TLS mode",
    ),
    option_long("set-dnssec", "MODE", "Set per-interface DNSSEC mode"),
    option_long("set-nta", "DOMAIN", "Set per-interface DNSSEC NTA"),
    option_long("revert", "", "Revert per-interface configuration"),
    RAW,
    NO_PAGER,
    LEGEND,
    INTROSPECT_CLI,
];

const NATIVE_OPTIONS: &[Opt] = &[
    option_namespace("resolvectl"),
    HELP,
    VERSION,
    IPV4,
    IPV6,
    INTERFACE,
    PROTOCOL,
    TYPE,
    CLASS,
    SERVICE_ADDRESS,
    SERVICE_TXT,
    CNAME,
    option_long("validate", "BOOL", "Allow DNSSEC validation (default: yes)"),
    option_long(
        "synthesize",
        "BOOL",
        "Allow synthetic response (default: yes)",
    ),
    option_long("cache", "BOOL", "Allow response from cache (default: yes)"),
    option_long(
        "stale-data",
        "BOOL",
        "Allow response from cache with stale data (default: yes)",
    ),
    option_long(
        "relax-single-label",
        "BOOL",
        "Allow single label lookups to go upstream (default: no)",
    ),
    option_long(
        "zone",
        "BOOL",
        "Allow response from locally registered mDNS/LLMNR records (default: yes)",
    ),
    option_long(
        "trust-anchor",
        "BOOL",
        "Allow response from local trust anchor (default: yes)",
    ),
    option_long(
        "network",
        "BOOL",
        "Allow response from network (default: yes)",
    ),
    SEARCH,
    RAW,
    NO_PAGER,
    NO_ASK_PASSWORD,
    LEGEND,
    JSON,
    LOWERCASE_J,
    INTROSPECT_CLI,
];

const N_OPTIONS: usize =
    resolvconf_compat::OPTIONS.len() + COMPAT_OPTIONS.len() + NATIVE_OPTIONS.len();

const OPTIONS: [Opt; N_OPTIONS] = {
    let parts = [resolvconf_compat::OPTIONS, COMPAT_OPTIONS, NATIVE_OPTIONS];
    let mut all = [HELP; N_OPTIONS];
    let (mut n, mut part) = (0, 0);
    while part < parts.len() {
        let mut i = 0;
        while i < parts[part].len() {
            all[n] = parts[part][i];
            n += 1;
            i += 1;
        }
        part += 1;
    }
    all
};

/// False if that was a request for a list, which has been answered.
fn parse_protocol(c: &mut Context, arg: &str) -> Result<bool> {
    c.flags |= match arg {
        "help" => {
            if c.legend {
                println!("Known protocol types:");
            }
            println!("dns\nllmnr\nllmnr-ipv4\nllmnr-ipv6\nmdns\nmdns-ipv4\nmdns-ipv6");
            return Ok(false);
        }
        "dns" => SD_RESOLVED_DNS,
        "llmnr" => SD_RESOLVED_LLMNR,
        "llmnr-ipv4" => SD_RESOLVED_LLMNR_IPV4,
        "llmnr-ipv6" => SD_RESOLVED_LLMNR_IPV6,
        "mdns" => SD_RESOLVED_MDNS,
        "mdns-ipv4" => SD_RESOLVED_MDNS_IPV4,
        "mdns-ipv6" => SD_RESOLVED_MDNS_IPV6,
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown protocol specifier: {arg}"
            ));
        }
    };
    Ok(true)
}

fn help_dns_types(c: &Context) {
    if c.legend {
        println!("Known DNS RR types:");
    }
    for t in (0..DNS_TYPE_MAX).filter_map(dns_type_to_string) {
        println!("{t}");
    }
}

fn help_dns_classes(c: &Context) {
    if c.legend {
        println!("Known DNS RR classes:");
    }
    for t in (0..=DNS_CLASS_ANY).filter_map(dns_class_to_string) {
        println!("{t}");
    }
}

/// The options that both programs have, apart from those about the program itself. False if there is nothing left to do.
fn parse_common_option(c: &mut Context, option: &str, opts: &OptionParser) -> Result<bool> {
    let boolean = || parse_boolean_argument(&format!("--{option}="), Some(opts.arg()));
    let mut set_flag = |flag: u64, b: bool| {
        c.flags = if b { c.flags | flag } else { c.flags & !flag };
    };
    match option {
        "4" => c.family = libc::AF_INET,
        "6" => c.family = libc::AF_INET6,
        "interface" => {
            c.ifname_mangle(opts.arg())?;
        }
        "protocol" => return parse_protocol(c, opts.arg()),
        "type" => {
            if opts.arg() == "help" {
                help_dns_types(c);
                return Ok(false);
            }
            c.type_ = dns_type_from_string(opts.arg()).ok_or_else(|| {
                log_error_errno!(
                    Errno::EINVAL,
                    "Failed to parse RR record type {}",
                    opts.arg()
                )
            })?;
        }
        "class" => {
            if opts.arg() == "help" {
                help_dns_classes(c);
                return Ok(false);
            }
            c.class = dns_class_from_string(opts.arg()).ok_or_else(|| {
                log_error_errno!(
                    Errno::EINVAL,
                    "Failed to parse RR record class {}",
                    opts.arg()
                )
            })?;
        }
        "service-address" => set_flag(SD_RESOLVED_NO_ADDRESS, !boolean()?),
        "service-txt" => {
            set_flag(SD_RESOLVED_NO_TXT, !boolean()?);
            c.service_txt_set = true;
        }
        "cname" => set_flag(SD_RESOLVED_NO_CNAME, !boolean()?),
        "validate" => set_flag(SD_RESOLVED_NO_VALIDATE, !boolean()?),
        "synthesize" => set_flag(SD_RESOLVED_NO_SYNTHESIZE, !boolean()?),
        "cache" => set_flag(SD_RESOLVED_NO_CACHE, !boolean()?),
        "stale-data" => set_flag(SD_RESOLVED_NO_STALE, !boolean()?),
        "relax-single-label" => set_flag(SD_RESOLVED_RELAX_SINGLE_LABEL, boolean()?),
        "zone" => set_flag(SD_RESOLVED_NO_ZONE, !boolean()?),
        "trust-anchor" => set_flag(SD_RESOLVED_NO_TRUST_ANCHOR, !boolean()?),
        "network" => set_flag(SD_RESOLVED_NO_NETWORK, !boolean()?),
        "search" => set_flag(SD_RESOLVED_NO_SEARCH, !boolean()?),
        "raw" => {
            if on_tty() {
                return Err(log_error_synthetic!(
                    Errno::ENOTTY,
                    "Refusing to write binary data to tty."
                ));
            }
            c.raw = match opts.optional_arg() {
                None | Some("payload") => RawType::Payload,
                Some("packet") => RawType::Packet,
                Some(arg) => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Unknown --raw specifier \"{arg}\"."
                    ));
                }
            };
            c.legend = false;
        }
        "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
        "legend" => c.legend = boolean()?,
        "introspect-cli" => return CLI.introspect_cli(c.json_format_flags).map(|_| false),
        #[expect(
            clippy::unreachable,
            reason = "the parser returns only options of our tables, and all of these are above or in the callers"
        )]
        _ => unreachable!(),
    }
    Ok(true)
}

fn check_class(c: &mut Context) -> Result {
    if c.type_ == 0 && c.class != 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--class= may only be used in conjunction with --type=."
        ));
    }
    if c.type_ != 0 && c.class == 0 {
        c.class = DNS_CLASS_IN;
    }
    Ok(())
}

/// The positional arguments, None if there is nothing left to do.
fn compat_parse_argv(argv: Vec<OsString>, c: &mut Context) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv).namespace("systemd-resolve");
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => {
                println!("systemd-resolve is deprecated. Call resolvectl instead.");
                return Ok(None);
            }
            "version" => {
                version();
                return Ok(None);
            }
            "service" => c.mode = ExecutionMode::ResolveService,
            "openpgp" => c.mode = ExecutionMode::ResolveOpenpgp,
            "tlsa" => {
                c.mode = ExecutionMode::ResolveTlsa;
                c.service_family = opts.optional_arg().map(str::to_owned);
                if let Some(family) = c.service_family.as_deref()
                    && !service_family_is_valid(family)
                {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Unknown service family \"{family}\"."
                    ));
                }
            }
            "statistics" => c.mode = ExecutionMode::Statistics,
            "reset-statistics" => c.mode = ExecutionMode::ResetStatistics,
            "status" => c.mode = ExecutionMode::Status,
            "flush-caches" => c.mode = ExecutionMode::FlushCaches,
            "reset-server-features" => c.mode = ExecutionMode::ResetServerFeatures,
            "revert" => c.mode = ExecutionMode::RevertLink,
            _ if option.starts_with("set-") => {
                let arg = opts.arg().to_owned();
                match option {
                    "set-dns" => c.set_dns.push(arg),
                    "set-domain" => c.set_domain.push(arg),
                    "set-llmnr" => c.set_llmnr = Some(arg),
                    "set-mdns" => c.set_mdns = Some(arg),
                    "set-dnsovertls" => c.set_dns_over_tls = Some(arg),
                    "set-dnssec" => c.set_dnssec = Some(arg),
                    "set-nta" => c.set_nta.push(arg),
                    #[expect(
                        clippy::unreachable,
                        reason = "the table has no other options that begin with set-"
                    )]
                    _ => unreachable!(),
                }
                c.mode = ExecutionMode::SetLink;
            }
            _ => {
                if !parse_common_option(c, option, &opts)? {
                    return Ok(None);
                }
                if option == "type" {
                    c.mode = ExecutionMode::ResolveRecord;
                }
            }
        }
    }

    if c.type_ != 0 && c.mode == ExecutionMode::ResolveService {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--service and --type= may not be combined."
        ));
    }
    check_class(c)?;
    if matches!(c.mode, ExecutionMode::SetLink | ExecutionMode::RevertLink) && c.ifindex <= 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--set-dns=, --set-domain=, --set-llmnr=, --set-mdns=, --set-dnsovertls=, --set-dnssec=, --set-nta= and --revert require --interface=."
        ));
    }
    Ok(Some(opts.args()))
}

/// As [`compat_parse_argv`].
fn native_parse_argv(argv: Vec<OsString>, c: &mut Context) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv).namespace("resolvectl");
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => {
                CLI.command_print_help_name("resolvectl", Some(c.pager_flags))?;
                return Ok(None);
            }
            "version" => {
                version();
                return Ok(None);
            }
            "no-ask-password" => c.ask_password = false,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => c.json_format_flags = flags,
                None => return Ok(None),
            },
            "j" => c.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            _ => {
                if !parse_common_option(c, option, &opts)? {
                    return Ok(None);
                }
            }
        }
    }

    if c.raw != RawType::None && c.json_format_flags.enabled() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--raw and --json= may not be combined."
        ));
    }
    check_class(c)?;
    Ok(Some(opts.args()))
}

fn translate(
    c: &mut Context,
    verb: &str,
    single_arg: Option<&str>,
    args: &[String],
) -> Result<i32> {
    let mut fake = vec![verb.to_owned()];
    fake.extend(single_arg.map(str::to_owned));
    fake.extend_from_slice(args);
    CLI.dispatch_verb(&fake, c)
}

fn compat_main(c: &mut Context, args: &[String]) -> Result<i32> {
    use ExecutionMode as M;
    let ifname = c.ifname.clone();
    let ifname = ifname.as_deref();
    match c.mode {
        M::ResolveHost | M::ResolveRecord => translate(c, "query", None, args),
        M::ResolveService => translate(c, "service", None, args),
        M::ResolveOpenpgp => translate(c, "openpgp", None, args),
        M::ResolveTlsa => {
            let family = c.service_family.clone();
            translate(c, "tlsa", family.as_deref(), args)
        }
        M::Statistics => translate(c, "statistics", None, &[]),
        M::ResetStatistics => translate(c, "reset-statistics", None, &[]),
        M::FlushCaches => translate(c, "flush-caches", None, &[]),
        M::ResetServerFeatures => translate(c, "reset-server-features", None, &[]),
        M::Status => translate(c, "status", None, args),
        M::SetLink => {
            let one = |value: &Option<String>| value.iter().cloned().collect::<Vec<_>>();
            let no = c.disable_default_route.then(|| "no".to_owned());
            for (verb, args) in [
                ("default-route", one(&no)),
                ("dns", c.set_dns.clone()),
                ("domain", c.set_domain.clone()),
                ("nta", c.set_nta.clone()),
                ("llmnr", one(&c.set_llmnr)),
                ("mdns", one(&c.set_mdns)),
                ("dnsovertls", one(&c.set_dns_over_tls)),
                ("dnssec", one(&c.set_dnssec)),
            ] {
                if !args.is_empty() {
                    translate(c, verb, ifname, &args)?;
                }
            }
            Ok(0)
        }
        M::RevertLink => translate(c, "revert", ifname, &[]),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut c = Context::default();
    let progname = invoked_as();
    if progname.contains("resolvconf") {
        if !resolvconf_compat::resolvconf_parse_argv(argv, &mut c)? {
            return Ok(0);
        }
        return compat_main(&mut c, &[]);
    }
    if progname.contains("systemd-resolve") {
        return match compat_parse_argv(argv, &mut c)? {
            Some(args) => compat_main(&mut c, &args),
            None => Ok(0),
        };
    }
    match native_parse_argv(argv, &mut c)? {
        Some(args) => CLI.dispatch_verb(&args, &mut c),
        None => Ok(0),
    }
}

fn main() -> ExitCode {
    main_function(run)
}
