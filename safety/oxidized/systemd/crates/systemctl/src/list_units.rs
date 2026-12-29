//! `src/systemctl/systemctl-list-units.c`

use std::cmp::Ordering;

use sd_basic::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::path_util::{path_compare, path_is_absolute};
use sd_basic::sd_login::sd_get_machine_names;
use sd_basic::strv::strv_contains;
use sd_basic::time::{DualTimestamp, Usec, timestamp_is_set};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::unit_name::unit_name_from_path;
use sd_basic::{Result, log_error_errno, log_error_errno_field, log_warning_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_unit_util::{UnitInfo, strcasecmp_ptr, unit_info_compare};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};

use crate::systemctl::Context;
use crate::util::*;

/// With --recursive also those of the containers.
fn get_unit_list_recursive(c: &Context, bus: &Bus, patterns: &[String]) -> Result<Vec<UnitInfo>> {
    let mut unit_infos = get_unit_list(c, bus, None, patterns)?;
    if c.recursive {
        for i in sd_get_machine_names()
            .map_err(|e| log_error_errno!(e, "Failed to get machine names"))?
        {
            let container = match Bus::open_system_machine(&i) {
                Ok(container) => container,
                Err(e) => {
                    log_warning_errno!(e, "Failed to connect to container {i}, ignoring");
                    continue;
                }
            };
            unit_infos.extend(get_unit_list(c, &container, Some(&i), patterns)?);
            container.flush_close();
        }
    }
    Ok(unit_infos)
}

fn output_legend(c: &Context, type_: &str, n_items: usize) {
    if !c.show_legend() {
        return;
    }
    let on = if n_items > 0 {
        ansi_highlight()
    } else {
        ansi_highlight_red()
    };
    println!("\n{on}{n_items} {type_}s listed.{}", ansi_normal());
    if !c.all {
        println!("Pass --all to see loaded but inactive {type_}s, too.");
    }
}

/// Usually it is a single unit, but nothing says that it has to be.
fn cell_triggered(triggered: &[String]) -> Cell {
    match triggered {
        [] => Cell::empty(),
        [t] => Cell::string(t),
        l => Cell::strv(l.iter().cloned()),
    }
}

fn format_unit_id(u: &UnitInfo) -> String {
    match &u.machine {
        Some(machine) => format!("{machine}:{}", u.id),
        None => u.id.clone(),
    }
}

fn new_table(c: &Context, headers: &[&str]) -> Table {
    let mut table = Table::new(headers);
    table.set_header(c.show_legend());
    if c.full {
        table.set_width(0);
    }
    table.set_ersatz_string(TableErsatz::Dash);
    table
}

