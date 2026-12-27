use libsystemd_network::dhcp_message_dump::{DumpDhcpMessageFlags, dump_dhcp_message};
use sd_basic::{Errno, Result, log_error_errno};
use sd_netlink::Netlink;
use sd_shared::log_error_synthetic;

use crate::Context;
use crate::networkctl_link_info::acquire_link_info;
use crate::networkctl_util::{dump_json, varlink_connect_networkd};

/// `dhcp-lease INTERFACE [CODE[:FORMAT]...]`
pub fn verb_dhcp_lease(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    c.pager_open();

    let rtnl = Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to netlink"))?;
    let mut vl = varlink_connect_networkd()?;

    let ifname = &args[1];
    let links = acquire_link_info(Some(&mut vl), &rtnl, &args[1..2])?;
    let link = match links.as_slice() {
        // Logged already.
        [] => return Err(Errno::EINVAL),
        [link] => link,
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Interface name '{ifname}' matches multiple interfaces."
            ));
        }
    };
    let Some(message) = &link.dhcp_message else {
        return Err(log_error_synthetic!(
            Errno::ENODATA,
            "Interface '{}' does not have DHCPv4 lease.",
            link.name
        ));
    };

    if c.json_format_flags.enabled() {
        dump_json(&message.build_json(), c)
            .map_err(|e| log_error_errno!(e, "Failed to dump JSON variant"))?;
        return Ok(0);
    }

    let mut flags = DumpDhcpMessageFlags::empty();
    flags.set(DumpDhcpMessageFlags::LEGEND, c.legend);
    flags.set(DumpDhcpMessageFlags::FULL, c.full);
    dump_dhcp_message(message, &args[2..], flags).map(|()| 0)
}
