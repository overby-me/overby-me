//! `src/nspawn/nspawn-network.c`: network interfaces of the container.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::mount::{MntFlags, MsFlags};
use sd_basic::ether_addr_util::{EtherAddr, ether_addr_is_null};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::id128::Id128;
use sd_basic::lock_util::make_lock_file;
use sd_basic::log::LOG_ERR;
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_util::{mount_nofollow_verbose, umount_recursive};
use sd_basic::namespace_util::{
    NamespaceFds, NamespaceType, namespace_enter, namespace_open_by_type, netns_acquire,
};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::socket_util::ifname_valid;
use sd_basic::stat_util::dir_is_empty;
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_warning, log_warning_errno};
use sd_device::{Device, log_device_error_errno, reset_cached_udev_availability, udev_available};
use sd_net_shared::netif_util::{net_generate_mac, net_shorten_ifname};
use sd_netlink::netlink_types_genl::*;
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::{
    ResolveInterfaceNameFlags, rtnl_rename_link, rtnl_resolve_ifname_full, rtnl_resolve_interface,
    rtnl_resolve_interface_or_warn, rtnl_set_link_alternative_names_by_ifname,
};
use sd_netlink::{Message, Netlink};
use sd_shared::log_error_synthetic;

/// Name outside of the container, and inside.
pub type InterfacePair = (String, String);

const HOST_HASH_KEY: Id128 = Id128::make("1a376fc746ec450bada3d53106605db1");
const CONTAINER_HASH_KEY: Id128 = Id128::make("c3c4f919b557b21ce6cf1427039ceea2");
const VETH_EXTRA_HOST_HASH_KEY: Id128 = Id128::make("48c7f6b7ea9d4c9eb728d4de91d5bf66");
const VETH_EXTRA_CONTAINER_HASH_KEY: Id128 = Id128::make("af501761cef94d35840d2b2054bece59");
const MACVLAN_HASH_KEY: Id128 = Id128::make("00136dbc66834481bb0cf9511f24a66f");

const ALTIFNAMSIZ: usize = 128;
const MACVLAN_MODE_BRIDGE: u32 = 4;
const IPVLAN_MODE_L2: u16 = 0;
const NL80211_CMD_SET_WIPHY_NETNS: u8 = 49;
const NETWORK_ZONE_LOCK: &str = "/run/systemd/nspawn-network-zone";

fn open_rtnl() -> Result<Netlink> {
    Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to netlink"))
}

fn remove_one_link(rtnl: &Netlink, name: &str) -> Result {
    if name.is_empty() {
        return Ok(());
    }
    let mut m = Message::new_link(rtnl, RTM_DELLINK, 0)
        .map_err(|e| log_error_errno!(e, "Failed to allocate netlink message"))?;
    m.append_string(IFLA_IFNAME, name)
        .map_err(|e| log_error_errno!(e, "Failed to add netlink interface name"))?;

    match rtnl.call(&mut m, 0) {
        Ok(_) | Err(Errno::ENODEV) => Ok(()),
        Err(e) => Err(log_error_errno!(e, "Failed to remove interface {name}")),
    }
}

fn set_alternative_ifname(rtnl: &Netlink, ifname: &str, altifname: Option<&str>) {
    let Some(altifname) = altifname else { return };
    if altifname.len() >= ALTIFNAMSIZ {
        log_warning!(
            "Alternative interface name '{altifname}' for '{ifname}' is too long, ignoring"
        );
        return;
    }
    if let Err(e) =
        rtnl_set_link_alternative_names_by_ifname(&mut Some(rtnl.clone()), ifname, &[altifname])
    {
        log_warning_errno!(
            e,
            "Failed to set alternative interface name '{altifname}' to '{ifname}', ignoring"
        );
    }
}

fn add_veth(
    rtnl: &Netlink,
    pid: &PidRef,
    (ifname_host, altifname_host, mac_host): (&str, Option<&str>, &EtherAddr),
    (ifname_container, mac_container): (&str, &EtherAddr),
) -> Result {
    let build = || -> Result<Message> {
        let mut m = Message::new_link(rtnl, RTM_NEWLINK, 0)?;
        m.append_string(IFLA_IFNAME, ifname_host)?;
        m.append_ether_addr(IFLA_ADDRESS, mac_host)?;
        m.open_container(IFLA_LINKINFO)?;
        m.open_container_union(IFLA_INFO_DATA, "veth")?;
        m.open_container(VETH_INFO_PEER)?;
        m.append_string(IFLA_IFNAME, ifname_container)?;
        m.append_ether_addr(IFLA_ADDRESS, mac_container)?;
        m.append_u32(IFLA_NET_NS_PID, pid.pid as u32)?;
        m.close_container()?;
        m.close_container()?;
        m.close_container()?;
        Ok(m)
    };
    let mut m = build().map_err(|e| log_error_errno!(e, "Failed to allocate netlink message"))?;
    rtnl.call(&mut m, 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to add new veth interfaces ({ifname_host}:{ifname_container})"
        )
    })?;

    set_alternative_ifname(rtnl, ifname_host, altifname_host);
    Ok(())
}