fn output_units_list(c: &Context, unit_infos: &[UnitInfo]) -> Result {
    let mut table = new_table(
        c,
        &["", "unit", "load", "active", "sub", "job", "description"],
    );
    if c.plain {
        table.hide_column_from_display(&[0]);
    }

    let mut job_count = 0;
    for (i, u) in unit_infos.iter().enumerate() {
        let underline = unit_infos
            .get(i + 1)
            .is_some_and(|n| unit_type_suffix(&u.id) != unit_type_suffix(&n.id));

        let (mut on_loaded, mut on_active, mut on_sub, mut on_circle) = ("", "", "", "");
        match u.load_state.as_str() {
            "not-found" => {
                on_loaded = ansi_highlight_yellow();
                on_circle = ansi_highlight_yellow();
            }
            "bad-setting" | "error" | "masked" => {
                on_loaded = ansi_highlight_red();
                on_circle = ansi_highlight_yellow();
            }
            _ => {}
        }
        let mut circle = matches!(
            u.load_state.as_str(),
            "not-found" | "bad-setting" | "error" | "masked"
        );

        match u.active_state.as_str() {
            // More important than what the load state says.
            "failed" => {
                (on_active, on_sub, on_circle) = (
                    ansi_highlight_red(),
                    ansi_highlight_red(),
                    ansi_highlight_red(),
                );
                circle = true;
            }
            "reloading" | "activating" | "maintenance" | "refreshing" | "deactivating" => {
                (on_active, on_sub) = (ansi_highlight(), ansi_highlight());
                if !circle {
                    on_circle = ansi_highlight();
                    circle = true;
                }
            }
            "inactive" => (on_active, on_sub) = (ansi_grey(), ansi_grey()),
            _ => {}
        }
        // Services without a process deserve less attention.
        if on_sub.is_empty() && u.id.ends_with(".service") && u.sub_state == "exited" {
            on_sub = ansi_grey();
        }
        circle &= !c.plain;

        let add = |text: &str, color: &'static str| {
            let cell = Cell::string(text).color(color);
            if underline {
                cell.both_underlines()
            } else {
                cell
            }
        };
        table.add_many([
            add(
                if circle {
                    glyph(Glyph::BlackCircle)
                } else {
                    " "
                },
                on_circle,
            ),
            add(&format_unit_id(u), on_active),
            add(&u.load_state, on_loaded),
            add(&u.active_state, on_active),
            add(&u.sub_state, on_sub),
            add(if u.job_id != 0 { &u.job_type } else { "" }, ""),
            add(&u.description, ""),
        ]);
        if u.job_id != 0 {
            job_count += 1;
        }
    }

    if job_count == 0 {
        table.hide_column_from_display(&[5]);
    }
    output_table(c, &mut table)?;

    if !c.show_legend() {
        return Ok(());
    }
    let records = unit_infos.len();
    let (grey, off) = (ansi_grey(), ansi_normal());
    if records > 0 {
        let arrow = glyph(Glyph::ArrowRight);
        println!(
            "\n\
             {grey}Legend: LOAD   {arrow} Reflects whether the unit definition was properly loaded.{off}\n\
             {grey}        ACTIVE {arrow} The high-level unit activation state, i.e. generalization of SUB.{off}\n\
             {grey}        SUB    {arrow} The low-level unit activation state, values depend on unit type.{off}"
        );
        if job_count > 0 {
            println!("{grey}        JOB    {arrow} Pending job for the unit.{off}");
        }
    }
    println!();

    let on = if records > 0 {
        ansi_highlight()
    } else {
        ansi_highlight_red()
    };
    let hint =
        format!("{grey}To show all installed unit files use 'systemctl list-unit-files'.{off}");
    if c.all || strv_contains(&c.states, "inactive") {
        println!("{on}{records} loaded units listed.{off}\n{hint}");
    } else if c.states.is_empty() {
        println!(
            "{on}{records} loaded units listed.{off} \
             {grey}Pass --all to see loaded but inactive units, too.{off}\n{hint}"
        );
    } else {
        println!("{records} loaded units listed.");
    }
    Ok(())
}

pub fn verb_list_units(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let patterns = args.get(1..).unwrap_or_default();
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.pager_open();

    let mut unit_infos = if c.with_dependencies {
        get_unit_list_recursive(c, &bus, &append_unit_dependencies(c, &bus, patterns))?
    } else {
        get_unit_list_recursive(c, &bus, patterns)?
    };
    unit_infos.sort_by(unit_info_compare);
    output_units_list(c, &unit_infos)?;
    Ok(0)
}

/// The units of the type that the verb is about.
fn get_units_of_type(
    c: &mut Context,
    args: &[String],
    suffix: &str,
) -> Result<(Bus, Vec<UnitInfo>)> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.pager_open();

    let patterns = args.get(1..).unwrap_or_default();
    let (names, _) = expand_unit_names(c, &bus, patterns, Some(suffix))?;
    // If no unit matched the patterns, an empty list would mean all of them.
    let mut unit_infos = if patterns.is_empty() || !names.is_empty() {
        get_unit_list_recursive(c, &bus, &names)?
    } else {
        vec![]
    };
    unit_infos.retain(|u| u.id.ends_with(suffix));
    Ok((bus, unit_infos))
}

fn get_triggered_units(bus: &Bus, path: &str) -> Result<Vec<String>> {
    get_property(bus, path, UNIT_INTERFACE, "Triggers")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to determine triggers: {e}"))
}

struct SocketInfo<'a> {
    unit: &'a UnitInfo,
    type_: String,
    /// Or another kind of address.
    path: String,
    triggered: Vec<String>,
}

fn socket_info_compare(a: &SocketInfo, b: &SocketInfo) -> Ordering {
    let absolute = path_is_absolute(&a.path);
    strcasecmp_ptr(a.unit.machine.as_deref(), b.unit.machine.as_deref())
        .then_with(|| absolute.cmp(&path_is_absolute(&b.path)))
        .then_with(|| {
            if absolute {
                path_compare(&a.path, &b.path)
            } else {
                a.path.cmp(&b.path)
            }
        })
        .then_with(|| a.type_.cmp(&b.type_))
}

