//! `networkctl dhcp-lease`: shows the header and the options of a message.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr};

use sd_basic::ansi_color::{ansi_add_underline, ansi_highlight, ansi_normal};
use sd_basic::escape::cescape;
use sd_basic::ether_addr_util::hw_addr_to_string;
use sd_basic::in_addr_util::in_addr_prefix_to_string;
use sd_basic::parse_util::safe_atou8;
use sd_basic::{Errno, Result, log_error_errno, string_table};
use sd_net_shared::arphrd_util::arphrd_to_name;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;

use crate::dhcp_message::DhcpMessage;
use crate::dhcp_protocol::*;
use crate::iovec_util::iovec_split;
use crate::sd_dns_resolver::dns_resolvers_to_dot_strv;
use crate::tlv_util::{Tlv, TlvFlags};

bitflags::bitflags! {
    /// `DumpDHCPMessageFlag`
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct DumpDhcpMessageFlags: u32 {
        const LEGEND = 1 << 0;
        const FULL = 1 << 1;
    }
}

fn to_hex(data: &[u8]) -> String {
    data.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn new_table(headers: &[&str], sort: &[usize], flags: DumpDhcpMessageFlags) -> Table {
    let mut table = Table::new(headers);
    apply_flags(&mut table, flags);
    table.set_sort(sort);
    // The columns to sort by are numbers.
    for column in sort {
        table.set_align_percent(*column, 100);
    }
    table
}

fn apply_flags(table: &mut Table, flags: DumpDhcpMessageFlags) {
    table.set_header(flags.contains(DumpDhcpMessageFlags::LEGEND));
    if flags.contains(DumpDhcpMessageFlags::FULL) {
        table.set_width(0);
    }
}

fn append_table(
    out: &mut String,
    title: &str,
    table: &Table,
    flags: DumpDhcpMessageFlags,
) -> Result {
    if flags.contains(DumpDhcpMessageFlags::LEGEND) {
        *out += &format!(
            "{}{}{title}:{}\n",
            ansi_highlight(),
            ansi_add_underline(),
            ansi_normal()
        );
    }
    *out += &table
        .format_to_string()
        .map_err(|e| log_error_errno!(e, "Failed to print table"))?;
    Ok(())
}

fn read_sub_tlv(message: &DhcpMessage, code: u8, tlv_flags: TlvFlags) -> Result<Tlv> {
    message
        .get_option_sub_tlv(code, tlv_flags)
        .map_err(|e| log_error_errno!(e, "Failed to read DHCP option {code}"))
}

fn dump_vendor_specific_information(
    out: &mut String,
    message: &DhcpMessage,
    flags: DumpDhcpMessageFlags,
) -> Result {
    let mut table = new_table(&["code", "data"], &[0], flags);
    let tlv = read_sub_tlv(
        message,
        SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION,
        TlvFlags::DHCP4_SUBOPTION,
    )?;
    for (tag, entries) in tlv.iter() {
        for data in entries {
            table.add_many([Cell::uint(tag), Cell::string(to_hex(data))]);
        }
    }
    out.push('\n');
    append_table(out, "Vendor-Specific Information", &table, flags)
}

fn dump_vendor_identifying_vendor_class(
    out: &mut String,
    message: &DhcpMessage,
    flags: DumpDhcpMessageFlags,
) -> Result {
    let mut table = new_table(&["enterprise-number", "data"], &[0], flags);
    let code = SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_CLASS;
    let tlv = read_sub_tlv(message, code, TlvFlags::DHCP4_VENDOR_IDENTIFYING_OPTION)?;
    for (enterprise_number, entries) in tlv.iter() {
        let classes = iovec_split(&entries.concat(), 1).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to parse vendor class of enterprise number {enterprise_number}"
            )
        })?;
        table.add_many([
            Cell::uint(enterprise_number),
            Cell::strv(classes.iter().map(cescape)),
        ]);
    }
    out.push('\n');
    append_table(out, "Vendor-Identifying Vendor Class", &table, flags)
}

