//! `src/core/load-fragment.c`: unit files.
//!
//! The settings are in [`table`], their parsers in the other modules by topic.

mod cgroup;
mod exec;
mod generic;
mod sandbox;
mod service;
mod socket;
mod table;
mod util;

#[cfg(test)]
mod fuzz;
#[cfg(test)]
mod tests;

pub use cgroup::*;
pub use exec::*;
pub use generic::*;
pub use sandbox::*;
pub use service::*;
pub use socket::*;
pub use table::unit_dump_config_items;
pub use util::Field;

pub use sd_basic::conf_parser::{
    config_parse_log_facility, config_parse_personality, config_parse_rlimit, config_parse_signal,
};

use std::fs::File;

use indexmap::IndexSet;
use nix::sys::stat::{FileStat, fstat};
use sd_basic::conf_parser::{ConfigParseFlags, config_parse, config_parse_stream};
use sd_basic::errno::errno_of;
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::path_extract_filename;
use sd_basic::selinux_util::{dlopen_libselinux, mac_selinux_use};
use sd_basic::stat_util::null_or_empty;
use sd_basic::time::{Usec, timespec_load};
use sd_basic::unit_def::UnitLoadState;
use sd_basic::unit_file::{unit_file_build_name_map, unit_file_find_fragment};
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid, unit_name_replace_instance};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use std::os::fd::AsFd;

use crate::manager::Manager;
use crate::unit::{UnitIdx, unit_choose_id, unit_merge, unit_merge_by_name, unit_vtable};
use table::{UnitFile, lookup};

/// Copies of a few essential unit files, so that the system can boot and shut down, and get to a
/// rescue shell, even if there are none. They are what upstream embeds, without comments.
const BUILTIN_UNITS: &[(&str, &str)] = &[
    (
        "basic.target",
        include_str!("load_fragment/builtin_units/basic.target"),
    ),
    (
        "exit.target",
        include_str!("load_fragment/builtin_units/exit.target"),
    ),
    (
        "final.target",
        include_str!("load_fragment/builtin_units/final.target"),
    ),
    (
        "graphical.target",
        include_str!("load_fragment/builtin_units/graphical.target"),
    ),
    (
        "halt.target",
        include_str!("load_fragment/builtin_units/halt.target"),
    ),
    (
        "kexec.target",
        include_str!("load_fragment/builtin_units/kexec.target"),
    ),
    (
        "multi-user.target",
        include_str!("load_fragment/builtin_units/multi-user.target"),
    ),
    (
        "poweroff.target",
        include_str!("load_fragment/builtin_units/poweroff.target"),
    ),
    (
        "reboot.target",
        include_str!("load_fragment/builtin_units/reboot.target"),
    ),
    (
        "shutdown.target",
        include_str!("load_fragment/builtin_units/shutdown.target"),
    ),
    (
        "sigpwr.target",
        include_str!("load_fragment/builtin_units/sigpwr.target"),
    ),
    (
        "soft-reboot.target",
        include_str!("load_fragment/builtin_units/soft-reboot.target"),
    ),
    (
        "sysinit.target",
        include_str!("load_fragment/builtin_units/sysinit.target"),
    ),
    (
        "systemd-exit.service",
        include_str!("load_fragment/builtin_units/systemd-exit.service"),
    ),
    (
        "systemd-halt.service",
        include_str!("load_fragment/builtin_units/systemd-halt.service"),
    ),
    (
        "systemd-kexec.service",
        include_str!("load_fragment/builtin_units/systemd-kexec.service"),
    ),
    (
        "systemd-poweroff.service",
        include_str!("load_fragment/builtin_units/systemd-poweroff.service"),
    ),
    (
        "systemd-reboot.service",
        include_str!("load_fragment/builtin_units/systemd-reboot.service"),
    ),
    (
        "systemd-soft-reboot.service",
        include_str!("load_fragment/builtin_units/systemd-soft-reboot.service"),
    ),
    (
        "umount.target",
        include_str!("load_fragment/builtin_units/umount.target"),
    ),
];

fn mtime(st: &FileStat) -> Usec {
    timespec_load(&libc::timespec {
        tv_sec: st.st_mtime,
        tv_nsec: st.st_mtime_nsec,
    })
}

/// Parses `f`, or if there is none the file at `path`, into the unit.
fn parse_file(
    m: &mut Manager,
    u: UnitIdx,
    path: &str,
    f: Option<File>,
) -> Result<Option<FileStat>> {
    let id = m[u].id.clone();
    let sections = unit_vtable(m, u).sections;
    config_parse(
        Some(&id),
        path,
        f,
        Some(sections),
        &lookup,
        ConfigParseFlags::empty(),
        &mut UnitFile { m, u },
    )
}

fn parse_builtin(m: &mut Manager, u: UnitIdx, mut data: &[u8]) -> Result {
    let id = m[u].id.clone();
    let sections = unit_vtable(m, u).sections;
    let flags = ConfigParseFlags::empty();
    config_parse_stream(
        Some(&id),
        &id,
        &mut data,
        Some(sections),
        &lookup,
        flags,
        &mut UnitFile { m, u },
    )
}

