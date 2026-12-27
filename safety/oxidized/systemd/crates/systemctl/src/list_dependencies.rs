//! `src/systemctl/systemctl-list-dependencies.c`

use std::cmp::Ordering;

use sd_basic::ansi_color::{ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::special::SPECIAL_DEFAULT_TARGET;
use sd_basic::string_util::{ascii_strcasecmp, ellipsize};
use sd_basic::strv::{strv_contains, strv_overlap, strv_remove};
use sd_basic::terminal_util::columns;
use sd_basic::unit_def::{UnitActiveState, UnitType, unit_active_state_to_glyph};
use sd_basic::unit_name::unit_name_to_type;
use sd_basic::{Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_unit_util::unit_load_state;

use crate::systemctl::Context;
use crate::util::*;

/// `branches` has a bit for every level above that has something below this one.
fn list_dependencies_print(
    c: &Context,
    name: &str,
    state: Option<UnitActiveState>,
    level: u32,
    branches: u32,
    last: bool,
) {
    let max_len = columns().max(20) as usize;

    match state.filter(|_| !c.plain) {
        None => print!("  "),
        Some(state) => {
            let on = match state {
                UnitActiveState::Active
                | UnitActiveState::Reloading
                | UnitActiveState::Refreshing
                | UnitActiveState::Activating => ansi_highlight_green(),
                UnitActiveState::Inactive | UnitActiveState::Deactivating => ansi_normal(),
                _ => ansi_highlight_red(),
            };
            print!(
                "{on}{}{} ",
                glyph(unit_active_state_to_glyph(state)),
                ansi_normal()
            );
        }
    }

    let mut len = 0;
    if !c.plain {
        for i in (0..=level).rev() {
            len += 2;
            if len > max_len - 3 && !c.full {
                println!("{}...", if max_len % 2 == 1 { "" } else { " " });
                return;
            }
            print!(
                "{}",
                glyph(match i.checked_sub(1) {
                    Some(i) if branches & 1u32.checked_shl(i).unwrap_or(0) != 0 =>
                        Glyph::TreeVertical,
                    Some(_) => Glyph::TreeSpace,
                    None if last => Glyph::TreeRight,
                    None => Glyph::TreeBranch,
                })
            );
        }
    }

    if c.full {
        println!("{name}");
    } else {
        println!(
            "{}",
            ellipsize(name, max_len - len, 100)
                .as_deref()
                .unwrap_or(name)
        );
    }
}

/// Targets come last.
fn list_dependencies_compare(a: &str, b: &str) -> Ordering {
    let is_target = |n| unit_name_to_type(n) == Some(UnitType::Target);
    is_target(a)
        .cmp(&is_target(b))
        .then_with(|| ascii_strcasecmp(a, b))
}

/// `units` are those above in the tree, or with --plain all that were listed.
fn list_dependencies_one(
    c: &Context,
    bus: &Bus,
    name: &str,
    level: u32,
    units: &mut Vec<String>,
    branches: u32,
) -> Result {
    units.push(name.into());
    let mut deps = unit_get_dependencies(c, bus, name)?;
    deps.sort_by(|a, b| list_dependencies_compare(a, b));

    let mut circular = false;
    for (i, dep) in deps.iter().enumerate() {
        let is_last = i + 1 == deps.len();
        if strv_contains(units, dep) {
            circular = true;
            continue;
        }
        if !c.types.is_empty() && !strv_contains(&c.types, unit_type_suffix(dep)) {
            continue;
        }

        let active_state = get_state_one_unit(bus, dep)?;
        if !c.states.is_empty() {
            let load_state = unit_load_state(bus, dep)?;
            let sub_state = get_sub_state_one_unit(bus, dep)?;
            if !strv_overlap(&c.states, &[active_state.as_str(), &load_state, &sub_state]) {
                continue;
            }
        }

        list_dependencies_print(
            c,
            dep,
            Some(active_state),
            level,
            branches,
            is_last && !circular,
        );
        if c.all || unit_name_to_type(dep) == Some(UnitType::Target) {
            list_dependencies_one(
                c,
                bus,
                dep,
                level + 1,
                units,
                (branches << 1) | u32::from(!is_last),
            )?;
        }
    }

    if circular && !c.plain {
        list_dependencies_print(c, "...", None, level, branches, true);
    }
    if !c.plain {
        strv_remove(units, name);
    }
    Ok(())
}

pub fn verb_list_dependencies(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    // There is no tree if some of the units are left out.
    c.plain |= !c.types.is_empty() || !c.states.is_empty();

    let bus = c.acquire_bus(BusFocus::Manager)?;
    let units = if args.len() > 1 {
        expand_unit_names(c, &bus, &args[1..], None)
            .map_err(|e| log_error_errno!(e, "Failed to expand names"))?
            .0
    } else {
        vec![SPECIAL_DEFAULT_TARGET.into()]
    };

    c.pager_open();

    let mut done = vec![];
    for (i, u) in units.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("{u}");
        list_dependencies_one(c, &bus, u, 0, &mut done, 0)?;
    }
    Ok(0)
}