fn dump_vendor_identifying_vendor_specific_information(
    out: &mut String,
    message: &DhcpMessage,
    flags: DumpDhcpMessageFlags,
) -> Result {
    let mut table = new_table(&["enterprise-number", "code", "data"], &[0, 1], flags);
    let code = SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_SPECIFIC_INFORMATION;
    let tlv = read_sub_tlv(message, code, TlvFlags::DHCP4_VENDOR_IDENTIFYING_OPTION)?;
    for (enterprise_number, entries) in tlv.iter() {
        let mut sub_tlv = Tlv::new(TlvFlags::DHCP4_SUBOPTION);
        sub_tlv.parse(&entries.concat()).map_err(|e| {
            log_error_errno!(e, "Failed to parse vendor specific information of enterprise number {enterprise_number}")
        })?;
        for (code, entries) in sub_tlv.iter() {
            for data in entries {
                table.add_many([
                    Cell::uint(enterprise_number),
                    Cell::uint(code),
                    Cell::string(to_hex(data)),
                ]);
            }
        }
    }
    out.push('\n');
    append_table(
        out,
        "Vendor-Identifying Vendor-Specific Information",
        &table,
        flags,
    )
}

string_table! {
    /// How to show an option, as a user can ask for it.
    enum DhcpOptionType {
        Auto = "auto",
        Hex = "hex",
        Flag = "flag",
        Bool = "bool",
        Uint8 = "uint8",
        Uint16 = "uint16",
        Time = "time",
        String = "string",
        Address = "address",
    }
}

/// How to show an option if the user has not said it.
enum Automatic {
    As(DhcpOptionType),
    Sip,
    Fqdn,
    Route,
    LengthPrefixedData,
    SearchDomains,
    Dnr,
    Sixrd,
    /// In a table of its own.
    Tbd,
}

