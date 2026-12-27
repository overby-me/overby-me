//! `src/analyze/analyze-dot.c`

use sd_basic::ansi_color::on_tty;
use sd_basic::glob_util::string_is_glob;
use sd_basic::strv::strv_fnmatch;
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::{Result, log_info, log_notice};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::{UnitInfo, bus_parse_unit_info};
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::log_error_synthetic;

use crate::analyze::{
    Args, DotMode, UNIT_INTERFACE, acquire_bus, bus_get_unit_property_strv, get_property,
};

struct Patterns {
    /// For both ends.
    any: Vec<String>,
    from: Vec<String>,
    to: Vec<String>,
}

fn graph_one_property(bus: &Bus, u: &UnitInfo, prop: &str, color: &str, p: &Patterns) -> Result {
    let match_patterns = strv_fnmatch(&p.any, &u.id);
    if !p.from.is_empty() && !match_patterns && !strv_fnmatch(&p.from, &u.id) {
        return Ok(());
    }

    for unit in bus_get_unit_property_strv(bus, &u.unit_path, prop)? {
        let match_patterns2 = strv_fnmatch(&p.any, &unit);
        if !p.to.is_empty() && !match_patterns2 && !strv_fnmatch(&p.to, &unit) {
            continue;
        }
        if !p.any.is_empty() && !match_patterns && !match_patterns2 {
            continue;
        }
        println!("\t\"{}\"->\"{unit}\" [color=\"{color}\"];", u.id);
    }
    Ok(())
}

fn graph_one(bus: &Bus, mode: DotMode, u: &UnitInfo, patterns: &Patterns) -> Result {
    if matches!(mode, DotMode::Order | DotMode::All) {
        graph_one_property(bus, u, "After", "green", patterns)?;
    }
    if matches!(mode, DotMode::Require | DotMode::All) {
        for (prop, color) in [
            ("Requires", "black"),
            ("Requisite", "darkblue"),
            ("BindsTo", "gold"),
            ("Wants", "grey66"),
            ("Conflicts", "red"),
        ] {
            graph_one_property(bus, u, prop, color, patterns)?;
        }
    }
    Ok(())
}

/// Adds the primary name of units that are given by another one.
fn expand_patterns(bus: &Bus, patterns: &[String]) -> Result<Vec<String>> {
    let mut expanded_patterns = Vec::new();
    for pattern in patterns {
        expanded_patterns.push(pattern.clone());
        if string_is_glob(pattern) {
            continue;
        }
        let path = unit_dbus_path_from_name(pattern);
        let unit_id = get_property::<String>(bus, &path, UNIT_INTERFACE, "Id")
            .map_err(|e| log_error_synthetic!(e.errno(), "Failed to get ID: {e}"))?;
        if *pattern != unit_id {
            expanded_patterns.push(unit_id);
        }
    }
    Ok(expanded_patterns)
}

pub fn verb_dot(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    let patterns = Patterns {
        any: expand_patterns(&bus, argv.get(1..).unwrap_or_default())?,
        from: expand_patterns(&bus, &args.dot_from_patterns)?,
        to: expand_patterns(&bus, &args.dot_to_patterns)?,
    };

    let reply = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "ListUnits", &())
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to list units: {e}"))?;
    reply
        .enter_container(b'a', Some("(ssssssouso)"))
        .map_err(bus_log_parse_error)?;

    println!("digraph systemd {{");
    while let Some(u) = bus_parse_unit_info(&reply).map_err(bus_log_parse_error)? {
        graph_one(&bus, args.dot, &u, &patterns)?;
    }
    println!("}}");

    log_info!(
        "   Color legend: black     = Requires\n                 \
                          dark blue = Requisite\n                 \
                          gold      = BindsTo\n                 \
                          dark grey = Wants\n                 \
                          red       = Conflicts\n                 \
                          green     = After\n"
    );
    if on_tty() && !args.quiet {
        log_notice!(
            "-- You probably want to process this output with graphviz' dot tool.\n\
             -- Try a shell pipeline like 'systemd-analyze dot | dot -Tsvg > systemd.svg'!\n"
        );
    }
    Ok(0)
}
