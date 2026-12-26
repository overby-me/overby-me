use crate::chase::{ChaseFlags, chase};
use crate::conf_files::{ConfFilesFlags, conf_files_list_strv};
use crate::escape::xescape;
use crate::fileio::{WriteStringFileFlags, write_string_file};
use crate::path_util::{filename_is_valid, path_join};
use crate::unit_def::UnitType;
use crate::unit_name::{
    UnitNameFlags, unit_name_build_from_type, unit_name_is_valid, unit_name_template,
    unit_name_to_instance, unit_name_to_prefix, unit_name_to_type, unit_prefix_is_valid,
};
use crate::{Errno, Result};
use std::collections::HashSet;

/// The directory and the path of a drop-in. The level, if there is one, becomes a number in front of
/// the name.
pub fn drop_in_file(
    dir: &str,
    unit: &str,
    level: Option<u32>,
    name: &str,
) -> Result<(String, String)> {
    let n = xescape(name, "/.");
    if !filename_is_valid(&n) {
        return Err(Errno::EINVAL);
    }
    let unit_dir = path_join(&[dir, &format!("{unit}.d")]);
    let prefix = level.map_or(String::new(), |l| format!("{l}-"));
    let path = format!("{unit_dir}/{prefix}{n}.conf");
    Ok((unit_dir, path))
}

pub fn write_drop_in(dir: &str, unit: &str, level: Option<u32>, name: &str, data: &str) -> Result {
    let (_, p) = drop_in_file(dir, unit, level, name)?;
    let flags = WriteStringFileFlags::CREATE
        | WriteStringFileFlags::ATOMIC
        | WriteStringFileFlags::MKDIR_0755
        | WriteStringFileFlags::LABEL;
    write_string_file(&p, data, flags)
}

fn unit_file_add_dir(original_root: Option<&str>, path: &str, dirs: &mut Vec<String>) -> Result {
    match chase(path, original_root, ChaseFlags::empty()) {
        Ok(c) => dirs.push(c.path),
        Err(Errno::ENOENT) => {}
        // Nobody can create such a directory. This happens for units of devices with long paths.
        Err(e @ Errno::ENAMETOOLONG) => {
            crate::log_full_errno_field!(
                crate::log::LOG_DEBUG,
                e,
                "Path '{path}' too long, couldn't canonicalize, ignoring."
            );
        }
        Err(e) => {
            return Err(log_warning_errno!(
                e,
                "Failed to canonicalize path '{path}'"
            ));
        }
    }
    Ok(())
}

/// The names whose drop-ins apply to the unit, the most specific first: the name itself, its template,
/// and for "foo-bar-waldo.service" also "foo-bar-.service" and "foo-.service". On failure what was
/// found so far stays in the list.
fn unit_file_expand_dropin_names(name: &str, names: &mut Vec<String>) -> Result {
    names.push(name.into());

    let is_instance = unit_name_is_valid(name, UnitNameFlags::INSTANCE);
    if is_instance {
        let template = unit_name_template(name)
            .map_err(|e| log_error_errno!(e, "Failed to generate template from unit name"))?;
        unit_file_expand_dropin_names(&template, names)?;
    }
    // Top level drop-ins, e.g. "service".
    if UnitType::from_string(name).is_some() {
        return Ok(());
    }

    let mut prefix = unit_name_to_prefix(name)
        .map_err(|e| log_error_errno!(e, "Failed to derive unit name prefix from unit name"))?;
    let mut chopped = false;
    loop {
        let n = match prefix.rfind('-') {
            None | Some(0) => return Ok(()),
            Some(n) => n,
        };
        if n + 1 < prefix.len() || chopped {
            prefix.truncate(n + 1);
            break;
        }
        // A trailing dash is chopped off, but only one.
        prefix.truncate(n);
        chopped = true;
    }
    if !unit_prefix_is_valid(&prefix) {
        return Ok(());
    }

    let kind = unit_name_to_type(name).ok_or_else(|| {
        log_error!("Failed to derive unit type from unit name: {name}");
        Errno::EINVAL
    })?;
    let instance = if is_instance {
        unit_name_to_instance(name)
            .map_err(|e| log_error_errno!(e, "Failed to derive unit name instance from unit name"))?
            .1
    } else {
        None
    };
    let built = unit_name_build_from_type(&prefix, instance.as_deref(), kind)
        .map_err(|e| log_error_errno!(e, "Failed to build prefix unit name"))?;
    unit_file_expand_dropin_names(&built, names)
}

fn unit_file_find_dirs(
    original_root: Option<&str>,
    unit_path_cache: Option<&HashSet<String>>,
    lookup_path: &[String],
    name: &str,
    suffix: &str,
    dirs: &mut Vec<String>,
) {
    let mut candidates = Vec::new();
    let _ = unit_file_expand_dropin_names(name, &mut candidates);
    for p in lookup_path {
        for c in &candidates {
            let path = format!("{p}/{c}{suffix}");
            if unit_path_cache.is_some_and(|cache| !cache.contains(&path)) {
                continue;
            }
            // A failure is only about the less specific names in this directory.
            if unit_file_add_dir(original_root, &path, dirs).is_err() {
                break;
            }
        }
    }
}

/// The drop-ins for a unit with these names, from directories like `NAME.d` if `dir_suffix` is
/// `.d`. The cache lists the directories that exist.
#[expect(
    clippy::implicit_hasher,
    reason = "callers without a cache pass None, which would have to name a hasher then"
)]
pub fn unit_file_find_dropin_paths<'a>(
    original_root: Option<&str>,
    lookup_path: &[String],
    unit_path_cache: Option<&HashSet<String>>,
    dir_suffix: &str,
    file_suffix: Option<&str>,
    name: Option<&'a str>,
    aliases: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>> {
    let mut dirs = Vec::new();
    let mut find = |n: &str| {
        unit_file_find_dirs(
            original_root,
            unit_path_cache,
            lookup_path,
            n,
            dir_suffix,
            &mut dirs,
        )
    };
    let mut any = None;
    for n in name.into_iter().chain(aliases) {
        find(n);
        any.get_or_insert(n);
    }
    // All the names are of the same type. Its drop-ins are the most generic ones and come last.
    if let Some(n) = any {
        let kind = unit_name_to_type(n).ok_or_else(|| {
            log_error!("Failed to derive unit type from unit name: {n}");
            Errno::EINVAL
        })?;
        find(kind.as_str());
    }
    if dirs.is_empty() {
        return Ok(Vec::new());
    }
    conf_files_list_strv(file_suffix, None, ConfFilesFlags::WARN, &dirs)
        .map_err(|e| log_warning_errno!(e, "Failed to create the list of configuration files"))
}

#[cfg(test)]
#[path = "tests/dropin.rs"]
mod tests;