fn dhcp_option_type_from_code(code: u8) -> Automatic {
    use Automatic::*;
    use DhcpOptionType::*;
    match code {
        SD_DHCP_OPTION_SUBNET_MASK
        | SD_DHCP_OPTION_ROUTER
        | SD_DHCP_OPTION_TIME_SERVER
        | SD_DHCP_OPTION_NAME_SERVER
        | SD_DHCP_OPTION_DOMAIN_NAME_SERVER
        | SD_DHCP_OPTION_LOG_SERVER
        | SD_DHCP_OPTION_QUOTES_SERVER
        | SD_DHCP_OPTION_LPR_SERVER
        | SD_DHCP_OPTION_IMPRESS_SERVER
        | SD_DHCP_OPTION_RLP_SERVER
        | SD_DHCP_OPTION_SWAP_SERVER
        | SD_DHCP_OPTION_BROADCAST
        | SD_DHCP_OPTION_ROUTER_REQUEST
        | SD_DHCP_OPTION_NIS_SERVER
        | SD_DHCP_OPTION_NTP_SERVER
        | SD_DHCP_OPTION_NETBIOS_NAME_SERVER
        | SD_DHCP_OPTION_NETBIOS_DIST_SERVER
        | SD_DHCP_OPTION_X_WINDOW_FONT
        | SD_DHCP_OPTION_X_WINDOW_MANAGER
        | SD_DHCP_OPTION_REQUESTED_IP_ADDRESS
        | SD_DHCP_OPTION_SERVER_IDENTIFIER
        | SD_DHCP_OPTION_NIS_SERVER_ADDR
        | SD_DHCP_OPTION_HOME_AGENT_ADDRESS
        | SD_DHCP_OPTION_SMTP_SERVER
        | SD_DHCP_OPTION_POP3_SERVER
        | SD_DHCP_OPTION_NNTP_SERVER
        | SD_DHCP_OPTION_WWW_SERVER
        | SD_DHCP_OPTION_FINGER_SERVER
        | SD_DHCP_OPTION_IRC_SERVER
        | SD_DHCP_OPTION_STREETTALK_SERVER
        | SD_DHCP_OPTION_STDA_SERVER => As(Address),
        SD_DHCP_OPTION_HOST_NAME
        | SD_DHCP_OPTION_MERIT_DUMP_FILE
        | SD_DHCP_OPTION_DOMAIN_NAME
        | SD_DHCP_OPTION_ROOT_PATH
        | SD_DHCP_OPTION_EXTENSION_FILE
        | SD_DHCP_OPTION_NIS_DOMAIN
        | SD_DHCP_OPTION_NETBIOS_SCOPE
        | SD_DHCP_OPTION_ERROR_MESSAGE
        | SD_DHCP_OPTION_VENDOR_CLASS_IDENTIFIER
        | SD_DHCP_OPTION_NETWARE_IP_DOMAIN
        | SD_DHCP_OPTION_NIS_DOMAIN_NAME
        | SD_DHCP_OPTION_BOOT_SERVER_NAME
        | SD_DHCP_OPTION_BOOT_FILENAME
        | SD_DHCP_OPTION_POSIX_TIMEZONE
        | SD_DHCP_OPTION_TZDB_TIMEZONE
        | SD_DHCP_OPTION_DHCP_CAPTIVE_PORTAL
        | SD_DHCP_OPTION_MUD_URL => As(String),
        SD_DHCP_OPTION_BOOT_FILE_SIZE
        | SD_DHCP_OPTION_MAX_DATAGRAM_ASSEMBLY
        | SD_DHCP_OPTION_MTU_INTERFACE
        | SD_DHCP_OPTION_MAXIMUM_MESSAGE_SIZE => As(Uint16),
        SD_DHCP_OPTION_FORWARD
        | SD_DHCP_OPTION_SOURCE_ROUTE
        | SD_DHCP_OPTION_MTU_SUBNET
        | SD_DHCP_OPTION_MASK_DISCOVERY
        | SD_DHCP_OPTION_MASK_SUPPLIER
        | SD_DHCP_OPTION_ROUTER_DISCOVERY
        | SD_DHCP_OPTION_TRAILERS
        | SD_DHCP_OPTION_ETHERNET
        | SD_DHCP_OPTION_KEEPALIVE_DATA => As(Bool),
        SD_DHCP_OPTION_DEFAULT_IP_TTL
        | SD_DHCP_OPTION_DEFAULT_TCP_TTL
        | SD_DHCP_OPTION_NETBIOS_NODE_TYPE
        | SD_DHCP_OPTION_OVERLOAD
        | SD_DHCP_OPTION_MESSAGE_TYPE => As(Uint8),
        SD_DHCP_OPTION_MTU_TIMEOUT
        | SD_DHCP_OPTION_ARP_TIMEOUT
        | SD_DHCP_OPTION_KEEPALIVE_TIME
        | SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME
        | SD_DHCP_OPTION_RENEWAL_TIME
        | SD_DHCP_OPTION_REBINDING_TIME
        | SD_DHCP_OPTION_IPV6_ONLY_PREFERRED => As(Time),
        SD_DHCP_OPTION_RAPID_COMMIT => As(Flag),
        SD_DHCP_OPTION_STATIC_ROUTE
        | SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE
        | SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE => Route,
        SD_DHCP_OPTION_USER_CLASS => LengthPrefixedData,
        SD_DHCP_OPTION_FQDN => Fqdn,
        SD_DHCP_OPTION_DOMAIN_SEARCH => SearchDomains,
        SD_DHCP_OPTION_SIP_SERVER => Sip,
        SD_DHCP_OPTION_V4_DNR => Dnr,
        SD_DHCP_OPTION_6RD => Sixrd,
        SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION
        | SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_CLASS
        | SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_SPECIFIC_INFORMATION => Tbd,
        _ => As(Hex),
    }
}

fn addresses(addrs: &[Ipv4Addr]) -> impl Iterator<Item = String> {
    addrs.iter().map(ToString::to_string)
}

/// The value of an option as that type.
fn option_as(message: &DhcpMessage, code: u8, option_type: DhcpOptionType) -> Result<Cell> {
    Ok(match option_type {
        DhcpOptionType::Auto | DhcpOptionType::Hex => {
            Cell::string(to_hex(&message.get_option_alloc(code)?))
        }
        DhcpOptionType::Flag => {
            message.get_option_flag(code)?;
            Cell::boolean(true)
        }
        DhcpOptionType::Bool => Cell::boolean(message.get_option_u8(code)? != 0),
        DhcpOptionType::Uint8 => Cell::uint(message.get_option_u8(code)?),
        DhcpOptionType::Uint16 => Cell::uint(message.get_option_u16(code)?),
        DhcpOptionType::Time => Cell::new(CellData::Timespan(message.get_option_sec(code, true)?)),
        DhcpOptionType::String => Cell::string(message.get_option_string(code)?),
        DhcpOptionType::Address => Cell::strv(addresses(&message.get_option_addresses(code)?)),
    })
}

