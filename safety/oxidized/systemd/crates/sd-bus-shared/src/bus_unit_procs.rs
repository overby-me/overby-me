//! `src/shared/bus-unit-procs.c`: the processes of a unit as a tree of control groups.

use std::collections::{BTreeMap, HashMap};

use sd_basic::ansi_color::{ansi_grey, ansi_normal};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::path_util::{empty_or_root, empty_to_root, path_simplify};
use sd_basic::string_util::ellipsize;
use sd_basic::terminal_util::columns;
use sd_basic::{Errno, Result, log_warning_errno};
use sd_bus::{Bus, BusResult};
use sd_shared::output_mode::OutputFlags;

use crate::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};

#[derive(Default)]
struct CGroupInfo {
    /// PID to process name.
    pids: BTreeMap<u32, String>,
    /// Paths of the children.
    children: Vec<String>,
    done: bool,
}

type CGroups = HashMap<String, CGroupInfo>;

fn add_cgroup<'a>(cgroups: &'a mut CGroups, path: &str) -> Result<&'a mut CGroupInfo> {
    let path = path_simplify(empty_to_root(Some(path)));
    if !cgroups.contains_key(&path) && !empty_or_root(Some(&path)) {
        let (parent, _) = path.rsplit_once('/').ok_or(Errno::EINVAL)?;
        add_cgroup(cgroups, parent)?.children.push(path.clone());
    }
    Ok(cgroups.entry(path).or_default())
}

/// The name, cut off so that it fits next to the PID. 0 columns means no limit.
fn fit_name(name: &str, n_columns: usize, width: usize) -> String {
    if n_columns == 0 {
        return name.into();
    }
    let k = n_columns.saturating_sub(2 + width + 1).max(20);
    ellipsize(name, k, 100).unwrap_or_else(|| name.into())
}

fn dump_processes(
    cgroups: &mut CGroups,
    cgroup_path: &str,
    prefix: &str,
    mut n_columns: usize,
) -> Result {
    let cgroup_path = path_simplify(empty_to_root(Some(cgroup_path)));
    let Some(cg) = cgroups.get_mut(&cgroup_path) else {
        return Ok(());
    };
    cg.done = true;

    let mut children = cg.children.clone();
    children.sort();

    let width = cg.pids.keys().last().map_or(0, |p| p.to_string().len());
    let n = cg.pids.len();
    for (i, (pid, name)) in cg.pids.iter().enumerate() {
        let more = i + 1 < n || !children.is_empty();
        println!(
            "{prefix}{}{}{pid:width$} {}{}",
            glyph(if more {
                Glyph::TreeBranch
            } else {
                Glyph::TreeRight
            }),
            ansi_grey(),
            fit_name(name, n_columns, width),
            ansi_normal()
        );
    }

    if n_columns != 0 {
        n_columns = n_columns.saturating_sub(2).max(20);
    }
    for (i, child) in children.iter().enumerate() {
        let (_, name) = child.rsplit_once('/').ok_or(Errno::EINVAL)?;
        let more = i + 1 < children.len();
        println!(
            "{prefix}{}{name}",
            glyph(if more {
                Glyph::TreeBranch
            } else {
                Glyph::TreeRight
            })
        );
        let special = glyph(if more {
            Glyph::TreeVertical
        } else {
            Glyph::TreeSpace
        });
        dump_processes(cgroups, child, &format!("{prefix}{special}"), n_columns)?;
    }
    Ok(())
}

/// Those in control groups that were not displayed yet, as a list.
fn dump_extra_processes(cgroups: &CGroups, prefix: &str, n_columns: usize) {
    let pids: BTreeMap<u32, &String> = cgroups
        .values()
        .filter(|cg| !cg.done)
        .flat_map(|cg| cg.pids.iter().map(|(p, n)| (*p, n)))
        .collect();
    let width = pids.keys().last().map_or(0, |p| p.to_string().len());
    for (pid, name) in pids {
        println!(
            "{prefix}{} {pid:width$} {}",
            glyph(Glyph::TriangularBullet),
            fit_name(name, n_columns, width)
        );
    }
}

/// 0 columns stands for the width of the terminal.
pub fn unit_show_processes(
    bus: &Bus,
    unit: &str,
    cgroup_path: Option<&str>,
    prefix: &str,
    mut n_columns: usize,
    flags: OutputFlags,
) -> BusResult {
    if flags.contains(OutputFlags::FULL_WIDTH) {
        n_columns = 0;
    } else if n_columns == 0 {
        n_columns = columns() as usize;
    }

    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "GetUnitProcesses", &(unit,))?;

    let mut cgroups = CGroups::new();
    for (path, pid, name) in reply.read::<Vec<(&str, u32, &str)>>()? {
        match add_cgroup(&mut cgroups, path) {
            Ok(cg) => {
                cg.pids.entry(pid).or_insert_with(|| name.into());
            }
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Invalid process description in GetUnitProcesses reply: cgroup=\"{path}\" pid={pid} command=\"{name}\", ignoring"
                );
            }
        }
    }

    dump_processes(&mut cgroups, cgroup_path.unwrap_or(""), prefix, n_columns)?;
    if !flags.contains(OutputFlags::HIDE_EXTRA) {
        dump_extra_processes(&cgroups, prefix, n_columns);
    }
    Ok(())
}
