//! `src/systemctl/systemctl-list-unit-files.c`

use std::cmp::Ordering;

use sd_basic::ansi_color::*;
use sd_basic::install::{
    PresetAction, UnitFilePresets, UnitFileState, unit_file_get_list, unit_file_query_preset,
};
use sd_basic::path_util::path_extract_filename;
use sd_basic::string_util::ascii_strcasecmp;
use sd_basic::strv::{strv_contains, strv_fnmatch_or_empty};
use sd_basic::{
    Errno, Result, log_debug_errno, log_debug_errno_field, log_error_errno, log_error_errno_field,
};
use sd_bus::names::SD_BUS_ERROR_UNKNOWN_METHOD;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_util::{bus_log_create_error, bus_log_parse_error};
use sd_shared::ansi_color::ansi_grey_underline;
use sd_shared::format_table::{Cell, Table, TableErsatz};

use crate::systemctl::Context;
use crate::util::*;

struct UnitFile {
    path: String,
    /// `None` if the manager told a state we do not know.
    state: Option<UnitFileState>,
}

fn compare_unit_file_list(a: &UnitFile, b: &UnitFile) -> Ordering {
    fn suffix(u: &UnitFile) -> Option<&str> {
        u.path.rfind('.').map(|i| &u.path[i..])
    }
    let by_type = suffix(a)
        .zip(suffix(b))
        .map_or(Ordering::Equal, |(a, b)| ascii_strcasecmp(a, b));
    by_type.then_with(|| {
        match (
            path_extract_filename(&a.path),
            path_extract_filename(&b.path),
        ) {
            (Ok(a), Ok(b)) => ascii_strcasecmp(&a, &b),
            (a, b) => a.is_ok().cmp(&b.is_ok()),
        }
    })
}

fn output_show_unit_file(
    c: &Context,
    u: &UnitFile,
    states: &[String],
    patterns: &[String],
) -> bool {
    let id = match path_extract_filename(&u.path) {
        Ok(id) => id,
        Err(e) => {
            log_debug_errno!(e, "Failed to extract unit name from path {}", u.path);
            return false;
        }
    };
    if !strv_fnmatch_or_empty(patterns, &id, libc::FNM_NOESCAPE) {
        return false;
    }
    if !c.types.is_empty()
        && !u
            .path
            .rsplit_once('.')
            .is_some_and(|(_, t)| strv_contains(&c.types, t))
    {
        return false;
    }
    states.is_empty() || u.state.is_some_and(|s| strv_contains(states, s.as_str()))
}

fn ansi_highlight_red_underline() -> &'static str {
    if underline_enabled() {
        "\x1b[0;1;4;31m"
    } else {
        ansi_highlight_red()
    }
}

fn ansi_highlight_green_underline() -> &'static str {
    if underline_enabled() {
        "\x1b[0;1;4;32m"
    } else {
        ansi_highlight_green()
    }
}

fn ansi_highlight_yellow_underline() -> &'static str {
    match get_color_mode() {
        _ if !underline_enabled() => ansi_highlight_yellow(),
        ColorMode::C16 => "\x1b[0;1;4;33m",
        ColorMode::C256 => "\x1b[0;1;4;33m\x1b[0;1;4;38:5:185m",
        _ => "\x1b[0;1;4;38:5:185m",
    }
}

fn preset_action_to_color(action: PresetAction, underline: bool) -> &'static str {
    match (action, underline) {
        (PresetAction::Enable, false) => ansi_highlight_green(),
        (PresetAction::Enable, true) => ansi_highlight_green_underline(),
        (PresetAction::Disable, false) => ansi_highlight_red(),
        (PresetAction::Disable, true) => ansi_highlight_red_underline(),
        (PresetAction::Ignore, false) => ansi_highlight_yellow(),
        (PresetAction::Ignore, true) => ansi_highlight_yellow_underline(),
        (PresetAction::Unknown, _) => "",
    }
}