/// The value of an option as fits its code.
fn option_automatic(message: &DhcpMessage, code: u8) -> Result<Cell> {
    Ok(match dhcp_option_type_from_code(code) {
        Automatic::As(option_type) => option_as(message, code, option_type)?,
        Automatic::Sip => match message.get_option_domains(code) {
            Ok(domains) => Cell::strv(domains),
            Err(_) => option_as(message, code, DhcpOptionType::Address)?,
        },
        Automatic::Fqdn => {
            let (flags, fqdn) = message.get_option_fqdn()?;
            Cell::string(format!("flags: 0x{flags:x}, fqdn: {fqdn}"))
        }
        Automatic::Route => {
            let routes = message.get_option_routes(code)?;
            Cell::strv(routes.iter().map(|r| {
                let destination =
                    in_addr_prefix_to_string(IpAddr::V4(r.dst_addr), r.dst_prefixlen.into());
                format!("{destination} via {}", r.gw_addr)
            }))
        }
        Automatic::LengthPrefixedData => Cell::strv(
            message
                .get_option_length_prefixed_data(code, 1)?
                .iter()
                .map(cescape),
        ),
        Automatic::SearchDomains => Cell::strv(message.get_option_domains(code)?),
        Automatic::Dnr => Cell::strv(dns_resolvers_to_dot_strv(&message.get_option_dnr()?)),
        Automatic::Sixrd => {
            let sixrd = message.get_option_6rd()?;
            Cell::string(format!(
                "ipv4masklen: {}, prefix: {}, br_addresses: {}",
                sixrd.ipv4masklen,
                in_addr_prefix_to_string(IpAddr::V6(sixrd.prefix), sixrd.prefixlen.into()),
                addresses(&sixrd.br_addresses)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
        Automatic::Tbd => Cell::string("See below."),
    })
}

fn dump_dhcp_option_one(
    table: &mut Table,
    message: &DhcpMessage,
    code: u8,
    option_type: DhcpOptionType,
) -> Result {
    let read_as = |t| option_as(message, code, t);
    let cell = match option_type {
        DhcpOptionType::Auto if !message.has_option(code) => {
            return Err(match dhcp_option_type_from_code(code) {
                Automatic::Tbd => log_error_synthetic!(
                    Errno::ENODATA,
                    "The DHCP message does not have option {code}."
                ),
                _ => log_error_errno!(Errno::ENODATA, "Failed to read DHCP option {code}"),
            });
        }
        DhcpOptionType::Auto => option_automatic(message, code)
            .or_else(|_| read_as(DhcpOptionType::Hex))
            .map_err(|e| log_error_errno!(e, "Failed to read DHCP option {code}"))?,
        DhcpOptionType::Hex => read_as(option_type)
            .map_err(|e| log_error_errno!(e, "Failed to read DHCP option {code}"))?,
        DhcpOptionType::Flag => read_as(option_type)
            .map_err(|e| log_error_errno!(e, "Failed to dump DHCP option {code} as flag"))?,
        DhcpOptionType::Bool => read_as(option_type)
            .map_err(|e| log_error_errno!(e, "Failed to read option {code} as boolean"))?,
        _ => read_as(option_type)
            .map_err(|e| log_error_errno!(e, "Failed to read option {code} as {option_type}"))?,
    };
    table.add_many([
        Cell::uint(code),
        Cell::opt_string(dhcp_option_code_to_string(code)),
        cell,
    ]);
    Ok(())
}

/// `CODE[:TYPE]`
fn parse_arg(arg: &str) -> Result<(u8, DhcpOptionType)> {
    let (code_str, type_str) = arg
        .split_once(':')
        .map_or((arg, None), |(code, t)| (code, Some(t)));
    let code = safe_atou8(code_str)
        .map_err(|e| log_error_errno!(e, "Failed to parse option code number '{code_str}'"))?;
    if matches!(code, SD_DHCP_OPTION_PAD | SD_DHCP_OPTION_END) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid option code number: {code}"
        ));
    }
    let option_type = match type_str {
        None => DhcpOptionType::Auto,
        Some(s) => DhcpOptionType::from_string(s)
            .ok_or_else(|| log_error_errno!(Errno::EINVAL, "Failed to parse option type '{s}'"))?,
    };
    Ok((code, option_type))
}

