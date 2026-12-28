//! The Varlink servers, with sockets such as the service manager passes.

use std::os::unix::net::UnixListener;

use sd_varlink::{ERROR_INVALID_PARAMETER, Reply, Step, Varlink};

use super::*;
use crate::forward::{LinkCarrierState, LinkOnlineState, LinkOperationalState};
use crate::networkd_link::LinkState as State;
use crate::networkd_manager::manager_new;
use crate::networkd_manager_bus::tests::add_link;
use crate::networkd_network::network_new;
use crate::networkd_resolve_hook::{
    manager_notify_hook_filters, manager_varlink_init_resolve_hook,
};
use crate::networkd_varlink_metrics::manager_varlink_metrics_init;

/// A client of the server that `init` sets up.
fn connect(m: &mut Manager, init: fn(&mut Manager, Option<OwnedFd>) -> Result) -> Varlink {
    let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/socket");
    init(m, Some(UnixListener::bind(&path).unwrap().into())).unwrap();
    // Without effect, there is one.
    init(m, None).unwrap();
    let client = Varlink::connect_address(&path).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    client
}

/// Lets both sides work until neither has anything to do.
fn pump(m: &mut Manager, client: &mut Varlink) -> Vec<Reply> {
    let (mut replies, mut idle) = (Vec::new(), 0);
    while idle < 2 {
        idle = if sd_event::run(m, 0).unwrap() {
            0
        } else {
            idle + 1
        };
        while client.is_connected() {
            match client.process().unwrap() {
                Step::Reply(r) => replies.push(r),
                Step::Progress => (),
                Step::Idle if client.wait(0).unwrap() => (),
                Step::Idle => break,
            }
            idle = 0;
        }
    }
    replies
}

/// The error and the parameters.
fn call(
    m: &mut Manager,
    client: &mut Varlink,
    method: &str,
    parameters: &str,
) -> (Option<String>, String) {
    let parameters = json::parse(parameters, json::ParseFlags::empty()).unwrap();
    client.invoke(method, parameters).unwrap();
    let mut replies = pump(m, client);
    assert_eq!(replies.len(), 1, "{method}");
    let reply = replies.remove(0);
    (reply.error_id, reply.parameters.to_string())
}

fn invalid_parameter(name: &str) -> (Option<String>, String) {
    (
        Some(ERROR_INVALID_PARAMETER.into()),
        format!("{{\"parameter\":\"{name}\"}}"),
    )
}

#[test]
fn network() {
    let mut m = manager_new(true).unwrap();
    m.operational_state = LinkOperationalState::DegradedCarrier;
    m.carrier_state = Some(LinkCarrierState::DegradedCarrier);
    m.online_state = Some(LinkOnlineState::Partial);
    let mut client = connect(&mut m, manager_varlink_init);

    let (e, v) = call(&mut m, &mut client, "io.systemd.Network.GetStates", "{}");
    let expect = "{\"AddressState\":\"off\",\"IPv4AddressState\":\"off\",\"IPv6AddressState\":\"off\",\
                  \"CarrierState\":\"degraded-carrier\",\"OnlineState\":\"partial\",\"OperationalState\":\"degraded-carrier\"}";
    assert_eq!((e, v), (None, expect.into()));

    let (e, v) = call(
        &mut m,
        &mut client,
        "io.systemd.Network.GetNamespaceId",
        "{}",
    );
    let inode = nix::sys::stat::stat("/proc/self/ns/net").unwrap().st_ino;
    assert!(
        e.is_none() && v.starts_with(&format!("{{\"NamespaceId\":{inode},\"NamespaceNSID\":")),
        "{v}"
    );
}

