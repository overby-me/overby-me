//! What a DHCPv4 server gives to a client, and how the client gets it from a message.

use std::net::Ipv4Addr;
use std::rc::Rc;

use sd_basic::in_addr_util::{in4_addr_default_subnet_mask, in4_addr_netmask_to_prefixlen};
use sd_basic::string_util::{URI_RESERVED, URI_UNRESERVED};
use sd_basic::time::{
    TripleTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec, clock_supported, format_timespan,
    timezone_is_valid, usec_add,
};
use sd_basic::{Errno, Result};
use sd_event::HasEventLoop;

use crate::dhcp_message::{Dhcp6rd, DhcpMessage, in4_addr_mask};
use crate::dhcp_protocol::*;
use crate::dhcp_route::DhcpRoute;
use crate::ip_util::IPV4_MIN_REASSEMBLY_SIZE;
use crate::network_common::network_test_mode_enabled;
use crate::sd_dhcp_client::{
    DhcpClient, log_dhcp_client, log_dhcp_client_errno, log_dhcp_client_synthetic,
};
use crate::sd_dns_resolver::DnsResolver;

/// Shorter lifetimes are extended to this.
const MIN_LIFETIME_USEC: Usec = 30 * USEC_PER_SEC;

/// `sd_dhcp_lease_server_type_t`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DhcpLeaseServerType {
    Dns,
    Ntp,
    Sip,
    Pop3,
    Smtp,
    Lpr,
}

impl DhcpLeaseServerType {
    pub const COUNT: usize = 6;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Dns,
        Self::Ntp,
        Self::Sip,
        Self::Pop3,
        Self::Smtp,
        Self::Lpr,
    ];
}

/// `sd_dhcp_lease`. It does not change once it is shared. The functions that read a value return `ENODATA` if it is missing.
#[derive(Clone, Debug)]
pub struct DhcpLease {
    pub message: Rc<DhcpMessage>,

    // These are 0 if they are not set.
    t1: Usec,
    t2: Usec,
    lifetime: Usec,
    timestamp: TripleTimestamp,
    pub(crate) ipv6_only_preferred_usec: Usec,

    // These are 0.0.0.0 if they are not set.
    pub(crate) address: Ipv4Addr,
    pub(crate) server_address: Ipv4Addr,
    subnet_mask: Ipv4Addr,
    broadcast: Ipv4Addr,

    router: Vec<Ipv4Addr>,
    /// Indexed by [`DhcpLeaseServerType`].
    servers: [Vec<Ipv4Addr>; DhcpLeaseServerType::COUNT],
    dnr: Vec<DnsResolver>,
    static_routes: Vec<DhcpRoute>,
    classless_routes: Vec<DhcpRoute>,

    /// 0 if it is not set.
    mtu: u16,

    domainname: Option<String>,
    search_domains: Vec<String>,
    hostname: Option<String>,
    captive_portal: Option<String>,
    timezone: Option<String>,
    sixrd: Option<Dhcp6rd>,
}

fn if_set_usec(t: Usec) -> Result<Usec> {
    if t == 0 { Err(Errno::ENODATA) } else { Ok(t) }
}

fn if_set_address(a: Ipv4Addr) -> Result<Ipv4Addr> {
    if a.is_unspecified() {
        Err(Errno::ENODATA)
    } else {
        Ok(a)
    }
}

fn if_set_list<T>(l: &[T]) -> Result<&[T]> {
    if l.is_empty() {
        Err(Errno::ENODATA)
    } else {
        Ok(l)
    }
}

impl DhcpLease {
    pub fn set_timestamp(&mut self, timestamp: TripleTimestamp) {
        self.timestamp = if timestamp.is_set() {
            timestamp
        } else {
            TripleTimestamp::now()
        };
    }

