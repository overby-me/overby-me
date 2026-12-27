use libsystemd_network::sd_network::{
    sd_network_get_dns, sd_network_get_ntp, sd_network_get_online_state,
    sd_network_get_operational_state, sd_network_get_route_domains, sd_network_get_search_domains,
};
use sd_basic::fs_util::get_files_in_directory;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::string_util::strna;
use sd_basic::{Errno, Result, log_error_errno};
use sd_hwdb::Hwdb;
use sd_netlink::Netlink;
use sd_shared::format_table::{Cell, Table};

use crate::Context;
use crate::networkctl_dump_util::{dump_addresses, dump_gateways, dump_list};
use crate::networkctl_journal::show_logs;
use crate::networkctl_util::{online_state_to_color, operational_state_to_color};

/// The numbers of all links that networkd knows, None if there are none.
fn get_netifs() -> Result<Option<String>> {
    let mut netifs = match get_files_in_directory("/run/systemd/netif/links/") {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to list network interfaces"))?,
    };
    netifs.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    Ok((!netifs.is_empty()).then(|| netifs.join(", ")))
}

pub fn system_status(c: &Context, rtnl: &Netlink, hwdb: Option<&mut Hwdb>) -> Result {
    let operational_state = sd_network_get_operational_state().ok();
    let operational_state = operational_state.as_deref();
    let color = operational_state_to_color(None, operational_state);
    let online_state = sd_network_get_online_state().ok();
    let online_color = online_state_to_color(online_state.as_deref());

    let mut table = Table::new_vertical();
    if c.full {
        table.set_width(0);
    }

    let netifs = get_netifs()?;

    table.add_many([
        Cell::field("State"),
        Cell::string(strna(operational_state)).color(color.on),
        Cell::field("Online state"),
        Cell::string(online_state.as_deref().unwrap_or("unknown")).color(online_color.on),
    ]);
    dump_addresses(rtnl, None, &mut table, 0)?;
    dump_gateways(rtnl, hwdb, &mut table, 0)?;
    for (key, l) in [
        ("DNS", sd_network_get_dns()),
        ("Search Domains", sd_network_get_search_domains()),
        ("Route Domains", sd_network_get_route_domains()),
        ("NTP", sd_network_get_ntp()),
    ] {
        dump_list(&mut table, key, &l.unwrap_or_default());
    }

    println!(
        "{}{}{} Interfaces: {}",
        color.on,
        glyph(Glyph::BlackCircle),
        color.off,
        strna(netifs.as_deref())
    );
    table.print_or_warn()?;
    show_logs(c, None)
}
