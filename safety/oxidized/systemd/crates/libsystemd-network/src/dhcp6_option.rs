//! The options of DHCPv6 messages: a code, a length, and the data.

use std::collections::VecDeque;
use std::net::Ipv6Addr;
use std::rc::Rc;

use sd_basic::escape::cescape;
use sd_basic::string_util::{MakeCStringMode, make_cstring, strextend_with_separator};
use sd_basic::time::{USEC_PER_SEC, Usec, format_timespan};
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp6_protocol::*;
use crate::dns_domain::*;
use crate::network_common::u32_sec_to_usec;
use crate::sd_dhcp_duid::SYSTEMD_PEN;
use crate::sd_dhcp6_client::{
    Dhcp6Client, log_dhcp6_client, log_dhcp6_client_errno, log_dhcp6_client_synthetic,
};
use crate::sd_dhcp6_protocol::*;

/// Code and length.
pub const DHCP6_OPTION_HEADER_SIZE: usize = 4;

/// `sd_dhcp6_option`. The enterprise identifier is only of interest for the options of vendors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dhcp6Option {
    pub enterprise_identifier: u32,
    pub option: u16,
    pub data: Vec<u8>,
}

impl Dhcp6Option {
    pub fn new(option: u16, data: &[u8], enterprise_identifier: u32) -> Rc<Self> {
        Rc::new(Self {
            enterprise_identifier,
            option,
            data: data.to_vec(),
        })
    }
}

/// `DHCP6Address`: an address, or a prefix with its length, which is 0 for an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dhcp6Address {
    pub address: Ipv6Addr,
    pub prefixlen: u8,
    pub lifetime_preferred: Usec,
    pub lifetime_valid: Usec,
}

/// `DHCP6IA`: an identity association, which is what a server assigns addresses or prefixes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dhcp6Ia {
    /// `SD_DHCP6_OPTION_IA_NA`, `_TA` or `_PD`.
    pub ia_type: u16,
    pub id: u32,
    pub lifetime_t1: Usec,
    pub lifetime_t2: Usec,
    /// The last one in the message comes first.
    pub addresses: VecDeque<Dhcp6Address>,
}

impl Dhcp6Ia {
    pub fn new(ia_type: u16) -> Self {
        Self {
            ia_type,
            id: 0,
            lifetime_t1: 0,
            lifetime_t2: 0,
            addresses: VecDeque::new(),
        }
    }
}

