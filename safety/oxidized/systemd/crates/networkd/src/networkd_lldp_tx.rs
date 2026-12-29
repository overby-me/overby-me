//! Sending LLDP.

use libsystemd_network::sd_lldp::{
    SD_LLDP_SYSTEM_CAPABILITIES_BRIDGE, SD_LLDP_SYSTEM_CAPABILITIES_ROUTER,
    SD_LLDP_SYSTEM_CAPABILITIES_STATION,
};
use libsystemd_network::sd_lldp_tx::LldpMulticastMode;
use sd_basic::conf_log_errno_field;
use sd_basic::parse_util::parse_boolean;

use crate::forward::*;
use crate::networkd_lldp_rx::link_has_lldp_peer;
use crate::networkd_sysctl::link_get_ip_forwarding;
use crate::prelude::*;

fn set_capabilities(m: &Manager, link: &Link, lldp_tx: &LldpTx) -> Result {
    let forwards = [AF_INET, AF_INET6]
        .into_iter()
        .any(|family| link_get_ip_forwarding(m, link, family) == Some(true));
    lldp_tx.set_capabilities(
        SD_LLDP_SYSTEM_CAPABILITIES_STATION
            | SD_LLDP_SYSTEM_CAPABILITIES_BRIDGE
            | SD_LLDP_SYSTEM_CAPABILITIES_ROUTER,
        if forwards {
            SD_LLDP_SYSTEM_CAPABILITIES_ROUTER
        } else {
            SD_LLDP_SYSTEM_CAPABILITIES_STATION
        },
    )
}

pub fn link_lldp_tx_configure(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(network) = link.network() else {
        return Ok(());
    };
    let Some(mode) = network
        .lldp_multicast_mode
        .filter(|_| link_has_lldp_peer(link))
    else {
        return Ok(());
    };
    if link.lldp_tx.borrow().is_some() {
        return Err(Errno::EBUSY);
    }

    let lldp_tx = LldpTx::new();
    lldp_tx.attach_event(0)?;
    lldp_tx.set_ifindex(link.ifindex)?;
    lldp_tx.set_hwaddr(link.hw_addr.borrow().ether().unwrap_or_default())?;
    lldp_tx.set_multicast_mode(mode);
    set_capabilities(m, link, &lldp_tx)?;
    lldp_tx.set_port_description(network.description.as_deref())?;
    lldp_tx.set_mud_url(network.lldp_mudurl.as_deref())?;
    if let Some(netdev) = link.netdev().filter(|n| n.kind == NetDevKind::Vlan) {
        lldp_tx.set_vlan_id(netdev.vlan()?.id);
    }
    link.lldp_tx.replace(Some(lldp_tx));
    Ok(())
}

pub fn link_lldp_tx_update_capabilities(m: &mut Manager, link: &Rc<Link>) -> Result {
    let Some(lldp_tx) = link.lldp_tx.borrow().clone() else {
        return Ok(());
    };
    set_capabilities(m, link, &lldp_tx)?;
    if lldp_tx.is_running() {
        lldp_tx.stop(m);
        lldp_tx.start(m)?;
    }
    Ok(())
}

/// `None` does not send anything.
pub fn config_parse_lldp_multicast_mode(
    c: &ParseContext<'_>,
    mode: &mut Option<LldpMulticastMode>,
) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        *mode = None;
    } else if let Ok(b) = parse_boolean(rvalue) {
        *mode = b.then_some(LldpMulticastMode::NearestBridge);
    } else if let Some(m) = LldpMulticastMode::from_string(rvalue) {
        *mode = Some(m);
    } else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            Errno::EINVAL,
            "Failed to parse {}=, ignoring assignment: {rvalue}",
            c.lvalue
        );
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networkd_lldp_rx::{LldpMode, link_lldp_rx_configure};
    use crate::networkd_manager::manager_new;
    use crate::test_util::{new_link, parse_network};

    #[test]
    fn settings() {
        let m = manager_new(true).unwrap();
        let emit = |value| {
            parse_network(&m, &format!("[Network]\nEmitLLDP=no\nEmitLLDP={value}\n"))
                .lldp_multicast_mode
        };
        for (value, mode) in [
            ("yes", Some(LldpMulticastMode::NearestBridge)),
            ("nearest-bridge", Some(LldpMulticastMode::NearestBridge)),
            ("non-tpmr-bridge", Some(LldpMulticastMode::NonTpmrBridge)),
            ("customer-bridge", Some(LldpMulticastMode::CustomerBridge)),
            ("no", None),
            ("", None),
            ("foo", None),
        ] {
            assert_eq!(emit(value), mode, "{value}");
        }
        let receive =
            |value| parse_network(&m, &format!("[Network]\nLLDP=no\nLLDP={value}\n")).lldp_mode;
        assert_eq!(["yes", "routers-only", "0", "foo"].map(receive), {
            [
                LldpMode::Yes,
                LldpMode::RoutersOnly,
                LldpMode::No,
                LldpMode::No,
            ]
        });
    }

    #[test]
    fn configure() {
        let m = &mut manager_new(true).unwrap();
        for (kind, text, expected) in [
            (
                None,
                "LLDP=yes\nEmitLLDP=yes\nDescription=foo",
                (true, true),
            ),
            (None, "LLDP=no", (false, false)),
            (
                Some("veth"),
                "LLDP=routers-only\nEmitLLDP=customer-bridge",
                (true, true),
            ),
            (Some("bridge"), "LLDP=yes\nEmitLLDP=yes", (false, false)),
            (Some("bond"), "LLDP=yes\nEmitLLDP=yes", (false, false)),
        ] {
            let network = parse_network(m, &format!("[Network]\n{text}\n"));
            let mut link = new_link(m, 42, "lldp-test", network);
            m.links_by_index.clear();
            m.links_by_name.clear();
            m.links_by_hw_addr.clear();
            Rc::get_mut(&mut link).unwrap().kind = kind.map(String::from);
            link_lldp_rx_configure(m, &link).unwrap();
            link_lldp_tx_configure(m, &link).unwrap();
            let configured = (
                link.lldp_rx.borrow().is_some(),
                link.lldp_tx.borrow().is_some(),
            );
            assert_eq!(configured, expected, "{kind:?} {text}");
            if expected.1 {
                assert_eq!(link_lldp_tx_configure(m, &link), Err(Errno::EBUSY));
                link_lldp_tx_update_capabilities(m, &link).unwrap();
            }
        }
    }
}
