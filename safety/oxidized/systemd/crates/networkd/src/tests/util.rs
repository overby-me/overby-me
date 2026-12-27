//! What the tests of several modules need: a .network file, and an interface with a manager in a network of their own.

use std::process::Command;

use sd_basic::conf_parser::{ConfigParseFlags, config_item_perf_lookup, config_parse_stream};
use sd_event::{HasEventLoop, run};
use sd_netlink::linux::*;
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::testing::may_change_kernel;

use crate::networkd_address::manager_rtnl_process_address;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::manager_new;
use crate::networkd_neighbor::manager_rtnl_process_neighbor;
use crate::networkd_network::network_new;
use crate::networkd_network_gperf::network_network_gperf_lookup;
use crate::networkd_queue::{manager_process_remove_requests, manager_process_requests};
use crate::networkd_routing_policy_rule::manager_rtnl_process_rule;
use crate::prelude::*;

pub const MAC: EtherAddr = [0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc];

const CHILD_VARIABLE: &str = "NETWORKD_TEST_CHILD";

/// Runs the test again in a network that only has a loopback interface, and returns true there. False in the first process,
/// which has nothing left to do. Skips the test where it must not change anything.
pub fn in_own_network(test: &str) -> bool {
    if !may_change_kernel() {
        return false;
    }
    if std::env::var_os(CHILD_VARIABLE).is_some() {
        return true;
    }
    let mut child = Command::new("unshare");
    child.arg("--net").arg(std::env::current_exe().unwrap());
    child
        .args([test, "--exact", "--nocapture"])
        .env(CHILD_VARIABLE, "1");
    assert!(
        child.status().unwrap().success(),
        "{test} failed in its network"
    );
    false
}

/// The file as it is parsed, not verified.
pub fn parse_network(m: &Manager, text: &str) -> Network {
    let mut network = network_new(m, "/run/systemd/network/25-test.network", "25-test");
    let sections = [
        "Match",
        "Network",
        "Address",
        "Neighbor",
        "IPv6AddressLabel",
        "RoutingPolicyRule",
    ];
    config_parse_stream(
        None,
        "/run/systemd/network/25-test.network",
        &mut text.as_bytes(),
        Some(&sections),
        &config_item_perf_lookup(network_network_gperf_lookup),
        ConfigParseFlags::WARN,
        &mut network,
    )
    .unwrap();
    network
}

/// An ethernet interface with [`MAC`] that is up. The manager knows it, the kernel need not.
pub fn new_link(m: &mut Manager, ifindex: i32, ifname: &str, network: Network) -> Rc<Link> {
    let link = Rc::new(link_alloc(
        ifindex,
        ARPHRD_ETHER,
        ifname,
        Some("dummy".into()),
        String::new(),
    ));
    link.hw_addr.replace(HwAddrData::new(&MAC).unwrap());
    link.flags.set(IFF_UP | IFF_RUNNING | IFF_LOWER_UP);
    link.kernel_operstate.set(IF_OPER_UP);
    link.activated.set(true);
    link.state.set(LinkState::Configuring);
    link.network_cell.replace(Some(Rc::new(network)));
    m.links_by_index.insert(ifindex, Rc::clone(&link));
    m.links_by_name.insert(ifname.into(), Rc::clone(&link));
    m.links_by_hw_addr
        .insert(link.hw_addr.borrow().clone(), Rc::clone(&link));
    link
}

/// A manager with a connection to the kernel, and the interface dummy98, which the kernel has, too. For [`in_own_network`].
pub fn manager_with_dummy(text: &str) -> (Manager, Rc<Link>) {
    assert!(may_change_kernel());
    let mut m = manager_new(true).unwrap();
    let rtnl = EventNetlink::new(Netlink::open().unwrap());
    m.rtnl = Some(rtnl.clone());

    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, 0).unwrap();
    message.link_set_flags(IFF_UP, IFF_UP).unwrap();
    message.append_string(IFLA_IFNAME, "dummy98").unwrap();
    message.append_ether_addr(IFLA_ADDRESS, &MAC).unwrap();
    message.open_container(IFLA_LINKINFO).unwrap();
    message.append_string(IFLA_INFO_KIND, "dummy").unwrap();
    message.close_container().unwrap();
    rtnl.call(&mut message, 0).unwrap();
    let ifindex = nix::net::if_::if_nametoindex("dummy98").unwrap() as i32;

    rtnl.attach_event(&mut m, 0).unwrap();
    type Process = fn(&mut Manager, &mut Message) -> Result<bool>;
    let matches: [(u16, u16, Process); 3] = [
        (RTM_NEWADDR, RTM_DELADDR, manager_rtnl_process_address),
        (RTM_NEWNEIGH, RTM_DELNEIGH, manager_rtnl_process_neighbor),
        (RTM_NEWRULE, RTM_DELRULE, manager_rtnl_process_rule),
    ];
    for (new, del, process) in matches {
        rtnl.add_match(new, Rc::new(process), "").unwrap();
        rtnl.add_match(del, Rc::new(process), "").unwrap();
    }

    let network = parse_network(&m, text);
    let link = new_link(&mut m, ifindex, "dummy98", network);
    (m, link)
}

/// Sends the requests and handles the replies, until `done`.
pub fn run_until(m: &mut Manager, done: impl Fn(&Manager) -> bool) {
    let end = m.event_loop().now(libc::CLOCK_MONOTONIC) + 20 * USEC_PER_SEC;
    loop {
        manager_process_remove_requests(m).unwrap();
        manager_process_requests(m).unwrap();
        if done(m) {
            return;
        }
        run(m, USEC_PER_SEC / 10).unwrap();
        assert!(m.event_loop().now(libc::CLOCK_MONOTONIC) < end, "timed out");
    }
}

/// What ip(8) prints about our network.
pub fn ip(args: &[&str]) -> String {
    let output = Command::new("ip").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "ip {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