/// Whether a client may ask for the option, according to the registry of IANA. Some are asked for whenever they make
/// sense, and are not up to the user.
pub fn dhcp6_option_can_request(option: u16) -> bool {
    matches!(
        option,
        SD_DHCP6_OPTION_VENDOR_OPTS
            | SD_DHCP6_OPTION_SIP_SERVER_DOMAIN_NAME
            | SD_DHCP6_OPTION_SIP_SERVER_ADDRESS
            | SD_DHCP6_OPTION_DNS_SERVER
            | SD_DHCP6_OPTION_DOMAIN
            | SD_DHCP6_OPTION_NIS_SERVER
            | SD_DHCP6_OPTION_NISP_SERVER
            | SD_DHCP6_OPTION_NIS_DOMAIN_NAME
            | SD_DHCP6_OPTION_NISP_DOMAIN_NAME
            | SD_DHCP6_OPTION_SNTP_SERVER
            | SD_DHCP6_OPTION_BCMCS_SERVER_D
            | SD_DHCP6_OPTION_BCMCS_SERVER_A
            | SD_DHCP6_OPTION_GEOCONF_CIVIC
            | SD_DHCP6_OPTION_CLIENT_FQDN
            | SD_DHCP6_OPTION_PANA_AGENT
            | SD_DHCP6_OPTION_POSIX_TIMEZONE
            | SD_DHCP6_OPTION_TZDB_TIMEZONE
            | SD_DHCP6_OPTION_MIP6_HNIDF
            | SD_DHCP6_OPTION_MIP6_VDINF
            | SD_DHCP6_OPTION_V6_LOST
            | SD_DHCP6_OPTION_CAPWAP_AC_V6
            | SD_DHCP6_OPTION_IPV6_ADDRESS_MOS
            | SD_DHCP6_OPTION_IPV6_FQDN_MOS
            | SD_DHCP6_OPTION_NTP_SERVER
            | SD_DHCP6_OPTION_V6_ACCESS_DOMAIN
            | SD_DHCP6_OPTION_SIP_UA_CS_LIST
            | SD_DHCP6_OPTION_BOOTFILE_URL
            | SD_DHCP6_OPTION_BOOTFILE_PARAM
            | SD_DHCP6_OPTION_NII
            | SD_DHCP6_OPTION_GEOLOCATION
            | SD_DHCP6_OPTION_AFTR_NAME
            | SD_DHCP6_OPTION_ERP_LOCAL_DOMAIN_NAME
            | SD_DHCP6_OPTION_PD_EXCLUDE
            | SD_DHCP6_OPTION_MIP6_IDINF
            | SD_DHCP6_OPTION_MIP6_UDINF
            | SD_DHCP6_OPTION_MIP6_HNP
            | SD_DHCP6_OPTION_MIP6_HAA
            | SD_DHCP6_OPTION_MIP6_HAF
            | SD_DHCP6_OPTION_RDNSS_SELECTION
            | SD_DHCP6_OPTION_KRB_PRINCIPAL_NAME
            | SD_DHCP6_OPTION_KRB_REALM_NAME
            | SD_DHCP6_OPTION_KRB_DEFAULT_REALM_NAME
            | SD_DHCP6_OPTION_KRB_KDC
            | SD_DHCP6_OPTION_ADDRSEL
            | SD_DHCP6_OPTION_ADDRSEL_TABLE
            | SD_DHCP6_OPTION_V6_PCP_SERVER
            | SD_DHCP6_OPTION_DHCP4_O_DHCP6_SERVER
            | SD_DHCP6_OPTION_S46_BR
            | SD_DHCP6_OPTION_S46_CONT_MAPE
            | SD_DHCP6_OPTION_S46_CONT_MAPT
            | SD_DHCP6_OPTION_S46_CONT_LW
            | SD_DHCP6_OPTION_4RD
            | SD_DHCP6_OPTION_4RD_MAP_RULE
            | SD_DHCP6_OPTION_4RD_NON_MAP_RULE
            | SD_DHCP6_OPTION_CAPTIVE_PORTAL
            | SD_DHCP6_OPTION_MPL_PARAMETERS
            | SD_DHCP6_OPTION_S46_PRIORITY
            | SD_DHCP6_OPTION_V6_PREFIX64
            | SD_DHCP6_OPTION_V6_SZTP_REDIRECT
            | SD_DHCP6_OPTION_S46_BIND_IPV6_PREFIX
            | SD_DHCP6_OPTION_V6_DOTS_RI
            | SD_DHCP6_OPTION_V6_DOTS_ADDRESS
            | SD_DHCP6_OPTION_IPV6_ADDRESS_ANDSF
            | SD_DHCP6_OPTION_V6_DNR
            | SD_DHCP6_OPTION_REGISTERED_DOMAIN
            | SD_DHCP6_OPTION_FORWARD_DIST_MANAGER
            | SD_DHCP6_OPTION_REVERSE_DIST_MANAGER
            | SD_DHCP6_OPTION_ADDR_REG_ENABLE
    )
}

pub fn dhcp6_option_append(buf: &mut Vec<u8>, code: u16, optval: &[u8]) -> Result {
    let len = u16::try_from(optval.len()).ok().ok_or(Errno::ENOBUFS)?;
    buf.extend(code.to_be_bytes());
    buf.extend(len.to_be_bytes());
    buf.extend(optval);
    Ok(())
}

pub fn dhcp6_option_append_vendor_option(
    buf: &mut Vec<u8>,
    vendor_options: &[Rc<Dhcp6Option>],
) -> Result {
    for o in vendor_options {
        let mut p = o.enterprise_identifier.to_be_bytes().to_vec();
        dhcp6_option_append(&mut p, o.option, &o.data)?;
        dhcp6_option_append(buf, SD_DHCP6_OPTION_VENDOR_OPTS, &p)?;
    }
    Ok(())
}