    /// When the server was asked. `EOPNOTSUPP` for other clocks than those of the timestamp.
    pub fn get_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        let known = [
            libc::CLOCK_REALTIME,
            libc::CLOCK_REALTIME_ALARM,
            libc::CLOCK_MONOTONIC,
            libc::CLOCK_BOOTTIME,
            libc::CLOCK_BOOTTIME_ALARM,
        ];
        if !known.contains(&clock) || !clock_supported(clock) {
            return Err(Errno::EOPNOTSUPP);
        }
        if !self.timestamp.is_set() {
            return Err(Errno::ENODATA);
        }
        Ok(self.timestamp.by_clock(clock))
    }

    pub fn get_address(&self) -> Result<Ipv4Addr> {
        if_set_address(self.address)
    }

    pub fn get_broadcast(&self) -> Result<Ipv4Addr> {
        if_set_address(self.broadcast)
    }

    /// `USEC_INFINITY` if it does not expire.
    pub fn get_lifetime(&self) -> Result<Usec> {
        if_set_usec(self.lifetime)
    }

    /// After what time to renew the lease.
    pub fn get_t1(&self) -> Result<Usec> {
        if_set_usec(self.t1)
    }

    /// After what time to ask any server, if the one that the lease is from has not answered.
    pub fn get_t2(&self) -> Result<Usec> {
        if_set_usec(self.t2)
    }

    pub fn get_lifetime_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        Ok(usec_add(self.get_lifetime()?, self.get_timestamp(clock)?))
    }

    pub fn get_t1_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        Ok(usec_add(self.get_t1()?, self.get_timestamp(clock)?))
    }

    pub fn get_t2_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        Ok(usec_add(self.get_t2()?, self.get_timestamp(clock)?))
    }

    pub fn get_mtu(&self) -> Result<u16> {
        if self.mtu == 0 {
            Err(Errno::ENODATA)
        } else {
            Ok(self.mtu)
        }
    }

    pub fn get_servers(&self, what: DhcpLeaseServerType) -> Result<&[Ipv4Addr]> {
        if_set_list(&self.servers[what as usize])
    }

    pub fn get_dns(&self) -> Result<&[Ipv4Addr]> {
        self.get_servers(DhcpLeaseServerType::Dns)
    }

    pub fn get_ntp(&self) -> Result<&[Ipv4Addr]> {
        self.get_servers(DhcpLeaseServerType::Ntp)
    }

    pub fn get_sip(&self) -> Result<&[Ipv4Addr]> {
        self.get_servers(DhcpLeaseServerType::Sip)
    }

    pub fn get_domainname(&self) -> Result<&str> {
        self.domainname.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_hostname(&self) -> Result<&str> {
        self.hostname.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_captive_portal(&self) -> Result<&str> {
        self.captive_portal.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_dnr(&self) -> Result<&[DnsResolver]> {
        if_set_list(&self.dnr)
    }

    pub fn get_router(&self) -> Result<&[Ipv4Addr]> {
        if_set_list(&self.router)
    }

    pub fn get_netmask(&self) -> Result<Ipv4Addr> {
        if_set_address(self.subnet_mask)
    }

    /// The network of the address and the length of its prefix.
    pub fn get_prefix(&self) -> Result<(Ipv4Addr, u8)> {
        let address = self.get_address()?;
        let prefixlen = in4_addr_netmask_to_prefixlen(self.get_netmask()?);
        Ok((in4_addr_mask(address, prefixlen), prefixlen))
    }

    pub fn get_server_identifier(&self) -> Result<Ipv4Addr> {
        if_set_address(self.server_address)
    }

    pub fn get_static_routes(&self) -> Result<&[DhcpRoute]> {
        if_set_list(&self.static_routes)
    }

    pub fn get_classless_routes(&self) -> Result<&[DhcpRoute]> {
        if_set_list(&self.classless_routes)
    }

    pub fn get_search_domains(&self) -> Result<&[String]> {
        if_set_list(&self.search_domains)
    }

    pub fn get_6rd(&self) -> Result<&Dhcp6rd> {
        self.sixrd.as_ref().ok_or(Errno::ENODATA)
    }

    pub fn has_6rd(&self) -> bool {
        self.sixrd.is_some()
    }

    pub fn get_timezone(&self) -> Result<&str> {
        self.timezone.as_deref().ok_or(Errno::ENODATA)
    }

    /// Whether `other` means the same configuration of the interface.
    pub(crate) fn equal(&self, other: &DhcpLease) -> bool {
        self.address == other.address
            && self.subnet_mask == other.subnet_mask
            && self.router == other.router
    }
}

fn name(code: u8) -> &'static str {
    dhcp_option_code_to_string(code).unwrap_or("n/a")
}

/// The value of an option that the lease is good for without, `None` if it is missing or invalid.
fn optional<M: HasEventLoop + 'static, T>(
    client: &DhcpClient<M>,
    code: u8,
    value: Result<T>,
) -> Option<T> {
    match value {
        Ok(v) => Some(v),
        Err(Errno::ENODATA) => None,
        Err(e) => {
            log_dhcp_client_errno!(client, e, "Failed to parse {} option, ignoring", name(code));
            None
        }
    }
}

