//! What unit files there are, and which names they go by.

use crate::chase::{ChaseFlags, chase};
use crate::dirent_util::read_entries_all;
use crate::errno::{Errno, Result};
use crate::fs_util::readlinkat_malloc;
use crate::glyph_util::{Glyph, glyph};
use crate::initrd_util::in_initrd;
use crate::log::LOG_NOTICE;
use crate::path_lookup::LookupPaths;
use crate::path_util::{
    is_path, path_equal_filename, path_extract_filename, path_is_absolute, path_join,
    path_split_prefix_filename, path_startswith_set,
};
use crate::siphash24::Siphash;
use crate::special::{
    SPECIAL_EMERGENCY_TARGET, SPECIAL_GRAPHICAL_TARGET, SPECIAL_MULTI_USER_TARGET,
    SPECIAL_RESCUE_TARGET,
};
use crate::stat_util::{is_dir, null_or_empty_path};
use crate::strv::strv_contains;
use crate::time::timespec_load;
use crate::unit_def::UnitType;
use crate::unit_name::{
    UnitNameFlags, unit_name_classify, unit_name_is_valid, unit_name_replace_instance,
    unit_name_template, unit_name_to_instance, unit_name_to_type,
};
use indexmap::IndexSet;
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, BorrowedFd};

crate::string_table! {
    pub enum UnitFileState {
        Enabled = "enabled",
        EnabledRuntime = "enabled-runtime",
        Linked = "linked",
        LinkedRuntime = "linked-runtime",
        Alias = "alias",
        Masked = "masked",
        MaskedRuntime = "masked-runtime",
        Static = "static",
        Disabled = "disabled",
        Indirect = "indirect",
        Generated = "generated",
        Transient = "transient",
        Bad = "bad",
    }
}

pub fn unit_type_may_alias(t: UnitType) -> bool {
    use UnitType as T;
    matches!(
        t,
        T::Service | T::Socket | T::Target | T::Device | T::Timer | T::Path
    )
}

pub fn unit_type_may_template(t: UnitType) -> bool {
    use UnitType as T;
    matches!(t, T::Service | T::Socket | T::Target | T::Timer | T::Path)
}

/// Whether a symlink of this name can point to a unit file of that name without being an alias.
/// `instance_propagation`: one in a directory of dependencies of a template, whose instances depend
/// on the corresponding instance of the target.
pub fn unit_symlink_name_compatible(
    symlink: &str,
    target: &str,
    instance_propagation: bool,
) -> bool {
    let of = |name| unit_name_classify(name).unwrap_or(UnitNameFlags::empty());
    let (source_type, target_type) = (of(symlink), of(target));
    if symlink == target && source_type.intersects(UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
        return true;
    }
    target_type == UnitNameFlags::TEMPLATE
        && (source_type == UnitNameFlags::INSTANCE
            || (instance_propagation && source_type == UnitNameFlags::TEMPLATE))
        && unit_name_template(symlink).is_ok_and(|t| t == target)
}

