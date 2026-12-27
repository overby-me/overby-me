//! Runs our requests against the kernel, in a network namespace that a test has for itself.
//!
//! This makes the kernel load modules for the whole machine (sch_*, dummy, bridge, vxlan), from whatever namespace. Hence it is only
//! for a virtual machine where we are root, with the programs ip, tc and bridge: `TESTPROGRAM --include-ignored`.

use sd_basic::conf_parser::{ConfigParseFlags, config_item_perf_lookup, config_parse_stream};
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::testing::may_change_kernel;

use crate::networkd_bridge_fdb::network_drop_invalid_bridge_fdb_entries;
use crate::networkd_bridge_mdb::network_drop_invalid_bridge_mdb_entries;
use crate::networkd_bridge_vlan::network_adjust_bridge_vlan;
use crate::networkd_link::{link_get_by_name, manager_rtnl_process_link};
use crate::networkd_manager::{manager_enumerate_internal, manager_new};
use crate::networkd_network::network_new;
use crate::networkd_network_gperf::network_network_gperf_lookup;
use crate::networkd_queue::manager_process_requests;
use crate::prelude::*;
use crate::tc::qdisc::{manager_rtnl_process_qdisc, network_drop_invalid_qdisc};
use crate::tc::tclass::{manager_rtnl_process_tclass, network_drop_invalid_tclass};

/// The settings of the text, with what cannot be used dropped.
pub fn network(m: &Manager, text: &str) -> Network {
    let mut network = network_new(m, "/etc/systemd/network/test.network", "test");
    let sections: Vec<&str> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix('['))
        .filter_map(|l| l.strip_suffix(']'))
        .collect();
    config_parse_stream(
        None,
        "/etc/systemd/network/test.network",
        &mut text.as_bytes(),
        Some(&sections),
        &config_item_perf_lookup(network_network_gperf_lookup),
        ConfigParseFlags::WARN,
        &mut network,
    )
    .unwrap();
    network_drop_invalid_qdisc(&mut network);
    network_drop_invalid_tclass(&mut network);
    network_drop_invalid_bridge_fdb_entries(&mut network);
    network_drop_invalid_bridge_mdb_entries(&mut network);
    network_adjust_bridge_vlan(&mut network);
    network
}

/// The permission to change the kernel, which everything below needs.
pub struct Namespace(());

impl Namespace {
    /// Moves the thread of the test, and the programs it starts, to a new namespace. `None` if this is not the place for that.
    pub fn enter() -> Option<Self> {
        if !may_change_kernel() {
            return None;
        }
        // SAFETY: only changes which network this thread sees.
        assert_eq!(
            unsafe { libc::unshare(libc::CLONE_NEWNET) },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        let namespace = Self(());
        let links = namespace.run("ip -o link show");
        assert!(
            links.lines().count() == 1 && links.contains(" lo: "),
            "{links}"
        );
        Some(namespace)
    }

    /// Runs a program and returns what it prints.
    pub fn run(&self, command: &str) -> String {
        let words: Vec<&str> = command.split_whitespace().collect();
        let output = std::process::Command::new(words[0])
            .args(&words[1..])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{command}: {text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        println!("$ {command}\n{text}");
        text
    }

    /// Knows the links that exist, and hears of disciplines and classes.
    pub fn manager(&self) -> Manager {
        let mut m = manager_new(true).unwrap();
        let rtnl = EventNetlink::new(Netlink::open().unwrap());
        m.rtnl = Some(rtnl.clone());
        rtnl.attach_event(&mut m, 0).unwrap();
        for (message_type, process) in [
            (
                RTM_NEWQDISC,
                manager_rtnl_process_qdisc as fn(&mut Manager, &mut Message) -> Result<bool>,
            ),
            (RTM_DELQDISC, manager_rtnl_process_qdisc),
            (RTM_NEWTCLASS, manager_rtnl_process_tclass),
            (RTM_DELTCLASS, manager_rtnl_process_tclass),
        ] {
            rtnl.add_match(message_type, Rc::new(process), "").unwrap();
        }

        // Only messages of the family AF_BRIDGE have the VLANs.
        for family in [libc::AF_UNSPEC, libc::AF_BRIDGE] {
            let mut req = Message::new_link(&rtnl, RTM_GETLINK, 0).unwrap();
            req.link_set_family(family).unwrap();
            manager_enumerate_internal(&mut m, &rtnl, &mut req, manager_rtnl_process_link).unwrap();
        }
        m
    }
}

/// A link that is ready for being configured with these settings.
pub fn link(m: &Manager, name: &str, network: Rc<Network>) -> Rc<Link> {
    let link = link_get_by_name(m, name).unwrap();
    *link.network_cell.borrow_mut() = Some(network);
    link.state.set(LinkState::Configuring);
    link.activated.set(true);
    link.master_set.set(true);
    link
}

/// Processes requests, replies and notifications.
pub fn wait_until(m: &mut Manager, done: impl Fn() -> bool) {
    for _ in 0..200 {
        manager_process_requests(m).unwrap();
        if done() {
            return;
        }
        sd_event::run(m, 10_000).unwrap();
    }
    panic!("Did not happen in time.");
}

/// Processes what is there already.
pub fn settle(m: &mut Manager) {
    while sd_event::run(m, 20_000).unwrap() {}
}