/// Returns the number and the name of the interface on the host.
pub fn setup_veth(
    machine_name: &str,
    pid: &PidRef,
    bridge: bool,
    provided_mac: &EtherAddr,
) -> Result<(i32, String)> {
    let long = format!("{}{machine_name}", if bridge { "vb-" } else { "ve-" });
    let shortened = net_shorten_ifname(&long, true);
    let (n, a) = match &shortened {
        Some(n) => (n.as_str(), Some(long.as_str())),
        None => (long.as_str(), None),
    };

    let mac_container = if ether_addr_is_null(provided_mac) {
        net_generate_mac(machine_name, CONTAINER_HASH_KEY, 0).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to generate predictable MAC address for container side"
            )
        })?
    } else {
        *provided_mac
    };
    let mac_host = net_generate_mac(machine_name, HOST_HASH_KEY, 0).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to generate predictable MAC address for host side"
        )
    })?;

    let rtnl = open_rtnl()?;
    add_veth(&rtnl, pid, (n, a, &mac_host), ("host0", &mac_container))?;

    let u = nix::net::if_::if_nametoindex(n)
        .map_err(|e| log_error_errno!(e, "Failed to resolve interface {n}"))?;
    Ok((u as i32, n.to_string()))
}

pub fn setup_veth_extra(machine_name: &str, pid: &PidRef, pairs: &[InterfacePair]) -> Result {
    if pairs.is_empty() {
        return Ok(());
    }
    let rtnl = open_rtnl()?;
    for (idx, (a, b)) in pairs.iter().enumerate() {
        let mac = |key, side: &str| {
            net_generate_mac(machine_name, key, idx as u64).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to generate predictable MAC address for {side} side of extra veth link"
                )
            })
        };
        let mac_container = mac(VETH_EXTRA_CONTAINER_HASH_KEY, "container")?;
        let mac_host = mac(VETH_EXTRA_HOST_HASH_KEY, "host")?;
        add_veth(&rtnl, pid, (a, None, &mac_host), (b, &mac_container))?;
    }
    Ok(())
}

fn join_bridge(rtnl: &Netlink, veth_name: &str, bridge_name: &str) -> Result<i32> {
    let bridge_ifi = rtnl_resolve_interface(&mut Some(rtnl.clone()), bridge_name)?;
    let mut m = Message::new_link(rtnl, RTM_SETLINK, 0)?;
    m.link_set_flags(libc::IFF_UP as u32, libc::IFF_UP as u32)?;
    m.append_string(IFLA_IFNAME, veth_name)?;
    m.append_u32(IFLA_MASTER, bridge_ifi as u32)?;
    rtnl.call(&mut m, 0)?;
    Ok(bridge_ifi)
}

fn create_bridge(rtnl: &Netlink, bridge_name: &str) -> Result {
    let mut m = Message::new_link(rtnl, RTM_NEWLINK, 0)?;
    m.append_string(IFLA_IFNAME, bridge_name)?;
    m.open_container(IFLA_LINKINFO)?;
    m.open_container_union(IFLA_INFO_DATA, "bridge")?;
    m.close_container()?;
    m.close_container()?;
    rtnl.call(&mut m, 0).map(drop)
}

/// Returns the number of the bridge.
pub fn setup_bridge(veth_name: &str, bridge_name: &str, create: bool) -> Result<i32> {
    let rtnl = open_rtnl()?;

    // The lock is system-wide, so that nobody removes the bridge as empty while we are about to join it.
    let _bridge_lock = create
        .then(|| {
            make_lock_file(NETWORK_ZONE_LOCK, libc::LOCK_EX)
                .map_err(|e| log_error_errno!(e, "Failed to take network zone lock"))
        })
        .transpose()?;

    let mut n = 0;
    loop {
        match join_bridge(&rtnl, veth_name, bridge_name) {
            Ok(bridge_ifi) => return Ok(bridge_ifi),
            Err(e) if e != Errno::ENODEV || !create || n > 10 => {
                return Err(log_error_errno!(
                    e,
                    "Failed to add interface {veth_name} to bridge {bridge_name}"
                ));
            }
            Err(_) => {}
        }
        n += 1;
        create_bridge(&rtnl, bridge_name)
            .map_err(|e| log_error_errno!(e, "Failed to create bridge interface {bridge_name}"))?;
    }
}