/// For symlinks that make one unit an alias of another, as opposed to ones for dependencies and to
/// unit files outside of the search path. `EINVAL` if the source is not a valid unit name or of a
/// type that cannot have aliases, `EXDEV` if the target is not valid or does not match, `ELOOP` if
/// both have the same name.
pub fn unit_validate_alias_symlink_or_warn(log_level: i32, filename: &str, target: &str) -> Result {
    let src = path_extract_filename(filename)?;
    let dst = path_extract_filename(target)?;

    let (src_name_type, src_instance) = unit_name_to_instance(&src).map_err(|e| {
        crate::log_full_errno!(log_level, e, "{filename}: not a valid unit name \"{src}\"")
    })?;
    let src_unit_type = unit_name_to_type(&src).ok_or(Errno::EINVAL)?;
    if !unit_type_may_alias(src_unit_type) {
        crate::log_full!(
            log_level,
            "{filename}: symlinks are not allowed for units of this type, rejecting."
        );
        return Err(Errno::EINVAL);
    }
    if src_name_type != UnitNameFlags::PLAIN && !unit_type_may_template(src_unit_type) {
        crate::log_full!(
            log_level,
            "{filename}: templates not allowed for {src_unit_type} units, rejecting."
        );
        return Err(Errno::EINVAL);
    }

    if src == dst {
        crate::log_debug!("{filename}: unit self-alias: {src} → {dst}, ignoring.");
        return Err(Errno::ELOOP);
    }
    let (dst_name_type, dst_instance) = unit_name_to_instance(&dst).map_err(|e| {
        let e = if e == Errno::EINVAL { Errno::EXDEV } else { e };
        crate::log_full_errno!(
            log_level,
            e,
            "{filename} points to \"{dst}\" which is not a valid unit name"
        )
    })?;
    if dst_name_type != src_name_type
        && !(src_name_type == UnitNameFlags::INSTANCE && dst_name_type == UnitNameFlags::TEMPLATE)
    {
        crate::log_full!(
            log_level,
            "{filename}: symlink target name type \"{dst}\" does not match source, rejecting."
        );
        return Err(Errno::EXDEV);
    }
    if dst_name_type == UnitNameFlags::INSTANCE && src_instance != dst_instance {
        crate::log_full!(
            log_level,
            "{filename}: unit symlink target \"{dst}\" instance name doesn't match, rejecting."
        );
        return Err(Errno::EXDEV);
    }
    if unit_name_to_type(&dst) != Some(src_unit_type) {
        crate::log_full!(
            log_level,
            "{filename}: symlink target \"{dst}\" has incompatible suffix, rejecting."
        );
        return Err(Errno::EXDEV);
    }
    Ok(())
}

const FOLLOW_MAX: usize = 8;

/// Follows aliases until there is a path. `ENOENT` if there is no such name, `ENXIO` if something
/// further on is missing.
fn unit_ids_map_get<'a>(
    unit_ids_map: &'a HashMap<String, String>,
    unit_name: &str,
) -> Result<&'a str> {
    let mut id: Option<&str> = None;
    for _ in 0..FOLLOW_MAX {
        let t = match (unit_ids_map.get(id.unwrap_or(unit_name)), id) {
            (Some(t), _) => t,
            (None, None) => return Err(Errno::ENOENT),
            // A symlink to an instance may mean the template.
            (None, Some(id)) => match unit_name_template(id) {
                Ok(template) => unit_ids_map.get(&template).ok_or(Errno::ENXIO)?,
                Err(Errno::EINVAL) => return Err(Errno::ENXIO),
                Err(e) => {
                    return Err(crate::log_error_errno!(
                        e,
                        "Failed to determine template name for {id}"
                    ));
                }
            },
        };
        if path_is_absolute(t) {
            return Ok(t);
        }
        id = Some(t);
    }
    Err(Errno::ELOOP)
}

/// Whether nobody but us changes this directory.
fn lookup_paths_mtime_exclude(lp: &LookupPaths, path: &str) -> bool {
    [
        &lp.generator,
        &lp.generator_early,
        &lp.generator_late,
        &lp.transient,
        &lp.persistent_control,
        &lp.runtime_control,
    ]
    .iter()
    .any(|p| p.as_deref() == Some(path))
}

const HASH_KEY: [u8; 16] = [
    0x4e, 0x86, 0x1b, 0xe3, 0x39, 0xb3, 0x40, 0x46, 0x98, 0x5d, 0xb8, 0x11, 0x34, 0x8f, 0xc3, 0xc1,
];

/// Hashes the modification times of the directories, and tells whether that gives the same as
/// before.
pub fn lookup_paths_timestamp_hash_same(lp: &LookupPaths, timestamp_hash: u64) -> (bool, u64) {
    let mut state = Siphash::new(&HASH_KEY);
    for dir in lp
        .search_path
        .iter()
        .filter(|dir| !lookup_paths_mtime_exclude(lp, dir))
    {
        match nix::sys::stat::stat(dir.as_str()) {
            Ok(st) => state.compress_u64(timespec_load(&libc::timespec {
                tv_sec: st.st_mtime,
                tv_nsec: st.st_mtime_nsec,
            })),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                crate::log_debug_errno!(e, "Failed to stat {dir}, ignoring");
            }
        }
    }
    let updated = state.finalize();
    if updated != timestamp_hash {
        crate::log_debug!("Modification times have changed, need to update cache.");
    }
    (updated == timestamp_hash, updated)
}

