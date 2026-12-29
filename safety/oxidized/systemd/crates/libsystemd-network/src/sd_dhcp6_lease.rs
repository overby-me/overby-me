//! What a DHCPv6 server has told a client. A lease does not change once it was read from a message.

use std::net::{IpAddr, Ipv6Addr};
use std::rc::Rc;

use sd_basic::in_addr_util::{in_addr_is_localhost, in_addr_is_multicast};
use sd_basic::string_util::{URI_RESERVED, URI_UNRESERVED};
use sd_basic::strv::strv_extend_strv;
use sd_basic::time::{
    TripleTimestamp, USEC_INFINITY, USEC_PER_DAY, USEC_PER_SEC, Usec, clock_supported,
    format_timespan, timestamp_is_set,
};
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp6_option::*;
use crate::dhcp6_protocol::*;
use crate::dns_domain::dns_name_is_valid_ldh;
use crate::network_common::{time_span_to_stamp, u32_sec_to_usec};
use crate::sd_dhcp6_client::{
    Dhcp6Client, log_dhcp6_client, log_dhcp6_client_errno, log_dhcp6_client_errno_field,
    log_dhcp6_client_synthetic,
};
use crate::sd_dhcp6_protocol::*;
use crate::sd_dns_resolver::{DnsResolver, dnr_parse_svc_params, dns_resolver_prio_compare};

const IRT_DEFAULT: Usec = USEC_PER_DAY;
const IRT_MINIMUM: Usec = 600 * USEC_PER_SEC;

#[derive(Clone, Debug)]
pub struct Dhcp6Lease {
    pub(crate) clientid: Option<Vec<u8>>,
    pub(crate) serverid: Option<Vec<u8>>,
    pub(crate) preference: u8,
    pub(crate) rapid_commit: bool,
    timestamp: TripleTimestamp,
    lifetime_t1: Usec,
    lifetime_t2: Usec,
    lifetime_valid: Usec,
    server_address: Ipv6Addr,
    pub(crate) ia_na: Option<Dhcp6Ia>,
    pub(crate) ia_pd: Option<Dhcp6Ia>,
    dns: Vec<Ipv6Addr>,
    dnr: Vec<DnsResolver>,
    domains: Vec<String>,
    ntp: Vec<Ipv6Addr>,
    ntp_fqdn: Vec<String>,
    pub(crate) sntp: Vec<Ipv6Addr>,
    sip: Vec<Ipv6Addr>,
    sip_domains: Vec<String>,
    fqdn: Option<String>,
    captive_portal: Option<String>,
    vendor_options: Vec<Rc<Dhcp6Option>>,
}

fn if_any<T>(list: &[T]) -> Result<&[T]> {
    if list.is_empty() {
        Err(Errno::ENODATA)
    } else {
        Ok(list)
    }
}

