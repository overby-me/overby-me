use sd_basic::in_addr_util::in_addr_prefix_to_string;
use sd_basic::{Errno, Result, log_error_errno};
use sd_netlink::netlink_types_rtnl::{IFAL_ADDRESS, IFAL_LABEL, RTM_GETADDRLABEL};
use sd_netlink::{Message, Netlink};
use sd_shared::format_table::{Cell, Table};

use crate::Context;

fn dump_address_labels(c: &Context, rtnl: &Netlink) -> Result {
    let mut req = Message::new_addrlabel(rtnl, RTM_GETADDRLABEL, 0, libc::AF_INET6)
        .map_err(|e| log_error_errno!(e, "Could not allocate RTM_GETADDRLABEL message"))?;
    req.set_request_dump(true)?;
    let reply = rtnl.call_dump(&mut req, 0)?;

    let mut table = Table::new(&["label", "prefix/prefixlen"]);
    if c.full {
        table.set_width(0);
    }
    table.set_sort(&[0]);
    let label = table.header_cell(0);
    *label = label.clone().align_percent(100).ellipsize_percent(100);
    table.set_align_percent(1, 100);

    for m in reply {
        if let Err(e) = m.errno() {
            log_error_errno!(e, "Failed to get netlink message, ignoring");
            continue;
        }
        let label = match m.read_u32(IFAL_LABEL) {
            Ok(label) => label,
            Err(Errno::ENODATA) => 0,
            Err(e) => {
                log_error_errno!(e, "Could not read IFAL_LABEL, ignoring");
                continue;
            }
        };
        let Ok(prefix) = m.read_in_addr(IFAL_ADDRESS, libc::AF_INET6) else {
            continue;
        };
        let Ok(prefixlen) = m.addrlabel_get_prefixlen() else {
            continue;
        };
        table.add_many([
            Cell::uint(label),
            Cell::string(in_addr_prefix_to_string(prefix, prefixlen.into())),
        ]);
    }
    table.print_or_warn()
}

pub fn verb_list_address_labels(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let rtnl = Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to netlink"))?;
    dump_address_labels(c, &rtnl).map(|()| 0)
}