/// Whether this can be a directory with symlinks to dependencies or with drop-ins, for one unit or
/// all of a type.
fn directory_name_is_valid(name: &str) -> bool {
    [".wants", ".requires", ".upholds", ".d"]
        .iter()
        .any(|suffix| {
            name.strip_suffix(suffix).is_some_and(|chopped| {
                unit_name_is_valid(chopped, UnitNameFlags::ANY)
                    || UnitType::from_string(chopped).is_some()
            })
        })
}

/// What the symlink `filename` in `dir` means, or the one with the full path `filename` if there is
/// no `dir`. The search path includes the root directory.
///
/// A symlink to somewhere in the search path is an alias, and the result is the name of the target
/// and false. Otherwise it links a unit file, or masks it, and the result is its own path and true.
/// With `resolve_destination_target` the first part is always the path of the target.
pub fn unit_file_resolve_symlink(
    root_dir: Option<&str>,
    search_path: &[String],
    dir: Option<&str>,
    dirfd: BorrowedFd,
    filename: &str,
    resolve_destination_target: bool,
) -> Result<(String, bool)> {
    let target = readlinkat_malloc(dirfd, filename).map_err(|e| {
        let separator = if dir.is_some() { "/" } else { "" };
        crate::log_warning_errno!(
            e,
            "Failed to read symlink {}{separator}{filename}",
            dir.unwrap_or_default()
        )
    })?;

    let split;
    let (dir, filename) = match dir {
        Some(dir) => (dir, filename),
        None => {
            split = path_split_prefix_filename(filename)?;
            if split.2 {
                crate::log_warning!("Unexpected path to a directory \"{filename}\", refusing.");
                return Err(Errno::EISDIR);
            }
            (split.0.as_deref().ok_or(Errno::EINVAL)?, split.1.as_str())
        }
    };

    let is_abs = path_is_absolute(&target);
    let target = match root_dir {
        Some(root) if is_abs => path_join(&[root, &target]),
        _ if !is_abs => path_join(&[dir, &target]),
        _ => target,
    };

    // Gets rid of "." and ".." in the path.
    let simplified = chase(
        &target,
        root_dir,
        ChaseFlags::NOFOLLOW | ChaseFlags::NONEXISTENT,
    )
    .map_err(|e| {
        crate::log_warning_errno!(
            e,
            "Failed to resolve symlink {dir}/{filename} pointing to {target}"
        )
    })?
    .path;

    let arrow = glyph(Glyph::ArrowRight);
    if let Some(tail) = path_startswith_set(&simplified, search_path) {
        let target_name = path_extract_filename(&simplified)?;
        unit_validate_alias_symlink_or_warn(LOG_NOTICE, filename, &simplified)?;
        if is_path(tail) {
            crate::log_warning!(
                "Suspicious symlink {dir}/{filename} {arrow} {simplified}, treating as alias."
            );
        }
        Ok((
            if resolve_destination_target {
                simplified
            } else {
                target_name
            },
            false,
        ))
    } else {
        crate::log_debug!("Linked unit file: {dir}/{filename} {arrow} {simplified}");
        Ok((
            if resolve_destination_target {
                simplified
            } else {
                path_join(&[dir, filename])
            },
            true,
        ))
    }
}

