//! `netdev/batadv.c`: B.A.T.M.A.N. advanced, a mesh.

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::parse_util::parse_size;
use sd_basic::string_table;
use sd_basic::time::USEC_PER_MSEC;
use sd_netlink::linux::{ARPHRD_ETHER, BATADV_CMD_SET_MESH};
use sd_netlink::netlink_types_genl::{
    BATADV_ATTR_AGGREGATED_OGMS_ENABLED, BATADV_ATTR_BRIDGE_LOOP_AVOIDANCE_ENABLED,
    BATADV_ATTR_DISTRIBUTED_ARP_TABLE_ENABLED, BATADV_ATTR_FRAGMENTATION_ENABLED,
    BATADV_ATTR_GW_BANDWIDTH_DOWN, BATADV_ATTR_GW_BANDWIDTH_UP, BATADV_ATTR_GW_MODE,
    BATADV_ATTR_HOP_PENALTY, BATADV_ATTR_MESH_IFINDEX, BATADV_ATTR_ORIG_INTERVAL, BATADV_NL_NAME,
};
use sd_netlink::netlink_types_rtnl::IFLA_BATADV_ALGO_NAME;

use super::{NetDevData, NetDevVTable, manager_genl, netdev_call_async, netdev_is_managed};
use crate::prelude::*;

string_table! {
    /// Numbered as by the kernel.
    pub enum BatadvGatewayModes {
        Off = "off",
        Client = "client",
        Server = "server",
    }
}

string_table! {
    pub enum BatadvRoutingAlgorithm {
        BatmanV = "batman-v",
        BatmanIv = "batman-iv",
    }
}

fn batadv_routing_algorithm_kernel_to_string(a: BatadvRoutingAlgorithm) -> &'static str {
    match a {
        BatadvRoutingAlgorithm::BatmanV => "BATMAN_V",
        BatadvRoutingAlgorithm::BatmanIv => "BATMAN_IV",
    }
}

pub struct BatmanAdvanced {
    pub gateway_mode: BatadvGatewayModes,
    /// In 100 kbit/s.
    pub gateway_bandwidth_down: u32,
    pub gateway_bandwidth_up: u32,
    pub hop_penalty: u8,
    pub routing_algorithm: BatadvRoutingAlgorithm,
    pub originator_interval: Usec,
    pub aggregation: bool,
    pub bridge_loop_avoidance: bool,
    pub distributed_arp_table: bool,
    pub fragmentation: bool,
}

fn batadv_init() -> BatmanAdvanced {
    BatmanAdvanced {
        gateway_mode: BatadvGatewayModes::Off,
        gateway_bandwidth_down: 10000,
        gateway_bandwidth_up: 2000,
        hop_penalty: 15,
        routing_algorithm: BatadvRoutingAlgorithm::BatmanV,
        originator_interval: 1000,
        aggregation: true,
        bridge_loop_avoidance: true,
        distributed_arp_table: true,
        fragmentation: true,
    }
}

pub fn config_parse_batadv_gateway_mode(
    c: &ParseContext<'_>,
    data: &mut BatadvGatewayModes,
) -> Result<bool> {
    config_parse_enum(c, data, BatadvGatewayModes::from_string)
}

pub fn config_parse_batadv_routing_algorithm(
    c: &ParseContext<'_>,
    data: &mut BatadvRoutingAlgorithm,
) -> Result<bool> {
    config_parse_enum(c, data, BatadvRoutingAlgorithm::from_string)
}

pub fn config_parse_badadv_bandwidth(c: &ParseContext<'_>, bandwidth: &mut u32) -> Result<bool> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    let k = match parse_size(rvalue, 1000) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse '{lvalue}=', ignoring assignment: {rvalue}"
            );
            return Ok(false);
        }
    };
    let k = k / 1000 / 100;
    if k > u32::MAX.into() {
        conf_log!(
            c,
            LOG_WARNING,
            "The value of '{lvalue}=', is outside of 0...429496729500000 range: {rvalue}"
        );
    }
    *bandwidth = k as u32;
    Ok(false)
}

fn netdev_batman_set_handler(_m: &mut Manager, message: &mut Message, netdev: &Rc<NetDev>) {
    match message.errno() {
        Ok(()) => log_link_debug!(netdev, "BATADV parameters set success"),
        Err(e) => {
            log_link_warning_errno!(netdev, e, "BATADV parameters could not be set");
        }
    }
}

pub(super) fn netdev_batadv_post_create_message(netdev: &NetDev, message: &mut Message) -> Result {
    let b = netdev.batadv()?;
    let interval = b.originator_interval.div_ceil(USEC_PER_MSEC);
    message.append_u32(BATADV_ATTR_MESH_IFINDEX, netdev.ifindex.get() as u32)?;
    message.append_u8(BATADV_ATTR_GW_MODE, b.gateway_mode as u8)?;
    message.append_u8(BATADV_ATTR_AGGREGATED_OGMS_ENABLED, b.aggregation.into())?;
    message.append_u8(
        BATADV_ATTR_BRIDGE_LOOP_AVOIDANCE_ENABLED,
        b.bridge_loop_avoidance.into(),
    )?;
    message.append_u8(
        BATADV_ATTR_DISTRIBUTED_ARP_TABLE_ENABLED,
        b.distributed_arp_table.into(),
    )?;
    message.append_u8(BATADV_ATTR_FRAGMENTATION_ENABLED, b.fragmentation.into())?;
    message.append_u8(BATADV_ATTR_HOP_PENALTY, b.hop_penalty)?;
    message.append_u32(BATADV_ATTR_ORIG_INTERVAL, interval as u32)?;
    message.append_u32(BATADV_ATTR_GW_BANDWIDTH_DOWN, b.gateway_bandwidth_down)?;
    message.append_u32(BATADV_ATTR_GW_BANDWIDTH_UP, b.gateway_bandwidth_up)
}

fn netdev_batadv_post_create(m: &mut Manager, netdev: &Rc<NetDev>) -> Result {
    if !netdev_is_managed(m, netdev) {
        // Already detached, due to e.g. reloading .netdev files.
        return Ok(());
    }
    let genl = manager_genl(m)?;
    let mut message = genl
        .genl_message_new(BATADV_NL_NAME, BATADV_CMD_SET_MESH)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not allocate netlink message"))?;
    netdev_batadv_post_create_message(netdev, &mut message)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not create netlink message"))?;
    netdev_call_async(&genl, &mut message, netdev, netdev_batman_set_handler)
        .map_err(|e| log_link_error_errno!(netdev, e, "Could not send netlink message"))
}

fn netdev_batadv_fill_message_create(
    _m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let algorithm = batadv_routing_algorithm_kernel_to_string(netdev.batadv()?.routing_algorithm);
    message.append_string(IFLA_BATADV_ALGO_NAME, algorithm)
}

pub static BATADV_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "BatmanAdvanced"],
    init: |_| NetDevData::Batadv(batadv_init()),
    fill_message_create: Some(netdev_batadv_fill_message_create),
    post_create: Some(netdev_batadv_post_create),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