fn dump_dhcp_options(
    out: &mut String,
    message: &DhcpMessage,
    args: &[impl AsRef<str>],
    flags: DumpDhcpMessageFlags,
) -> Result {
    let mut table = new_table(&["code", "name", "data"], &[0], flags);
    let mut automatic = Vec::new();
    let mut dump_one = |code, option_type| {
        if option_type == DhcpOptionType::Auto {
            automatic.push(code);
        }
        dump_dhcp_option_one(&mut table, message, code, option_type)
    };
    if args.is_empty() {
        for (tag, _) in message.options.iter() {
            dump_one(tag as u8, DhcpOptionType::Auto)?;
        }
    } else {
        for arg in args {
            let (code, option_type) = parse_arg(arg.as_ref())?;
            dump_one(code, option_type)?;
        }
    }
    append_table(out, "Options", &table, flags)?;

    if automatic.contains(&SD_DHCP_OPTION_VENDOR_SPECIFIC_INFORMATION) {
        dump_vendor_specific_information(out, message, flags)?;
    }
    if automatic.contains(&SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_CLASS) {
        dump_vendor_identifying_vendor_class(out, message, flags)?;
    }
    if automatic.contains(&SD_DHCP_OPTION_VENDOR_IDENTIFYING_VENDOR_SPECIFIC_INFORMATION) {
        dump_vendor_identifying_vendor_specific_information(out, message, flags)?;
    }
    Ok(())
}

fn dump_dhcp_header(
    out: &mut String,
    message: &DhcpMessage,
    flags: DumpDhcpMessageFlags,
) -> Result {
    let mut table = Table::new_vertical();
    apply_flags(&mut table, flags);

    let header = &message.header;
    let hw_addr = message
        .get_hw_addr()
        .map_err(|e| log_error_errno!(e, "Failed to get hardware address from DHCP message"))?;
    let address = |a: Ipv4Addr| Cell::new(CellData::InAddr(IpAddr::V4(a)));
    table.add_many([
        Cell::field("Hardware Type"),
        Cell::opt_string(arphrd_to_name(header.htype.into())),
        Cell::field("Hardware Address"),
        Cell::string(hw_addr_to_string(&hw_addr)),
        Cell::field("Client Address"),
        address(header.yiaddr),
    ]);
    for (name, a) in [
        ("Server Address", header.siaddr),
        ("Relay Agent Address", header.giaddr),
    ] {
        if !a.is_unspecified() {
            table.add_many([Cell::field(name), address(a)]);
        }
    }

    let overload = message
        .get_option_u8(SD_DHCP_OPTION_OVERLOAD)
        .unwrap_or(DHCP_OVERLOAD_NONE);
    for (flag, name, field) in [
        (DHCP_OVERLOAD_SNAME, "Server Host Name", &header.sname[..]),
        (DHCP_OVERLOAD_FILE, "Boot File Name", &header.file[..]),
    ] {
        let s = field.split(|b| *b == 0).next().unwrap_or_default();
        if overload & flag == 0 && !s.is_empty() {
            table.add_many([
                Cell::field(name),
                Cell::string(std::string::String::from_utf8_lossy(s)),
            ]);
        }
    }
    append_table(out, "Header", &table, flags)
}

/// What [`dump_dhcp_message`] prints. If this fails, `out` has what comes before the error, which is logged.
fn dump(
    out: &mut String,
    message: &DhcpMessage,
    args: &[impl AsRef<str>],
    flags: DumpDhcpMessageFlags,
) -> Result {
    if args.is_empty() {
        dump_dhcp_header(out, message, flags)?;
        out.push('\n');
    }
    dump_dhcp_options(out, message, args, flags)
}

/// Prints everything, or only the options that `args` name. Errors are logged.
pub fn dump_dhcp_message(
    message: &DhcpMessage,
    args: &[impl AsRef<str>],
    flags: DumpDhcpMessageFlags,
) -> Result {
    let mut out = String::new();
    let r = dump(&mut out, message, args, flags);
    let mut stdout = sd_basic::stdio::stdout();
    stdout
        .write_all(out.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| log_error_errno!(sd_basic::errno::errno_of(&e), "Failed to print table"))?;
    r
}

#[cfg(test)]
pub fn dump_to_string(message: &DhcpMessage, args: &[&str]) -> Result<String> {
    let mut out = String::new();
    dump(&mut out, message, args, DumpDhcpMessageFlags::all())?;
    Ok(out)
}