/// Finds all unit files.
///
/// `unit_ids_map` gets for every name the path of the unit file, or the name it is an alias of.
/// `unit_names_map` gets for every unit all names that refer to it. That includes its own one only
/// if there is a file or symlink called like that: if not, something points to it, but it cannot be
/// loaded. `path_cache` gets all paths found, including directories of drop-ins and dependencies.
///
/// Returns false without doing anything if none of the directories changed since
/// `cache_timestamp_hash` was set.
#[expect(
    clippy::implicit_hasher,
    reason = "makes the maps itself, and callers that pass None would have to name a hasher"
)]
pub fn unit_file_build_name_map(
    lp: &LookupPaths,
    cache_timestamp_hash: Option<&mut u64>,
    unit_ids_map: &mut Option<HashMap<String, String>>,
    unit_names_map: &mut Option<HashMap<String, Vec<String>>>,
    path_cache: Option<&mut Option<HashSet<String>>>,
) -> Result<bool> {
    // The hash is taken before reading anything, so that concurrent changes make it outdated.
    if let Some(hash) = cache_timestamp_hash {
        let (same, updated) = lookup_paths_timestamp_hash_same(lp, *hash);
        if same {
            return Ok(false);
        }
        *hash = updated;
    }

    let mut ids: HashMap<String, String> = HashMap::new();
    // In the order of discovery, on which the order of aliases depends.
    let mut found: Vec<String> = Vec::new();
    let mut paths = path_cache.is_some().then(HashSet::new);

    // Both the directories and what they are symlinks to, or else all unit files in the latter
    // would look like linked ones. The former are for aliases that are dangling symlinks.
    let mut expanded_search_path: Vec<String> = Vec::new();
    for dir in &lp.search_path {
        expanded_search_path.push(dir.clone());
        match chase(dir, None, ChaseFlags::empty()) {
            Ok(resolved) if !strv_contains(&expanded_search_path, &resolved.path) => {
                expanded_search_path.push(resolved.path);
            }
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) => {
                crate::log_warning_errno!(e, "Failed to resolve symlink {dir}, ignoring");
            }
        }
    }

    for dir in &lp.search_path {
        let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let mut d = match Dir::open(dir.as_str(), flags, Mode::empty()) {
            Ok(d) => d,
            Err(Errno::ENOENT) => continue,
            Err(e) => {
                crate::log_warning_errno!(e, "Failed to open \"{dir}\", ignoring");
                continue;
            }
        };
        let entries = read_entries_all(&mut d).unwrap_or_else(|e| {
            crate::log_warning_errno!(e, "Failed to read \"{dir}\", ignoring");
            Vec::new()
        });

        for de in &entries {
            let Some(name) = de.name() else { continue };
            let is_unit = unit_name_is_valid(name, UnitNameFlags::ANY);
            let is_directory = match de.kind {
                libc::DT_REG if is_unit => false,
                libc::DT_LNK if is_unit => false,
                // These are of interest for the cache only.
                libc::DT_DIR if paths.is_some() && directory_name_is_valid(name) => true,
                libc::DT_LNK if paths.is_some() && directory_name_is_valid(name) => {
                    match readlinkat_malloc(d.as_fd(), name) {
                        Ok(target) if is_dir(&target, true) == Ok(true) => true,
                        Ok(_) => continue,
                        Err(e) => {
                            crate::log_warning_errno!(
                                e,
                                "Failed to read symlink {dir}/{name}, ignoring"
                            );
                            continue;
                        }
                    }
                }
                _ => continue,
            };

            let filename = path_join(&[dir, name]);
            if let Some(paths) = &mut paths {
                paths.insert(filename.clone());
            }
            // An entry in a directory of higher priority hides this one.
            if is_directory || ids.contains_key(name) {
                continue;
            }

            let dst = if de.kind == libc::DT_LNK {
                // Loops are not checked for here, but by unit_ids_map_get().
                let root = lp.root_dir.as_deref();
                match unit_file_resolve_symlink(
                    root,
                    &expanded_search_path,
                    Some(dir),
                    d.as_fd(),
                    name,
                    false,
                ) {
                    Ok((dst, _)) => dst,
                    Err(_) => continue,
                }
            } else {
                crate::log_debug!("unit_file_build_name_map: normal unit file: {filename}");
                filename
            };
            found.push(name.to_owned());
            ids.insert(name.to_owned(), dst);
        }
    }

    let mut names: HashMap<String, Vec<String>> = HashMap::new();
    for src in found {
        let Ok(dst_path) = unit_ids_map_get(&ids, &src) else {
            continue;
        };
        if null_or_empty_path(dst_path) != Ok(false) {
            continue;
        }
        let mut dst = match path_extract_filename(dst_path) {
            Ok(dst) => dst,
            Err(e) => {
                crate::log_debug_errno!(e, "Failed to extract file name from {dst_path}, ignoring");
                continue;
            }
        };

        // A symlink from an instance to a template is an alias of that instance only.
        if unit_name_is_valid(&dst, UnitNameFlags::TEMPLATE) {
            let (name_type, inst) = unit_name_to_instance(&src).map_err(|e| {
                crate::log_error_errno!(e, "Failed to extract instance part from {src}")
            })?;
            if let Some(inst) = inst.filter(|_| name_type == UnitNameFlags::INSTANCE) {
                match unit_name_replace_instance(&dst, &inst) {
                    Ok(dst_inst) => dst = dst_inst,
                    Err(e) => {
                        crate::log_debug_errno!(
                            e,
                            "Failed to build alias name ({dst} + {inst}), ignoring"
                        );
                        continue;
                    }
                }
            }
        }
        names.entry(dst).or_default().push(src);
    }

    *unit_ids_map = Some(ids);
    *unit_names_map = Some(names);
    if let Some(cache) = path_cache {
        *cache = paths;
    }
    Ok(true)
}