/// Removes the bridge if it is empty.
pub fn remove_bridge(bridge_name: Option<&str>) -> Result {
    let Some(bridge_name) = bridge_name.filter(|n| !n.is_empty()) else {
        return Ok(());
    };
    let _bridge_lock = make_lock_file(NETWORK_ZONE_LOCK, libc::LOCK_EX)
        .map_err(|e| log_error_errno!(e, "Failed to take network zone lock"))?;

    match dir_is_empty(&format!("/sys/class/net/{bridge_name}/brif"), false) {
        Err(Errno::ENOENT) | Ok(false) => return Ok(()),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Can't detect if bridge {bridge_name} is empty"
            ));
        }
        Ok(true) => {}
    }
    remove_one_link(&open_rtnl()?, bridge_name)
}

fn test_network_interface_initialized(name: &str) -> Result {
    if !udev_available() {
        return Ok(());
    }
    let d = Device::new_from_ifname(name)
        .map_err(|e| log_error_errno!(e, "Failed to get device {name}"))?;
    if !d.is_processed().map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether interface {name} is initialized"
        )
    })? {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Network interface {name} is not initialized yet."
        ));
    }
    if d.is_renaming().map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine the interface {name} is being renamed"
        )
    })? {
        return Err(log_error_synthetic!(
            Errno::EBUSY,
            "Interface {name} is being renamed."
        ));
    }
    Ok(())
}

pub fn test_network_interfaces_initialized(iface_pairs: &[InterfacePair]) -> Result {
    iface_pairs
        .iter()
        .try_for_each(|(a, _)| test_network_interface_initialized(a))
}

/// Replaces alternative names. Before kernel 6.6 (commit 8e15aee62161) an interface cannot be found by
/// such a name once it is in another network namespace.
pub fn resolve_network_interface_names(iface_pairs: &mut [InterfacePair]) -> Result {
    let mut rtnl = None;
    for (from, to) in iface_pairs {
        let info = rtnl_resolve_ifname_full(&mut rtnl, ResolveInterfaceNameFlags::all(), from)?;
        *from = info.name;

        // An interface cannot be renamed to one of its alternative names, so it keeps the name it has.
        if info.altnames.contains(to) {
            to.clone_from(from);
        }
    }
    Ok(())
}

fn netns_child_begin(netns_fd: BorrowedFd, want_original: bool) -> Result<Option<OwnedFd>> {
    let original_netns_fd = want_original
        .then(|| {
            namespace_open_by_type(NamespaceType::Net)
                .map_err(|e| log_error_errno!(e, "Failed to open original network namespace"))
        })
        .transpose()?;

    namespace_enter(NamespaceFds {
        netns: Some(netns_fd),
        ..Default::default()
    })
    .map_err(|e| log_error_errno!(e, "Failed to enter child network namespace"))?;

    if let Err(e) = umount_recursive("/sys/", MntFlags::empty()) {
        log_debug_errno!(e, "Failed to unmount directories below /sys/, ignoring");
    }
    let _ = mkdir_p("/sys/", 0o755);

    // sd-device needs the sysfs of the network namespace.
    mount_nofollow_verbose(
        LOG_ERR,
        Some("sysfs"),
        "/sys/",
        Some("sysfs"),
        MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV,
        None,
    )
    .map_err(|e| log_error_errno!(e, "Failed to mount sysfs on /sys/"))?;

    // The answer may be different for the new /sys/.
    reset_cached_udev_availability();

    Ok(original_netns_fd)
}

/// Runs `child` in the other network namespace and waits for it. If `want_original`, it is given the
/// present namespace.
fn in_netns(
    netns_fd: BorrowedFd,
    want_original: bool,
    child: impl FnOnce(Option<OwnedFd>) -> Result,
) -> Result {
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::WAIT
        | ForkFlags::LOG
        | ForkFlags::NEW_MOUNTNS
        | ForkFlags::MOUNTNS_SLAVE;
    match pidref_safe_fork("(sd-netns)", flags)
        .map_err(|e| log_error_errno!(e, "Failed to fork process (sd-netns)"))?
    {
        ForkResult::Parent(_) => Ok(()),
        ForkResult::Child(_) => {
            let r = netns_child_begin(netns_fd, want_original).and_then(child);
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe {
                libc::_exit(if r.is_err() {
                    libc::EXIT_FAILURE
                } else {
                    libc::EXIT_SUCCESS
                })
            }
        }
    }
}