pub fn dhcp6_option_append_ia(buf: &mut Vec<u8>, ia: &Dhcp6Ia) -> Result {
    // Clients leave all lifetimes at zero, see RFC 8415 and https://github.com/systemd/systemd/issues/18090.
    const NO_LIFETIMES: [u8; 8] = [0; 8];

    let mut data = ia.id.to_be_bytes().to_vec();
    if ia.ia_type != SD_DHCP6_OPTION_IA_TA {
        data.extend(NO_LIFETIMES);
    }
    for a in &ia.addresses {
        let mut p = Vec::new();
        if ia.ia_type == SD_DHCP6_OPTION_IA_PD {
            if a.prefixlen == 0 {
                return Err(Errno::EINVAL);
            }
            p.extend(NO_LIFETIMES);
            p.push(a.prefixlen);
            p.extend(a.address.octets());
            dhcp6_option_append(&mut data, SD_DHCP6_OPTION_IA_PD_PREFIX, &p)?;
        } else {
            p.extend(a.address.octets());
            p.extend(NO_LIFETIMES);
            dhcp6_option_append(&mut data, SD_DHCP6_OPTION_IAADDR, &p)?;
        }
    }
    dhcp6_option_append(buf, ia.ia_type, &data)
}

pub fn dhcp6_option_append_fqdn(buf: &mut Vec<u8>, fqdn: Option<&str>) -> Result {
    let Some(fqdn) = fqdn.filter(|f| !f.is_empty()) else {
        return Ok(());
    };
    let mut name = dns_name_to_wire_format(fqdn, DNS_WIRE_FORMAT_HOSTNAME_MAX, false)?;
    // RFC 4704, section 4.2: only what is fully qualified ends with an empty label.
    if dns_name_is_single_label(fqdn) {
        name.pop();
    }
    name.insert(0, DHCP6_FQDN_FLAG_S);
    dhcp6_option_append(buf, SD_DHCP6_OPTION_CLIENT_FQDN, &name)
}

fn append_class_data(p: &mut Vec<u8>, class: &[String]) -> Result {
    for s in class {
        let len = u16::try_from(s.len())
            .ok()
            .filter(|l| *l > 0)
            .ok_or(Errno::EINVAL)?;
        p.extend(len.to_be_bytes());
        p.extend(s.bytes());
    }
    Ok(())
}

pub fn dhcp6_option_append_user_class(buf: &mut Vec<u8>, user_class: &[String]) -> Result {
    if user_class.is_empty() {
        return Ok(());
    }
    let mut p = Vec::new();
    append_class_data(&mut p, user_class)?;
    dhcp6_option_append(buf, SD_DHCP6_OPTION_USER_CLASS, &p)
}

pub fn dhcp6_option_append_vendor_class(buf: &mut Vec<u8>, vendor_class: &[String]) -> Result {
    if vendor_class.is_empty() {
        return Ok(());
    }
    let mut p = SYSTEMD_PEN.to_be_bytes().to_vec();
    append_class_data(&mut p, vendor_class)?;
    dhcp6_option_append(buf, SD_DHCP6_OPTION_VENDOR_CLASS, &p)
}

/// Code and data of the option at `offset`, which moves behind it. `EBADMSG` if the buffer ends within it.
pub fn dhcp6_option_parse<'a>(buf: &'a [u8], offset: &mut usize) -> Result<(u16, &'a [u8])> {
    let option = buf.get(*offset..).ok_or(Errno::EBADMSG)?;
    let ([c0, c1, l0, l1], rest) = option.split_first_chunk().ok_or(Errno::EBADMSG)?;
    let len = usize::from(u16::from_be_bytes([*l0, *l1]));
    let data = rest.get(..len).ok_or(Errno::EBADMSG)?;
    *offset += DHCP6_OPTION_HEADER_SIZE + len;
    Ok((u16::from_be_bytes([*c0, *c1]), data))
}

/// The code of the status, and a text about it for logs.
pub fn dhcp6_option_parse_status(data: &[u8]) -> Result<(u16, String)> {
    let (status, message) = data.split_first_chunk().ok_or(Errno::EBADMSG)?;
    let status = u16::from_be_bytes(*status);
    // RFC 8415, section 21.13: the message does not end with a NUL. It may contain anything.
    let mut message = cescape(message);
    if let Some(s) = dhcp6_message_status_to_string(status) {
        strextend_with_separator(&mut message, ": ", s);
    }
    Ok((status, message))
}

/// `None` if it is empty.
pub fn dhcp6_option_parse_string(data: &[u8]) -> Result<Option<String>> {
    if data.is_empty() {
        return Ok(None);
    }
    let string = make_cstring(data, MakeCStringMode::RefuseTrailingNul)?;
    String::from_utf8(string.to_vec())
        .map(Some)
        .ok()
        .ok_or(Errno::EINVAL)
}

