//! NetLabel=, which has the kernel label the packets of an address for SELinux and the like.

use sd_basic::in_addr_util::{
    in_addr_mask, in_addr_prefix_to_string, in_addr_prefixlen_to_netmask,
};
use sd_netlink::netlink_types_genl::*;

use crate::networkd_address::Address;
use crate::prelude::*;

const NLBL_UNLABEL_C_STATICADD: u8 = 3;
const NLBL_UNLABEL_C_STATICREMOVE: u8 = 4;

/// With a label it is set, otherwise removed.
fn netlabel_command(
    m: &Manager,
    link: &Rc<Link>,
    address: &Address,
    label: Option<&str>,
) -> Result {
    if m.state.get() == ManagerState::Stopped {
        return Ok(());
    }
    let genl = m.genl.clone().ok_or(Errno::ENOTCONN)?;
    let command = if label.is_some() {
        NLBL_UNLABEL_C_STATICADD
    } else {
        NLBL_UNLABEL_C_STATICREMOVE
    };
    let mut message = genl.genl_message_new(NETLBL_NLTYPE_UNLABELED_NAME, command)?;
    message.append_string(NLBL_UNLABEL_A_IFACE, &link.ifname())?;
    if let Some(label) = label {
        message.append_string(NLBL_UNLABEL_A_SECCTX, label)?;
    }

    // The kernel applies the mask when an address is added, but removes only an exact match.
    let masked = in_addr_mask(address.in_addr, address.prefixlen.get());
    let netmask = in_addr_prefixlen_to_netmask(address.family, address.prefixlen.get())?;
    let (addr, mask) = match masked {
        IpAddr::V4(_) => (NLBL_UNLABEL_A_IPV4ADDR, NLBL_UNLABEL_A_IPV4MASK),
        IpAddr::V6(_) => (NLBL_UNLABEL_A_IPV6ADDR, NLBL_UNLABEL_A_IPV6MASK),
    };
    message.append_in_addr(addr, masked)?;
    message.append_in_addr(mask, netmask)?;

    let link = Rc::clone(link);
    let handler = move |_: &mut Manager, message: &mut Message| {
        match message.errno() {
            Ok(()) => log_link_debug!(link, "NetLabel operation successful"),
            Err(e) => {
                log_link_message_warning_errno!(
                    link,
                    message,
                    e,
                    "NetLabel operation failed, ignoring"
                );
            }
        }
        Ok(())
    };
    genl.call_async(&mut message, Rc::new(handler), 0, "netlabel")
        .map(drop)
}

pub fn address_add_netlabel(m: &Manager, link: &Rc<Link>, address: &Address) {
    let Some(label) = address.netlabel.borrow().clone() else {
        return;
    };
    let prefix = in_addr_prefix_to_string(address.in_addr, address.prefixlen.get().into());
    match netlabel_command(m, link, address, Some(&label)) {
        Ok(()) => log_link_debug!(link, "Adding NetLabel {label} for IP address {prefix}"),
        Err(e) => {
            log_link_warning_errno_field!(
                link,
                e,
                "Adding NetLabel {label} for IP address {prefix} failed, ignoring"
            );
        }
    }
}

pub fn address_del_netlabel(m: &Manager, link: &Rc<Link>, address: &Address) {
    let Some(label) = address.netlabel.borrow().clone() else {
        return;
    };
    let prefix = in_addr_prefix_to_string(address.in_addr, address.prefixlen.get().into());
    match netlabel_command(m, link, address, None) {
        Ok(()) => log_link_debug!(link, "Deleting NetLabel {label} for IP address {prefix}"),
        Err(e) => {
            log_link_warning_errno_field!(
                link,
                e,
                "Deleting NetLabel {label} for IP address {prefix} failed, ignoring"
            );
        }
    }
}
