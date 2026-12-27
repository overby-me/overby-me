use sd_basic::Result;
use sd_basic::string_util::strna;
use sd_basic::strv::strv_fnmatch;
use sd_basic::terminal_util::columns;
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, MANDATORY, RELAX, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_call_and_log;
use sd_varlink::{Varlink, dispatch_table};

use crate::Context;
use crate::networkctl_dump_util::dump_list;
use crate::networkctl_util::{dump_json, varlink_connect_networkd};

const GET_LLDP_NEIGHBORS: &str = "io.systemd.Network.GetLLDPNeighbors";
const DISPATCH_FLAGS: DispatchFlags = DispatchFlags::LOG.union(DispatchFlags::ALLOW_EXTENSIONS);

#[derive(Default)]
struct InterfaceInfo {
    ifindex: i32,
    ifname: Option<String>,
    altnames: Vec<String>,
    neighbors: Value,
}

const INTERFACE_INFO_DISPATCH_TABLE: &[DispatchField<InterfaceInfo>] = dispatch_table! { InterfaceInfo;
    "InterfaceIndex",            _,                   json::dispatch_ifindex, ifindex,   MANDATORY | RELAX;
    "InterfaceName",             VariantType::String, json::dispatch_string,  ifname,    MANDATORY;
    "InterfaceAlternativeNames", VariantType::Array,  json::dispatch_strv,    altnames,  0;
    "Neighbors",                 VariantType::Array,  json::dispatch_variant, neighbors, 0;
};

#[derive(Default)]
struct LldpNeighborInfo {
    chassis_id: Option<String>,
    port_id: Option<String>,
    port_description: Option<String>,
    system_name: Option<String>,
    system_description: Option<String>,
    capabilities: u16,
    vlan_id: u16,
}

const LLDP_NEIGHBOR_DISPATCH_TABLE: &[DispatchField<LldpNeighborInfo>] = dispatch_table! { LldpNeighborInfo;
    "ChassisID",           VariantType::String, json::dispatch_string, chassis_id,         0;
    "PortID",              VariantType::String, json::dispatch_string, port_id,            0;
    "PortDescription",     VariantType::String, json::dispatch_string, port_description,   0;
    "SystemName",          VariantType::String, json::dispatch_string, system_name,        0;
    "SystemDescription",   VariantType::String, json::dispatch_string, system_description, 0;
    "EnabledCapabilities", _,                   json::dispatch_uint16, capabilities,       0;
    "VlanID",              _,                   json::dispatch_uint16, vlan_id,            0;
};

impl InterfaceInfo {
    fn parse(v: &Value) -> Result<Self> {
        let mut info = Self::default();
        json::dispatch(v, INTERFACE_INFO_DISPATCH_TABLE, DISPATCH_FLAGS, &mut info)?;
        Ok(info)
    }

    /// `interface_match_pattern()`
    fn matches(&self, patterns: &[String]) -> bool {
        patterns.is_empty()
            || self
                .ifname
                .as_deref()
                .is_some_and(|n| strv_fnmatch(patterns, n))
            || strv_fnmatch(patterns, &self.ifindex.to_string())
            || self.altnames.iter().any(|n| strv_fnmatch(patterns, n))
    }

    fn neighbors(&self) -> impl Iterator<Item = Result<LldpNeighborInfo>> {
        self.neighbors.as_array().into_iter().flatten().map(|v| {
            let mut info = LldpNeighborInfo::default();
            json::dispatch(v, LLDP_NEIGHBOR_DISPATCH_TABLE, DISPATCH_FLAGS, &mut info)?;
            Ok(info)
        })
    }
}

