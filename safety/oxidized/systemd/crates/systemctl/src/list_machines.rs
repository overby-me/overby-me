//! `src/systemctl/systemctl-list-machines.c`

use sd_basic::ansi_color::{ansi_highlight_red, ansi_highlight_yellow};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::sd_login::{sd_get_machine_names, sd_machine_get_class};
use sd_basic::string_util::{ascii_strcasecmp, strna};
use sd_basic::strv::strv_fnmatch_or_empty;
use sd_basic::time::Usec;
use sd_basic::{Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_shared::format_table::{Cell, Table, TableErsatz};

use crate::systemctl::Context;
use crate::util::{BusFocus, SYSTEMD1, output_table};

#[derive(Default)]
pub struct MachineInfo {
    pub is_host: bool,
    pub name: String,
    pub version: Option<String>,
    pub tainted: Option<String>,
    pub timestamp: Usec,
    pub n_names: u32,
    pub n_failed_units: u32,
    pub n_jobs: u32,
    pub control_group: Option<String>,
    pub state: Option<String>,
}

pub static MACHINE_INFO_PROPERTY_MAP: &[BusPropertiesMap<MachineInfo>] = &[
    bus_property!("Version", "s", version),
    bus_property!("Tainted", "s", tainted),
    bus_property!("UserspaceTimestamp", "t", timestamp),
    bus_property!("NNames", "u", n_names),
    bus_property!("NFailedUnits", "u", n_failed_units),
    bus_property!("NJobs", "u", n_jobs),
    bus_property!("ControlGroup", "s", control_group),
    bus_property!("SystemState", "s", state),
];

fn get_machine_properties(bus: &Bus, mi: &mut MachineInfo) {
    let _ = bus_map_all_properties(
        bus,
        SYSTEMD1,
        "/org/freedesktop/systemd1",
        MACHINE_INFO_PROPERTY_MAP,
        mi,
    );
}

fn get_machine_list(bus: &Bus, patterns: &[String]) -> Result<Vec<MachineInfo>> {
    let show = |name: &str| strv_fnmatch_or_empty(patterns, name, libc::FNM_NOESCAPE);
    let mut machine_infos = vec![];

    let hn = gethostname_malloc();
    if show(&hn) {
        let mut mi = MachineInfo {
            is_host: true,
            name: hn,
            ..Default::default()
        };
        get_machine_properties(bus, &mut mi);
        machine_infos.push(mi);
    }

    for name in
        sd_get_machine_names().map_err(|e| log_error_errno!(e, "Failed to get machine list"))?
    {
        if !show(&name) || sd_machine_get_class(&name).as_deref() != Ok("container") {
            continue;
        }
        let mut mi = MachineInfo {
            name,
            ..Default::default()
        };
        if let Ok(container) = Bus::open_system_machine(&mi.name) {
            get_machine_properties(&container, &mut mi);
            container.flush_close();
        }
        machine_infos.push(mi);
    }
    Ok(machine_infos)
}

fn output_machines_list(c: &Context, machine_infos: &[MachineInfo]) -> Result {
    let mut table = Table::new(&["", "name", "state", "failed", "jobs"]);
    table.set_header(c.show_legend());
    if c.plain {
        table.hide_column_from_display(&[0]);
    }
    if c.full {
        table.set_width(0);
    }
    table.set_ersatz_string(TableErsatz::Dash);

    for m in machine_infos {
        let state = m.state.as_deref();
        let on_state = match state {
            Some("degraded") => ansi_highlight_red(),
            Some("running") => "",
            _ => ansi_highlight_yellow(),
        };
        let circle = state != Some("running");
        let on_failed = if m.n_failed_units > 0 {
            ansi_highlight_red()
        } else {
            ""
        };
        table.add_many([
            Cell::string(if circle {
                glyph(Glyph::BlackCircle)
            } else {
                " "
            })
            .color(on_state),
            Cell::string(if m.is_host {
                format!("{} (host)", m.name)
            } else {
                m.name.clone()
            }),
            Cell::string(strna(state)).color(on_state),
            Cell::uint(m.n_failed_units).color(on_failed),
            Cell::uint(m.n_jobs),
        ]);
    }
    output_table(c, &mut table)?;

    if c.show_legend() {
        println!();
        if machine_infos.iter().any(|m| m.state.is_none()) && !nix::unistd::geteuid().is_root() {
            println!("Notice: some information only available to privileged users was not shown.");
        }
        println!("{} machines listed.", machine_infos.len());
    }
    Ok(())
}

pub fn verb_list_machines(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    let mut machine_infos = get_machine_list(&bus, args.get(1..).unwrap_or_default())?;

    c.pager_open();

    // The host comes first.
    machine_infos.sort_by(|a, b| {
        b.is_host
            .cmp(&a.is_host)
            .then_with(|| ascii_strcasecmp(&a.name, &b.name))
    });
    output_machines_list(c, &machine_infos)?;
    Ok(0)
}