/// Forgets a unit file that was removed by the caller, or finds all unit files again if anything
/// else changed. The latter returns true.
#[expect(
    clippy::implicit_hasher,
    reason = "the maps are those of unit_file_build_name_map()"
)]
pub fn unit_file_remove_from_name_map(
    lp: &LookupPaths,
    cache_timestamp_hash: &mut u64,
    unit_ids_map: &mut Option<HashMap<String, String>>,
    unit_names_map: &mut Option<HashMap<String, Vec<String>>>,
    path_cache: &mut Option<HashSet<String>>,
    path: &str,
) -> Result<bool> {
    if unit_file_build_name_map(
        lp,
        Some(cache_timestamp_hash),
        unit_ids_map,
        unit_names_map,
        Some(path_cache),
    )? {
        return Ok(true);
    }
    let name = path_extract_filename(path)
        .map_err(|e| crate::log_warning_errno!(e, "Failed to extract file name from '{path}'"))?;
    if let Some(ids) = unit_ids_map {
        ids.remove(&name);
    }
    if let Some(names) = unit_names_map
        && let Some(l) = names.get_mut(&name)
    {
        l.retain(|n| *n != name);
        if l.is_empty() {
            names.remove(&name);
        }
    }
    if let Some(cache) = path_cache {
        cache.remove(path);
    }
    Ok(false)
}

struct NameFinder<'a> {
    unit_ids_map: &'a HashMap<String, String>,
    unit_name_map: &'a HashMap<String, Vec<String>>,
    unit_name: &'a str,
    name_type: UnitNameFlags,
    instance: Option<&'a str>,
    names: IndexSet<String>,
}