fn move_wlan_interface_impl(
    genl: &mut Option<Netlink>,
    netns_fd: BorrowedFd,
    dev: &Device,
) -> Result {
    let genl = match genl {
        Some(genl) => genl,
        None => genl.insert(
            Netlink::open_genl()
                .map_err(|e| log_error_errno!(e, "Failed to connect to generic netlink"))?,
        ),
    };
    let mut m = genl
        .genl_message_new(NL80211_GENL_NAME, NL80211_CMD_SET_WIPHY_NETNS)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to allocate netlink message"))?;
    let phy_index = dev
        .sysattr_unsigned("phy80211/index")
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to get phy index"))?;
    m.append_u32(NL80211_ATTR_WIPHY, phy_index).map_err(|e| {
        log_device_error_errno!(dev, e, "Failed to append phy index to netlink message")
    })?;
    m.append_u32(NL80211_ATTR_NETNS_FD, netns_fd.as_raw_fd() as u32)
        .map_err(|e| {
            log_device_error_errno!(dev, e, "Failed to append namespace fd to netlink message")
        })?;
    genl.call(&mut m, 0)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to move interface to namespace"))?;
    Ok(())
}

fn move_wlan_interface_one(
    genl: &mut Option<Netlink>,
    temp_netns_fd: &mut Option<OwnedFd>,
    netns_fd: BorrowedFd,
    dev: &Device,
    name: Option<&str>,
) -> Result {
    let Some(name) = name else {
        return move_wlan_interface_impl(genl, netns_fd, dev);
    };

    // The command that moves takes a phy, not an interface, and no name for the interface. So it is
    // renamed in a temporary network namespace on the way.
    let temp = match temp_netns_fd {
        Some(fd) => fd,
        None => temp_netns_fd.insert(
            netns_acquire()
                .map_err(|e| log_error_errno!(e, "Failed to acquire new network namespace"))?,
        ),
    };
    move_wlan_interface_impl(genl, temp.as_fd(), dev)?;

    let sysname = dev
        .sysname()
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to get interface name"))?;
    in_netns(temp.as_fd(), false, |_| {
        rtnl_rename_link(&mut None, &sysname, name).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to rename network interface '{sysname}' to '{name}'"
            )
        })?;
        let temp_dev = Device::new_from_ifname(name)
            .map_err(|e| log_error_errno!(e, "Failed to acquire device '{name}'"))?;
        move_wlan_interface_impl(&mut None, netns_fd, &temp_dev)
    })
    .map_err(|e| log_error_errno!(e, "Failed to fork process (nspawn-rename-wlan)"))
}

fn move_network_interface_one(
    rtnl: &mut Option<Netlink>,
    netns_fd: BorrowedFd,
    dev: &Device,
    name: Option<&str>,
) -> Result {
    let rtnl = match rtnl {
        Some(rtnl) => rtnl,
        None => rtnl.insert(
            Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to rtnetlink"))?,
        ),
    };
    let ifindex = dev
        .ifindex()
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to get ifindex"))?;
    let mut m = Message::new_link(rtnl, RTM_SETLINK, ifindex)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to allocate netlink message"))?;
    m.append_u32(IFLA_NET_NS_FD, netns_fd.as_raw_fd() as u32)
        .map_err(|e| {
            log_device_error_errno!(dev, e, "Failed to append namespace fd to netlink message")
        })?;
    if let Some(name) = name {
        m.append_string(IFLA_IFNAME, name)
            .map_err(|e| log_device_error_errno!(dev, e, "Failed to add netlink interface name"))?;
    }
    rtnl.call(&mut m, 0)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to move interface to namespace"))?;
    Ok(())
}

pub fn move_network_interfaces<'a>(
    netns_fd: BorrowedFd,
    iface_pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result {
    let (mut rtnl, mut genl, mut temp_netns_fd) = (None, None, None);
    for (from, to) in iface_pairs {
        let name = (from != to).then_some(to);
        let dev = Device::new_from_ifname(from)
            .map_err(|e| log_error_errno!(e, "Unknown interface name {from}"))?;
        if dev.is_devtype(Some("wlan")) == Ok(true) {
            move_wlan_interface_one(&mut genl, &mut temp_netns_fd, netns_fd, &dev, name)?;
        } else {
            move_network_interface_one(&mut rtnl, netns_fd, &dev, name)?;
        }
    }
    Ok(())
}

