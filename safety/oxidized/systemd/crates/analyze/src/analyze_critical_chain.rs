//! `src/analyze/analyze-critical-chain.c`

use std::cmp::Reverse;
use std::collections::HashMap;

use sd_basic::Result;
use sd_basic::ansi_color::{ansi_highlight_red, ansi_normal};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log_error_errno_field;
use sd_basic::special::SPECIAL_DEFAULT_TARGET;
use sd_basic::time::{USEC_PER_MSEC, Usec, format_timespan, timestamp_is_set};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_bus::Bus;

use sd_shared::pager::pager_open;

use crate::analyze::{Args, UNIT_INTERFACE, acquire_bus, bus_get_unit_property_strv, get_property};
use crate::analyze_time_data::{BootTimes, UnitTimes, acquire_boot_times, acquire_time_data};

struct Chain<'a> {
    bus: &'a Bus,
    boot: &'a BootTimes,
    unit_times: HashMap<&'a str, &'a UnitTimes>,
    fuzz: Usec,
}

fn msec(t: Usec) -> String {
    format_timespan(t, USEC_PER_MSEC)
}

impl Chain<'_> {
    /// A line of the tree. Each bit of `branches` says for a level above whether there is more to come in it.
    fn list_dependencies_print(
        &self,
        name: &str,
        level: u32,
        branches: u32,
        last: bool,
        times: Option<&UnitTimes>,
    ) {
        for i in (0..level).rev() {
            let more = branches & 1u32.wrapping_shl(i) != 0;
            print!(
                "{}",
                glyph(if more {
                    Glyph::TreeVertical
                } else {
                    Glyph::TreeSpace
                })
            );
        }
        print!(
            "{}",
            glyph(if last {
                Glyph::TreeRight
            } else {
                Glyph::TreeBranch
            })
        );

        let start = self.boot.userspace_time;
        match times.filter(|t| t.activating >= start) {
            Some(t) if timestamp_is_set(t.time) => println!(
                "{}{name} @{} +{}{}",
                ansi_highlight_red(),
                msec(t.activating - start),
                msec(t.time),
                ansi_normal()
            ),
            Some(t) => println!("{name} @{}", msec(t.activated.wrapping_sub(start))),
            None => println!("{name}"),
        }
    }

    fn list_dependencies_one(
        &self,
        name: &str,
        level: u32,
        units: &mut Vec<String>,
        branches: u32,
    ) -> Result {
        units.push(name.into());

        let mut deps =
            bus_get_unit_property_strv(self.bus, &unit_dbus_path_from_name(name), "After")?;
        deps.sort_by_key(|d| Reverse(self.unit_times.get(d.as_str()).map_or(0, |t| t.activated)));

        let in_range: Vec<&UnitTimes> = deps
            .iter()
            .filter_map(|d| self.unit_times.get(d.as_str()).copied())
            .filter(|t| t.activated > 0 && t.activated <= self.boot.finish_time)
            .collect();
        let service_longest = in_range.iter().map(|t| t.activated).max().unwrap_or(0);
        let to_print: Vec<&UnitTimes> = in_range
            .into_iter()
            .filter(|t| service_longest - t.activated <= self.fuzz)
            .collect();

        for (i, times) in to_print.iter().enumerate() {
            let last = i + 1 == to_print.len();
            self.list_dependencies_print(&times.name, level, branches, last, Some(times));

            let branches = branches << 1 | u32::from(!last);
            if units.contains(&times.name) {
                self.list_dependencies_print("...", level + 1, branches, true, None);
            } else {
                self.list_dependencies_one(&times.name, level + 1, units, branches)?;
            }
        }
        Ok(())
    }

    fn list_dependencies(&self, name: &str) -> Result {
        let path = unit_dbus_path_from_name(name);
        let id = get_property::<String>(self.bus, &path, UNIT_INTERFACE, "Id")
            .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get ID: {e}"))?;

        let start = self.boot.userspace_time;
        match self.unit_times.get(id.as_str()) {
            None => {}
            Some(t) if t.time > 0 => println!(
                "{}{id} +{}{}",
                ansi_highlight_red(),
                msec(t.time),
                ansi_normal()
            ),
            Some(t) if t.activated > start => println!("{id} @{}", msec(t.activated - start)),
            Some(_) => println!("{id}"),
        }
        self.list_dependencies_one(name, 0, &mut Vec::new(), 0)
    }
}

pub fn verb_critical_chain(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    let boot = acquire_boot_times(&bus, args, true)?;
    let times = acquire_time_data(&bus, &boot)?;
    if times.is_empty() {
        return Ok(0);
    }
    let chain = Chain {
        bus: &bus,
        boot: &boot,
        unit_times: times.iter().map(|u| (u.name.as_str(), u)).collect(),
        fuzz: args.fuzz,
    };

    pager_open(args.pager_flags);
    println!(
        "The time when unit became active or started is printed after the \"@\" character.\n\
         The time the unit took to start is printed after the \"+\" character.\n"
    );

    // What goes wrong with one of them was logged, and does not count.
    if argv.len() > 1 {
        for name in &argv[1..] {
            let _ = chain.list_dependencies(name);
        }
    } else {
        let _ = chain.list_dependencies(SPECIAL_DEFAULT_TARGET);
    }
    Ok(0)
}