impl Dhcp6Lease {
    pub fn get_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        let has_clock = matches!(
            clock,
            libc::CLOCK_REALTIME
                | libc::CLOCK_REALTIME_ALARM
                | libc::CLOCK_MONOTONIC
                | libc::CLOCK_BOOTTIME
                | libc::CLOCK_BOOTTIME_ALARM
        );
        if !has_clock || !clock_supported(clock) {
            return Err(Errno::EOPNOTSUPP);
        }
        Ok(self.timestamp.by_clock(clock))
    }

    fn if_managed(&self, lifetime: Usec) -> Result<Usec> {
        if self.ia_na.is_none() && self.ia_pd.is_none() {
            Err(Errno::ENODATA)
        } else {
            Ok(lifetime)
        }
    }

    /// When to renew the lease, relative to the timestamp. This and the following lifetimes are `ENODATA` if there are
    /// neither addresses nor prefixes.
    pub fn get_t1(&self) -> Result<Usec> {
        self.if_managed(self.lifetime_t1)
    }

    pub fn get_t1_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        Ok(time_span_to_stamp(
            self.get_t1()?,
            self.get_timestamp(clock)?,
        ))
    }

    /// When to ask any server instead.
    pub fn get_t2(&self) -> Result<Usec> {
        self.if_managed(self.lifetime_t2)
    }

    pub fn get_t2_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        Ok(time_span_to_stamp(
            self.get_t2()?,
            self.get_timestamp(clock)?,
        ))
    }

    pub fn get_valid_lifetime(&self) -> Result<Usec> {
        self.if_managed(self.lifetime_valid)
    }

    pub fn get_valid_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        Ok(time_span_to_stamp(
            self.get_valid_lifetime()?,
            self.get_timestamp(clock)?,
        ))
    }

    /// Unspecified if it is not known.
    pub fn get_server_address(&self) -> Ipv6Addr {
        self.server_address
    }

    pub fn has_address(&self) -> bool {
        self.ia_na.is_some()
    }

    /// In place of upstream's iterator, `FOREACH_DHCP6_ADDRESS()`.
    pub fn addresses(&self) -> impl Iterator<Item = &Dhcp6Address> {
        self.ia_na.iter().flat_map(|ia| &ia.addresses)
    }

    pub fn has_pd_prefix(&self) -> bool {
        self.ia_pd.is_some()
    }

    /// In place of upstream's iterator, `FOREACH_DHCP6_PD_PREFIX()`.
    pub fn pd_prefixes(&self) -> impl Iterator<Item = &Dhcp6Address> {
        self.ia_pd.iter().flat_map(|ia| &ia.addresses)
    }

    /// When an address or a prefix of this lease stops being preferred, and valid:
    /// `sd_dhcp6_lease_get_address_lifetime_timestamp()` and `sd_dhcp6_lease_get_pd_lifetime_timestamp()`.
    pub fn get_lifetime_timestamp(
        &self,
        a: &Dhcp6Address,
        clock: libc::clockid_t,
    ) -> Result<(Usec, Usec)> {
        let t = self.get_timestamp(clock)?;
        Ok((
            time_span_to_stamp(a.lifetime_preferred, t),
            time_span_to_stamp(a.lifetime_valid, t),
        ))
    }

    pub fn get_dns(&self) -> Result<&[Ipv6Addr]> {
        if_any(&self.dns)
    }

    pub fn get_dnr(&self) -> Result<&[DnsResolver]> {
        if_any(&self.dnr)
    }

    pub fn get_domains(&self) -> Result<&[String]> {
        if_any(&self.domains)
    }

    pub fn get_ntp_addrs(&self) -> Result<&[Ipv6Addr]> {
        // The SNTP option is deprecated.
        if self.ntp.is_empty() && self.ntp_fqdn.is_empty() {
            if_any(&self.sntp)
        } else {
            if_any(&self.ntp)
        }
    }

    pub fn get_ntp_fqdn(&self) -> Result<&[String]> {
        if_any(&self.ntp_fqdn)
    }

    pub fn get_sip_addrs(&self) -> Result<&[Ipv6Addr]> {
        if_any(&self.sip)
    }

    pub fn get_sip_domains(&self) -> Result<&[String]> {
        if_any(&self.sip_domains)
    }

    pub fn get_fqdn(&self) -> Result<&str> {
        self.fqdn.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_captive_portal(&self) -> Result<&str> {
        self.captive_portal.as_deref().ok_or(Errno::ENODATA)
    }

    /// In the order of the message.
    pub fn get_vendor_options(&self) -> Result<&[Rc<Dhcp6Option>]> {
        if_any(&self.vendor_options)
    }

    pub(crate) fn new(
        timestamp: Option<TripleTimestamp>,
        server_address: Option<Ipv6Addr>,
    ) -> Self {
        let is_set = |t: &TripleTimestamp| {
            [t.realtime, t.monotonic, t.boottime]
                .into_iter()
                .any(timestamp_is_set)
        };
        Self {
            clientid: None,
            serverid: None,
            preference: 0,
            rapid_commit: false,
            timestamp: timestamp
                .filter(is_set)
                .unwrap_or_else(TripleTimestamp::now),
            lifetime_t1: 0,
            lifetime_t2: 0,
            lifetime_valid: 0,
            server_address: server_address.unwrap_or(Ipv6Addr::UNSPECIFIED),
            ia_na: None,
            ia_pd: None,
            dns: Vec::new(),
            dnr: Vec::new(),
            domains: Vec::new(),
            ntp: Vec::new(),
            ntp_fqdn: Vec::new(),
            sntp: Vec::new(),
            sip: Vec::new(),
            sip_domains: Vec::new(),
            fqdn: None,
            captive_portal: None,
            vendor_options: Vec::new(),
        }
    }

    fn set_lifetime(&mut self) {
        let (mut t1, mut t2, mut min_valid_lt) = (USEC_INFINITY, USEC_INFINITY, USEC_INFINITY);
        for ia in self.ia_na.iter().chain(&self.ia_pd) {
            t1 = t1.min(ia.lifetime_t1);
            t2 = t2.min(ia.lifetime_t2);
            min_valid_lt = ia
                .addresses
                .iter()
                .map(|a| a.lifetime_valid)
                .fold(min_valid_lt, Usec::min);
        }
        if t2 == 0 || t2 > min_valid_lt {
            t1 = min_valid_lt / 2;
            t2 = min_valid_lt / 10 * 8;
        }
        self.lifetime_valid = min_valid_lt;
        self.lifetime_t1 = t1;
        self.lifetime_t2 = t2;
    }

    fn add_domains(domains: &mut Vec<String>, optval: &[u8]) -> Result {
        if !optval.is_empty() {
            strv_extend_strv(domains, &dhcp6_option_parse_domainname_list(optval)?, true);
        }
        Ok(())
    }

    fn add_addresses(addresses: &mut Vec<Ipv6Addr>, optval: &[u8]) -> Result {
        if !optval.is_empty() {
            addresses.extend(dhcp6_option_parse_addresses(optval)?);
        }
        Ok(())
    }

    /// False if the resolver is only known by name. It is ignored then.
    fn add_dnr(&mut self, optval: &[u8]) -> Result<bool> {
        fn take_u16(data: &mut &[u8]) -> Result<u16> {
            let (n, rest) = data.split_first_chunk().ok_or(Errno::EBADMSG)?;
            *data = rest;
            Ok(u16::from_be_bytes(*n))
        }
        let mut optval = optval;
        let priority = take_u16(&mut optval)?;
        let len = take_u16(&mut optval)?;
        let (name, mut optval) = optval.split_at_checked(len.into()).ok_or(Errno::EBADMSG)?;
        let auth_name = dhcp6_option_parse_domainname(name)?;
        if !dns_name_is_valid_ldh(&auth_name) {
            return Err(Errno::EBADMSG);
        }
        // RFC 9463, section 3.1.6: only the name.
        if optval.is_empty() {
            return Ok(false);
        }

        let len = take_u16(&mut optval)?;
        let (addrs, params) = optval.split_at_checked(len.into()).ok_or(Errno::EBADMSG)?;
        let addrs: Vec<_> = dhcp6_option_parse_addresses(addrs)?
            .into_iter()
            .map(IpAddr::V6)
            .collect();
        // RFC 9463, section 6.2: these have to be discarded.
        if addrs
            .iter()
            .any(|a| in_addr_is_multicast(*a) || in_addr_is_localhost(*a))
        {
            return Err(Errno::EBADMSG);
        }

        let mut res = DnsResolver {
            priority,
            auth_name: Some(auth_name),
            family: libc::AF_INET6,
            addrs,
            ..Default::default()
        };
        dnr_parse_svc_params(params, &mut res)?;
        self.dnr.push(res);
        self.dnr.sort_by(dns_resolver_prio_compare);
        Ok(true)
    }

    fn add_ntp(&mut self, optval: &[u8]) -> Result {
        let mut offset = 0;
        while offset < optval.len() {
            let (subopt, subval) = dhcp6_option_parse(optval, &mut offset)?;
            match subopt {
                DHCP6_NTP_SUBOPTION_SRV_ADDR | DHCP6_NTP_SUBOPTION_MC_ADDR => {
                    if subval.len() != 16 {
                        return Err(Errno::EINVAL);
                    }
                    self.ntp.extend(dhcp6_option_parse_addresses(subval)?);
                }
                DHCP6_NTP_SUBOPTION_SRV_FQDN => {
                    let server = dhcp6_option_parse_domainname(subval)?;
                    if !self.ntp_fqdn.contains(&server) {
                        self.ntp_fqdn.push(server);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn set_fqdn(&mut self, optval: &[u8]) -> Result {
        match optval {
            [] => Ok(()),
            [_] => Err(Errno::ENODATA),
            // The flags are of no use for clients.
            [_flags, name @ ..] => {
                self.fqdn = Some(dhcp6_option_parse_domainname(name)?);
                Ok(())
            }
        }
    }

    fn set_captive_portal(&mut self, optval: &[u8]) -> Result {
        let uri = dhcp6_option_parse_string(optval)?;
        let valid = |c| URI_RESERVED.contains(c) || URI_UNRESERVED.contains(c);
        if uri.as_ref().is_some_and(|uri| !uri.chars().all(valid)) {
            return Err(Errno::EINVAL);
        }
        self.captive_portal = uri;
        Ok(())
    }

    fn add_vendor_option(&mut self, optval: &[u8]) -> Result {
        let enterprise_id = u32::from_be_bytes(*optval.first_chunk().ok_or(Errno::EBADMSG)?);
        let mut offset = 4;
        while offset < optval.len() {
            let (subopt, subval) = dhcp6_option_parse(optval, &mut offset)?;
            self.vendor_options
                .push(Dhcp6Option::new(subopt, subval, enterprise_id));
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm for every option, as upstream"
    )]
    fn parse_message<M: HasEventLoop + 'static>(
        &mut self,
        client: &Dhcp6Client<M>,
        message_type: u8,
        options: &[u8],
    ) -> Result {
        let type_string = dhcp6_message_type_to_string(message_type).unwrap_or("n/a");
        let information_request = client.state.get() == Dhcp6State::InformationRequest;
        let mut irt = IRT_DEFAULT;

        let mut offset = 0;
        while offset < options.len() {
            let remaining = options.len() - offset;
            if remaining < DHCP6_OPTION_HEADER_SIZE {
                log_dhcp6_client!(
                    client,
                    "Ignoring {} invalid byte(s) at the end of the packet",
                    remaining
                );
                break;
            }
            let (optcode, optval) = dhcp6_option_parse(options, &mut offset).map_err(|e| {
                log_dhcp6_client_errno!(
                    client,
                    e,
                    "Failed to parse option header at offset {} of total length {}",
                    offset,
                    options.len()
                )
            })?;

            let ignore = |r: Result, what: &str| {
                if let Err(e) = r {
                    log_dhcp6_client_errno!(client, e, "Failed to parse {} option, ignoring", what);
                }
            };
            match optcode {
                SD_DHCP6_OPTION_CLIENTID => {
                    if self.clientid.is_some() {
                        return Err(log_dhcp6_client_synthetic!(
                            client,
                            Errno::EINVAL,
                            "{} contains multiple client IDs",
                            type_string
                        ));
                    }
                    self.clientid = (!optval.is_empty()).then(|| optval.to_vec());
                }
                SD_DHCP6_OPTION_SERVERID => {
                    if self.serverid.is_some() {
                        return Err(log_dhcp6_client_synthetic!(
                            client,
                            Errno::EINVAL,
                            "{} contains multiple server IDs",
                            type_string
                        ));
                    }
                    self.serverid = (!optval.is_empty()).then(|| optval.to_vec());
                }
                SD_DHCP6_OPTION_PREFERENCE => {
                    let [preference] = optval else {
                        return Err(log_dhcp6_client_synthetic!(
                            client,
                            Errno::EINVAL,
                            "Received invalid length for preference."
                        ));
                    };
                    self.preference = *preference;
                }
                SD_DHCP6_OPTION_STATUS_CODE => {
                    let (status, message) = dhcp6_option_parse_status(optval).map_err(|e| {
                        log_dhcp6_client_errno!(client, e, "Failed to parse status code")
                    })?;
                    if status != DHCP6_STATUS_SUCCESS {
                        return Err(log_dhcp6_client_synthetic!(
                            client,
                            dhcp6_message_status_to_errno(status),
                            "Received {} message with non-zero status{}",
                            type_string,
                            status_suffix(&message)
                        ));
                    }
                }
                SD_DHCP6_OPTION_IA_NA | SD_DHCP6_OPTION_IA_PD => {
                    let (name, iaid, slot) = if optcode == SD_DHCP6_OPTION_IA_NA {
                        ("NA", client.ia_na.borrow().id, &mut self.ia_na)
                    } else {
                        ("PD", client.ia_pd.borrow().id, &mut self.ia_pd)
                    };
                    if information_request {
                        log_dhcp6_client!(
                            client,
                            "Ignoring IA {} option in information requesting mode.",
                            name
                        );
                        continue;
                    }
                    match dhcp6_option_parse_ia(client, iaid, optcode, optval) {
                        Err(e) => {
                            log_dhcp6_client_errno!(
                                client,
                                e,
                                "Failed to parse IA_{} option, ignoring",
                                name
                            );
                        }
                        Ok(_) if slot.is_some() => {
                            log_dhcp6_client!(
                                client,
                                "Received duplicate matching IA_{} option, ignoring.",
                                name
                            );
                        }
                        Ok(ia) => *slot = Some(ia),
                    }
                }
                SD_DHCP6_OPTION_RAPID_COMMIT => {
                    if !optval.is_empty() {
                        log_dhcp6_client!(
                            client,
                            "Received rapid commit option with an invalid length ({}), ignoring.",
                            optval.len()
                        );
                    }
                    self.rapid_commit = true;
                }
                SD_DHCP6_OPTION_DNS_SERVER => {
                    ignore(Self::add_addresses(&mut self.dns, optval), "DNS server")
                }
                SD_DHCP6_OPTION_DOMAIN => {
                    ignore(Self::add_domains(&mut self.domains, optval), "domain list")
                }
                SD_DHCP6_OPTION_NTP_SERVER => ignore(self.add_ntp(optval), "NTP server"),
                SD_DHCP6_OPTION_SNTP_SERVER => {
                    ignore(Self::add_addresses(&mut self.sntp, optval), "SNTP server")
                }
                SD_DHCP6_OPTION_SIP_SERVER_ADDRESS => {
                    ignore(
                        Self::add_addresses(&mut self.sip, optval),
                        "SIP server address",
                    );
                }
                SD_DHCP6_OPTION_SIP_SERVER_DOMAIN_NAME => {
                    ignore(
                        Self::add_domains(&mut self.sip_domains, optval),
                        "SIP server domain name",
                    );
                }
                SD_DHCP6_OPTION_CAPTIVE_PORTAL => {
                    ignore(self.set_captive_portal(optval), "captive portal")
                }
                SD_DHCP6_OPTION_CLIENT_FQDN => ignore(self.set_fqdn(optval), "FQDN"),
                SD_DHCP6_OPTION_INFORMATION_REFRESH_TIME => {
                    let time = optval.try_into().ok().ok_or_else(|| {
                        log_dhcp6_client_synthetic!(
                            client,
                            Errno::EINVAL,
                            "Received information refresh time option with an invalid length ({}).",
                            optval.len()
                        )
                    })?;
                    irt = u32_sec_to_usec(u32::from_be_bytes(time), false);
                }
                // Unlike the others above, this one is not ignored if it is invalid, no matter what the message says.
                SD_DHCP6_OPTION_V6_DNR => {
                    let added = self.add_dnr(optval).map_err(|e| {
                        log_dhcp6_client_errno!(client, e, "Failed to parse DNR option, ignoring")
                    })?;
                    if !added {
                        log_dhcp6_client!(client, "Received ADN-only DNRv6 option, ignoring.");
                    }
                }
                SD_DHCP6_OPTION_VENDOR_OPTS => ignore(self.add_vendor_option(optval), "vendor"),
                _ => {}
            }
        }

        let Some(clientid) = &self.clientid else {
            return Err(log_dhcp6_client_synthetic!(
                client,
                Errno::EINVAL,
                "{} message does not contain client ID. Ignoring.",
                type_string
            ));
        };
        if client.duid.borrow().get_raw() != Ok(clientid) {
            return Err(log_dhcp6_client_synthetic!(
                client,
                Errno::EINVAL,
                "The client ID in {} message does not match. Ignoring.",
                type_string
            ));
        }

        if information_request {
            let refresh = irt.max(IRT_MINIMUM);
            client.information_refresh_time_usec.set(refresh);
            log_dhcp6_client!(
                client,
                "New information request will be refused in {}.",
                format_timespan(refresh, USEC_PER_SEC)
            );
            return Ok(());
        }
        if self.serverid.is_none() {
            return Err(log_dhcp6_client_errno_field!(
                client,
                Errno::ENODATA,
                "{} has no server id",
                type_string
            ));
        }
        if self.ia_na.is_none() && self.ia_pd.is_none() {
            return Err(log_dhcp6_client_synthetic!(
                client,
                Errno::EINVAL,
                "No IA_PD prefix or IA_NA address received. Ignoring."
            ));
        }
        self.set_lifetime();
        Ok(())
    }

    /// `EADDRNOTAVAIL` if the server says that there is no such lease, `EINVAL` or whatever else is wrong with an
    /// option if the message is to be ignored.
    pub fn new_from_message<M: HasEventLoop + 'static>(
        client: &Dhcp6Client<M>,
        message: &[u8],
        timestamp: Option<TripleTimestamp>,
        server_address: Option<Ipv6Addr>,
    ) -> Result<Self> {
        let ([message_type, _, _, _], options) =
            message.split_first_chunk().ok_or(Errno::EBADMSG)?;
        let mut lease = Self::new(timestamp, server_address);
        lease.parse_message(client, *message_type, options)?;
        Ok(lease)
    }
}