/// How a status is appended to a log message.
pub(crate) fn status_suffix(message: &str) -> String {
    if message.is_empty() {
        ".".into()
    } else {
        format!(": {message}")
    }
}

fn dhcp6_option_parse_ia_options<M: HasEventLoop + 'static>(
    client: &Dhcp6Client<M>,
    buf: &[u8],
) -> Result {
    let mut offset = 0;
    while offset < buf.len() {
        let (code, data) = dhcp6_option_parse(buf, &mut offset)?;
        match code {
            SD_DHCP6_OPTION_STATUS_CODE => match dhcp6_option_parse_status(data) {
                Ok((0, _)) => {}
                Ok((_, message)) => {
                    return Err(log_dhcp6_client_synthetic!(
                        client,
                        Errno::EINVAL,
                        "Received an IA address or PD prefix option with non-zero status{}",
                        status_suffix(&message)
                    ));
                }
                Err(e) => {
                    log_dhcp6_client_errno!(
                        client,
                        e,
                        "Received an IA address or PD prefix option with an invalid status sub option, ignoring"
                    );
                }
            },
            _ => log_dhcp6_client!(
                client,
                "Received an unknown sub option {} in IA address or PD prefix, ignoring.",
                code
            ),
        }
    }
    Ok(())
}

/// Takes the first bytes.
fn take<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    let (head, rest) = data.split_first_chunk().ok_or(Errno::EBADMSG)?;
    *data = rest;
    Ok(*head)
}

fn take_lifetime(data: &mut &[u8]) -> Result<Usec> {
    Ok(u32_sec_to_usec(u32::from_be_bytes(take(data)?), true))
}

fn dhcp6_option_parse_ia_address<M: HasEventLoop + 'static>(
    client: &Dhcp6Client<M>,
    ia: &mut Dhcp6Ia,
    mut data: &[u8],
) -> Result {
    if !matches!(ia.ia_type, SD_DHCP6_OPTION_IA_NA | SD_DHCP6_OPTION_IA_TA) {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received an IA address sub-option in an invalid option, ignoring."
        ));
    }

    let a = Dhcp6Address {
        address: take::<16>(&mut data)?.into(),
        prefixlen: 0,
        lifetime_preferred: take_lifetime(&mut data)?,
        lifetime_valid: take_lifetime(&mut data)?,
    };
    if a.lifetime_valid == 0 {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received an IA address with zero valid lifetime, ignoring."
        ));
    }
    if a.lifetime_preferred > a.lifetime_valid {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received an IA address with preferred lifetime {} larger than valid lifetime {}, ignoring.",
            format_timespan(a.lifetime_preferred, USEC_PER_SEC),
            format_timespan(a.lifetime_valid, USEC_PER_SEC)
        ));
    }

    dhcp6_option_parse_ia_options(client, data)?;
    ia.addresses.push_front(a);
    Ok(())
}

fn dhcp6_option_parse_ia_pdprefix<M: HasEventLoop + 'static>(
    client: &Dhcp6Client<M>,
    ia: &mut Dhcp6Ia,
    mut data: &[u8],
) -> Result {
    if ia.ia_type != SD_DHCP6_OPTION_IA_PD {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received an PD prefix sub-option in an invalid option, ignoring"
        ));
    }

    let a = Dhcp6Address {
        lifetime_preferred: take_lifetime(&mut data)?,
        lifetime_valid: take_lifetime(&mut data)?,
        prefixlen: u8::from_be_bytes(take(&mut data)?),
        address: take::<16>(&mut data)?.into(),
    };
    if a.lifetime_valid == 0 {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received a PD prefix with zero valid lifetime, ignoring."
        ));
    }
    if a.lifetime_preferred > a.lifetime_valid {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received a PD prefix with preferred lifetime {} larger than valid lifetime {}, ignoring.",
            format_timespan(a.lifetime_preferred, USEC_PER_SEC),
            format_timespan(a.lifetime_valid, USEC_PER_SEC)
        ));
    }
    if !(1..=128).contains(&a.prefixlen) {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received a PD prefix with invalid prefix length {}, ignoring.",
            a.prefixlen
        ));
    }

    dhcp6_option_parse_ia_options(client, data)?;
    ia.addresses.push_front(a);
    Ok(())
}