impl NameFinder<'_> {
    fn add_name(&mut self, name: &str) {
        if self.names.insert(name.to_owned()) && name != self.unit_name {
            crate::log_debug!("Unit {} has alias {name}.", self.unit_name);
        }
    }

    /// Adds a name and its aliases. `fragment_basename` is set if that is the one of the unit file.
    fn add_names(&mut self, fragment_basename: Option<&str>, name: &str) -> Result {
        // A template is no name of a unit.
        if self.name_type != UnitNameFlags::TEMPLATE {
            self.add_name(name);
        }

        // It does not matter which of the aliases is looked up.
        for alias in self.unit_name_map.get(name).into_iter().flatten() {
            let instance = match self.instance {
                Some(instance)
                    if self.name_type == UnitNameFlags::INSTANCE
                        && unit_name_is_valid(alias, UnitNameFlags::TEMPLATE) =>
                {
                    instance
                }
                _ => {
                    self.add_name(alias);
                    continue;
                }
            };
            let inst = unit_name_replace_instance(alias, instance).map_err(|e| {
                crate::log_debug_errno!(e, "Cannot build instance name {alias} + {instance}")
            })?;
            // Exclude aliases that point elsewhere.
            // See https://github.com/systemd/systemd/pull/13119#discussion_r308145418.
            let inst_fragment = match unit_ids_map_get(self.unit_ids_map, &inst) {
                Ok(f) => Some(f),
                Err(Errno::ENOENT | Errno::ENXIO) => None,
                Err(e) => {
                    return Err(crate::log_debug_errno!(
                        e,
                        "Cannot find instance fragment {inst}"
                    ));
                }
            };
            if let (Some(inst_fragment), Some(basename)) = (inst_fragment, fragment_basename)
                && !path_equal_filename(inst_fragment, basename)
            {
                crate::log_debug!(
                    "Instance {inst} has fragment {inst_fragment} and is not an alias of {}.",
                    self.unit_name
                );
                continue;
            }
            self.add_name(&inst);
        }
        Ok(())
    }
}

/// The path of the unit file, if there is one, and all names of the unit, which are looked for only
/// `with_names`. For an instance they include the name of the template its unit file is.
///
/// A symlink between templates makes all instances aliases of each other, except for an instance
/// that has a unit file of its own.
#[expect(
    clippy::implicit_hasher,
    reason = "the maps are those of unit_file_build_name_map()"
)]
pub fn unit_file_find_fragment<'a>(
    unit_ids_map: &'a HashMap<String, String>,
    unit_name_map: &HashMap<String, Vec<String>>,
    unit_name: &str,
    with_names: bool,
) -> Result<(Option<&'a str>, IndexSet<String>)> {
    let (name_type, instance) = unit_name_to_instance(unit_name)?;
    let mut finder = NameFinder {
        unit_ids_map,
        unit_name_map,
        unit_name,
        name_type,
        instance: instance.as_deref(),
        names: IndexSet::new(),
    };
    if with_names {
        finder.add_names(None, unit_name)?;
    }

    let mut fragment = match unit_ids_map_get(unit_ids_map, unit_name) {
        Ok(f) => Some(f),
        Err(Errno::ENOENT | Errno::ENXIO) => None,
        Err(e) => return Err(crate::log_debug_errno!(e, "Cannot load unit {unit_name}")),
    };
    if fragment.is_none() && name_type == UnitNameFlags::INSTANCE {
        let template = unit_name_template(unit_name)
            .map_err(|e| crate::log_debug_errno!(e, "Failed to determine template name"))?;
        fragment = match unit_ids_map_get(unit_ids_map, &template) {
            Ok(f) => Some(f),
            Err(Errno::ENOENT | Errno::ENXIO) => None,
            Err(e) => {
                return Err(crate::log_debug_errno!(
                    e,
                    "Cannot load template {template}"
                ));
            }
        };
    }

    if let Some(fragment) = fragment
        && with_names
    {
        let basename = path_extract_filename(fragment)?;
        if basename != unit_name {
            finder.add_names(Some(&basename), &basename)?;
        }
    }
    Ok((fragment, finder.names))
}

/// The target for a word of the kernel command line.
pub fn runlevel_to_target(word: &str) -> Option<&'static str> {
    if in_initrd() {
        return match word.strip_prefix("rd.")? {
            "emergency" => Some(SPECIAL_EMERGENCY_TARGET),
            "rescue" => Some(SPECIAL_RESCUE_TARGET),
            _ => None,
        };
    }
    match word {
        "emergency" | "-b" => Some(SPECIAL_EMERGENCY_TARGET),
        "rescue" | "single" | "-s" | "s" | "S" | "1" => Some(SPECIAL_RESCUE_TARGET),
        "2" | "3" | "4" => Some(SPECIAL_MULTI_USER_TARGET),
        "5" => Some(SPECIAL_GRAPHICAL_TARGET),
        _ => None,
    }
}

#[cfg(test)]
#[path = "tests/unit_file.rs"]
mod tests;