pub fn move_back_network_interfaces(
    child_netns_fd: BorrowedFd,
    interface_pairs: &[InterfacePair],
) -> Result {
    if interface_pairs.is_empty() {
        return Ok(());
    }
    in_netns(child_netns_fd, true, |parent_netns_fd| {
        let parent_netns_fd = parent_netns_fd.ok_or(Errno::EBADF)?;
        // The other way round, so that the interfaces get their old names back.
        let reversed = interface_pairs
            .iter()
            .rev()
            .map(|(from, to)| (to.as_str(), from.as_str()));
        move_network_interfaces(parent_netns_fd.as_fd(), reversed)
    })
}

/// Creates an interface in the container on top of `link`, `add_data` completes the message.
fn add_sub_interface(
    rtnl: &Netlink,
    pid: &PidRef,
    (link, name): (&str, &str),
    kind: &str,
    mac: Option<&EtherAddr>,
    add_mode: impl FnOnce(&mut Message) -> Result,
) -> Result {
    let ifi = rtnl_resolve_interface_or_warn(&mut Some(rtnl.clone()), link)?;
    let shortened = net_shorten_ifname(name, true);
    let n = shortened.as_deref().unwrap_or(name);

    let build = || -> Result<Message> {
        let mut m = Message::new_link(rtnl, RTM_NEWLINK, 0)?;
        m.append_u32(IFLA_LINK, ifi as u32)?;
        m.append_string(IFLA_IFNAME, n)?;
        if let Some(mac) = mac {
            m.append_ether_addr(IFLA_ADDRESS, mac)?;
        }
        m.append_u32(IFLA_NET_NS_PID, pid.pid as u32)?;
        m.open_container(IFLA_LINKINFO)?;
        m.open_container_union(IFLA_INFO_DATA, kind)?;
        add_mode(&mut m)?;
        m.close_container()?;
        m.close_container()?;
        Ok(m)
    };
    let mut m = build().map_err(|e| log_error_errno!(e, "Failed to allocate netlink message"))?;
    rtnl.call(&mut m, 0)
        .map_err(|e| log_error_errno!(e, "Failed to add new {kind} interfaces"))?;

    if shortened.is_some() {
        set_alternative_ifname(rtnl, n, Some(name));
    }
    Ok(())
}

pub fn setup_macvlan(machine_name: &str, pid: &PidRef, iface_pairs: &[InterfacePair]) -> Result {
    if iface_pairs.is_empty() {
        return Ok(());
    }
    let rtnl = open_rtnl()?;
    for (idx, (i, b)) in iface_pairs.iter().enumerate() {
        let mac = net_generate_mac(machine_name, MACVLAN_HASH_KEY, idx as u64)
            .map_err(|e| log_error_errno!(e, "Failed to create MACVLAN MAC address"))?;
        add_sub_interface(&rtnl, pid, (i, b), "macvlan", Some(&mac), |m| {
            m.append_u32(IFLA_MACVLAN_MODE, MACVLAN_MODE_BRIDGE)
        })?;
    }
    Ok(())
}

fn remove_macvlan_impl(interface_pairs: &[InterfacePair]) -> Result {
    let rtnl = open_rtnl()?;
    for (_, b) in interface_pairs {
        let shortened = net_shorten_ifname(b, true);
        let n = shortened.as_deref().unwrap_or(b);
        if let Err(e) = remove_one_link(&rtnl, n) {
            log_warning_errno!(e, "Failed to remove macvlan interface {n}, ignoring");
        }
    }
    Ok(())
}

/// Sometimes the kernel keeps these links after the namespace died, see issue #680.
pub fn remove_macvlan(child_netns_fd: BorrowedFd, interface_pairs: &[InterfacePair]) -> Result {
    if interface_pairs.is_empty() {
        return Ok(());
    }
    in_netns(child_netns_fd, true, |_parent_netns_fd| {
        remove_macvlan_impl(interface_pairs)
    })
}

pub fn setup_ipvlan(_machine_name: &str, pid: &PidRef, iface_pairs: &[InterfacePair]) -> Result {
    if iface_pairs.is_empty() {
        return Ok(());
    }
    let rtnl = open_rtnl()?;
    for (i, b) in iface_pairs {
        add_sub_interface(&rtnl, pid, (i, b), "ipvlan", None, |m| {
            m.append_u16(IFLA_IPVLAN_MODE, IPVLAN_MODE_L2)
        })?;
    }
    Ok(())
}