/// `ENOANO` if it is for another IAID, `EINVAL` if it has a status other than success or invalid lifetimes, `EBADMSG`
/// if it is malformed, `ENODATA` if it has no valid address or prefix.
pub fn dhcp6_option_parse_ia<M: HasEventLoop + 'static>(
    client: &Dhcp6Client<M>,
    iaid: u32,
    option_code: u16,
    option_data: &[u8],
) -> Result<Dhcp6Ia> {
    let mut header = option_data;
    let mut ia = Dhcp6Ia::new(option_code);
    ia.id = u32::from_be_bytes(take(&mut header)?);
    if option_code != SD_DHCP6_OPTION_IA_TA {
        ia.lifetime_t1 = take_lifetime(&mut header)?;
        ia.lifetime_t2 = take_lifetime(&mut header)?;
    }

    // According to RFC 8415 these are to be ignored, but not the rest of the message.
    if ia.id != iaid {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::ENOANO,
            "Received an IA option with a different IAID from the one chosen by the client, ignoring."
        ));
    }
    // If T2 is zero, both are derived from the lifetimes of the addresses later.
    if ia.lifetime_t1 > ia.lifetime_t2 {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received an IA option with T1 {} > T2 {}, ignoring.",
            format_timespan(ia.lifetime_t1, USEC_PER_SEC),
            format_timespan(ia.lifetime_t2, USEC_PER_SEC)
        ));
    }
    if ia.lifetime_t1 == 0 && ia.lifetime_t2 > 0 {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::EINVAL,
            "Received an IA option with zero T1 and non-zero T2 ({}), ignoring.",
            format_timespan(ia.lifetime_t2, USEC_PER_SEC)
        ));
    }

    let mut offset = option_data.len() - header.len();
    while offset < option_data.len() {
        let (subopt, subdata) = dhcp6_option_parse(option_data, &mut offset)?;
        match subopt {
            // What is wrong with one of them does not concern the others.
            SD_DHCP6_OPTION_IAADDR => {
                let _ = dhcp6_option_parse_ia_address(client, &mut ia, subdata);
            }
            SD_DHCP6_OPTION_IA_PD_PREFIX => {
                let _ = dhcp6_option_parse_ia_pdprefix(client, &mut ia, subdata);
            }
            SD_DHCP6_OPTION_STATUS_CODE => match dhcp6_option_parse_status(subdata) {
                Ok((0, _)) => {}
                Ok((_, message)) => {
                    return Err(log_dhcp6_client_synthetic!(
                        client,
                        Errno::EINVAL,
                        "Received an IA option with non-zero status{}",
                        status_suffix(&message)
                    ));
                }
                Err(e) => {
                    log_dhcp6_client_errno!(
                        client,
                        e,
                        "Received an IA option with an invalid status sub option, ignoring"
                    );
                }
            },
            _ => log_dhcp6_client!(
                client,
                "Received an IA option with an unknown sub-option {}, ignoring",
                subopt
            ),
        }
    }

    if ia.addresses.is_empty() {
        return Err(log_dhcp6_client_synthetic!(
            client,
            Errno::ENODATA,
            "Received an IA option without valid IA addresses or PD prefixes, ignoring."
        ));
    }
    Ok(ia)
}

pub fn dhcp6_option_parse_addresses(optval: &[u8]) -> Result<Vec<Ipv6Addr>> {
    let (addrs, rest) = optval.as_chunks::<16>();
    if addrs.is_empty() || !rest.is_empty() {
        return Err(Errno::EBADMSG);
    }
    Ok(addrs.iter().map(|a| Ipv6Addr::from(*a)).collect())
}

/// `ENODATA` if it is empty or the root.
pub fn dhcp6_option_parse_domainname(mut optval: &[u8]) -> Result<String> {
    let domain = dns_name_from_wire_format(&mut optval)?;
    if domain.is_empty() {
        return Err(Errno::ENODATA);
    }
    if optval.is_empty() {
        Ok(domain)
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn dhcp6_option_parse_domainname_list(mut optval: &[u8]) -> Result<Vec<String>> {
    if optval.len() <= 1 {
        return Err(Errno::ENODATA);
    }
    if optval.last() != Some(&0) {
        return Err(Errno::EINVAL);
    }
    let mut names = Vec::new();
    while !optval.is_empty() {
        let name = dns_name_from_wire_format(&mut optval)?;
        if dns_name_is_root(&name) {
            return Err(Errno::EBADMSG);
        }
        names.push(name);
    }
    Ok(names)
}
