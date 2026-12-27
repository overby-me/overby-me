use std::net::IpAddr;

use libsystemd_network::sd_dhcp_client_id::DhcpClientId;
use libsystemd_network::sd_dhcp_protocol::SD_DHCP_OPTION_TZDB_TIMEZONE;
use libsystemd_network::sd_network::*;
use sd_basic::escape::cescape;
use sd_basic::ether_addr_util::{HwAddrData, ether_addr_to_string, hw_addr_to_string};
use sd_basic::extract_word::ExtractFlags;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::in_addr_util::{in_addr_is_multicast, in_addr_to_string};
use sd_basic::string_util::strna;
use sd_basic::strv::strv_split_full;
use sd_basic::time::{USEC_PER_MSEC, Usec, jiffies_to_usec, timezone_is_valid};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_hwdb::Hwdb;
use sd_net_shared::netif_util::net_get_type_string;
use sd_netlink::Netlink;
use sd_shared::format_table::{Cell, CellData, Table, format_bytes_full};
use sd_varlink::json::{self, DispatchField, DispatchFlags, MANDATORY, VariantType};
use sd_varlink::{Varlink, dispatch_table};

use crate::Context;
use crate::bond_util::bond_mode_to_string;
use crate::bridge_util::{BR_STATE_BLOCKING, bridge_state_to_string};
use crate::geneve_util::geneve_df_to_string;
use crate::ipvlan_util::{IPVLAN_F_PRIVATE, IPVLAN_F_VEPA, ipvlan_mode_to_string};
use crate::macvlan_util::macvlan_mode_to_string;
use crate::networkctl_description::dump_description;
use crate::networkctl_dump_util::{dump_addresses, dump_gateways, dump_list, ieee_oui};
use crate::networkctl_journal::show_logs;
use crate::networkctl_link_info::{LinkInfo, acquire_link_info};
use crate::networkctl_lldp::dump_lldp_neighbors;
use crate::networkctl_status_system::system_status;
use crate::networkctl_util::{
    json_variant_find_object, online_state_to_color, operational_state_to_color,
    setup_state_to_color, varlink_connect_networkd,
};

fn add(table: &mut Table, key: &str, cell: Cell) {
    table.add_many([Cell::field(key), cell]);
}

/// Nothing without a value.
fn table_add_string_line(table: &mut Table, key: &str, value: Option<&str>) {
    if let Some(value) = value.filter(|v| !v.is_empty()) {
        add(table, key, Cell::string(value));
    }
}

fn in_addr_cell(a: IpAddr) -> Cell {
    Cell::string(in_addr_to_string(a))
}

fn msec_cell(usec: Usec) -> Cell {
    Cell::new(CellData::TimespanMsec(usec))
}

fn ifindex_cell(ifindex: i32) -> Cell {
    Cell::new(CellData::Ifindex(ifindex))
}

fn dump_dhcp_leases(table: &mut Table, prefix: &str, link: &LinkInfo) -> Result {
    let leases =
        match json_variant_find_object(&link.description, &["Interface", "DHCPServer", "Leases"]) {
            Err(Errno::ENODATA) => return Ok(()),
            r => r?,
        };

    #[derive(Default)]
    struct LeaseInfo {
        address: Option<String>,
        client_id: Vec<u8>,
    }
    const TABLE: &[DispatchField<LeaseInfo>] = dispatch_table! { LeaseInfo;
        "AddressString", VariantType::String, json::dispatch_string,     address,   MANDATORY;
        "ClientId",      VariantType::Array,  json::dispatch_byte_array, client_id, 0;
    };

    let mut buf = Vec::new();
    for lease in leases.as_array().into_iter().flatten() {
        let mut info = LeaseInfo::default();
        let flags = DispatchFlags::LOG | DispatchFlags::WARNING | DispatchFlags::ALLOW_EXTENSIONS;
        if json::dispatch(lease, TABLE, flags, &mut info).is_err() {
            continue;
        }
        let client_id =
            DhcpClientId::to_string_from_raw(&info.client_id).map(|id| format!(" (to {id})"));
        buf.push(info.address.unwrap_or_default() + &client_id.unwrap_or_default());
    }
    if buf.is_empty() {
        buf.push("none".into());
    }
    dump_list(table, prefix, &buf);
    Ok(())
}

fn dump_ifindexes(table: &mut Table, prefix: &str, ifindexes: &[i32]) {
    for (i, ifindex) in ifindexes.iter().enumerate() {
        table.add(if i == 0 {
            Cell::field(prefix)
        } else {
            Cell::empty()
        });
        table.add(ifindex_cell(*ifindex));
    }
}

