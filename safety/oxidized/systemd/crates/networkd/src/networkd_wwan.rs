//! Mobile broadband: modems of ModemManager, and the addresses of their connections, which are called bearers.

use std::rc::Weak;

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::{
    ConfigParseStringFlags, config_parse_bool, config_parse_string, config_parse_tristate,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::parse_util::safe_atou;
use sd_basic::socket_netlink::InAddrFull;
use sd_daemon_shared::BusSlot;

use crate::forward::*;
use crate::networkd_address::{
    Address, address_configure_handler_internal, address_get, address_remove, link_request_address,
};
use crate::networkd_dhcp_common::{link_dhcp4_enabled, link_dhcp6_enabled};
use crate::networkd_dhcp4::dhcp4_start;
use crate::networkd_dhcp6::dhcp6_start;
use crate::networkd_link::{link_check_ready, link_enter_failed, link_get_by_name, link_set_state};
use crate::networkd_ndisc::{link_ndisc_enabled, ndisc_start};
use crate::networkd_route::{
    Route, link_request_route, route_configure_handler_internal, route_get, route_remove,
};
use crate::networkd_route_nexthop::RouteNextHop;
use crate::networkd_setlink::link_request_to_bring_up_or_down;
use crate::prelude::*;

/// `MM_BEARER_IP_FAMILY_*`
pub const MM_BEARER_IP_FAMILY_NONE: u32 = 0;
const MM_BEARER_IP_FAMILY_IPV4: u32 = 1 << 0;
const MM_BEARER_IP_FAMILY_IPV6: u32 = 1 << 1;
const MM_BEARER_IP_FAMILY_IPV4V6: u32 = 1 << 2;
const MM_BEARER_IP_FAMILY_ANY: u32 = 0xFFFF_FFFF;

/// `MM_BEARER_ALLOWED_AUTH_*`
pub const MM_BEARER_ALLOWED_AUTH_UNKNOWN: u32 = 0;
const MM_BEARER_ALLOWED_AUTH_NONE: u32 = 1 << 0;
const MM_BEARER_ALLOWED_AUTH_PAP: u32 = 1 << 1;
const MM_BEARER_ALLOWED_AUTH_CHAP: u32 = 1 << 2;
const MM_BEARER_ALLOWED_AUTH_MSCHAP: u32 = 1 << 3;
const MM_BEARER_ALLOWED_AUTH_MSCHAPV2: u32 = 1 << 4;
const MM_BEARER_ALLOWED_AUTH_EAP: u32 = 1 << 5;

/// `MM_BEARER_IP_METHOD_*`
const MM_BEARER_IP_METHOD_STATIC: u32 = 2;
const MM_BEARER_IP_METHOD_DHCP: u32 = 3;

/// `MM_MODEM_STATE_*`
const MM_MODEM_STATE_UNKNOWN: i32 = 0;
/// `MM_MODEM_STATE_FAILED_REASON_*`
pub const MM_MODEM_STATE_FAILED_REASON_NONE: u32 = 0;

/// `Ip4Config` or `Ip6Config` of a [`Bearer`].
pub struct BearerIpConfig<A> {
    /// `MM_BEARER_IP_METHOD_*`
    pub method: Cell<u32>,
    pub prefixlen: Cell<u8>,
    /// Unspecified if it is not known. The same goes for the gateway.
    pub address: Cell<A>,
    pub gateway: Cell<A>,
}

impl<A> BearerIpConfig<A> {
    fn new(null: A) -> Self
    where
        A: Copy,
    {
        Self {
            method: Cell::new(0),
            prefixlen: Cell::new(0),
            address: Cell::new(null),
            gateway: Cell::new(null),
        }
    }
}

pub struct Bearer {
    pub modem: Weak<Modem>,

    /// For the GetAll() call.
    pub slot_getall: RefCell<Option<BusSlot<Manager>>>,

    /// Such as /org/freedesktop/ModemManager/Bearer/0.
    pub path: String,
    /// Of the interface, such as wwan0.
    pub name: RefCell<Option<String>>,

    /// Which of the following two there are.
    pub ip_type: Cell<AddressFamily>,
    pub ip4: BearerIpConfig<Ipv4Addr>,
    pub ip6: BearerIpConfig<Ipv6Addr>,
    pub dns: RefCell<Vec<InAddrFull>>,

    pub connected: Cell<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModemReconnectState {
    /// There is nothing to do, the modem is connected for example.
    Done,
    Scheduled,
    /// For the modem to recover.
    Waiting,
}

pub struct Modem {
    pub slot_propertieschanged: RefCell<Option<BusSlot<Manager>>>,
    pub slot_connect: RefCell<Option<BusSlot<Manager>>>,

    /// Such as /org/freedesktop/ModemManager/Modem/0.
    pub path: String,
    pub manufacturer: RefCell<Option<String>>,
    pub model: RefCell<Option<String>>,
    /// The port that is a network interface.
    pub port_name: RefCell<Option<String>>,

    pub bearers_by_path: RefCell<IndexMap<String, Rc<Bearer>>>,
    pub bearers_by_name: RefCell<IndexMap<String, Rc<Bearer>>>,

    /// `MM_MODEM_STATE_*`
    pub state: Cell<i32>,
    /// `MM_MODEM_STATE_FAILED_REASON_*`
    pub state_fail_reason: Cell<u32>,
    pub reconnect_state: Cell<ModemReconnectState>,
}

/// Forgets about it. It does nothing anymore once the last reference is gone.
pub fn bearer_free(b: &Rc<Bearer>) {
    b.slot_getall.take();
    let Some(modem) = b.modem.upgrade() else {
        return;
    };
    modem
        .bearers_by_path
        .borrow_mut()
        .retain(|_, other| !Rc::ptr_eq(other, b));
    modem
        .bearers_by_name
        .borrow_mut()
        .retain(|_, other| !Rc::ptr_eq(other, b));
}

/// EEXIST if there is one with this path.
pub fn bearer_new(modem: &Rc<Modem>, path: &str) -> Result<Rc<Bearer>> {
    if modem.bearers_by_path.borrow().contains_key(path) {
        return Err(Errno::EEXIST);
    }
    let b = Rc::new(Bearer {
        modem: Rc::downgrade(modem),
        slot_getall: RefCell::new(None),
        path: path.into(),
        name: RefCell::new(None),
        ip_type: Cell::new(AddressFamily::NO),
        ip4: BearerIpConfig::new(Ipv4Addr::UNSPECIFIED),
        ip6: BearerIpConfig::new(Ipv6Addr::UNSPECIFIED),
        dns: RefCell::new(Vec::new()),
        connected: Cell::new(false),
    });
    modem
        .bearers_by_path
        .borrow_mut()
        .insert(path.into(), Rc::clone(&b));
    Ok(b)
}

pub fn bearer_set_name(b: &Rc<Bearer>, name: &str) {
    if b.name.borrow().as_deref() == Some(name) {
        return;
    }
    let Some(modem) = b.modem.upgrade() else {
        return;
    };
    let mut bearers_by_name = modem.bearers_by_name.borrow_mut();
    bearers_by_name.retain(|_, other| !Rc::ptr_eq(other, b));
    if name.is_empty() {
        b.name.take();
        return;
    }
    *b.name.borrow_mut() = Some(name.into());

    // When the modem connects again, maybe with other options, there can be a new bearer for the same interface. We may learn about that
    // before the old one is gone.
    if let Some(old) = bearers_by_name.insert(name.into(), Rc::clone(b)) {
        old.name.take();
    }
}

pub fn bearer_get_by_path(m: &Manager, path: &str) -> Option<Rc<Bearer>> {
    m.modems_by_path
        .values()
        .find_map(|modem| modem.bearers_by_path.borrow().get(path).cloned())
}

/// EEXIST if there is one with this path.
pub fn modem_new(m: &mut Manager, path: &str) -> Result<Rc<Modem>> {
    if m.modems_by_path.contains_key(path) {
        return Err(Errno::EEXIST);
    }
    let modem = Rc::new(Modem {
        slot_propertieschanged: RefCell::new(None),
        slot_connect: RefCell::new(None),
        path: path.into(),
        manufacturer: RefCell::new(None),
        model: RefCell::new(None),
        port_name: RefCell::new(None),
        bearers_by_path: RefCell::default(),
        bearers_by_name: RefCell::default(),
        state: Cell::new(MM_MODEM_STATE_UNKNOWN),
        state_fail_reason: Cell::new(MM_MODEM_STATE_FAILED_REASON_NONE),
        reconnect_state: Cell::new(ModemReconnectState::Done),
    });
    m.modems_by_path.insert(path.into(), Rc::clone(&modem));
    Ok(modem)
}

pub fn modem_get_by_path(m: &Manager, path: &str) -> Option<Rc<Modem>> {
    m.modems_by_path.get(path).cloned()
}

pub fn link_get_modem(m: &Manager, link: &Link) -> Option<Rc<Modem>> {
    m.modems_by_path
        .values()
        .find(|modem| modem.port_name.borrow().as_deref() == Some(&*link.ifname()))
        .cloned()
}

pub fn link_get_bearer(m: &Manager, link: &Link) -> Option<Rc<Bearer>> {
    let ifname = link.ifname();
    m.modems_by_path
        .values()
        .find_map(|modem| modem.bearers_by_name.borrow().get(&*ifname).cloned())
}

/// False if the interface belongs to a modem that does not want DHCP for this family. True for all others.
pub fn link_dhcp_enabled_by_bearer(m: &Manager, link: &Link, family: i32) -> bool {
    let Some(b) = link_get_bearer(m, link) else {
        return true;
    };
    let method = if family == AF_INET {
        &b.ip4.method
    } else {
        &b.ip6.method
    };
    b.connected.get()
        && b.ip_type.get().contains(AddressFamily::from_af(family))
        && method.get() == MM_BEARER_IP_METHOD_DHCP
}

fn bearer_check_configured(m: &mut Manager, link: &Rc<Link>) {
    if link.bearer_messages.get() == 0 {
        link.bearer_configured.set(true);
        link_check_ready(m, link);
    }
}

fn bearer_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)? {
        bearer_check_configured(m, link);
    }
    Ok(())
}

