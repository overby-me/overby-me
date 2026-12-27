//! Receiving LLDP.

use libsystemd_network::sd_lldp::{
    SD_LLDP_SYSTEM_CAPABILITIES_ALL, SD_LLDP_SYSTEM_CAPABILITIES_ALL_ROUTERS,
};
use libsystemd_network::sd_lldp_rx::LldpRxEvent;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::string_table;
use sd_netlink::linux::{ARPHRD_ETHER, IFF_LOOPBACK};

use crate::forward::*;
use crate::prelude::*;

string_table! {
    pub enum LldpMode {
        No = "no",
        Yes = "yes",
        RoutersOnly = "routers-only",
    }
}

/// Bridges and bonds have no direct connection to a peer, but their slaves have. The kernel does not even forward LLDP to the bridge.
pub fn link_has_lldp_peer(link: &Link) -> bool {
    link.flags.get() & IFF_LOOPBACK == 0
        && link.iftype == ARPHRD_ETHER
        && !matches!(link.kind.as_deref(), Some("bridge" | "bond"))
}

fn lldp_rx_handler(m: &mut Manager, event: LldpRxEvent, link: &Rc<Link>) {
    if event != LldpRxEvent::Added {
        return;
    }
    let Some(lldp_tx) = link.lldp_tx.borrow().clone() else {
        return;
    };
    log_link_debug!(
        link,
        "Received LLDP datagram from previously unknown neighbor, restarting 'fast' LLDP transmission."
    );
    lldp_tx.stop(m);
    if let Err(e) = lldp_tx.start(m) {
        log_link_warning_errno!(link, e, "Failed to restart LLDP transmission");
    }
}

pub fn link_lldp_rx_configure(_m: &mut Manager, link: &Rc<Link>) -> Result {
    let mode = link.network().map_or(LldpMode::No, |n| n.lldp_mode);
    if !link_has_lldp_peer(link) || mode == LldpMode::No {
        return Ok(());
    }
    if link.lldp_rx.borrow().is_some() {
        return Err(Errno::EBUSY);
    }

    let lldp_rx = LldpRx::new();
    lldp_rx.attach_event(0)?;
    lldp_rx.set_ifindex(link.ifindex)?;
    lldp_rx.match_capabilities(if mode == LldpMode::RoutersOnly {
        SD_LLDP_SYSTEM_CAPABILITIES_ALL_ROUTERS
    } else {
        SD_LLDP_SYSTEM_CAPABILITIES_ALL
    })?;
    lldp_rx.set_filter_address(link.hw_addr.borrow().ether());
    let weak = Rc::downgrade(link);
    lldp_rx.set_callback(Some(Rc::new(move |m, _, event, _| {
        if let Some(link) = weak.upgrade() {
            lldp_rx_handler(m, event, &link);
        }
    })));
    link.lldp_rx.replace(Some(lldp_rx));
    Ok(())
}

pub fn config_parse_lldp_mode(c: &ParseContext<'_>, data: &mut LldpMode) -> Result<bool> {
    config_parse_enum(c, data, |s| {
        LldpMode::from_string_with_boolean(s, LldpMode::Yes)
    })
}