pub fn verb_list_sockets(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let (bus, unit_infos) = get_units_of_type(c, args, ".socket")?;

    let mut sockets = vec![];
    for unit in &unit_infos {
        let triggered = get_triggered_units(&bus, &unit.unit_path)?;
        let listen: Vec<(String, String)> = get_property(
            &bus,
            &unit.unit_path,
            "org.freedesktop.systemd1.Socket",
            "Listen",
        )
        .map_err(|e| {
            log_error_errno_field!(e.errno(), "Failed to get list of listening sockets: {e}")
        })?;
        for (type_, path) in listen {
            sockets.push(SocketInfo {
                unit,
                type_,
                path,
                triggered: triggered.clone(),
            });
        }
    }
    sockets.sort_by(socket_info_compare);

    let mut table = new_table(c, &["listen", "type", "unit", "activates"]);
    if !c.show_types {
        table.set_display(&[0, 2, 3]);
    }
    for s in &sockets {
        table.add_many([
            Cell::string(&s.path),
            Cell::string(&s.type_),
            Cell::string(format_unit_id(s.unit)),
            cell_triggered(&s.triggered),
        ]);
    }
    // Upstream does not care whether this works.
    if output_table(c, &mut table).is_ok() {
        output_legend(c, "socket", sockets.len());
    }
    Ok(0)
}

struct TimerInfo<'a> {
    unit: &'a UnitInfo,
    next_elapse: Usec,
    last_trigger: DualTimestamp,
    triggered: Vec<String>,
}

fn get_timer_timestamps(
    bus: &Bus,
    path: &str,
    monotonic: &str,
    realtime: &str,
    what: &str,
) -> Result<DualTimestamp> {
    let get = |member| {
        get_property(bus, path, "org.freedesktop.systemd1.Timer", member)
            .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get {what} time: {e}"))
    };
    Ok(DualTimestamp {
        monotonic: get(monotonic)?,
        realtime: get(realtime)?,
    })
}

/// When a timer elapses next, on the wall clock.
pub fn calc_next_elapse(nw: &DualTimestamp, next: &DualTimestamp) -> Usec {
    if !timestamp_is_set(next.monotonic) {
        return next.realtime;
    }
    let converted = if next.monotonic > nw.monotonic {
        nw.realtime.wrapping_add(next.monotonic - nw.monotonic)
    } else {
        nw.realtime.wrapping_sub(nw.monotonic - next.monotonic)
    };
    if timestamp_is_set(next.realtime) {
        converted.min(next.realtime)
    } else {
        converted
    }
}

fn timer_info_compare(a: &TimerInfo, b: &TimerInfo) -> Ordering {
    strcasecmp_ptr(a.unit.machine.as_deref(), b.unit.machine.as_deref())
        .then_with(|| a.next_elapse.cmp(&b.next_elapse))
        .then_with(|| a.unit.id.cmp(&b.unit.id))
}

pub fn verb_list_timers(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let (bus, unit_infos) = get_units_of_type(c, args, ".timer")?;

    let nw = DualTimestamp::now();
    let mut timers = vec![];
    for unit in &unit_infos {
        let path = &unit.unit_path;
        let triggered = get_triggered_units(&bus, path)?;
        let next = get_timer_timestamps(
            &bus,
            path,
            "NextElapseUSecMonotonic",
            "NextElapseUSecRealtime",
            "next elapse",
        )?;
        let last_trigger = get_timer_timestamps(
            &bus,
            path,
            "LastTriggerUSecMonotonic",
            "LastTriggerUSec",
            "last trigger",
        )?;
        timers.push(TimerInfo {
            unit,
            next_elapse: calc_next_elapse(&nw, &next),
            last_trigger,
            triggered,
        });
    }
    timers.sort_by(timer_info_compare);

    let mut table = new_table(c, &["next", "left", "last", "passed", "unit", "activates"]);
    table.set_align_percent(1, 100);
    table.set_align_percent(3, 100);
    for t in &timers {
        table.add_many([
            Cell::new(CellData::Timestamp(t.next_elapse)),
            Cell::new(CellData::TimestampLeft(t.next_elapse)),
            Cell::new(CellData::Timestamp(t.last_trigger.realtime)),
            Cell::new(CellData::TimestampRelativeMonotonic(
                t.last_trigger.monotonic,
            )),
            Cell::string(format_unit_id(t.unit)),
            cell_triggered(&t.triggered),
        ]);
    }
    if output_table(c, &mut table).is_ok() {
        output_legend(c, "timer", timers.len());
    }
    Ok(0)
}