fn link_request_bearer_address(
    m: &mut Manager,
    link: &Rc<Link>,
    addr: IpAddr,
    prefixlen: u8,
) -> Result {
    if addr.is_unspecified() {
        return Ok(());
    }
    let source = Cell::new(NetworkConfigSource::ModemManager);
    let address = Address {
        source,
        ..Address::new(addr, prefixlen)
    };
    match address_get(link, &address) {
        None => link.bearer_configured.set(false),
        Some(existing) => existing.unmark(),
    }
    link_request_address(
        m,
        link,
        &address,
        Some(&link.bearer_messages),
        Some(bearer_address_handler),
    )
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to request address provided by bearer"))
    .map(drop)
}

fn bearer_route_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    link: &Rc<Link>,
    route: &Rc<Route>,
) -> Result {
    if route_configure_handler_internal(m, message, req, route)? {
        bearer_check_configured(m, link);
    }
    Ok(())
}

fn link_request_bearer_route(
    m: &mut Manager,
    link: &Rc<Link>,
    gw: IpAddr,
    prefsrc: IpAddr,
) -> Result {
    let Some(network) = link.network().filter(|_| !gw.is_unspecified()) else {
        return Ok(());
    };
    if network.mm_use_gateway == Some(false) {
        return Ok(());
    }
    let family = if gw.is_ipv4() { AF_INET } else { AF_INET6 };
    let mut route = Route {
        source: Cell::new(NetworkConfigSource::ModemManager),
        family,
        prefsrc,
        nexthop: RouteNextHop {
            family,
            gw: Some(gw),
            ..Default::default()
        },
        ..Default::default()
    };
    if network.mm_route_metric_set {
        route.priority = network.mm_route_metric;
        route.priority_set = true;
    }
    match route_get(m, &route) {
        None => link.bearer_configured.set(false),
        Some(existing) => existing.unmark(),
    }
    link_request_route(
        m,
        link,
        &route,
        Some(&link.bearer_messages),
        Some(bearer_route_handler),
    )
    .map_err(|e| log_link_warning_errno!(link, e, "Failed to request gateway provided by bearer"))
    .map(drop)
}

