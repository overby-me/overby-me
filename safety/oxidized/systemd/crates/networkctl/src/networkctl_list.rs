use libsystemd_network::sd_network::{
    sd_network_link_get_operational_state, sd_network_link_get_setup_state,
};
use sd_basic::{Result, log_error_errno};
use sd_net_shared::netif_util::net_get_type_string;
use sd_netlink::Netlink;
use sd_shared::format_table::{Cell, Table, TableErsatz};

use crate::Context;
use crate::networkctl_description::dump_description;
use crate::networkctl_link_info::acquire_link_info;
use crate::networkctl_util::{operational_state_to_color, setup_state_to_color};

pub fn verb_list_links(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if dump_description(c, args)? {
        return Ok(0);
    }

    let rtnl = Netlink::open().map_err(|e| log_error_errno!(e, "Failed to connect to netlink"))?;
    let links = acquire_link_info(None, &rtnl, &args[1..])?;

    c.pager_open();

    let mut table = Table::new(&["idx", "link", "type", "operational", "setup"]);
    if c.full {
        table.set_width(0);
    }
    table.set_header(c.legend);
    table.set_ersatz_string(TableErsatz::Dash);
    let idx = table.header_cell(0);
    *idx = idx
        .clone()
        .minimum_width(3)
        .weight(0)
        .ellipsize_percent(100)
        .align_percent(100);
    let name = table.header_cell(1);
    *name = name.clone().ellipsize_percent(100);

    for link in &links {
        let operational_state = sd_network_link_get_operational_state(link.ifindex).ok();
        let color = operational_state_to_color(Some(&link.name), operational_state.as_deref());
        let setup_state = sd_network_link_get_setup_state(link.ifindex).ok();
        let setup_color = setup_state_to_color(setup_state.as_deref());
        table.add_many([
            Cell::int(link.ifindex),
            Cell::string(&link.name),
            Cell::opt_string(net_get_type_string(link.sd_device.as_ref(), link.iftype)),
            Cell::opt_string(operational_state).color(color.on),
            Cell::string(setup_state.as_deref().unwrap_or("unmanaged")).color(setup_color.on),
        ]);
    }
    table.print_or_warn()?;

    if c.legend {
        println!("\n{} links listed.", links.len());
    }
    Ok(0)
}
