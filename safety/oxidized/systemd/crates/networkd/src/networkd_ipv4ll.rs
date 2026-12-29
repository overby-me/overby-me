//! IPv4 link-local addresses.

use libsystemd_network::sd_ipv4ll::Ipv4LLEvent;
use sd_basic::conf_log_errno_field;
use sd_basic::ether_addr_util::ether_addr_is_null;
use sd_basic::in_addr_util::{in_addr_from_string, in4_addr_is_link_local_dynamic};
use sd_basic::parse_util::parse_boolean;
use sd_net_shared::netif_util::net_get_unique_predictable_data;
use sd_netlink::linux::RT_SCOPE_LINK;

use crate::forward::*;
use crate::networkd_address::{
    Address, address_configure_handler_internal, address_remove_and_cancel, link_request_address,
};
use crate::networkd_ipv4acd::link_ipv4acd_supported;
use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_get_by_hw_addr, link_has_carrier,
    link_request_stacked_netdevs,
};
use crate::networkd_network::KeepConfiguration;
use crate::prelude::*;

pub const IPV4LL_ROUTE_METRIC: u32 = 2048;

pub fn link_ipv4ll_enabled(link: &Link) -> bool {
    link_ipv4acd_supported(link)
        && link.network().is_some_and(|n| {
            n.bond.is_none()
                && n.link_local
                    .is_some_and(|f| f.contains(AddressFamily::IPV4))
        })
}

fn address_new_from_ipv4ll(ll: &Ipv4LL) -> Result<Address> {
    Ok(Address {
        source: Cell::new(NetworkConfigSource::Ipv4LL),
        scope: Cell::new(RT_SCOPE_LINK),
        route_metric: Cell::new(IPV4LL_ROUTE_METRIC),
        ..Address::new(ll.get_address()?.into(), 16)
    })
}

fn ipv4ll_address_lost(m: &mut Manager, ll: &Ipv4LL, link: &Rc<Link>) -> Result {
    link.ipv4ll_address_configured.set(false);

    let address = match address_new_from_ipv4ll(ll) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r?,
    };
    log_link_debug!(link, "IPv4 link-local release {}", address.in_addr);
    address_remove_and_cancel(m, &Rc::new(address), link)
}