/// The interfaces in a reply.
fn interfaces(reply: &Value) -> impl Iterator<Item = &Value> {
    reply
        .get("Neighbors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

pub fn dump_lldp_neighbors(vl: &mut Varlink, table: &mut Table, ifindex: i32) -> Result {
    let reply = varlink_call_and_log(
        vl,
        GET_LLDP_NEIGHBORS,
        Builder::new().integer("InterfaceIndex", ifindex),
    )?;

    let in_parentheses = |s: Option<&str>| match s.unwrap_or("") {
        "" => String::new(),
        s => format!(" ({s})"),
    };
    let mut buf = Vec::new();
    for v in interfaces(&reply) {
        let info = InterfaceInfo::parse(v)?;
        if info.ifindex != ifindex {
            continue;
        }
        for neighbor in info.neighbors() {
            let neighbor = neighbor?;
            buf.push(format!(
                "{}{} on port {}{}",
                strna(neighbor.system_name.as_deref()),
                in_parentheses(neighbor.system_description.as_deref()),
                strna(neighbor.port_id.as_deref()),
                in_parentheses(neighbor.port_description.as_deref())
            ));
        }
    }
    dump_list(table, "Connected To", &buf);
    Ok(())
}

/// In the order of the bits.
const CAPABILITIES: [&str; 11] = [
    "o - Other",
    "p - Repeater",
    "b - Bridge",
    "w - WLAN Access Point",
    "r - Router",
    "t - Telephone",
    "d - DOCSIS cable device",
    "a - Station",
    "c - Customer VLAN",
    "s - Service VLAN",
    "m - Two-port MAC Relay (TPMR)",
];

fn lldp_capabilities_to_string(x: u16) -> String {
    CAPABILITIES
        .iter()
        .enumerate()
        .map(|(i, c)| if x & (1 << i) != 0 { &c[..1] } else { "." })
        .collect()
}

fn lldp_capabilities_legend(c: &Context, x: u16) {
    if x == 0 {
        return;
    }
    let cols = columns() as usize;
    println!("\nCapability Flags:");
    let mut w = 0;
    for (i, capability) in CAPABILITIES.iter().enumerate() {
        if x & (1 << i) == 0 && !c.all {
            continue;
        }
        let newline = w + capability.len() + (if w == 0 { 0 } else { 2 }) > cols;
        if newline {
            w = 0;
        }
        let s = format!(
            "{}{}{capability}",
            if newline { "\n" } else { "" },
            if w == 0 { "" } else { "; " }
        );
        w += s.len();
        print!("{s}");
    }
    println!();
}

fn dump_lldp_neighbors_json(c: &Context, reply: &Value, patterns: &[String]) -> Result {
    if patterns.is_empty() {
        return dump_json(reply, c);
    }

    let mut array = Vec::new();
    for v in interfaces(reply) {
        if InterfaceInfo::parse(v)?.matches(patterns) {
            array.push(v.clone());
        }
    }
    dump_json(&Builder::new().pair("Neighbors", array).build(), c)
}

pub fn verb_link_lldp_status(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let patterns = &args[1..];
    let mut vl = varlink_connect_networkd()?;
    let reply = varlink_call_and_log(&mut vl, GET_LLDP_NEIGHBORS, Value::Null)?;

    if c.json_format_flags.enabled() {
        return dump_lldp_neighbors_json(c, &reply, patterns).map(|()| 0);
    }

    c.pager_open();

    let mut table = Table::new(&[
        "index",
        "link",
        "system-name",
        "system-description",
        "chassis-id",
        "port-id",
        "port-description",
        "caps",
    ]);
    if c.full {
        table.set_width(0);
    }
    table.set_header(c.legend);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_sort(&[0, 2]);
    table.hide_column_from_display(&[0]);
    // Make the capabilities not truncated
    let caps = table.header_cell(7);
    *caps = caps.clone().minimum_width(CAPABILITIES.len());

    let mut all = 0;
    let mut n = 0;
    for v in interfaces(&reply) {
        let info = InterfaceInfo::parse(v)?;
        if !info.matches(patterns) {
            continue;
        }
        for neighbor in info.neighbors() {
            let neighbor = neighbor?;
            all |= neighbor.capabilities;
            table.add_many([
                Cell::int(info.ifindex),
                Cell::opt_string(info.ifname.as_deref()),
                Cell::opt_string(neighbor.system_name),
                Cell::opt_string(neighbor.system_description),
                Cell::opt_string(neighbor.chassis_id),
                Cell::opt_string(neighbor.port_id),
                Cell::opt_string(neighbor.port_description),
                Cell::string(lldp_capabilities_to_string(neighbor.capabilities)),
            ]);
            n += 1;
        }
    }
    table.print_or_warn()?;

    if c.legend {
        lldp_capabilities_legend(c, all);
        println!("\n{n} neighbor(s) listed.");
    }
    Ok(0)
}
