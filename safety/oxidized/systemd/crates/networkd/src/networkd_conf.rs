//! networkd.conf, with `networkd-gperf.gperf`.

use sd_basic::conf_parser::*;
use sd_basic::time::format_timespan;

use crate::networkd_address_label::{self, manager_drop_invalid_address_labels};
use crate::networkd_dhcp_common::{
    config_parse_dhcp_option, config_parse_dhcp_option_tlv, config_parse_duid_rawdata,
    config_parse_duid_type, config_parse_manager_duid_rawdata, config_parse_manager_duid_type,
};
use crate::networkd_dhcp_server::config_parse_dhcp_server_persist_leases;
use crate::networkd_dhcp4::config_parse_dhcp_client_identifier;
use crate::networkd_dns::config_parse_use_domains;
use crate::networkd_route_util::config_parse_route_table_names;
use crate::networkd_speed_meter::SPEED_METER_MINIMUM_TIME_INTERVAL;
use crate::networkd_sysctl::config_parse_ipv6_privacy_extensions;
use crate::prelude::*;

sd_basic::config_items! {
    fn own_items(m: &mut Manager) {
        "Network.SpeedMeter": config_parse_bool => m.use_speed_meter;
        "Network.SpeedMeterIntervalSec": config_parse_sec => m.speed_meter_interval_usec;
        "Network.ManageForeignRoutingPolicyRules": config_parse_bool => m.manage_foreign_rules;
        "Network.ManageForeignRoutes": config_parse_bool => m.manage_foreign_routes;
        "Network.ManageForeignNextHops": config_parse_bool => m.manage_foreign_nexthops;
        "Network.RouteTable": config_parse_route_table_names;
        "Network.IPv4Forwarding": config_parse_tristate => m.ip_forwarding[0];
        "Network.IPv6Forwarding": config_parse_tristate => m.ip_forwarding[1];
        "Network.IPv6PrivacyExtensions": config_parse_ipv6_privacy_extensions => m.ipv6_privacy_extensions;
        "Network.UseDomains": config_parse_use_domains => m.use_domains;
        "IPv6AcceptRA.UseDomains": config_parse_use_domains => m.ndisc_use_domains;
        "DHCPv4.UseDomains": config_parse_use_domains => m.dhcp_use_domains;
        "DHCPv4.ClientIdentifier": config_parse_dhcp_client_identifier => m.dhcp_client_identifier;
        "DHCPv4.DUIDType": config_parse_duid_type => m.dhcp_duid;
        "DHCPv4.DUIDRawData": config_parse_duid_rawdata => m.dhcp_duid;
        "DHCPv6.UseDomains": config_parse_use_domains => m.dhcp6_use_domains;
        "DHCPv6.DUIDType": config_parse_duid_type => m.dhcp6_duid;
        "DHCPv6.DUIDRawData": config_parse_duid_rawdata => m.dhcp6_duid;
        "DHCPServer.PersistLeases": config_parse_dhcp_server_persist_leases => m.dhcp_server_persist_leases;
        "DHCPRelay.ServerAddress": config_parse_in_addr_non_null, AF_INET => m.dhcp_relay_server_address;
        "DHCPRelay.OverrideServerIdentifier": config_parse_bool => m.dhcp_relay_override_server_id;
        "DHCPRelay.RemoteId": config_parse_dhcp_option, 1 => m.dhcp_relay_remote_id;
        "DHCPRelay.ExtraOption": config_parse_dhcp_option_tlv => m.dhcp_relay_extra_options;
        // Deprecated.
        "DHCP.DUIDType": config_parse_manager_duid_type;
        "DHCP.DUIDRawData": config_parse_manager_duid_rawdata;
    }
}

fn networkd_gperf_lookup(key: &str) -> Option<ConfigItem<Manager>> {
    own_items(key).or_else(|| networkd_address_label::manager_items(key))
}

const SECTIONS: &[&str] = &[
    "Network",
    "IPv6AcceptRA",
    "IPv6AddressLabel",
    "DHCPv4",
    "DHCPv6",
    "DHCPServer",
    "DHCPRelay",
    "DHCP",
];

pub fn manager_parse_config_file(m: &mut Manager) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/networkd.conf",
        Some(SECTIONS),
        &config_item_perf_lookup(networkd_gperf_lookup),
        ConfigParseFlags::WARN,
        m,
    )?;

    if m.use_speed_meter && m.speed_meter_interval_usec < SPEED_METER_MINIMUM_TIME_INTERVAL {
        log_warning!(
            "SpeedMeterIntervalSec= is too small, using {}.",
            format_timespan(SPEED_METER_MINIMUM_TIME_INTERVAL, USEC_PER_SEC)
        );
        m.speed_meter_interval_usec = SPEED_METER_MINIMUM_TIME_INTERVAL;
    }

    manager_drop_invalid_address_labels(m);
    Ok(())
}

#[cfg(test)]
#[path = "tests/conf.rs"]
mod tests;