#[test]
fn links() {
    let mut m = manager_new(true).unwrap();
    let mut client = connect(&mut m, manager_varlink_init);
    add_link(&mut m, 1, "lo");
    add_link(&mut m, 2, "eth0")
        .alternative_names
        .replace(vec!["enp1s0".into()]);
    let mut call = |method: &str, parameters: &str| call(&mut m, &mut client, method, parameters);

    let method = "io.systemd.Network.GetLLDPNeighbors";
    assert_eq!(call(method, "{}"), (None, "{\"Neighbors\":[]}".into()));
    let eth0 = "{\"Neighbors\":[{\"InterfaceIndex\":2,\"InterfaceName\":\"eth0\",\
                \"InterfaceAlternativeNames\":[\"enp1s0\"],\"Neighbors\":[]}]}";
    for parameters in [
        r#"{"InterfaceIndex":2}"#,
        r#"{"InterfaceName":"eth0"}"#,
        r#"{"InterfaceName":"eth0","InterfaceIndex":2}"#,
        r#"{"InterfaceName":"eth0","InterfaceIndex":0}"#,
    ] {
        assert_eq!(
            call(method, parameters),
            (None, eth0.into()),
            "{parameters}"
        );
    }
    for (parameters, parameter) in [
        (r#"{"InterfaceIndex":3}"#, "InterfaceIndex"),
        (r#"{"InterfaceIndex":-1}"#, "InterfaceIndex"),
        (r#"{"InterfaceName":"eth1"}"#, "InterfaceName"),
        (
            r#"{"InterfaceName":"eth0","InterfaceIndex":1}"#,
            "InterfaceName",
        ),
        // No method that asks polkit.
        (
            r#"{"allowInteractiveAuthentication":true}"#,
            "allowInteractiveAuthentication",
        ),
    ] {
        assert_eq!(
            call(method, parameters),
            invalid_parameter(parameter),
            "{parameters}"
        );
    }

    for method in [
        "Describe",
        "Up",
        "Down",
        "Renew",
        "ForceRenew",
        "Reconfigure",
    ] {
        let method = format!("io.systemd.Network.Link.{method}");
        assert_eq!(call(&method, "{}"), invalid_parameter("InterfaceIndex"));
        assert_eq!(
            call(&method, r#"{"InterfaceName":"eth1"}"#),
            invalid_parameter("InterfaceName")
        );
    }
    for method in ["Renew", "ForceRenew"] {
        let method = format!("io.systemd.Network.Link.{method}");
        let (e, _) = call(
            &method,
            r#"{"InterfaceIndex":2,"allowInteractiveAuthentication":true}"#,
        );
        assert_eq!(
            e.as_deref(),
            Some("io.systemd.Network.Link.InterfaceUnmanaged")
        );
    }
}

#[test]
fn persistent_storage() {
    let mut m = manager_new(true).unwrap();
    m.persistent_storage_fd = None;
    let mut client = connect(&mut m, manager_varlink_init);
    client.set_allow_fd_passing_output(true).unwrap();
    let method = "io.systemd.Network.SetPersistentStorage";

    assert_eq!(
        call(&mut m, &mut client, method, r#"{"Ready":false}"#),
        (None, "{}".into())
    );
    // There has to be a descriptor, and of a directory.
    let (e, _) = call(&mut m, &mut client, method, r#"{"Ready":true}"#);
    assert_eq!(e.as_deref(), Some("io.systemd.System"));
    client
        .push_fd(std::fs::File::open("/proc/self/exe").unwrap().into())
        .unwrap();
    assert!(
        call(&mut m, &mut client, method, r#"{"Ready":true}"#)
            .0
            .is_some()
    );
    assert!(m.persistent_storage_fd.is_none());

    let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let open = || OwnedFd::from(std::fs::File::open(&dir).unwrap());
    for _ in 0..2 {
        client.push_fd(open()).unwrap();
        assert_eq!(
            call(&mut m, &mut client, method, r#"{"Ready":true}"#),
            (None, "{}".into())
        );
        let st = fstat(m.persistent_storage_fd.as_ref().unwrap()).unwrap();
        assert!(stat_inode_same(&st, &fstat(open()).unwrap()));
    }
    assert_eq!(
        call(&mut m, &mut client, method, r#"{"Ready":false}"#),
        (None, "{}".into())
    );
    assert!(m.persistent_storage_fd.is_none());
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn metrics() {
    let mut m = manager_new(true).unwrap();
    let mut client = connect(&mut m, manager_varlink_metrics_init);
    let list = |m: &mut Manager, client: &mut Varlink, method: &str| -> Vec<Value> {
        client.observe(method, ()).unwrap();
        let replies = pump(m, client);
        assert!(
            replies.iter().rev().skip(1).all(Reply::continues)
                && !replies.last().unwrap().continues()
        );
        replies.into_iter().map(|r| r.parameters).collect()
    };

    let families = list(&mut m, &mut client, "io.systemd.Metrics.Describe");
    let names: Vec<_> = families
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 9);
    assert!(names.is_sorted() && names.iter().all(|n| n.starts_with("io.systemd.Network.")));

    let link = add_link(&mut m, 2, "eth0");
    link.state.set(State::Configured);
    link.carrier_state.set(Some(LinkCarrierState::Off));
    let mut network = network_new(&m, "/run/systemd/network/25-foo.network", "25-foo");
    network.required_for_online = Some(false);
    link.network_cell.replace(Some(Rc::new(network)));
    let values = list(&mut m, &mut client, "io.systemd.Metrics.List");
    let find = |name: &str| {
        let v = values
            .iter()
            .find(|v| v["name"] == format!("io.systemd.Network.{name}"))
            .unwrap();
        v.to_string()
    };
    assert_eq!(
        find("ManagedInterfaces"),
        r#"{"name":"io.systemd.Network.ManagedInterfaces","value":1}"#
    );
    assert_eq!(
        find("AdministrativeState"),
        r#"{"name":"io.systemd.Network.AdministrativeState","object":"eth0","value":"configured"}"#
    );
    assert_eq!(
        find("RequiredForOnline"),
        r#"{"name":"io.systemd.Network.RequiredForOnline","object":"eth0","value":"no"}"#
    );
}

/// A link whose DHCP server has given an address to "host".
fn add_dhcp_server(m: &mut Manager, ifindex: i32, ifname: &str, domain: &str) {
    let link = add_link(m, ifindex, ifname);
    let mut network = network_new(m, "/run/systemd/network/25-foo.network", "25-foo");
    network.dhcp_server_local_lease_domain = Some(domain.into());
    link.network_cell.replace(Some(Rc::new(network)));
    let server = crate::forward::DhcpServer::new(ifindex).unwrap();
    let address = Ipv4Addr::new(192, 0, 2, ifindex as u8);
    server
        .set_static_lease(Some(address), &[1, 2, 3], Some("host"))
        .unwrap();
    link.dhcp_server.replace(Some(server));
}

#[test]
fn resolve_hook() {
    let mut m = manager_new(true).unwrap();
    let mut client = connect(&mut m, manager_varlink_init_resolve_hook);
    let filter = "io.systemd.Resolve.Hook.QueryFilter";
    assert_eq!(
        call(&mut m, &mut client, filter, "{}"),
        (None, "{\"filterDomains\":[]}".into())
    );

    let resolve = "io.systemd.Resolve.Hook.ResolveRecord";
    let question = r#"{"question":[{"key":{"type":1,"name":"foo.example.com"}}]}"#;
    assert_eq!(
        call(&mut m, &mut client, resolve, question),
        (None, "{}".into())
    );
    assert_eq!(
        call(&mut m, &mut client, resolve, "{\"question\":[]}"),
        invalid_parameter("question")
    );
    assert_eq!(
        call(&mut m, &mut client, resolve, "{}"),
        invalid_parameter("question")
    );

    for (ifindex, ifname, domain) in [
        (2, "eth0", "Example.com"),
        (3, "eth1", "example.com."),
        (4, "eth2", "lan"),
    ] {
        add_dhcp_server(&mut m, ifindex, ifname, domain);
    }
    let v = "{\"filterDomains\":[\"Example.com\",\"lan\"]}";
    assert_eq!(call(&mut m, &mut client, filter, "{}"), (None, v.into()));

    let mut resolve = |keys: &[(u16, &str)]| {
        let key =
            |(t, name): &(u16, &str)| format!("{{\"key\":{{\"type\":{t},\"name\":\"{name}\"}}}}");
        let question = keys.iter().map(key).collect::<Vec<_>>().join(",");
        call(
            &mut m,
            &mut client,
            resolve,
            &format!("{{\"question\":[{question}]}}"),
        )
        .1
    };
    // One of each link, but only for lookups of IPv4 addresses.
    let v = resolve(&[
        (1, "HOST.example.com"),
        (28, "host.example.com"),
        (1, "host.example.com"),
    ]);
    assert_eq!(v.matches("\"address\":[192,0,2,").count(), 2, "{v}");
    assert!(
        v.starts_with("{\"rcode\":0,\"answer\":[{\"rr\":{\"key\":")
            && v.contains("HOST.example.com"),
        "{v}"
    );
    let nxdomain = "{\"rcode\":3}";
    assert_eq!(resolve(&[(28, "host.lan")]), nxdomain);
    assert_eq!(resolve(&[(1, "foo.lan")]), nxdomain);
    assert_eq!(resolve(&[(1, "lan")]), nxdomain);
    assert_eq!(resolve(&[(1, "host.example.org")]), "{}");

    client.observe(filter, ()).unwrap();
    assert_eq!(pump(&mut m, &mut client).len(), 1);
    assert_eq!(m.query_filter_subscriptions.len(), 1);
    manager_notify_hook_filters(&mut m).unwrap();
    assert!(pump(&mut m, &mut client)[0].continues());
    client.close();
    // A program that another test is starting has a copy of the socket until it is executed.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !m.query_filter_subscriptions.is_empty() {
        assert!(std::time::Instant::now() < end, "timed out");
        sd_event::run(&mut m, 100_000).unwrap();
    }
}
