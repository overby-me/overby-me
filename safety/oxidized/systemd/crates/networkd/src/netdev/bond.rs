//! `netdev/bond.c`

use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::ether_addr_util::{
    ETHER_ADDR_NULL, ether_addr_is_multicast, ether_addr_is_null, parse_ether_addr,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::in_addr_from_string;
use sd_basic::time::USEC_PER_MSEC;
use sd_netlink::linux::ARPHRD_ETHER;
use sd_netlink::netlink_types_rtnl::{
    IFLA_BOND_AD_ACTOR_SYS_PRIO, IFLA_BOND_AD_ACTOR_SYSTEM, IFLA_BOND_AD_LACP_RATE,
    IFLA_BOND_AD_SELECT, IFLA_BOND_AD_USER_PORT_KEY, IFLA_BOND_ALL_SLAVES_ACTIVE,
    IFLA_BOND_ARP_ALL_TARGETS, IFLA_BOND_ARP_INTERVAL, IFLA_BOND_ARP_IP_TARGET,
    IFLA_BOND_ARP_VALIDATE, IFLA_BOND_DOWNDELAY, IFLA_BOND_FAIL_OVER_MAC, IFLA_BOND_LP_INTERVAL,
    IFLA_BOND_MIIMON, IFLA_BOND_MIN_LINKS, IFLA_BOND_MISSED_MAX, IFLA_BOND_MODE,
    IFLA_BOND_NUM_PEER_NOTIF, IFLA_BOND_PACKETS_PER_SLAVE, IFLA_BOND_PEER_NOTIF_DELAY,
    IFLA_BOND_PRIMARY_RESELECT, IFLA_BOND_RESEND_IGMP, IFLA_BOND_TLB_DYNAMIC_LB, IFLA_BOND_UPDELAY,
    IFLA_BOND_XMIT_HASH_POLICY,
};

use super::bond_util::{
    BondAdSelect, BondArpAllTargets, BondArpValidate, BondFailOverMac, BondLacpRate, BondMode,
    BondPrimaryReselect, BondXmitHashPolicy, NETDEV_BOND_ARP_TARGETS_MAX,
};
use super::{NetDevData, NetDevVTable, config_parse_bounded};
use crate::networkd_link::{link_get_by_index, link_is_up};
use crate::prelude::*;

/// Between instances where the bonding driver sends learning packets to each slaves peer switch.
const LEARNING_PACKETS_INTERVAL_MIN_SEC: Usec = USEC_PER_SEC;
const LEARNING_PACKETS_INTERVAL_MAX_SEC: Usec = 0x7fffffff * USEC_PER_SEC;

/// Number of IGMP membership reports to be issued after a failover event.
const RESEND_IGMP_MAX: u32 = 255;
const RESEND_IGMP_DEFAULT: u32 = 1;

/// Number of packets to transmit through a slave before moving to the next one.
const PACKETS_PER_SLAVE_MAX: u32 = 65535;
const PACKETS_PER_SLAVE_DEFAULT: u32 = 1;

/// Number of peer notifications (gratuitous ARPs and unsolicited IPv6 Neighbor Advertisements) to be issued after a
/// failover event.
const GRATUITOUS_ARP_MAX: u32 = 255;
const GRATUITOUS_ARP_DEFAULT: u32 = 1;

pub struct Bond {
    pub mode: Option<BondMode>,
    pub xmit_hash_policy: Option<BondXmitHashPolicy>,
    pub lacp_rate: Option<BondLacpRate>,
    pub ad_select: Option<BondAdSelect>,
    pub fail_over_mac: Option<BondFailOverMac>,
    pub arp_validate: Option<BondArpValidate>,
    pub arp_all_targets: Option<BondArpAllTargets>,
    pub primary_reselect: Option<BondPrimaryReselect>,

    pub tlb_dynamic_lb: Option<bool>,
    pub all_slaves_active: bool,
    pub resend_igmp: u32,
    pub packets_per_slave: u32,
    pub num_grat_arp: u32,
    pub min_links: u32,

    pub ad_actor_sys_prio: u16,
    pub ad_user_port_key: u16,
    pub ad_actor_system: EtherAddr,

    pub arp_missed_max: u8,

    pub miimon: Usec,
    pub updelay: Usec,
    pub downdelay: Usec,
    pub arp_interval: Usec,
    pub lp_interval: Usec,
    pub peer_notify_delay: Usec,

    pub arp_ip_targets: IndexSet<Ipv4Addr>,
}

macro_rules! define_config_parse_enum {
    ($($name:ident, $type:ty;)*) => {
        $(pub fn $name(c: &ParseContext<'_>, data: &mut Option<$type>) -> Result<bool> {
            config_parse_enum(c, data, |s| <$type>::from_string(s).map(Some))
        })*
    };
}

define_config_parse_enum! {
    config_parse_bond_mode, BondMode;
    config_parse_bond_xmit_hash_policy, BondXmitHashPolicy;
    config_parse_bond_lacp_rate, BondLacpRate;
    config_parse_bond_ad_select, BondAdSelect;
    config_parse_bond_fail_over_mac, BondFailOverMac;
    config_parse_bond_arp_validate, BondArpValidate;
    config_parse_bond_arp_all_targets, BondArpAllTargets;
    config_parse_bond_primary_reselect, BondPrimaryReselect;
}

fn netdev_bond_fill_message_create(
    m: &Manager,
    netdev: &NetDev,
    _link: Option<&Rc<Link>>,
    message: &mut Message,
) -> Result {
    let b = netdev.bond()?;
    let link = match netdev.ifindex.get() {
        ifindex @ 1.. => Some(link_get_by_index(m, ifindex)?),
        _ => None,
    };
    // The kernel refuses some settings in these cases.
    let up = link.as_ref().is_some_and(|l| link_is_up(l));
    let has_slaves = link.is_some_and(|l| !l.slaves.borrow().is_empty());
    let msec = |t: Usec| (t / USEC_PER_MSEC) as u32;

    if let Some(mode) = b.mode.filter(|_| !up && !has_slaves) {
        message.append_u8(IFLA_BOND_MODE, mode as u8)?;
    }
    if let Some(policy) = b.xmit_hash_policy {
        message.append_u8(IFLA_BOND_XMIT_HASH_POLICY, policy as u8)?;
    }
    if let Some(rate) = b
        .lacp_rate
        .filter(|_| b.mode == Some(BondMode::Ieee8023Ad) && !up)
    {
        message.append_u8(IFLA_BOND_AD_LACP_RATE, rate as u8)?;
    }
    if b.miimon != 0 {
        message.append_u32(IFLA_BOND_MIIMON, msec(b.miimon))?;
    }
    if b.peer_notify_delay != 0 {
        message.append_u32(IFLA_BOND_PEER_NOTIF_DELAY, msec(b.peer_notify_delay))?;
    }
    if b.downdelay != 0 {
        message.append_u32(IFLA_BOND_DOWNDELAY, msec(b.downdelay))?;
    }
    if b.updelay != 0 {
        message.append_u32(IFLA_BOND_UPDELAY, msec(b.updelay))?;
    }
    if b.arp_interval != 0 {
        message.append_u32(IFLA_BOND_ARP_INTERVAL, msec(b.arp_interval))?;
        if (LEARNING_PACKETS_INTERVAL_MIN_SEC..=LEARNING_PACKETS_INTERVAL_MAX_SEC)
            .contains(&b.lp_interval)
        {
            message.append_u32(IFLA_BOND_LP_INTERVAL, (b.lp_interval / USEC_PER_SEC) as u32)?;
        }
    }
    if let Some(select) = b
        .ad_select
        .filter(|_| b.mode == Some(BondMode::Ieee8023Ad) && !up)
    {
        message.append_u8(IFLA_BOND_AD_SELECT, select as u8)?;
    }
    if let Some(f) = b
        .fail_over_mac
        .filter(|_| b.mode == Some(BondMode::ActiveBackup) && !has_slaves)
    {
        message.append_u8(IFLA_BOND_FAIL_OVER_MAC, f as u8)?;
    }
    if let Some(validate) = b.arp_validate {
        message.append_u32(IFLA_BOND_ARP_VALIDATE, validate as u32)?;
    }
    if let Some(targets) = b.arp_all_targets {
        message.append_u32(IFLA_BOND_ARP_ALL_TARGETS, targets as u32)?;
    }
    if let Some(reselect) = b.primary_reselect {
        message.append_u8(IFLA_BOND_PRIMARY_RESELECT, reselect as u8)?;
    }
    if b.resend_igmp <= RESEND_IGMP_MAX {
        message.append_u32(IFLA_BOND_RESEND_IGMP, b.resend_igmp)?;
    }
    if b.packets_per_slave <= PACKETS_PER_SLAVE_MAX && b.mode == Some(BondMode::BalanceRr) {
        message.append_u32(IFLA_BOND_PACKETS_PER_SLAVE, b.packets_per_slave)?;
    }
    if b.num_grat_arp <= GRATUITOUS_ARP_MAX {
        message.append_u8(IFLA_BOND_NUM_PEER_NOTIF, b.num_grat_arp as u8)?;
    }
    if b.min_links != 0 {
        message.append_u32(IFLA_BOND_MIN_LINKS, b.min_links)?;
    }
    if b.ad_actor_sys_prio != 0 {
        message.append_u16(IFLA_BOND_AD_ACTOR_SYS_PRIO, b.ad_actor_sys_prio)?;
    }
    if b.ad_user_port_key != 0 && !up {
        message.append_u16(IFLA_BOND_AD_USER_PORT_KEY, b.ad_user_port_key)?;
    }
    if !ether_addr_is_null(&b.ad_actor_system) {
        message.append_ether_addr(IFLA_BOND_AD_ACTOR_SYSTEM, &b.ad_actor_system)?;
    }
    message.append_u8(IFLA_BOND_ALL_SLAVES_ACTIVE, b.all_slaves_active.into())?;
    if let Some(x) = b.tlb_dynamic_lb.filter(|_| !up) {
        message.append_u8(IFLA_BOND_TLB_DYNAMIC_LB, x.into())?;
    }
    if b.arp_missed_max > 0 {
        message.append_u8(IFLA_BOND_MISSED_MAX, b.arp_missed_max)?;
    }

    if b.arp_interval > 0 && !b.arp_ip_targets.is_empty() {
        message.open_container(IFLA_BOND_ARP_IP_TARGET)?;
        for (n, a) in (0..).zip(&b.arp_ip_targets) {
            message.append_u32(n, u32::from_ne_bytes(a.octets()))?;
        }
        message.close_container()?;
    }
    Ok(())
}

pub fn config_parse_arp_ip_target_address(
    c: &ParseContext<'_>,
    targets: &mut IndexSet<Ipv4Addr>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        targets.clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let n = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(n)) => n,
            Ok(None) => return Ok(false),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse Bond ARP IP target address, ignoring assignment: {}",
                    c.rvalue
                );
                return Ok(false);
            }
        };
        let ip = match in_addr_from_string(AF_INET, &n) {
            Ok(IpAddr::V4(ip)) => ip,
            r => {
                let e = r.err().unwrap_or(Errno::EINVAL);
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Bond ARP IP target address is invalid, ignoring assignment: {n}"
                );
                continue;
            }
        };
        if targets.len() >= NETDEV_BOND_ARP_TARGETS_MAX {
            conf_log!(
                c,
                LOG_WARNING,
                "Too many ARP IP targets are specified. The maximum number is {NETDEV_BOND_ARP_TARGETS_MAX}. Ignoring assignment: {n}"
            );
            continue;
        }
        targets.insert(ip);
    }
}