/// Makes the unit go by all of `names`, and by `id` first if it is one of them.
fn merge_by_names(
    m: &mut Manager,
    u: UnitIdx,
    mut names: IndexSet<String>,
    id: Option<&str>,
) -> Result {
    while let Some(k) = names.shift_remove_index(0) {
        if let Err(e) = unit_merge_by_name(m, u, &k) {
            // If the other unit cannot be merged into ours, then maybe the other way round.
            let other = m.unit(&k).ok_or(e)?;
            unit_merge(m, other, u)?;
            return merge_by_names(m, other, names, None);
        }
        if id == Some(&*k) {
            // Fails only if the unit does not have the name, which it was given just now.
            let _ = unit_choose_id(m, u, &k);
        }
    }
    Ok(())
}

/// Reads the unit file, without drop-ins. The load state stays at `Stub` if there is none.
pub fn unit_load_fragment(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].transient {
        m[u].access_selinux_context = None;
        m[u].load_state = UnitLoadState::Loaded;
        return Ok(());
    }

    unit_file_build_name_map(
        &m.lookup_paths,
        Some(&mut m.unit_cache_timestamp_hash),
        &mut m.unit_id_map,
        &mut m.unit_name_map,
        Some(&mut m.unit_path_cache),
    )
    .map_err(|e| log_error_errno!(e, "Failed to rebuild name map"))?;

    let (Some(ids), Some(name_map)) = (&m.unit_id_map, &m.unit_name_map) else {
        return Err(Errno::ENOENT);
    };
    let (fragment, names) = match unit_file_find_fragment(ids, name_map, &m[u].id, true) {
        Err(Errno::ENOENT) => (None, IndexSet::new()),
        r => r?,
    };
    let fragment = fragment.map(str::to_string);

    let mut id = m[u].id.clone();
    if let Some(fragment) = &fragment {
        load_fragment_file(m, u, fragment)?;

        id = path_extract_filename(fragment).map_err(|e| {
            log_debug_errno!(e, "Failed to extract filename from fragment '{fragment}'")
        })?;
        if unit_name_is_valid(&id, UnitNameFlags::TEMPLATE) {
            // The file of a template is only looked for if there is an instance.
            let instance = m[u].instance.clone().ok_or(Errno::EINVAL)?;
            id = unit_name_replace_instance(&id, &instance)
                .map_err(|e| log_debug_errno!(e, "Failed to build id ({id} + {instance})"))?;
        }
    } else if m.is_system()
        && let Some((name, data)) = BUILTIN_UNITS.iter().find(|(name, _)| *name == id)
    {
        log_unit_debug!(m, u, "Loading built-in fragment for {name}.");
        m[u].load_state = UnitLoadState::Loaded;
        m[u].fragment_mtime = 0;
        parse_builtin(m, u, data.as_bytes()).inspect_err(|e| {
            if *e == Errno::ENOEXEC {
                log_unit_notice_errno_field!(
                    m,
                    u,
                    Errno::ENOEXEC,
                    "Built-in unit configuration has fatal error, unit will not be started."
                );
            }
        })?;
    }

    // Devices and swaps have names that no file has, so units may exist under several of these.
    merge_by_names(m, u, names, Some(&id))
}

/// Parses the unit file, unless it stands for a masked unit.
fn load_fragment_file(m: &mut Manager, u: UnitIdx, fragment: &str) -> Result {
    let f = File::open(fragment)
        .map_err(|e| log_unit_notice_errno!(m, u, errno_of(&e), "Failed to open {fragment}"))?;
    let st = fstat(&f)?;

    let perpetual = m[u].perpetual;
    m[u].fragment_path = Some(fragment.into());
    if null_or_empty(&st) {
        // A perpetual unit cannot be masked.
        m[u].load_state = if perpetual {
            UnitLoadState::Loaded
        } else {
            UnitLoadState::Masked
        };
        m[u].fragment_mtime = 0;
        m[u].access_selinux_context = None;
        return Ok(());
    }
    // What access to the unit is checked against.
    m[u].access_selinux_context = if mac_selinux_use() {
        dlopen_libselinux(LOG_DEBUG)
            .and_then(|lib| lib.fgetfilecon(f.as_fd()))
            .unwrap_or_else(|e| {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to read SELinux context of '{fragment}', ignoring"
                );
                None
            })
    } else {
        None
    };
    m[u].load_state = UnitLoadState::Loaded;
    m[u].fragment_mtime = mtime(&st);
    parse_file(m, u, fragment, Some(f)).inspect_err(|e| {
        if *e == Errno::ENOEXEC {
            log_unit_notice_errno_field!(
                m,
                u,
                Errno::ENOEXEC,
                "Unit configuration has fatal error, unit will not be started."
            );
        }
    })?;
    Ok(())
}

/// Parses one more file, e.g. a drop-in, into the unit. Returns its modification time, or `None` if
/// it does not exist.
pub fn unit_load_dropin_file(m: &mut Manager, u: UnitIdx, path: &str) -> Result<Option<Usec>> {
    Ok(parse_file(m, u, path, None)?.map(|st| mtime(&st)))
}