fn ipv4ll_address_handler(
    m: &mut Manager,
    message: &mut Message,
    _req: &Rc<Request>,
    link: &Rc<Link>,
    address: &Rc<Address>,
) -> Result {
    if address_configure_handler_internal(m, message, link, address)? {
        link.ipv4ll_address_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn ipv4ll_address_claimed(m: &mut Manager, ll: &Ipv4LL, link: &Rc<Link>) -> Result {
    link.ipv4ll_address_configured.set(false);

    let address = match address_new_from_ipv4ll(ll) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r?,
    };
    log_link_debug!(link, "IPv4 link-local claim {}", address.in_addr);
    link_request_stacked_netdevs(m, link, Some(NetDevLocalAddressType::Ipv4LL))?;
    link_request_address(m, link, &address, None, Some(ipv4ll_address_handler)).map(drop)
}

fn ipv4ll_handler(m: &mut Manager, ll: &Rc<Ipv4LL>, event: Ipv4LLEvent, link: &Rc<Link>) {
    if matches!(link.state.get(), LinkState::Failed | LinkState::Linger) {
        return;
    }
    let r = match event {
        Ipv4LLEvent::Stop => ipv4ll_address_lost(m, ll, link),
        Ipv4LLEvent::Conflict => ipv4ll_address_lost(m, ll, link).and_then(|()| {
            ll.restart(m).map_err(|e| {
                log_link_warning_errno!(link, e, "Could not acquire IPv4 link-local address")
            })
        }),
        Ipv4LLEvent::Bind => ipv4ll_address_claimed(m, ll, link)
            .map_err(|e| log_link_error_errno!(link, e, "Failed to configure ipv4ll address")),
    };
    if r.is_err() {
        link_enter_failed(m, link);
    }
}

fn ipv4ll_check_mac(m: &Manager, mac: &EtherAddr) -> bool {
    HwAddrData::new(mac).is_ok_and(|hw_addr| link_get_by_hw_addr(m, &hw_addr).is_ok())
}

/// Which address to try first, if there is a reason for one. It is the interface's from then on.
fn ipv4ll_take_address(link: &Link, network: &Network) -> Option<Ipv4Addr> {
    let find = |source, wanted: fn(Ipv4Addr) -> bool| {
        link.addresses()
            .into_iter()
            .filter(|a| a.source.get() == source)
            .find_map(|a| match a.in_addr {
                IpAddr::V4(v4) if wanted(v4) => Some((a, v4)),
                _ => None,
            })
    };
    if let Some((_, address)) = find(NetworkConfigSource::Ipv4LL, |_| true) {
        return Some(address);
    }
    if let Some(IpAddr::V4(address)) = network.ipv4ll_start_address {
        return Some(address);
    }
    if !network
        .keep_configuration
        .contains(KeepConfiguration::DYNAMIC)
    {
        return None;
    }
    let (a, address) = find(NetworkConfigSource::Foreign, in4_addr_is_link_local_dynamic)?;
    // So that link_drop_unmanaged_addresses() leaves it alone.
    a.source.set(NetworkConfigSource::Ipv4LL);
    Some(address)
}

pub fn ipv4ll_configure(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(network) = link.network() else {
        return Ok(());
    };
    if !link_ipv4ll_enabled(link) || link.ipv4ll.borrow().is_some() {
        return Ok(());
    }

    let ll = Ipv4LL::new();
    ll.attach_event(0)?;
    let dev = link.dev.borrow().clone();
    if let Some(Ok(seed)) =
        dev.map(|dev| net_get_unique_predictable_data(&dev, /* use_sysname= */ true))
    {
        ll.set_address_seed(seed)?;
    }
    if let Some(address) = ipv4ll_take_address(link, &network) {
        ll.set_address(m, address)?;
    }
    ll.set_mac(m, link.hw_addr.borrow().ether().unwrap_or_default())?;
    ll.set_timeout(network.ipv4_dad_timeout_usec);
    ll.set_ifindex(link.ifindex)?;
    let weak = Rc::downgrade(link);
    ll.set_callback(Some(Rc::new(move |m, ll, event| {
        if let Some(link) = weak.upgrade() {
            ipv4ll_handler(m, ll, event, &link);
        }
    })));
    ll.set_check_mac_callback(Some(Rc::new(|m, _, mac| ipv4ll_check_mac(m, mac))));
    link.ipv4ll.replace(Some(ll));
    Ok(())
}

/// Returns whether it was started.
pub fn ipv4ll_start(m: &mut Manager, link: &Rc<Link>) -> Result<bool> {
    let Some(ll) = link.ipv4ll.borrow().clone() else {
        return Ok(false);
    };
    if ll.is_running() || !link_has_carrier(link) {
        return Ok(false);
    }
    // The DHCP client, when it is stopped on exit, is what would have us start then.
    if m.state.get() == ManagerState::Stopped {
        return Ok(false);
    }
    ll.start(m)?;
    Ok(true)
}

/// `network` is the previous .network file.
pub fn link_drop_ipv4ll_config(
    m: &mut Manager,
    link: &Rc<Link>,
    network: Option<&Rc<Network>>,
) -> Result {
    if link
        .network()
        .as_ref()
        .zip(network)
        .is_some_and(|(a, b)| Rc::ptr_eq(a, b))
    {
        return Ok(());
    }

    let mut ret = Ok(());
    let ll = link.ipv4ll.borrow().clone();
    if !link_ipv4ll_enabled(link) {
        if let Some(ll) = &ll {
            ll.stop(m);
        }
        // When we have just started, the client does not know the address. See also link_drop_dhcp4_config().
        for a in link
            .addresses()
            .iter()
            .filter(|a| a.source.get() == NetworkConfigSource::Ipv4LL)
        {
            let r = address_remove_and_cancel(m, a, link);
            ret = ret.and(r);
        }
    }
    link.ipv4ll.replace(None);
    if let Some(ll) = ll {
        ll.free(m);
    }
    ret
}

pub fn ipv4ll_update_mac(m: &mut Manager, link: &Rc<Link>) -> Result {
    let mac = link
        .hw_addr
        .borrow()
        .ether()
        .filter(|mac| !ether_addr_is_null(mac));
    let ll = link.ipv4ll.borrow().clone();
    match (ll, mac) {
        (Some(ll), Some(mac)) => ll.set_mac(m, mac),
        _ => Ok(()),
    }
}

/// Without LinkLocalAddressing= before it, the setting has no effect, as in upstream.
pub fn config_parse_ipv4ll(
    c: &ParseContext<'_>,
    link_local: &mut Option<AddressFamily>,
) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    let b = match parse_boolean(rvalue) {
        Ok(b) => b,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {lvalue}={rvalue}, ignoring assignment. Note that the setting {lvalue}= is deprecated, \
                 please use LinkLocalAddressing= instead."
            );
            return Ok(false);
        }
    };
    let mut family = link_local.unwrap_or_default();
    family.set(AddressFamily::IPV4, b);
    if link_local.is_some() {
        *link_local = Some(family);
    }
    conf_log!(
        c,
        LOG_WARNING,
        "{lvalue}={rvalue} is deprecated, please use LinkLocalAddressing={} instead.",
        family.as_str()
    );
    Ok(false)
}