pub fn config_parse_ad_actor_sys_prio(c: &ParseContext<'_>, prio: &mut u16) -> Result<bool> {
    config_parse_bounded(c, 1, u16::MAX, prio)
}

pub fn config_parse_ad_user_port_key(c: &ParseContext<'_>, key: &mut u16) -> Result<bool> {
    config_parse_bounded(c, 0, 1023, key)
}

pub fn config_parse_ad_actor_system(c: &ParseContext<'_>, system: &mut EtherAddr) -> Result<bool> {
    let rvalue = c.rvalue;
    match parse_ether_addr(rvalue) {
        Err(e) => {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Not a valid MAC address {rvalue}. Ignoring assignment"
            );
        }
        Ok(n) if ether_addr_is_null(&n) || ether_addr_is_multicast(&n) => conf_log!(
            c,
            LOG_WARNING,
            "Not an appropriate MAC address {rvalue}, cannot be null or multicast. Ignoring assignment."
        ),
        Ok(n) => *system = n,
    }
    Ok(false)
}

fn bond_init() -> Bond {
    Bond {
        mode: None,
        xmit_hash_policy: None,
        lacp_rate: None,
        ad_select: None,
        fail_over_mac: None,
        arp_validate: None,
        arp_all_targets: None,
        primary_reselect: None,
        tlb_dynamic_lb: None,
        all_slaves_active: false,
        resend_igmp: RESEND_IGMP_DEFAULT,
        packets_per_slave: PACKETS_PER_SLAVE_DEFAULT,
        num_grat_arp: GRATUITOUS_ARP_DEFAULT,
        min_links: 0,
        ad_actor_sys_prio: 0,
        ad_user_port_key: 0,
        ad_actor_system: ETHER_ADDR_NULL,
        arp_missed_max: 0,
        miimon: 0,
        updelay: 0,
        downdelay: 0,
        arp_interval: 0,
        lp_interval: LEARNING_PACKETS_INTERVAL_MIN_SEC,
        peer_notify_delay: 0,
        arp_ip_targets: IndexSet::new(),
    }
}

pub static BOND_VTABLE: NetDevVTable = NetDevVTable {
    sections: &["Match", "NetDev", "Bond"],
    init: |_| NetDevData::Bond(bond_init()),
    fill_message_create: Some(netdev_bond_fill_message_create),
    iftype: ARPHRD_ETHER,
    generate_mac: true,
    ..NetDevVTable::DEFAULT
};