fn dump_statistics(c: &Context, table: &mut Table, info: &LinkInfo) {
    let Some(stats) = info.stats.as_ref().filter(|_| c.stats) else {
        return;
    };
    for (key, value) in [
        ("Rx Packets", stats.rx_packets),
        ("Tx Packets", stats.tx_packets),
        ("Rx Bytes", stats.rx_bytes),
        ("Tx Bytes", stats.tx_bytes),
        ("Rx Errors", stats.rx_errors),
        ("Tx Errors", stats.tx_errors),
        ("Rx Dropped", stats.rx_dropped),
        ("Tx Dropped", stats.tx_dropped),
        ("Multicast Packets", stats.multicast),
        ("Collisions", stats.collisions),
    ] {
        add(table, key, Cell::uint(value));
    }
}

fn dump_hw_address(table: &mut Table, hwdb: Option<&mut Hwdb>, field: &str, addr: &HwAddrData) {
    let description = addr
        .ether()
        .and_then(|a| ieee_oui(hwdb, &a).ok())
        .map(|d| format!(" ({d})"));
    add(
        table,
        field,
        Cell::string(hw_addr_to_string(addr) + &description.unwrap_or_default()),
    );
}

/// The configuration file with its drop-ins as a tree, n/a if there is nothing.
fn format_config_files(main_config: Option<String>, dropins: &[String]) -> Option<Vec<String>> {
    let last = dropins.len().saturating_sub(1);
    let dropins = dropins.iter().enumerate().map(|(i, d)| {
        format!(
            "{}{d}",
            glyph(if i == last {
                Glyph::TreeRight
            } else {
                Glyph::TreeBranch
            })
        )
    });
    let files: Vec<String> = main_config.into_iter().chain(dropins).collect();
    (!files.is_empty()).then_some(files)
}

fn dump_bridge(table: &mut Table, info: &LinkInfo) {
    table.add_many([
        Cell::field("Forward Delay"),
        msec_cell(jiffies_to_usec(info.forward_delay)),
        Cell::field("Hello Time"),
        msec_cell(jiffies_to_usec(info.hello_time)),
        Cell::field("Max Age"),
        msec_cell(jiffies_to_usec(info.max_age)),
        Cell::field("Ageing Time"),
        msec_cell(jiffies_to_usec(info.ageing_time)),
        Cell::field("Priority"),
        Cell::uint(info.priority),
        Cell::field("STP"),
        Cell::boolean(info.stp_state > 0),
        Cell::field("Multicast IGMP Version"),
        Cell::uint(info.mcast_igmp_version),
        Cell::field("Cost"),
        Cell::uint(info.cost),
    ]);
    if let Some((n_learned, max_learned)) = info.fdb_learned {
        add(table, "FDB Learned", Cell::uint(n_learned));
        add(table, "FDB Max Learned", Cell::uint(max_learned));
    }
    if info.port_state <= BR_STATE_BLOCKING {
        add(
            table,
            "Port State",
            Cell::opt_string(bridge_state_to_string(info.port_state)),
        );
    }
}

fn dump_bond(table: &mut Table, info: &LinkInfo) {
    add(
        table,
        "Mode",
        Cell::opt_string(bond_mode_to_string(info.mode)),
    );
    for (key, msec) in [
        ("Miimon", info.miimon),
        ("Updelay", info.updelay),
        ("Downdelay", info.downdelay),
    ] {
        add(table, key, msec_cell(Usec::from(msec) * USEC_PER_MSEC));
    }
}

fn dump_vxlan(table: &mut Table, info: &LinkInfo) {
    let vxlan = &info.vxlan_info;
    if vxlan.vni > 0 {
        add(table, "VNI", Cell::uint(vxlan.vni));
    }
    if let Some(group) = vxlan.group {
        add(
            table,
            if in_addr_is_multicast(group) {
                "Group"
            } else {
                "Remote"
            },
            in_addr_cell(group),
        );
    }
    if let Some(local) = vxlan.local {
        add(table, "Local", in_addr_cell(local));
    }
    if vxlan.dest_port > 0 {
        add(table, "Destination Port", Cell::uint(vxlan.dest_port));
    }
    if vxlan.link > 0 {
        add(table, "Underlying Device", ifindex_cell(vxlan.link as i32));
    }
    add(table, "Learning", Cell::boolean(vxlan.learning));
    add(table, "RSC", Cell::boolean(vxlan.rsc));
    add(table, "L3MISS", Cell::boolean(vxlan.l3miss));
    add(table, "L2MISS", Cell::boolean(vxlan.l2miss));
    if vxlan.tos > 1 {
        add(table, "TOS", Cell::uint(vxlan.tos));
    }
    add(
        table,
        "TTL",
        Cell::string(if vxlan.ttl > 0 {
            vxlan.ttl.to_string()
        } else {
            "auto".into()
        }),
    );
}