pub fn config_parse_ipv4ll_address(
    c: &ParseContext<'_>,
    address: &mut Option<IpAddr>,
) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        *address = None;
        return Ok(false);
    }
    match in_addr_from_string(AF_INET, rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse {}=, ignoring assignment: {rvalue}",
                c.lvalue
            );
        }
        Ok(a) if !matches!(a, IpAddr::V4(v4) if in4_addr_is_link_local_dynamic(v4)) => conf_log!(
            c,
            LOG_WARNING,
            "Specified address cannot be used as an IPv4 link local address, ignoring assignment: {rvalue}"
        ),
        Ok(a) => *address = Some(a),
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networkd_manager::manager_new;
    use crate::test_util::{new_link, parse_network};

    fn link(m: &mut Manager, text: &str) -> Rc<Link> {
        let mut network = parse_network(m, &format!("[Network]\n{text}\n"));
        network.keep_configuration = network
            .keep_configuration_setting
            .unwrap_or(KeepConfiguration::NO);
        new_link(m, 42, "ipv4ll-test", network)
    }

    #[test]
    fn deprecated_setting() {
        let m = manager_new(true).unwrap();
        let link_local = |text: &str| parse_network(&m, &format!("[Network]\n{text}\n")).link_local;
        assert_eq!(
            link_local("LinkLocalAddressing=ipv6\nIPv4LL=yes"),
            Some(AddressFamily::YES)
        );
        assert_eq!(
            link_local("LinkLocalAddressing=yes\nIPv4LL=no"),
            Some(AddressFamily::IPV6)
        );
        assert_eq!(
            link_local("LinkLocalAddressing=ipv4\nIPv4LL=foo"),
            Some(AddressFamily::IPV4)
        );
        assert_eq!(link_local("IPv4LL=yes"), None);
    }

    #[test]
    fn start_address() {
        let m = manager_new(true).unwrap();
        for (value, valid) in [
            ("169.254.1.0", true),
            ("169.254.254.255", true),
            ("169.254.0.255", false),
            ("169.254.255.0", false),
            ("192.0.2.1", false),
            ("fe80::1", false),
        ] {
            let address = parse_network(&m, &format!("[Network]\nIPv4LLStartAddress={value}\n"))
                .ipv4ll_start_address;
            assert_eq!(address, value.parse().ok().filter(|_| valid), "{value}");
        }
        let text = "[Network]\nIPv4LLStartAddress=169.254.1.1\nIPv4LLStartAddress=\n";
        assert_eq!(parse_network(&m, text).ipv4ll_start_address, None);
    }

    #[test]
    fn address_to_try_first() {
        let m = &mut manager_new(true).unwrap();
        let first = |m: &mut Manager, text: &str, addresses: &[(&str, NetworkConfigSource)]| {
            let link = link(m, text);
            for (a, source) in addresses {
                let address = Address::new(a.parse().unwrap(), 16);
                address.source.set(*source);
                link.addresses_set.borrow_mut().insert(Rc::new(address));
            }
            let address = ipv4ll_take_address(&link, &link.network().unwrap());
            (
                address.map(|a| a.octets()[3]),
                link.addresses()
                    .iter()
                    .map(|a| a.source.get())
                    .collect::<Vec<_>>(),
            )
        };
        let (start, keep) = (
            "IPv4LLStartAddress=169.254.7.7",
            "KeepConfiguration=dynamic",
        );
        let foreign = [
            ("192.0.2.1", NetworkConfigSource::Foreign),
            ("169.254.8.8", NetworkConfigSource::Foreign),
        ];
        let own = [foreign[1], ("169.254.9.9", NetworkConfigSource::Ipv4LL)];
        assert_eq!(first(m, "", &[]).0, None);
        assert_eq!(first(m, start, &own).0, Some(9));
        assert_eq!(first(m, &format!("{start}\n{keep}"), &foreign).0, Some(7));
        assert_eq!(first(m, "", &foreign).0, None);
        let sources = vec![NetworkConfigSource::Foreign, NetworkConfigSource::Ipv4LL];
        assert_eq!(first(m, keep, &foreign), (Some(8), sources));
    }

    #[test]
    fn configure() {
        let m = &mut manager_new(true).unwrap();
        let link = link(
            m,
            "LinkLocalAddressing=ipv4\nIPv4LLStartAddress=169.254.7.7",
        );
        ipv4ll_configure(m, &link).unwrap();
        let ll = link.ipv4ll.borrow().clone().unwrap();
        // It has no address yet that it could lose or claim.
        ipv4ll_handler(m, &ll, Ipv4LLEvent::Bind, &link);
        ipv4ll_handler(m, &ll, Ipv4LLEvent::Stop, &link);
        assert_eq!(
            (m.request_queue.iter().count(), link.state.get()),
            (0, LinkState::Configuring)
        );

        // Whoever has the address of one of our interfaces is no reason for a conflict.
        assert!(ipv4ll_check_mac(m, &crate::test_util::MAC));
        assert!(!ipv4ll_check_mac(m, &[2; 6]));

        let same = link.network();
        link_drop_ipv4ll_config(m, &link, same.as_ref()).unwrap();
        assert!(link.ipv4ll.borrow().is_some());
        link_drop_ipv4ll_config(m, &link, None).unwrap();
        assert!(link.ipv4ll.borrow().is_none());
    }
}
