use super::*;
use crate::networkd_dhcp_server::DhcpServerPersistLeases;
use crate::networkd_dns::UseDomains;
use crate::networkd_manager::manager_new;
use crate::networkd_sysctl::Ipv6PrivacyExtensions;

fn parse(text: &str) -> Manager {
    let mut m = manager_new(true).unwrap();
    let lookup = config_item_perf_lookup(networkd_gperf_lookup);
    let flags = ConfigParseFlags::WARN;
    config_parse_stream(
        None,
        "networkd.conf",
        &mut text.as_bytes(),
        Some(SECTIONS),
        &lookup,
        flags,
        &mut m,
    )
    .unwrap();
    m
}

#[test]
fn settings() {
    let m = parse(
        "[Network]\nSpeedMeter=yes\nSpeedMeterIntervalSec=2s\nManageForeignRoutes=no\nManageForeignNextHops=no\nRouteTable=foo:7\n\
         IPv4Forwarding=yes\nIPv6PrivacyExtensions=kernel\nUseDomains=route\n[DHCPv4]\nUseDomains=yes\nDUIDType=uuid\n\
         [DHCPServer]\nPersistLeases=runtime\n[DHCPRelay]\nServerAddress=192.0.2.1\nOverrideServerIdentifier=yes\nRemoteId=string:foo\n",
    );
    assert!(
        m.use_speed_meter
            && !m.manage_foreign_routes
            && !m.manage_foreign_nexthops
            && m.manage_foreign_rules
    );
    assert_eq!(m.speed_meter_interval_usec, 2 * USEC_PER_SEC);
    assert_eq!(m.route_table_numbers_by_name["foo"], 7);
    assert_eq!(m.ip_forwarding, [Some(true), None]);
    assert_eq!(
        (m.use_domains, m.dhcp_use_domains),
        (Some(UseDomains::Route), Some(UseDomains::Yes))
    );
    assert_eq!(m.ipv6_privacy_extensions, Ipv6PrivacyExtensions::Kernel);
    assert_eq!(
        m.dhcp_server_persist_leases,
        DhcpServerPersistLeases::Runtime
    );
    assert_eq!(m.dhcp_relay_server_address, Some([192, 0, 2, 1].into()));
    assert!(m.dhcp_relay_override_server_id);
    assert_eq!(m.dhcp_relay_remote_id, b"foo");

    let m = parse("[DHCPServer]\nPersistLeases=foo\n[Network]\nIPv6PrivacyExtensions=foo\n");
    assert_eq!(m.dhcp_server_persist_leases, DhcpServerPersistLeases::Yes);
    assert_eq!(m.ipv6_privacy_extensions, Ipv6PrivacyExtensions::No);
}

/// `NETWORK_GPERF_DIR=.../src/network cargo test -- --ignored gperf`: every setting of upstream's table is known.
#[test]
#[ignore]
fn gperf_table_is_complete() {
    let dir = std::env::var("NETWORK_GPERF_DIR").unwrap();
    let text = std::fs::read_to_string(format!("{dir}/networkd-gperf.gperf")).unwrap();
    let (_, entries) = text.split_once("\n%%\n").unwrap();
    let keys = entries
        .lines()
        .filter(|l| !l.starts_with("/*"))
        .map(|l| l.split(',').next().unwrap());
    let missing: Vec<_> = keys
        .filter(|k| networkd_gperf_lookup(k).is_none())
        .collect();
    assert!(missing.is_empty(), "{missing:#?}");
}
