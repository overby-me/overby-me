//! `networkd-sriov.c`: settings of SR-IOV virtual functions, and which interfaces are ports of the same device.

use sd_basic::errno::errno_is_device_absent;
use sd_basic::string_util::{DIGITS, in_charset};
use sd_device::{Device, DeviceEnumerator};
use sd_net_shared::netif_sriov::{
    SrIov, SrIovAttribute, config_parse_sr_iov_boolean, config_parse_sr_iov_link_state,
    config_parse_sr_iov_mac, config_parse_sr_iov_uint32, config_parse_sr_iov_vlan_proto,
    sr_iov_has_config, sr_iov_set_netlink_message,
};
use sd_netlink::netlink_types_rtnl::RTM_SETLINK;

use crate::networkd_link::{link_check_ready, link_get_by_index};
use crate::networkd_queue::ByVf;
use crate::prelude::*;

fn sr_iov_request_type(attr: SrIovAttribute) -> RequestType {
    match attr {
        SrIovAttribute::VfMac => RequestType::SrIovVfMac,
        SrIovAttribute::VfSpoofchk => RequestType::SrIovVfSpoofchk,
        SrIovAttribute::VfRssQueryEn => RequestType::SrIovVfRssQueryEn,
        SrIovAttribute::VfTrust => RequestType::SrIovVfTrust,
        SrIovAttribute::VfLinkState => RequestType::SrIovVfLinkState,
        SrIovAttribute::VfVlanList => RequestType::SrIovVfVlanList,
    }
}

fn vf(sr_iov: &SrIov) -> u32 {
    // Sections without a number were dropped.
    sr_iov.vf.unwrap_or_default()
}