pub fn veth_extra_parse(l: &mut Vec<InterfacePair>, s: &str) -> Result {
    let mut p = Some(s);
    let mut next = || extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS);
    let a = next()?.filter(|a| ifname_valid(a)).ok_or(Errno::EINVAL)?;
    let b = next()?
        .filter(|b| ifname_valid(b))
        .unwrap_or_else(|| a.clone());
    if p.is_some() {
        return Err(Errno::EINVAL);
    }
    l.push((a, b));
    Ok(())
}

/// Sometimes the kernel keeps the links between host and container after the namespace died.
pub fn remove_veth_links(primary: Option<&str>, pairs: &[InterfacePair]) -> Result {
    let primary = primary.unwrap_or_default();
    if primary.is_empty() && pairs.is_empty() {
        return Ok(());
    }
    let rtnl = open_rtnl()?;
    let _ = remove_one_link(&rtnl, primary);
    for (a, _) in pairs {
        let _ = remove_one_link(&rtnl, a);
    }
    Ok(())
}

fn network_iface_pair_parse(
    iftype: &str,
    l: &mut Vec<InterfacePair>,
    s: &str,
    ifprefix: &str,
) -> Result {
    let mut p = Some(s);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to parse interface name"))?
    {
        let mut interface = Some(word.as_str());
        let a = extract_first_word(
            &mut interface,
            Some(":"),
            ExtractFlags::DONT_COALESCE_SEPARATORS,
        )
        .map_err(|e| log_error_errno!(e, "Failed to extract first word in {iftype} parameter"))?
        .ok_or_else(|| {
            log_error_synthetic!(
                Errno::EINVAL,
                "Short read while reading {iftype} parameter."
            )
        })?;
        let check = |name: &str| {
            if ifname_valid(name) {
                Ok(())
            } else {
                Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "{iftype}, interface name not valid: {name}"
                ))
            }
        };
        check(&a)?;

        // If there is no second name, the one made from the first can only be too long. Then it is
        // shortened later.
        let b = match interface.filter(|i| !i.is_empty()) {
            Some(interface) => {
                check(interface)?;
                interface.to_string()
            }
            None => format!("{ifprefix}{a}"),
        };
        l.push((a, b));
    }
    Ok(())
}

pub fn interface_pair_parse(l: &mut Vec<InterfacePair>, p: &str) -> Result {
    network_iface_pair_parse("Network interface", l, p, "")
}

pub fn macvlan_pair_parse(l: &mut Vec<InterfacePair>, p: &str) -> Result {
    network_iface_pair_parse("MACVLAN network interface", l, p, "mv-")
}

pub fn ipvlan_pair_parse(l: &mut Vec<InterfacePair>, p: &str) -> Result {
    network_iface_pair_parse("IPVLAN network interface", l, p, "iv-")
}

/// For `move_network_interfaces()`.
pub fn as_strs(pairs: &[InterfacePair]) -> impl Iterator<Item = (&str, &str)> {
    pairs.iter().map(|(a, b)| (a.as_str(), b.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(a: &str, b: &str) -> InterfacePair {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn second_names_default_to_the_first() {
        let mut l = Vec::new();
        interface_pair_parse(&mut l, "eth0 eth1:foo").unwrap();
        macvlan_pair_parse(&mut l, "eth0 eth1:foo").unwrap();
        ipvlan_pair_parse(&mut l, "eth0:").unwrap();
        assert_eq!(
            l,
            [
                pair("eth0", "eth0"),
                pair("eth1", "foo"),
                pair("eth0", "mv-eth0"),
                pair("eth1", "foo"),
                pair("eth0", "iv-eth0"),
            ]
        );
        assert_eq!(interface_pair_parse(&mut l, "a/b"), Err(Errno::EINVAL));
    }

    #[test]
    fn extra_veth_links() {
        let mut l = Vec::new();
        veth_extra_parse(&mut l, "a").unwrap();
        veth_extra_parse(&mut l, "a:b").unwrap();
        assert_eq!(l, [pair("a", "a"), pair("a", "b")]);
        assert_eq!(veth_extra_parse(&mut l, "a:b:c"), Err(Errno::EINVAL));
        assert_eq!(veth_extra_parse(&mut l, ":b"), Err(Errno::EINVAL));
    }
}