fn output_unit_file_list(c: &Context, units: &[UnitFile]) -> Result {
    let mut table = Table::new(&["unit file", "state", "preset"]);
    table.set_header(c.show_legend());
    if c.full {
        table.set_width(0);
    }
    table.set_ersatz_string(TableErsatz::Dash);

    let mut presets = UnitFilePresets::default();
    for (i, u) in units.iter().enumerate() {
        let underline = units
            .get(i + 1)
            .is_some_and(|n| unit_type_suffix(&u.path) != unit_type_suffix(&n.path));
        let on_underline = if underline { ansi_underline() } else { "" };
        let on_unit_color = match u.state {
            Some(
                UnitFileState::Masked
                | UnitFileState::MaskedRuntime
                | UnitFileState::Disabled
                | UnitFileState::Bad,
            ) => preset_action_to_color(PresetAction::Disable, underline),
            Some(UnitFileState::Enabled | UnitFileState::Alias) => {
                preset_action_to_color(PresetAction::Enable, underline)
            }
            _ => on_underline,
        };

        let id = path_extract_filename(&u.path)
            .map_err(|e| log_error_errno!(e, "Failed to extract unit name from path {}", u.path))?;
        table.add(Cell::string(&id).both_colors(on_underline));
        table.add(Cell::opt_string(u.state.map(|s| s.as_str())).both_colors(on_unit_color));

        table.add(if show_preset_for_state(u.state) {
            match unit_file_query_preset(
                c.runtime_scope,
                c.root.as_deref(),
                &id,
                Some(&mut presets),
            ) {
                Ok(action) => Cell::string(action.as_str())
                    .both_colors(preset_action_to_color(action, underline)),
                Err(_) => Cell::string("n/a").both_colors(if underline {
                    on_underline
                } else {
                    ansi_normal()
                }),
            }
        } else {
            Cell::empty().both_colors(if underline {
                ansi_grey_underline()
            } else {
                ansi_grey()
            })
        });
    }
    output_table(c, &mut table)?;

    if c.show_legend() {
        println!("\n{} unit files listed.", units.len());
    }
    Ok(())
}

fn get_unit_files_from_manager(c: &mut Context, patterns: &[String]) -> Result<Vec<UnitFile>> {
    let bus = c.acquire_bus(BusFocus::Manager)?;

    let with_deps;
    let names = if c.with_dependencies {
        with_deps = append_unit_dependencies(c, &bus, patterns);
        &with_deps
    } else {
        patterns
    };
    let mut m = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, "ListUnitFilesByPatterns")
        .map_err(bus_log_create_error)?;
    m.append_args(&(&c.states, names))
        .map_err(bus_log_create_error)?;

    let mut fallback = false;
    let reply = match bus.call(m, 0) {
        Err(e) if e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) => {
            log_debug_errno_field!(
                e, "Unable to list unit files through ListUnitFilesByPatterns, falling back to ListUnitsFiles method."
            );
            fallback = true;
            bus_call_method(&bus, &BUS_SYSTEMD_MGR, "ListUnitFiles", &())
        }
        r => r,
    }
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to list unit files: {e}"))?;

    // An old manager did not look at the arguments, so we have to.
    let (states, patterns) = if fallback {
        (c.states.as_slice(), patterns)
    } else {
        (&[][..], &[][..])
    };
    let list = reply
        .read::<Vec<(String, &str)>>()
        .map_err(bus_log_parse_error)?;
    Ok(list
        .into_iter()
        .map(|(path, state)| UnitFile {
            path,
            state: UnitFileState::from_string(state),
        })
        .filter(|u| output_show_unit_file(c, u, states, patterns))
        .collect())
}

pub fn verb_list_unit_files(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let patterns = args.get(1..).unwrap_or_default();
    let mut units = if install_client_side(c) == InstallClientSide::No {
        get_unit_files_from_manager(c, patterns)?
    } else {
        unit_file_get_list(c.runtime_scope, c.root.as_deref(), &c.states, patterns)
            .map_err(|e| log_error_errno!(e, "Failed to get unit file list"))?
            .into_values()
            .map(|u| UnitFile {
                path: u.path,
                state: Some(u.state),
            })
            .filter(|u| output_show_unit_file(c, u, &[], &[]))
            .collect()
    };

    c.pager_open();

    units.sort_by(compare_unit_file_list);
    output_unit_file_list(c, &units)?;
    if units.is_empty() {
        Err(Errno::ENOENT)
    } else {
        Ok(0)
    }
}