fn link_apply_bearer_ipv4(m: &mut Manager, link: &Rc<Link>, b: &Bearer) -> Result {
    let method = if b.connected.get() {
        Some(b.ip4.method.get())
    } else {
        None
    };
    if method == Some(MM_BEARER_IP_METHOD_STATIC) {
        link_request_bearer_address(m, link, b.ip4.address.get().into(), b.ip4.prefixlen.get())?;
        link_request_bearer_route(
            m,
            link,
            b.ip4.gateway.get().into(),
            b.ip4.address.get().into(),
        )?;
    }

    if method == Some(MM_BEARER_IP_METHOD_DHCP) {
        if !link_dhcp4_enabled(m, link) {
            log_link_notice!(
                link,
                "The WWAN connection requested DHCPv4 client, but it is disabled."
            );
        }
        dhcp4_start(m, link)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCPv4 client"))?;
    } else {
        let client = link.dhcp_client.borrow().clone();
        if let Some(client) = client {
            client.stop(m);
        }
    }
    Ok(())
}

fn link_apply_bearer_ipv6(m: &mut Manager, link: &Rc<Link>, b: &Bearer) -> Result {
    let method = if b.connected.get() {
        Some(b.ip6.method.get())
    } else {
        None
    };
    if method == Some(MM_BEARER_IP_METHOD_STATIC) {
        link_request_bearer_address(m, link, b.ip6.address.get().into(), b.ip6.prefixlen.get())?;
        link_request_bearer_route(
            m,
            link,
            b.ip6.gateway.get().into(),
            b.ip6.address.get().into(),
        )?;
    }

    if method == Some(MM_BEARER_IP_METHOD_DHCP) {
        if !link_ndisc_enabled(m, link) && !link_dhcp6_enabled(m, link) {
            log_link_notice!(
                link,
                "The WWAN connection requested IPv6 dynamic address configuration,but both IPv6 Router Discovery and \
                 DHCPv6 client are disabled."
            );
        }
        ndisc_start(m, link).map_err(|e| {
            log_link_warning_errno!(link, e, "Failed to start IPv6 Router Discovery")
        })?;
        dhcp6_start(m, link)
            .map_err(|e| log_link_warning_errno!(link, e, "Failed to start DHCPv6 client"))?;
    } else {
        let (client, ndisc) = (
            link.dhcp6_client.borrow().clone(),
            link.ndisc.borrow().clone(),
        );
        if let Some(client) = client {
            client.stop(m);
        }
        if let Some(ndisc) = ndisc {
            ndisc.stop(m);
        }
    }
    Ok(())
}

