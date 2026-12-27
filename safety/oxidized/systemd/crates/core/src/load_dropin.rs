//! `src/core/load-dropin.c`: the directories `UNIT.d/`, `UNIT.wants/` and so on.

use sd_basic::Result;
use sd_basic::dropin::unit_file_find_dropin_paths;
use sd_basic::fs_util::readlink_malloc;
use sd_basic::path_util::path_extract_filename;
use sd_basic::stat_util::{is_symlink, null_or_empty_path};
use sd_basic::strv::strv_extend_strv;
use sd_basic::unit_def::UnitDependency;
use sd_basic::unit_file::unit_symlink_name_compatible;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};

use crate::load_fragment::unit_load_dropin_file;
use crate::manager::Manager;
use crate::unit::{UnitDependencyMask, UnitIdx, unit_add_dependency_by_name};

/// The .conf files, without masked ones.
pub fn unit_find_dropin_paths(
    m: &Manager,
    u: UnitIdx,
    use_unit_path_cache: bool,
) -> Result<Vec<String>> {
    find_paths(m, u, use_unit_path_cache, ".d", Some(".conf"))
}

fn find_paths(
    m: &Manager,
    u: UnitIdx,
    use_unit_path_cache: bool,
    dir_suffix: &str,
    file_suffix: Option<&str>,
) -> Result<Vec<String>> {
    let cache = m.unit_path_cache.as_ref().filter(|_| use_unit_path_cache);
    let unit = &m[u];
    let id = (!unit.id.is_empty()).then_some(unit.id.as_str());
    unit_file_find_dropin_paths(
        None,
        &m.lookup_paths.search_path,
        cache,
        dir_suffix,
        file_suffix,
        id,
        unit.aliases.iter().map(String::as_str),
    )
}

/// The unit that a symlink in one of the dependency directories stands for.
fn dependency_of_symlink(m: &Manager, u: UnitIdx, d: UnitDependency, path: &str) -> Option<String> {
    if null_or_empty_path(path) == Ok(true) {
        log_unit_debug!(m, u, "{d} dependency is masked by {path}, ignoring.");
        return None;
    }
    match is_symlink(path) {
        Ok(true) => {}
        Ok(false) => {
            log_unit_warning!(
                m,
                u,
                "{d} dependency dropin {path} is not a symlink, ignoring."
            );
            return None;
        }
        Err(e) => {
            log_unit_warning_errno!(m, u, e, "{d} dropin {path} unreadable, ignoring");
            return None;
        }
    }

    let entry = path_extract_filename(path)
        .map_err(|e| {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to extract file name of {d} dependency dropin {path}, ignoring"
            )
        })
        .ok()?;
    if !unit_name_is_valid(&entry, UnitNameFlags::ANY) {
        log_unit_warning!(
            m,
            u,
            "{d} dependency dropin {path} is not a valid unit name, ignoring."
        );
        return None;
    }

    let target = readlink_malloc(path)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "readlink(\"{path}\") failed, ignoring"))
        .ok()?;
    let target_file = path_extract_filename(&target)
        .map_err(|e| {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to extract file name for dropin target {target}, ignoring"
            )
        })
        .ok()?;
    // Accepted for a long time, so this is not an error.
    if !unit_symlink_name_compatible(&entry, &target_file, m[u].instance.is_some()) {
        log_unit_warning!(
            m,
            u,
            "{d} dependency dropin {path} target {target} has different name"
        );
    }
    Some(entry)
}

fn process_deps(m: &mut Manager, u: UnitIdx, d: UnitDependency, dir_suffix: &str) -> Result {
    for path in find_paths(m, u, true, dir_suffix, None)? {
        let Some(entry) = dependency_of_symlink(m, u, d, &path) else {
            continue;
        };
        if let Err(e) = unit_add_dependency_by_name(m, u, d, &entry, true, UnitDependencyMask::FILE)
        {
            log_unit_warning_errno!(m, u, e, "Cannot add {d} dependency on {entry}, ignoring");
        }
    }
    Ok(())
}

pub fn unit_load_dropin(m: &mut Manager, u: UnitIdx) -> Result {
    process_deps(m, u, UnitDependency::Wants, ".wants")?;
    process_deps(m, u, UnitDependency::Requires, ".requires")?;
    process_deps(m, u, UnitDependency::Upholds, ".upholds")?;

    let Ok(paths) = unit_find_dropin_paths(m, u, true) else {
        return Ok(());
    };
    if paths.is_empty() {
        return Ok(());
    }
    strv_extend_strv(&mut m[u].dropin_paths, &paths, true);

    m[u].dropin_mtime = 0;
    for path in m[u].dropin_paths.clone() {
        if let Ok(Some(mtime)) = unit_load_dropin_file(m, u, &path) {
            m[u].dropin_mtime = m[u].dropin_mtime.max(mtime);
        }
    }
    Ok(())
}