fn lease_lifetime<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: &DhcpMessage,
) -> Result<Usec> {
    let code = SD_DHCP_OPTION_IP_ADDRESS_LEASE_TIME;
    let lifetime = match message.get_option_sec(code, true) {
        Ok(t) if t > 0 => t,
        r => match (client.fallback_lease_lifetime.get(), r) {
            (0, Err(e)) => {
                return Err(log_dhcp_client_errno!(
                    client,
                    e,
                    "Failed to read {} option",
                    name(code)
                ));
            }
            (0, Ok(_)) => {
                let e = Errno::EBADMSG;
                return Err(log_dhcp_client_synthetic!(
                    client,
                    e,
                    "The {} option set to 0 second.",
                    name(code)
                ));
            }
            (fallback, _) => fallback,
        },
    };
    // With a very short one the network becomes unstable.
    if lifetime <= MIN_LIFETIME_USEC {
        log_dhcp_client!(
            client,
            "The {} option is too short ({}), bumping lease lifetime to 30 seconds.",
            name(code),
            format_timespan(lifetime, USEC_PER_SEC)
        );
        return Ok(MIN_LIFETIME_USEC);
    }
    Ok(lifetime)
}

/// T1 and T2, such that 0 < T1 < T2 < lifetime.
fn lease_timeouts<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: &DhcpMessage,
    lifetime: Usec,
) -> (Usec, Usec) {
    let read = |code| match message.get_option_sec(code, true) {
        Err(e) if e != Errno::ENODATA => {
            log_dhcp_client_errno!(client, e, "Failed to read {} option, ignoring", name(code));
            0
        }
        t => t.unwrap_or(0),
    };
    // The defaults are from RFC 2131, section 4.4.5.
    let (default_t1, default_t2) = (lifetime / 2, lifetime / 8 * 7 + lifetime % 8 * 7 / 8);

    let mut t2 = read(SD_DHCP_OPTION_REBINDING_TIME);
    if t2 == 0 || t2 >= lifetime {
        t2 = default_t2;
    }
    let mut t1 = read(SD_DHCP_OPTION_RENEWAL_TIME);
    if t1 == 0 || t1 >= t2 {
        t1 = default_t1;
    }
    // The server may have set a T2 that is too short for the default of T1.
    if t1 >= t2 {
        t2 = default_t2;
    }
    (t1, t2)
}