struct AutomountInfo<'a> {
    unit: &'a UnitInfo,
    what: String,
    where_: String,
    timeout_idle_usec: Usec,
    mounted: bool,
}

fn automount_info_new<'a>(bus: &Bus, unit: &'a UnitInfo) -> Result<AutomountInfo<'a>> {
    const INTERFACE: &str = "org.freedesktop.systemd1.Automount";
    let where_: String = get_property(bus, &unit.unit_path, INTERFACE, "Where")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get automount target: {e}"))?;
    let timeout_idle_usec = get_property(bus, &unit.unit_path, INTERFACE, "TimeoutIdleUSec")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get idle timeout: {e}"))?;

    let mount = unit_name_from_path(&where_, ".mount")
        .map_err(|e| log_error_errno!(e, "Failed to generate unit name from path"))?;
    let mount_path = unit_dbus_path_from_name(&mount);
    let what = get_property(bus, &mount_path, "org.freedesktop.systemd1.Mount", "What")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get mount source: {e}"))?;
    let state: String = get_property(bus, &mount_path, UNIT_INTERFACE, "ActiveState")
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get mount state: {e}"))?;

    Ok(AutomountInfo {
        unit,
        what,
        where_,
        timeout_idle_usec,
        mounted: state == "active",
    })
}

pub fn verb_list_automounts(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let (bus, unit_infos) = get_units_of_type(c, args, ".automount")?;
    // As upstream: patterns are checked, but then lead to an empty list.
    let unit_infos = if args.len() > 1 { &[][..] } else { &unit_infos };

    let mut automounts = unit_infos
        .iter()
        .map(|u| automount_info_new(&bus, u))
        .collect::<Result<Vec<_>>>()?;
    automounts.sort_by(|a, b| {
        strcasecmp_ptr(a.unit.machine.as_deref(), b.unit.machine.as_deref())
            .then_with(|| path_compare(&a.where_, &b.where_))
    });

    let mut table = new_table(c, &["what", "where", "mounted", "idle timeout", "unit"]);
    for i in &automounts {
        table.add_many([
            Cell::string(&i.what),
            Cell::string(&i.where_),
            Cell::boolean(i.mounted),
            if timestamp_is_set(i.timeout_idle_usec) {
                Cell::new(CellData::TimespanMsec(i.timeout_idle_usec))
            } else {
                Cell::empty()
            },
            Cell::string(format_unit_id(i.unit)),
        ]);
    }
    if output_table(c, &mut table).is_ok() {
        output_legend(c, "automount", automounts.len());
    }
    Ok(0)
}

struct PathInfo<'a> {
    unit: &'a UnitInfo,
    path: String,
    condition: String,
    triggered: Vec<String>,
}

fn path_info_compare(a: &PathInfo, b: &PathInfo) -> Ordering {
    strcasecmp_ptr(a.unit.machine.as_deref(), b.unit.machine.as_deref())
        .then_with(|| path_compare(&a.path, &b.path))
        .then_with(|| a.condition.cmp(&b.condition))
        .then_with(|| strcasecmp_ptr(Some(&a.unit.id), Some(&b.unit.id)))
}

pub fn verb_list_paths(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let (bus, unit_infos) = get_units_of_type(c, args, ".path")?;

    let mut paths = vec![];
    for unit in &unit_infos {
        let triggered = get_triggered_units(&bus, &unit.unit_path)?;
        let list: Vec<(String, String)> = get_property(
            &bus,
            &unit.unit_path,
            "org.freedesktop.systemd1.Path",
            "Paths",
        )
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get paths: {e}"))?;
        for (condition, path) in list {
            paths.push(PathInfo {
                unit,
                path,
                condition,
                triggered: triggered.clone(),
            });
        }
    }
    paths.sort_by(path_info_compare);

    let mut table = new_table(c, &["path", "condition", "unit", "activates"]);
    for p in &paths {
        table.add_many([
            Cell::string(&p.path),
            Cell::string(&p.condition),
            Cell::string(format_unit_id(p.unit)),
            cell_triggered(&p.triggered),
        ]);
    }
    if output_table(c, &mut table).is_ok() {
        output_legend(c, "path", paths.len());
    }
    Ok(0)
}
