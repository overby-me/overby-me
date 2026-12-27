//! [IPv6AddressLabel] sections, of .network files and of networkd.conf.

use sd_basic::in_addr_util::{in_addr_prefix_from_string, in6_addr_is_ipv4_mapped_address};
use sd_basic::parse_util::safe_atou;
use sd_netlink::netlink_types_rtnl::{IFAL_ADDRESS, IFAL_LABEL, RTM_NEWADDRLABEL};

use crate::networkd_link::{
    link_check_ready, link_enter_failed, link_is_ready_to_configure, link_set_state,
};
use crate::networkd_network::section_object;
use crate::networkd_queue::ByAddress;
use crate::prelude::*;

type AddressLabels = IndexMap<ConfigSection, Rc<AddressLabel>>;

#[derive(Clone)]
pub struct AddressLabel {
    pub section: ConfigSection,
    /// Something in the section could not be parsed.
    pub invalid: bool,
    /// `None` is also the value that the kernel does not accept.
    pub label: Option<u32>,
    /// With its length.
    pub prefix: Option<(Ipv6Addr, u8)>,
}

impl AddressLabel {
    fn new_static(section: ConfigSection) -> Self {
        Self {
            section,
            invalid: false,
            label: None,
            prefix: None,
        }
    }
}

fn link_address_label_configure_handler(
    m: &mut Manager,
    message: &Message,
    link: &Rc<Link>,
) -> Result {
    if let Err(e) = message.errno()
        && e != Errno::EEXIST
    {
        log_link_message_warning_errno!(link, message, e, "Could not set address label");
        link_enter_failed(m, link);
        return Ok(());
    }
    if link.static_address_label_messages.get() == 0 {
        log_link_debug!(link, "Addresses label set.");
        link.static_address_labels_configured.set(true);
        link_check_ready(m, link);
    }
    Ok(())
}

fn manager_address_label_configure_handler(m: &mut Manager, message: &Message) -> Result {
    if let Err(e) = message.errno()
        && e != Errno::EEXIST
    {
        log_message_warning_errno!(message, e, "Could not set address label");
        return Ok(());
    }
    if m.static_address_label_messages.get() == 0 {
        log_debug!("Addresses label set.");
        m.static_address_labels_configured = true;
    }
    Ok(())
}

/// For all interfaces if the index is 0.
fn address_label_configure(
    m: &Manager,
    label: &AddressLabel,
    ifindex: i32,
    req: &Rc<Request>,
) -> Result {
    let (Some(number), Some((prefix, prefixlen))) = (label.label, label.prefix) else {
        return Err(Errno::EINVAL);
    };
    let rtnl = m.rtnl()?;
    let mut message = Message::new_addrlabel(&rtnl, RTM_NEWADDRLABEL, ifindex, AF_INET6)?;
    message.addrlabel_set_prefixlen(prefixlen)?;
    message.append_u32(IFAL_LABEL, number)?;
    message.append_in_addr(IFAL_ADDRESS, prefix.into())?;
    request_call_netlink_async(&rtnl, &mut message, req)
}

fn link_address_label_process_request(
    m: &mut Manager,
    req: &Rc<Request>,
    link: &Rc<Link>,
    label: &AddressLabel,
) -> Result<bool> {
    // Those of networkd.conf come first.
    if !link_is_ready_to_configure(m, link, false) || !m.static_address_labels_configured {
        return Ok(false);
    }
    address_label_configure(m, label, link.ifindex, req)
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to configure address label"))?;
    Ok(true)
}

fn manager_address_label_process_request(
    m: &mut Manager,
    req: &Rc<Request>,
    label: &AddressLabel,
) -> Result<bool> {
    address_label_configure(m, label, 0, req)
        .map_err(|e| log_warning_errno!(e, "Failed to configure address label"))?;
    Ok(true)
}

pub fn link_request_static_address_labels(m: &mut Manager, link: &Rc<Link>) -> Result {
    let network = link.network().ok_or(Errno::EINVAL)?;
    link.static_address_labels_configured.set(false);

    for label in network.address_labels_by_section.values() {
        let l = Rc::clone(label);
        link_queue_request_full(
            m,
            link,
            RequestType::AddressLabel,
            RequestObject::AddressLabel(ByAddress(Rc::clone(label))),
            move |m, req, link| link_address_label_process_request(m, req, link, &l),
            Some(&link.static_address_label_messages),
            Some(Rc::new(|m, message, req| match req.link() {
                Some(link) => link_address_label_configure_handler(m, message, link),
                None => Err(Errno::EINVAL),
            })),
        )
        .map_err(|e| log_link_warning_errno!(link, e, "Failed to request address label"))?;
    }

    if link.static_address_label_messages.get() == 0 {
        link.static_address_labels_configured.set(true);
        link_check_ready(m, link);
    } else {
        log_link_debug!(link, "Setting address labels.");
        link_set_state(m, link, LinkState::Configuring);
    }
    Ok(())
}