/// Only for tests outside of this crate: the client does it with all that it receives. The lease has no timestamp yet.
pub fn dhcp_lease_new_from_message<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: DhcpMessage,
) -> Result<DhcpLease> {
    let bootp = client.bootp.get();

    let address = message.header.yiaddr;
    if address.is_unspecified() {
        return Err(Errno::EBADMSG);
    }
    let subnet_mask = match message.get_option_address(SD_DHCP_OPTION_SUBNET_MASK) {
        Ok(a) => a,
        Err(_) => in4_addr_default_subnet_mask(address)?,
    };
    let code = SD_DHCP_OPTION_SERVER_IDENTIFIER;
    let server_address = match message.get_option_address(code) {
        Ok(a) => a,
        // BOOTP does not have the option.
        Err(_) if bootp => message.header.siaddr,
        Err(e) => {
            return Err(log_dhcp_client_errno!(
                client,
                e,
                "Failed to read {} option",
                name(code)
            ));
        }
    };
    let lifetime = if bootp {
        USEC_INFINITY
    } else {
        lease_lifetime(client, &message)?
    };
    let (t1, t2) = if lifetime == USEC_INFINITY {
        (0, 0)
    } else {
        lease_timeouts(client, &message, lifetime)
    };

    let address_of = |code| {
        optional(client, code, message.get_option_address(code)).unwrap_or(Ipv4Addr::UNSPECIFIED)
    };
    let addresses =
        |code| optional(client, code, message.get_option_addresses(code)).unwrap_or_default();
    let routes = |code| optional(client, code, message.get_option_routes(code));
    let string = |code| optional(client, code, message.get_option_string(code));
    let ignore_invalid = |code, value: &str| {
        log_dhcp_client!(
            client,
            "Received invalid {}, ignoring: {}",
            name(code),
            value
        );
    };

    let broadcast = address_of(SD_DHCP_OPTION_BROADCAST);
    let router = addresses(SD_DHCP_OPTION_ROUTER);
    let servers = [
        addresses(SD_DHCP_OPTION_DOMAIN_NAME_SERVER),
        addresses(SD_DHCP_OPTION_NTP_SERVER),
        addresses(SD_DHCP_OPTION_SIP_SERVER),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ];
    let static_routes = routes(SD_DHCP_OPTION_STATIC_ROUTE).unwrap_or_default();
    let classless_routes = routes(SD_DHCP_OPTION_CLASSLESS_STATIC_ROUTE)
        .or_else(|| routes(SD_DHCP_OPTION_PRIVATE_CLASSLESS_STATIC_ROUTE))
        .unwrap_or_default();
    let sixrd = optional(client, SD_DHCP_OPTION_6RD, message.get_option_6rd());
    let code = SD_DHCP_OPTION_DOMAIN_NAME;
    let domainname = optional(client, code, message.get_option_dns_name(code));

    let hostname = match message.get_option_hostname() {
        Err(e) if e != Errno::ENODATA => {
            log_dhcp_client_errno!(
                client,
                e,
                "Failed to parse {} and/or {} option, ignoring",
                name(SD_DHCP_OPTION_FQDN),
                name(SD_DHCP_OPTION_HOST_NAME)
            );
            None
        }
        r => r.ok(),
    };

    let code = SD_DHCP_OPTION_DOMAIN_SEARCH;
    let search_domains =
        optional(client, code, message.get_option_domains(code)).unwrap_or_default();
    let dnr = optional(client, SD_DHCP_OPTION_V4_DNR, message.get_option_dnr()).unwrap_or_default();

    let code = SD_DHCP_OPTION_DHCP_CAPTIVE_PORTAL;
    let captive_portal = string(code).filter(|url| {
        let valid = url
            .chars()
            .all(|c| URI_RESERVED.contains(c) || URI_UNRESERVED.contains(c));
        if !valid {
            ignore_invalid(code, url);
        }
        valid
    });
    let code = SD_DHCP_OPTION_TZDB_TIMEZONE;
    let timezone = string(code).filter(|tz| {
        let valid = timezone_is_valid(tz);
        if !valid {
            ignore_invalid(code, tz);
        }
        valid
    });

    let code = SD_DHCP_OPTION_MTU_INTERFACE;
    let mtu = match optional(client, code, message.get_option_u16(code)) {
        // RFC 2132 allows it down to 68, but with less than this IP is hardly usable.
        Some(mtu) if usize::from(mtu) < IPV4_MIN_REASSEMBLY_SIZE => {
            log_dhcp_client!(
                client,
                "Received too small {}, ignoring: {}",
                name(code),
                mtu
            );
            0
        }
        mtu => mtu.unwrap_or(0),
    };

    // RFC 8925, section 3.2: the option has to be ignored if the client did not ask for it.
    let code = SD_DHCP_OPTION_IPV6_ONLY_PREFERRED;
    let requested = !client.anonymize.get() && client.req_opts.borrow().contains(&code);
    let ipv6_only_preferred_usec = match requested.then(|| message.get_option_sec(code, false)) {
        Some(r) => optional(client, code, r).map_or(0, |t| {
            if network_test_mode_enabled() {
                t
            } else {
                t.max(MIN_V6ONLY_WAIT_USEC)
            }
        }),
        None => 0,
    };

    Ok(DhcpLease {
        message: Rc::new(message),
        t1,
        t2,
        lifetime,
        timestamp: TripleTimestamp::NULL,
        ipv6_only_preferred_usec,
        address,
        server_address,
        subnet_mask,
        broadcast,
        router,
        servers,
        dnr,
        static_routes,
        classless_routes,
        mtu,
        domainname,
        search_domains,
        hostname,
        captive_portal,
        timezone,
        sixrd,
    })
}

/// What a server has answered.
#[derive(Debug)]
pub(crate) enum DhcpReply {
    Offer(DhcpLease),
    Ack(DhcpLease),
    Nak,
}