fn link_apply_bearer_impl(m: &mut Manager, link: &Rc<Link>, b: Option<&Bearer>) -> Result {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(());
    }

    fn from_bearer<T: ConfigObject>(object: &Rc<T>) -> bool {
        object.source().get() == NetworkConfigSource::ModemManager
    }

    // What is still marked in the end is not wanted anymore.
    link.addresses()
        .iter()
        .filter(|a| from_bearer(a))
        .for_each(|a| a.mark());
    m.routes
        .iter()
        .filter(|r| from_bearer(r))
        .for_each(|r| r.mark());

    if let Some(b) = b {
        if b.ip_type.get().contains(AddressFamily::IPV4) {
            link_apply_bearer_ipv4(m, link, b)?;
        }
        if b.ip_type.get().contains(AddressFamily::IPV6) {
            link_apply_bearer_ipv6(m, link, b)?;
        }
    }

    let mut ret = Ok(());
    for address in link
        .addresses()
        .iter()
        .filter(|a| from_bearer(a) && a.is_marked())
    {
        if let Err(e) = address_remove(m, address, link) {
            ret = Err(e);
        }
    }
    for route in m
        .routes()
        .iter()
        .filter(|r| from_bearer(r) && r.is_marked())
    {
        if let Err(e) = route_remove(m, route) {
            ret = Err(e);
        }
    }
    ret?;

    if link.bearer_messages.get() == 0 {
        link.bearer_configured.set(true);
    }
    if !link.bearer_configured.get() {
        link_set_state(m, link, LinkState::Configuring);
    }
    link_check_ready(m, link);
    Ok(())
}

pub fn link_apply_bearer(m: &mut Manager, link: &Rc<Link>) -> Result {
    let b = link_get_bearer(m, link);
    link_apply_bearer_impl(m, link, b.as_deref()).inspect_err(|_| link_enter_failed(m, link))
}