pub fn manager_request_static_address_labels(m: &mut Manager) -> Result {
    m.static_address_labels_configured = false;

    let labels: Vec<_> = m.address_labels_by_section.values().cloned().collect();
    let messages = m.static_address_label_messages.clone();
    for label in labels {
        let object = RequestObject::AddressLabel(ByAddress(Rc::clone(&label)));
        manager_queue_request_full(
            m,
            RequestType::AddressLabel,
            object,
            move |m, req| manager_address_label_process_request(m, req, &label),
            Some(&messages),
            Some(Rc::new(|m, message, _| {
                manager_address_label_configure_handler(m, message)
            })),
        )
        .map_err(|e| log_warning_errno!(e, "Failed to request address label"))?;
    }

    if messages.get() == 0 {
        m.static_address_labels_configured = true;
    } else {
        log_debug!("Setting address labels.");
    }
    Ok(())
}

fn address_label_section_verify(label: &AddressLabel) -> bool {
    if label.invalid {
        return false;
    }
    let missing = match label {
        AddressLabel { prefix: None, .. } => "Prefix",
        AddressLabel { label: None, .. } => "Label",
        _ => return true,
    };
    conf_log!(
        &label.section,
        LOG_WARNING,
        "[IPv6AddressLabel] section without {missing}= setting specified. Ignoring [IPv6AddressLabel] section."
    );
    false
}

pub fn network_drop_invalid_address_labels(network: &mut Network) {
    network
        .address_labels_by_section
        .retain(|_, label| address_label_section_verify(label));
}

pub fn manager_drop_invalid_address_labels(m: &mut Manager) {
    m.address_labels_by_section
        .retain(|_, label| address_label_section_verify(label));
}

fn config_parse_ipv6_address_label_prefix(
    c: &ParseContext<'_>,
    label: &mut AddressLabel,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        label.prefix = None;
        return Ok(true);
    }
    let prefix = match in_addr_prefix_from_string(c.rvalue, AF_INET6) {
        Ok(p) => p,
        Err(e) => return c.parse_error(e),
    };
    let IpAddr::V6(address) = prefix.address else {
        return c.parse_error(Errno::EINVAL);
    };
    // See ip6addrlbl_alloc() in net/ipv6/addrlabel.c of the kernel.
    if in6_addr_is_ipv4_mapped_address(address) && prefix.prefixlen > 96 {
        conf_log!(
            c,
            LOG_WARNING,
            "The prefix length of IPv4 mapped address for address label must be equal to or smaller than 96, ignoring \
             assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    label.prefix = Some((address, prefix.prefixlen));
    Ok(true)
}

fn config_parse_ipv6_address_label(c: &ParseContext<'_>, label: &mut AddressLabel) -> Result<bool> {
    if c.rvalue.is_empty() {
        label.label = None;
        return Ok(true);
    }
    match safe_atou(c.rvalue) {
        Ok(u32::MAX) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Address label is invalid, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
        Ok(k) => {
            label.label = Some(k);
            Ok(true)
        }
        Err(e) => c.parse_error(e),
    }
}

fn section(
    c: &ParseContext<'_>,
    labels: &mut AddressLabels,
    parse: fn(&ParseContext<'_>, &mut AddressLabel) -> Result<bool>,
) -> Result<bool> {
    let label = section_object(labels, c, AddressLabel::new_static)?;
    let r = parse(c, label);
    label.invalid |= r != Ok(true);
    r
}

sd_basic::config_items! {
    pub fn network_items(n: &mut Network) {
        "IPv6AddressLabel.Prefix":
            |c, n| section(c, &mut n.address_labels_by_section, config_parse_ipv6_address_label_prefix);
        "IPv6AddressLabel.Label": |c, n| section(c, &mut n.address_labels_by_section, config_parse_ipv6_address_label);
    }
}

sd_basic::config_items! {
    /// For networkd.conf.
    pub fn manager_items(m: &mut Manager) {
        "IPv6AddressLabel.Prefix":
            |c, m| section(c, &mut m.address_labels_by_section, config_parse_ipv6_address_label_prefix);
        "IPv6AddressLabel.Label": |c, m| section(c, &mut m.address_labels_by_section, config_parse_ipv6_address_label);
    }
}

#[cfg(test)]
#[path = "tests/networkd_address_label.rs"]
mod tests;