fn unexpected<M: HasEventLoop + 'static>(client: &DhcpClient<M>, what: &str) -> Errno {
    log_dhcp_client_synthetic!(client, Errno::EBADMSG, "Received unexpected {}.", what)
}

fn lease_of<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: DhcpMessage,
    what: &str,
) -> Result<DhcpLease> {
    let lease = dhcp_lease_new_from_message(client, message).map_err(|e| {
        let protocol = if client.bootp.get() { "BOOTP" } else { "DHCP" };
        log_dhcp_client_errno!(client, e, "Failed to create {} lease", protocol)
    })?;
    log_dhcp_client!(client, "Received {} from {}", what, lease.server_address);
    Ok(lease)
}

fn client_parse_bootreply<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: DhcpMessage,
) -> Result<DhcpReply> {
    if client.state.get() != DhcpState::Selecting {
        return Err(unexpected(client, "BOOTREPLY"));
    }
    lease_of(client, message, "BOOTREPLY").map(DhcpReply::Ack)
}

fn client_parse_ack<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: DhcpMessage,
) -> Result<DhcpReply> {
    match client.state.get() {
        DhcpState::Selecting if client.rapid_commit.get() => {
            message
                .get_option_flag(SD_DHCP_OPTION_RAPID_COMMIT)
                .map_err(|e| {
                    log_dhcp_client_errno!(client, e, "Failed to get Rapid Commit option")
                })?;
        }
        DhcpState::Rebooting
        | DhcpState::Requesting
        | DhcpState::Renewing
        | DhcpState::Rebinding => {}
        _ => return Err(unexpected(client, "DHCPACK")),
    }
    lease_of(client, message, "DHCPACK").map(DhcpReply::Ack)
}

fn client_parse_offer<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: DhcpMessage,
) -> Result<DhcpReply> {
    if client.state.get() != DhcpState::Selecting {
        return Err(unexpected(client, "DHCPOFFER"));
    }
    lease_of(client, message, "DHCPOFFER").map(DhcpReply::Offer)
}

fn client_parse_nak<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    message: &DhcpMessage,
) -> Result<DhcpReply> {
    // It is an answer to DHCPREQUEST only.
    use DhcpState::*;
    if !matches!(
        client.state.get(),
        Rebooting | Requesting | Renewing | Rebinding
    ) {
        return Err(unexpected(client, "DHCPNAK"));
    }
    let a = message
        .get_option_address(SD_DHCP_OPTION_SERVER_IDENTIFIER)
        .map_err(|e| {
            log_dhcp_client_errno!(
                client,
                e,
                "Failed to read Server Identifier option in DHCPNAK"
            )
        })?;
    if client
        .lease
        .borrow()
        .as_ref()
        .is_some_and(|lease| lease.server_address != a)
    {
        let e = Errno::EBADMSG;
        return Err(log_dhcp_client_synthetic!(
            client,
            e,
            "Received DHCPNAK from unexpected server ({}).",
            a
        ));
    }
    let e = message.get_option_string(SD_DHCP_OPTION_ERROR_MESSAGE);
    log_dhcp_client!(
        client,
        "Received DHCPNAK: {}",
        e.as_deref().unwrap_or("n/a")
    );
    Ok(DhcpReply::Nak)
}

/// A lease that this returns has no timestamp yet. All errors mean that the message has to be ignored.
pub(crate) fn dhcp_client_parse_message<M: HasEventLoop + 'static>(
    client: &DhcpClient<M>,
    buf: &[u8],
) -> Result<DhcpReply> {
    let message = DhcpMessage::parse(
        buf,
        BOOTREPLY,
        Some(client.xid.get()),
        client.arp_type.get(),
        Some(&client.hw_addr.borrow()),
    )?;
    if client.bootp.get() {
        return client_parse_bootreply(client, message);
    }
    let message_type = message
        .get_option_u8(SD_DHCP_OPTION_MESSAGE_TYPE)
        .map_err(|e| log_dhcp_client_errno!(client, e, "Failed to read Message Type option"))?;
    match message_type {
        DHCP_OFFER => client_parse_offer(client, message),
        DHCP_ACK => client_parse_ack(client, message),
        DHCP_NAK => client_parse_nak(client, &message),
        t => {
            let e = Errno::EBADMSG;
            Err(log_dhcp_client_synthetic!(
                client,
                e,
                "Received message with unexpected type ({}).",
                t
            ))
        }
    }
}