fn sr_iov_handler(
    m: &mut Manager,
    message: &mut Message,
    req: &Rc<Request>,
    sr_iov: &SrIov,
    attr: SrIovAttribute,
) -> Result {
    let Some(link) = req.link() else {
        return Ok(());
    };
    if let Err(e) = message.errno() {
        log_link_message_warning_errno!(
            link,
            message,
            e,
            "Failed to set up {attr} for SR-IOV virtual function {}, ignoring",
            vf(sr_iov)
        );
    }
    if link.sr_iov_messages.get() == 0 {
        log_link_debug!(link, "Applied settings for SR-IOV virtual functions.");
        link.sr_iov_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn sr_iov_configure(
    m: &Manager,
    sr_iov: &SrIov,
    attr: SrIovAttribute,
    link: &Link,
    req: &Rc<Request>,
) -> Result {
    log_link_debug!(
        link,
        "Setting up {attr} for SR-IOV virtual function {}.",
        vf(sr_iov)
    );

    let rtnl = m.rtnl()?;
    let mut message = Message::new_link(&rtnl, RTM_SETLINK, link.ifindex)?;
    sr_iov_set_netlink_message(sr_iov, attr, &mut message)?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn sr_iov_process_request(
    m: &Manager,
    req: &Rc<Request>,
    link: &Link,
    sr_iov: &SrIov,
    attr: SrIovAttribute,
) -> Result<bool> {
    if !matches!(
        link.state.get(),
        LinkState::Configuring | LinkState::Configured
    ) {
        return Ok(false);
    }
    sr_iov_configure(m, sr_iov, attr, link, req).map_err(|e| {
        log_link_warning_errno!(
            link,
            e,
            "Failed to set up {attr} for SR-IOV virtual function {}",
            vf(sr_iov)
        )
    })?;
    Ok(true)
}

pub fn link_request_sr_iov_vfs(m: &mut Manager, link: &Rc<Link>) -> Result {
    link.sr_iov_configured.set(false);

    let network = link.network();
    for sr_iov in network.iter().flat_map(|n| n.sr_iov_by_section.values()) {
        let sr_iov = Rc::new(sr_iov.clone());
        for attr in SrIovAttribute::ALL
            .iter()
            .copied()
            .filter(|attr| sr_iov_has_config(&sr_iov, *attr))
        {
            let (to_process, to_handle) = (Rc::clone(&sr_iov), Rc::clone(&sr_iov));
            link_queue_request_full(
                m,
                link,
                sr_iov_request_type(attr),
                RequestObject::SrIov(ByVf(Rc::clone(&sr_iov))),
                move |m, req, link| sr_iov_process_request(m, req, link, &to_process, attr),
                Some(&link.sr_iov_messages),
                Some(Rc::new(move |m, message, req| {
                    sr_iov_handler(m, message, req, &to_handle, attr)
                })),
            )
            .map_err(|e| {
                log_link_warning_errno!(
                    link,
                    e,
                    "Failed to request to set up {attr} for SR-IOV virtual function {}",
                    vf(&sr_iov)
                )
            })?;
        }
    }

    if link.sr_iov_messages.get() == 0 {
        link.sr_iov_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Applying settings for SR-IOV virtual functions.");
    }
    Ok(())
}

/// The interface of this port of the device. ENODEV if there is none, ENXIO if there are several.
fn find_ifindex_from_pci_dev_port(pci_dev: &Device, dev_port: &str) -> Result<i32> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_parent(pci_dev);
    e.add_match_subsystem("net", true);
    e.add_match_sysattr("dev_port", Some(dev_port), true);
    match &e.devices()[..] {
        [] => Err(Errno::ENODEV),
        [dev] => dev.ifindex(),
        _ => Err(Errno::ENXIO),
    }
}

/// Connects the two only if both are known already.
fn manager_update_sr_iov_ifindices(
    m: &Manager,
    phys_port_ifindex: i32,
    virt_port_ifindex: i32,
) -> Result {
    let phys_link = link_get_by_index(m, phys_port_ifindex)?;
    let virt_link = link_get_by_index(m, virt_port_ifindex)?;

    phys_link
        .sr_iov_virt_port_ifindices
        .borrow_mut()
        .insert(virt_port_ifindex);
    log_link_debug!(
        phys_link,
        "Found SR-IOV VF port {}({virt_port_ifindex}).",
        virt_link.ifname()
    );

    let old = virt_link
        .sr_iov_phys_port_ifindex
        .replace(phys_port_ifindex);
    if old > 0
        && old != phys_port_ifindex
        && let Ok(old_phys_link) = link_get_by_index(m, old)
    {
        old_phys_link
            .sr_iov_virt_port_ifindices
            .borrow_mut()
            .remove(&virt_port_ifindex);
    }
    log_link_debug!(
        virt_link,
        "Found SR-IOV PF port {}({phys_port_ifindex}).",
        phys_link.ifname()
    );
    Ok(())
}

fn link_set_sr_iov_phys_port(m: &Manager, link: &Link, pci_dev: &Device, dev_port: &str) -> Result {
    if link.sr_iov_phys_port_ifindex.get() > 0 {
        return Ok(());
    }
    let pci_physfn_dev = pci_dev.new_child("physfn")?;
    let ifindex = find_ifindex_from_pci_dev_port(&pci_physfn_dev, dev_port)?;
    manager_update_sr_iov_ifindices(m, ifindex, link.ifindex)
}

fn link_set_sr_iov_virt_ports(
    m: &Manager,
    link: &Link,
    pci_dev: &Device,
    dev_port: &str,
) -> Result {
    link.sr_iov_virt_port_ifindices.borrow_mut().clear();

    for (name, child) in pci_dev.children().unwrap_or_default() {
        if !name
            .strip_prefix("virtfn")
            .is_some_and(|n| !n.is_empty() && in_charset(n, DIGITS))
        {
            continue;
        }
        let Ok(ifindex) = find_ifindex_from_pci_dev_port(&child, dev_port) else {
            continue;
        };
        // The other one will do this when it appears.
        let _ = manager_update_sr_iov_ifindices(m, link.ifindex, ifindex);
    }
    Ok(())
}

pub fn link_set_sr_iov_ifindices(m: &mut Manager, link: &Rc<Link>) -> Result {
    let dev = link.dev.borrow().clone().ok_or(Errno::ENODEV)?;

    let pci_dev = match dev.parent_with_subsystem_devtype("pci", None) {
        Ok(pci_dev) => pci_dev,
        Err(e) if errno_is_device_absent(e) => return Ok(()),
        Err(e) => {
            return Err(log_link_debug_errno!(
                link,
                e,
                "Failed to get parent PCI device"
            ));
        }
    };
    let dev_port = match dev.sysattr_safe_string("dev_port") {
        Ok(dev_port) => dev_port,
        // EINVAL and ENODEV are for a device that is being removed.
        Err(e) if errno_is_device_absent(e) || e == Errno::EINVAL => return Ok(()),
        Err(e) => {
            return Err(log_link_debug_errno!(
                link,
                e,
                "Failed to get 'dev_port' sysfs attribute"
            ));
        }
    };

    if let Err(e) = link_set_sr_iov_phys_port(m, link, &pci_dev, &dev_port)
        && !errno_is_device_absent(e)
    {
        return Err(log_link_debug_errno!(
            link,
            e,
            "Failed to set SR-IOV physical port"
        ));
    }
    if let Err(e) = link_set_sr_iov_virt_ports(m, link, &pci_dev, &dev_port)
        && !errno_is_device_absent(e)
    {
        return Err(log_link_debug_errno!(
            link,
            e,
            "Failed to set SR-IOV virtual ports"
        ));
    }
    Ok(())
}

pub fn link_clear_sr_iov_ifindices(m: &mut Manager, link: &Rc<Link>) {
    let phys_port_ifindex = link.sr_iov_phys_port_ifindex.replace(0);
    if phys_port_ifindex > 0
        && let Ok(phys_link) = link_get_by_index(m, phys_port_ifindex)
    {
        phys_link
            .sr_iov_virt_port_ifindices
            .borrow_mut()
            .remove(&link.ifindex);
    }
    for ifindex in link.sr_iov_virt_port_ifindices.take() {
        if let Ok(virt_link) = link_get_by_index(m, ifindex) {
            virt_link.sr_iov_phys_port_ifindex.set(0);
        }
    }
}

/// `allow_unmanaged` is for the link itself.
///
/// Some drivers take virtual ports down with their physical port, and may fail to configure them. When a virtual port goes up or
/// down, the physical port and the other virtual ones may go down, too. See issue #23315.
pub fn check_ready_for_all_sr_iov_ports(
    m: &Manager,
    link: &Rc<Link>,
    allow_unmanaged: bool,
    check_one: fn(&Rc<Link>, bool) -> bool,
) -> bool {
    if !check_one(link, allow_unmanaged) {
        return false;
    }

    let phys_port_ifindex = link.sr_iov_phys_port_ifindex.get();
    let phys_link = if phys_port_ifindex > 0 {
        match link_get_by_index(m, phys_port_ifindex) {
            Ok(phys_link) if check_one(&phys_link, true) => phys_link,
            _ => return false,
        }
    } else {
        Rc::clone(link)
    };

    let virt_ports = phys_link.sr_iov_virt_port_ifindices.borrow().clone();
    virt_ports
        .into_iter()
        .filter(|ifindex| *ifindex != link.ifindex)
        .all(|ifindex| {
            link_get_by_index(m, ifindex).is_ok_and(|virt_link| check_one(&virt_link, true))
        })
}

sd_basic::config_items! {
    /// The settings of [SR-IOV].
    pub fn network_items(n: &mut Network) {
        "SR-IOV.VirtualFunction": config_parse_sr_iov_uint32 => n.sr_iov_by_section;
        "SR-IOV.VLANId": config_parse_sr_iov_uint32 => n.sr_iov_by_section;
        "SR-IOV.QualityOfService": config_parse_sr_iov_uint32 => n.sr_iov_by_section;
        "SR-IOV.VLANProtocol": config_parse_sr_iov_vlan_proto => n.sr_iov_by_section;
        "SR-IOV.MACSpoofCheck": config_parse_sr_iov_boolean => n.sr_iov_by_section;
        "SR-IOV.QueryReceiveSideScaling": config_parse_sr_iov_boolean => n.sr_iov_by_section;
        "SR-IOV.Trust": config_parse_sr_iov_boolean => n.sr_iov_by_section;
        "SR-IOV.LinkState": config_parse_sr_iov_link_state => n.sr_iov_by_section;
        "SR-IOV.MACAddress": config_parse_sr_iov_mac => n.sr_iov_by_section;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networkd_link::link_alloc;
    use crate::networkd_manager::manager_new;
    use crate::tc::tests::namespace::network;

    fn add_link(m: &mut Manager, ifindex: i32) -> Rc<Link> {
        let link = Rc::new(link_alloc(
            ifindex,
            1,
            &format!("sim{ifindex}"),
            None,
            String::new(),
        ));
        m.links_by_index.insert(ifindex, Rc::clone(&link));
        link
    }

    #[test]
    fn every_setting_is_a_request() {
        let mut m = manager_new(true).unwrap();
        let link = add_link(&mut m, 1);
        *link.network_cell.borrow_mut() = Some(Rc::new(network(
            &m,
            "[SR-IOV]\nVirtualFunction=0\nVLANId=5\nMACSpoofCheck=yes\nQueryReceiveSideScaling=yes\nTrust=yes\n\
             LinkState=yes\nMACAddress=00:11:22:33:44:55\n[SR-IOV]\nVirtualFunction=1\nTrust=no\n",
        )));

        link_request_sr_iov_vfs(&mut m, &link).unwrap();
        let types: Vec<RequestType> = m.request_queue.iter().map(|r| r.request_type).collect();
        assert_eq!(
            types,
            [
                RequestType::SrIovVfMac,
                RequestType::SrIovVfSpoofchk,
                RequestType::SrIovVfRssQueryEn,
                RequestType::SrIovVfTrust,
                RequestType::SrIovVfLinkState,
                RequestType::SrIovVfVlanList,
                // Of another function, hence not the same request as above.
                RequestType::SrIovVfTrust,
            ]
        );
        assert_eq!(link.sr_iov_messages.get(), 7);
        assert!(!link.sr_iov_configured.get());

        // Once more: all of these are waiting already.
        link_request_sr_iov_vfs(&mut m, &link).unwrap();
        assert_eq!(
            (m.request_queue.iter().count(), link.sr_iov_messages.get()),
            (7, 7)
        );
    }

    #[test]
    fn ports_know_each_other() {
        let mut m = manager_new(true).unwrap();
        let [phys, virt1, virt2, other] = [1, 2, 3, 4].map(|i| add_link(&mut m, i));
        let virt_ports = |link: &Link| {
            let mut ports: Vec<i32> = link
                .sr_iov_virt_port_ifindices
                .borrow()
                .iter()
                .copied()
                .collect();
            ports.sort_unstable();
            ports
        };
        manager_update_sr_iov_ifindices(&m, 1, 2).unwrap();
        manager_update_sr_iov_ifindices(&m, 1, 3).unwrap();
        assert_eq!(
            manager_update_sr_iov_ifindices(&m, 1, 9),
            Err(Errno::ENODEV)
        );
        assert_eq!(virt_ports(&phys), [2, 3]);
        assert_eq!(virt2.sr_iov_phys_port_ifindex.get(), 1);

        // All ports of the device have to be ready, whichever is asked about. Only the first may not be unmanaged.
        let ready = |link: &Rc<Link>, allow_unmanaged: bool| match link.state.get() {
            LinkState::Configured => true,
            LinkState::Unmanaged => allow_unmanaged,
            _ => false,
        };
        let check = |m: &Manager, link| check_ready_for_all_sr_iov_ports(m, link, false, ready);
        for link in [&phys, &virt1, &other] {
            link.state.set(LinkState::Configured);
        }
        virt2.state.set(LinkState::Unmanaged);
        assert!(check(&m, &phys) && check(&m, &virt1) && check(&m, &other));
        assert!(!check(&m, &virt2));
        virt2.state.set(LinkState::Failed);
        assert!(!check(&m, &phys) && !check(&m, &virt1) && check(&m, &other));

        // A port that moves to another device is not left behind.
        manager_update_sr_iov_ifindices(&m, 4, 3).unwrap();
        assert_eq!((virt_ports(&phys), virt_ports(&other)), (vec![2], vec![3]));
        assert!(check(&m, &phys));

        link_clear_sr_iov_ifindices(&mut m, &virt1);
        assert_eq!(
            (virt_ports(&phys), virt1.sr_iov_phys_port_ifindex.get()),
            (vec![], 0)
        );
        link_clear_sr_iov_ifindices(&mut m, &other);
        assert_eq!(
            (virt_ports(&other), virt2.sr_iov_phys_port_ifindex.get()),
            (vec![], 0)
        );
    }
}