fn dump_tunnel(table: &mut Table, info: &LinkInfo) {
    for (key, address) in [("Local", info.local), ("Remote", info.remote)] {
        if let Some(address) = address.filter(|a| !a.is_unspecified()) {
            add(table, key, in_addr_cell(address));
        }
    }
}

fn dump_geneve(table: &mut Table, info: &LinkInfo) {
    add(table, "VNI", Cell::uint(info.vni));
    dump_tunnel(table, info);
    if info.ttl > 0 {
        add(table, "TTL", Cell::uint(info.ttl));
    }
    if info.tos > 0 {
        add(table, "TOS", Cell::uint(info.tos));
    }
    add(table, "Port", Cell::uint(info.tunnel_port));
    add(
        table,
        "Inherit",
        Cell::opt_string(geneve_df_to_string(info.inherit)),
    );
    if info.df > 0 {
        add(table, "IPDoNotFragment", Cell::uint(info.df));
    }
    add(table, "UDPChecksum", Cell::boolean(info.csum));
    add(table, "UDP6ZeroChecksumTx", Cell::boolean(info.csum6_tx));
    add(table, "UDP6ZeroChecksumRx", Cell::boolean(info.csum6_rx));
    if info.label > 0 {
        add(table, "FlowLabel", Cell::uint(info.label));
    }
}

fn dump_netdev(table: &mut Table, info: &LinkInfo) {
    match info.netdev_kind.as_str() {
        "bridge" => dump_bridge(table, info),
        "bond" => dump_bond(table, info),
        "vxlan" => dump_vxlan(table, info),
        "vlan" if info.vlan_id > 0 => add(table, "VLAN ID", Cell::uint(info.vlan_id)),
        "ipip" | "sit" | "gre" | "gretap" | "erspan" | "vti" | "ip6gre" | "ip6gretap"
        | "ip6erspan" | "vti6" => {
            dump_tunnel(table, info);
        }
        "geneve" => dump_geneve(table, info),
        "macvlan" | "macvtap" => {
            add(
                table,
                "Mode",
                Cell::opt_string(macvlan_mode_to_string(info.macvlan_mode)),
            );
        }
        "ipvlan" => {
            let flags = match info.ipvlan_flags {
                f if f & IPVLAN_F_PRIVATE != 0 => "private",
                f if f & IPVLAN_F_VEPA != 0 => "vepa",
                _ => "bridge",
            };
            let mode = ipvlan_mode_to_string(info.ipvlan_mode).unwrap_or("(null)");
            add(table, "Mode", Cell::string(format!("{mode} ({flags})")));
        }
        _ => {}
    }
}

fn dump_mtu(table: &mut Table, info: &LinkInfo) {
    if info.mtu == 0 {
        return;
    }
    let limits: Vec<String> = [("min", info.min_mtu), ("max", info.max_mtu)]
        .iter()
        .filter(|(_, mtu)| *mtu > 0)
        .map(|(name, mtu)| format!("{name}: {mtu}"))
        .collect();
    let limits = if limits.is_empty() {
        String::new()
    } else {
        format!(" ({})", limits.join(", "))
    };
    add(table, "MTU", Cell::string(format!("{}{limits}", info.mtu)));
}

