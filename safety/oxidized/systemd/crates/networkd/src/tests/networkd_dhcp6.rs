use super::*;
use crate::networkd_dhcp_server::tests::{add_link, settings};
use crate::networkd_manager::manager_new;

#[test]
fn parsers() {
    let m = manager_new(true).unwrap();
    let parse = |lines: &str| settings(&m, &format!("[DHCPv6]\n{lines}\n"));

    let hint = |lines: &str| {
        let n = parse(lines);
        (n.dhcp6_pd_prefix_hint, n.dhcp6_pd_prefix_length)
    };
    let none = (Ipv6Addr::UNSPECIFIED, 0);
    for bad in ["", "foo", "::/0", "192.0.2.0/24", "2001:db8::/129"] {
        assert_eq!(hint(&format!("PrefixDelegationHint={bad}")), none, "{bad}");
    }
    assert_eq!(
        hint("PrefixDelegationHint=::/48"),
        (Ipv6Addr::UNSPECIFIED, 48)
    );
    let prefix = "2001:db8::".parse().unwrap();
    assert_eq!(
        hint("PrefixDelegationHint=2001:db8::/56\nPrefixDelegationHint=foo"),
        (prefix, 56)
    );

    let start_mode = |s: &str| parse(&format!("WithoutRA={s}")).dhcp6_client_start_mode;
    assert_eq!(start_mode("no"), Some(Dhcp6ClientStartMode::No));
    assert_eq!(start_mode("solicit"), Some(Dhcp6ClientStartMode::Solicit));
    assert_eq!(
        start_mode("information-request"),
        Some(Dhcp6ClientStartMode::InformationRequest)
    );
    assert_eq!(start_mode("yes"), None);
}

#[test]
fn start_mode() {
    let m = &mut manager_new(true).unwrap();
    use Dhcp6ClientStartMode as M;
    let pd = "[DHCPPrefixDelegation]\nUplinkInterface=:self\n";
    for (i, (text, expected)) in [
        ("[Network]\nDHCPPrefixDelegation=yes\n".into(), M::No),
        (format!("[Network]\nDHCPPrefixDelegation=no\n{pd}"), M::No),
        (
            format!("[Network]\nDHCPPrefixDelegation=yes\n{pd}"),
            M::Solicit,
        ),
        (
            format!("[Network]\nDHCPPrefixDelegation=yes\n{pd}[DHCPv6]\nWithoutRA=no\n"),
            M::No,
        ),
        (
            "[Network]\nDHCPPrefixDelegation=no\n[DHCPv6]\nWithoutRA=information-request\n".into(),
            M::InformationRequest,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let network = settings(m, &text);
        let link = add_link(m, i as i32 + 1, &format!("link{i}"), network);
        assert_eq!(
            link_get_dhcp6_client_start_mode(m, &link),
            expected,
            "{text}"
        );
    }
}

/// Everything except for starting the client, for which the interface needs a carrier and an address.
#[test]
fn configure() {
    let m = &mut manager_new(true).unwrap();
    let text = "[Network]\nDHCP=ipv6\n[DHCPv6]\nMUDURL=https://example.com/foo\nSendHostname=yes\nHostname=foo\n\
                RequestOptions=59 23\nUserClass=a b\nVendorClass=c\nSendVendorOption=1234:5:string:foo\n\
                SendOption=99:string:bar\nPrefixDelegationHint=2001:db8::/56\nUseSIP=yes\nUseDomains=yes\n\
                IAID=0x12345678\nDUIDType=uuid\nDUIDRawData=00:11:22\nRapidCommit=no\nSendRelease=no\n";
    let network = settings(m, text);
    let link = add_link(m, 7, "veth99", network);

    dhcp6_configure(m, &link).unwrap();
    assert_eq!(dhcp6_configure(m, &link), Err(Errno::EBUSY));
    let client = link.dhcp6_client.borrow().clone().unwrap();
    assert!(!client.is_running());
    assert_eq!(dhcp6_start(m, &link), Ok(false));
    dhcp6_update_mac(m, &link).unwrap();
    assert!(!client.is_running());

    let mut text = String::new();
    link_serialize_dhcp6_client(&link, &mut text).unwrap();
    assert_eq!(
        text,
        "DHCP6_CLIENT_IAID=0x12345678\nDHCP6_CLIENT_DUID=UUID:001122\n"
    );

    // The same network again is not a change, another one is.
    let network = link.network();
    link_drop_dhcp6_config(m, &link, network.as_ref()).unwrap();
    assert!(link.dhcp6_client.borrow().is_some());
    link_drop_dhcp6_config(m, &link, None).unwrap();
    assert!(link.dhcp6_client.borrow().is_none());

    let mut text = String::new();
    link_serialize_dhcp6_client(&link, &mut text).unwrap();
    assert_eq!(text, "");
}

/// Addresses that conflict with those of the router are left out.
#[test]
fn conflicting_address() {
    let m = &mut manager_new(true).unwrap();
    let network = settings(m, "");
    let link = add_link(m, 7, "veth99", network);
    let ip6_addr: Ipv6Addr = "2001:db8::1".parse().unwrap();
    let address = Address::new(ip6_addr.into(), 128);
    assert!(verify_dhcp6_address(m, &link, &address));

    let existing = Rc::new(Address {
        source: Cell::new(NetworkConfigSource::NDisc),
        ..Address::new(ip6_addr.into(), 64)
    });
    link.addresses_set.borrow_mut().insert(Rc::clone(&existing));
    assert!(!verify_dhcp6_address(m, &link, &address));
    assert!(existing.also_requested_by_dhcp6.get());
    dhcp6_request_address(
        m,
        &link,
        Ipv6Addr::LOCALHOST,
        ip6_addr,
        USEC_INFINITY,
        USEC_INFINITY,
    )
    .unwrap();
    assert!(m.request_queue.list().is_empty());

    let other = "2001:db8::2".parse().unwrap();
    dhcp6_request_address(
        m,
        &link,
        Ipv6Addr::LOCALHOST,
        other,
        USEC_INFINITY,
        USEC_INFINITY,
    )
    .unwrap();
    assert_eq!(
        (m.request_queue.list().len(), link.dhcp6_messages.get()),
        (1, 1)
    );
    assert!(!link.dhcp6_configured.get());
    dhcp6_remove(m, &link, false).unwrap();
    assert_eq!(
        (m.request_queue.list().len(), link.dhcp6_messages.get()),
        (0, 0)
    );
}