pub fn bearer_update_link(m: &mut Manager, b: &Bearer) -> Result {
    let Some(name) = b.name.borrow().clone() else {
        return Ok(());
    };
    let Ok(link) = link_get_by_name(m, &name) else {
        return Ok(());
    };

    // The interface has to be brought up as well, because ModemManager brings it down while it connects.
    link_apply_bearer_impl(m, &link, Some(b))
        .and_then(|()| link_request_to_bring_up_or_down(m, &link, b.connected.get()))
        .inspect_err(|_| link_enter_failed(m, &link))
}

pub fn bearer_drop(m: &mut Manager, b: &Rc<Bearer>) {
    b.connected.set(false);
    // If that fails so did the link.
    let _ = bearer_update_link(m, b);
    bearer_free(b);
}

fn config_parse_mm_route_metric(c: &ParseContext<'_>, network: &mut Network) -> Result<bool> {
    if c.rvalue.is_empty() {
        network.mm_route_metric_set = false;
        return Ok(true);
    }
    match safe_atou(c.rvalue) {
        Err(e) => c.parse_error(e),
        Ok(metric) => {
            network.mm_route_metric = metric;
            network.mm_route_metric_set = true;
            Ok(true)
        }
    }
}

fn config_parse_mm_allowed_auth(c: &ParseContext<'_>, allowed_auth: &mut u32) -> Result<bool> {
    if c.rvalue.is_empty() {
        *allowed_auth = MM_BEARER_ALLOWED_AUTH_UNKNOWN;
        return Ok(true);
    }
    let mut p = Some(c.rvalue);
    loop {
        let auth = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Err(e) => return c.parse_error(e),
            Ok(None) => return Ok(true),
            Ok(Some(auth)) => auth,
        };
        *allowed_auth |= match auth.as_str() {
            "none" => MM_BEARER_ALLOWED_AUTH_NONE,
            "pap" => MM_BEARER_ALLOWED_AUTH_PAP,
            "chap" => MM_BEARER_ALLOWED_AUTH_CHAP,
            "mschap" => MM_BEARER_ALLOWED_AUTH_MSCHAP,
            "mschapv2" => MM_BEARER_ALLOWED_AUTH_MSCHAPV2,
            "eap" => MM_BEARER_ALLOWED_AUTH_EAP,
            _ => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Unknown auth value '{auth}', ignoring"
                );
                continue;
            }
        };
    }
}

fn config_parse_mm_ip_family(c: &ParseContext<'_>, ip_family: &mut u32) -> Result<bool> {
    *ip_family = match c.rvalue {
        "" => MM_BEARER_IP_FAMILY_NONE,
        "ipv4" => MM_BEARER_IP_FAMILY_IPV4,
        "ipv6" => MM_BEARER_IP_FAMILY_IPV6,
        "both" => MM_BEARER_IP_FAMILY_IPV4V6,
        "any" => MM_BEARER_IP_FAMILY_ANY,
        _ => return c.parse_error(Errno::EINVAL),
    };
    Ok(true)
}

const SAFE_AND_ASCII: i32 = ConfigParseStringFlags::SAFE_AND_ASCII.bits();

sd_basic::config_items! {
    /// The settings of the sections that belong here.
    pub fn network_items(n: &mut Network) {
        "MobileNetwork.APN": config_parse_string, SAFE_AND_ASCII => n.mm_apn;
        "MobileNetwork.AllowRoaming": config_parse_bool => n.mm_allow_roaming;
        "MobileNetwork.AllowedAuthenticationMechanisms": config_parse_mm_allowed_auth => n.mm_allowed_auth;
        "MobileNetwork.IPFamily": config_parse_mm_ip_family => n.mm_ip_family;
        "MobileNetwork.OperatorId": config_parse_string, SAFE_AND_ASCII => n.mm_operator_id;
        "MobileNetwork.User": config_parse_string, SAFE_AND_ASCII => n.mm_user;
        "MobileNetwork.Password": config_parse_string, SAFE_AND_ASCII => n.mm_password;
        "MobileNetwork.PIN": config_parse_string, SAFE_AND_ASCII => n.mm_pin;
        "MobileNetwork.RouteMetric": config_parse_mm_route_metric;
        "MobileNetwork.UseGateway": config_parse_tristate => n.mm_use_gateway;
    }
}