/// What the hardware does.
fn dump_physical(table: &mut Table, info: &LinkInfo) {
    if let Some(wlan) = &info.wlan_link_info {
        let ssid = wlan.ssid.as_ref().map_or("(null)".into(), cescape);
        let bssid = ether_addr_to_string(&wlan.bssid);
        add(
            table,
            "Wi-Fi access point",
            Cell::string(format!("{ssid} ({bssid})")),
        );
    }
    if let Some(bitrates) = &info.bitrates {
        let [tx, rx] =
            [bitrates.tx, bitrates.rx].map(|t| format_bytes_full(t, 0).unwrap_or("(null)".into()));
        add(
            table,
            "Bit Rate (Tx/Rx)",
            Cell::string(format!("{tx}Bps/{rx}Bps")),
        );
    }
    if info.tx_queues > 0 || info.rx_queues > 0 {
        let queues = format!("{}/{}", info.tx_queues, info.rx_queues);
        add(table, "Number of Queues (Tx/Rx)", Cell::string(queues));
    }
    if let Some(ethtool) = &info.ethtool_link_info {
        add(
            table,
            "Auto negotiation",
            Cell::boolean(ethtool.autonegotiation),
        );
        if let Some(speed) = ethtool.speed.filter(|s| *s > 0) {
            add(table, "Speed", Cell::new(CellData::Bps(speed)));
        }
        table_add_string_line(table, "Duplex", ethtool.duplex.map(|d| d.as_str()));
        table_add_string_line(table, "Port", ethtool.port.map(|p| p.as_str()));
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "prints line after line in the order of upstream"
)]
fn link_status_one(
    c: &Context,
    rtnl: &Netlink,
    mut hwdb: Option<&mut Hwdb>,
    vl: &mut Varlink,
    info: &mut LinkInfo,
) -> Result {
    let ifindex = info.ifindex;
    let operational_state = sd_network_link_get_operational_state(ifindex).ok();
    let color = operational_state_to_color(Some(&info.name), operational_state.as_deref());
    let online_state = sd_network_link_get_online_state(ifindex).ok();
    let online_color = online_state_to_color(online_state.as_deref());
    let setup_state = sd_network_link_get_setup_state(ifindex).ok();
    let setup_color = setup_state_to_color(setup_state.as_deref());

    let property = |key: &str| {
        info.sd_device
            .as_ref()
            .and_then(|d| d.property_value(key).ok())
    };
    let link_dropins = match property("ID_NET_LINK_FILE_DROPINS") {
        Some(joined) => strv_split_full(&joined, Some(":"), ExtractFlags::CUNESCAPE)?,
        None => Vec::new(),
    };
    let link = format_config_files(property("ID_NET_LINK_FILE"), &link_dropins);
    let network = format_config_files(
        sd_network_link_get_network_file(ifindex).ok(),
        &sd_network_link_get_network_file_dropins(ifindex).unwrap_or_default(),
    );
    let netdev = format_config_files(
        sd_network_link_get_netdev_file(ifindex).ok(),
        &sd_network_link_get_netdev_file_dropins(ifindex).unwrap_or_default(),
    );

    let mut table = Table::new_vertical();
    if c.full {
        table.set_width(0);
    }

    // Config files and basic states.
    if let Some(netdev) = netdev {
        add(&mut table, "NetDev File", Cell::strv(netdev));
    }
    let na = || vec!["n/a".to_owned()];
    add(&mut table, "Link File", Cell::strv(link.unwrap_or_else(na)));
    add(
        &mut table,
        "Network File",
        Cell::strv(network.unwrap_or_else(na)),
    );
    let state = format!(
        "{}{}{} ({}{}{})",
        color.on,
        strna(operational_state.as_deref()),
        color.off,
        setup_color.on,
        setup_state.as_deref().unwrap_or("unmanaged"),
        setup_color.off
    );
    add(&mut table, "State", Cell::string(state));
    let online_state = online_state.as_deref().unwrap_or("unknown");
    add(
        &mut table,
        "Online state",
        Cell::string(online_state).color(online_color.on),
    );

    let device = info.sd_device.as_ref();
    table_add_string_line(
        &mut table,
        "Type",
        net_get_type_string(device, info.iftype).as_deref(),
    );
    table_add_string_line(&mut table, "Kind", Some(&info.netdev_kind));
    table_add_string_line(&mut table, "Path", property("ID_PATH").as_deref());
    table_add_string_line(&mut table, "Driver", property("ID_NET_DRIVER").as_deref());
    table_add_string_line(
        &mut table,
        "Vendor",
        device.and_then(|d| d.vendor_string().ok()).as_deref(),
    );
    table_add_string_line(
        &mut table,
        "Model",
        device.and_then(|d| d.model_string().ok()).as_deref(),
    );

    info.alternative_names.sort();
    dump_list(&mut table, "Alternative Names", &info.alternative_names);

    if let Some(addr) = &info.hw_address {
        dump_hw_address(&mut table, hwdb.as_deref_mut(), "Hardware Address", addr);
    }
    if let Some(addr) = &info.permanent_hw_address {
        dump_hw_address(
            &mut table,
            hwdb.as_deref_mut(),
            "Permanent Hardware Address",
            addr,
        );
    }
    dump_mtu(&mut table, info);
    table_add_string_line(&mut table, "QDisc", info.qdisc.as_deref());
    if info.master > 0 {
        add(&mut table, "Master", ifindex_cell(info.master as i32));
    }
    if let Some(mode) = info.addr_gen_mode {
        const NAMES: [&str; 4] = ["eui64", "none", "stable-privacy", "random"];
        let name = NAMES.get(usize::from(mode)).copied();
        add(
            &mut table,
            "IPv6 Address Generation Mode",
            Cell::opt_string(name),
        );
    }

    dump_netdev(&mut table, info);
    dump_physical(&mut table, info);

    dump_addresses(rtnl, info.dhcp_message.as_ref(), &mut table, ifindex)?;
    dump_gateways(rtnl, hwdb, &mut table, ifindex)?;
    for (key, l) in [
        ("DNS", sd_network_link_get_dns(ifindex)),
        (
            "Search Domains",
            sd_network_link_get_search_domains(ifindex),
        ),
        ("Route Domains", sd_network_link_get_route_domains(ifindex)),
        ("NTP", sd_network_link_get_ntp(ifindex)),
        ("SIP", sd_network_link_get_sip(ifindex)),
    ] {
        dump_list(&mut table, key, &l.unwrap_or_default());
    }
    dump_ifindexes(
        &mut table,
        "Carrier Bound To",
        &sd_network_link_get_carrier_bound_to(ifindex).unwrap_or_default(),
    );
    dump_ifindexes(
        &mut table,
        "Carrier Bound By",
        &sd_network_link_get_carrier_bound_by(ifindex).unwrap_or_default(),
    );
    let activation_policy = sd_network_link_get_activation_policy(ifindex).ok();
    table_add_string_line(
        &mut table,
        "Activation Policy",
        activation_policy.as_deref(),
    );
    if let Ok(required) = sd_network_link_get_required_for_online(ifindex) {
        add(&mut table, "Required For Online", Cell::boolean(required));
    }
    if let Ok(url) = sd_network_link_get_captive_portal(ifindex) {
        add(&mut table, "Captive Portal", Cell::string(&url).url(&url));
    }

    let tz = info
        .dhcp_message
        .as_ref()
        .and_then(|m| m.get_option_string(SD_DHCP_OPTION_TZDB_TIMEZONE).ok());
    if let Some(tz) = tz.filter(|tz| timezone_is_valid(tz)) {
        add(&mut table, "Time Zone", Cell::string(tz));
    }
    if info.dhcp_client_id.is_set()
        && let Ok(id) = info.dhcp_client_id.to_string()
    {
        add(&mut table, "DHCPv4 Client ID", Cell::string(id));
    }
    if let Ok(iaid) = sd_network_link_get_dhcp6_client_iaid_string(ifindex) {
        add(&mut table, "DHCPv6 Client IAID", Cell::string(iaid));
    }
    if let Ok(duid) = sd_network_link_get_dhcp6_client_duid_string(ifindex) {
        add(&mut table, "DHCPv6 Client DUID", Cell::string(duid));
    }

    dump_lldp_neighbors(vl, &mut table, ifindex)?;
    dump_dhcp_leases(&mut table, "Offered DHCP leases", info)?;
    dump_statistics(c, &mut table, info);

    println!(
        "{}{}{} {ifindex}: {}",
        color.on,
        glyph(Glyph::BlackCircle),
        color.off,
        info.name
    );
    table.print_or_warn()?;
    show_logs(c, Some((ifindex, &info.name)))
}

pub fn verb_link_status(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if dump_description(c, args)? {
        return Ok(0);
    }

    c.pager_open();

    let rtnl = Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to netlink"))?;
    let mut hwdb = Hwdb::new()
        .map_err(|e| log_debug_errno!(e, "Failed to open hardware database"))
        .ok();
    let mut vl = varlink_connect_networkd()?;

    let mut links = if c.all {
        acquire_link_info(Some(&mut vl), &rtnl, &[])?
    } else if args.len() <= 1 {
        return system_status(c, &rtnl, hwdb.as_mut()).map(|()| 0);
    } else {
        acquire_link_info(Some(&mut vl), &rtnl, &args[1..])?
    };

    let mut ret = Ok(0);
    for (i, link) in links.iter_mut().enumerate() {
        if i > 0 {
            println!();
        }
        ret = ret.and(link_status_one(c, &rtnl, hwdb.as_mut(), &mut vl, link).map(|()| 0));
    }
    ret
}
