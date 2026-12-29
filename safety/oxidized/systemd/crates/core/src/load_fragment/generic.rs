//! The [Unit] section, and parsers for strings and paths that several sections share.

use sd_basic::condition::{Condition, ConditionType};
use sd_basic::conf_parser::{
    ParseContext, config_parse_path, config_parse_string, config_parse_strv,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::path_util::{path_equal, path_join, path_startswith};
use sd_basic::reboot_util::reboot_parameter_is_valid;
use sd_basic::string_util::WHITESPACE;
use sd_basic::unit_def::UnitDependency;
use sd_basic::unit_file::unit_file_find_fragment;
use sd_basic::unit_name::{
    UnitNameFlags, unit_name_is_valid, unit_name_prefix_equal, unit_name_to_type,
};
use sd_basic::web_util::documentation_url_is_valid;
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field};

use super::util::{Field, INVALID_SYNTAX, expanded, expanded_unquoted, next_word};
use crate::manager::Manager;
use crate::unit::{
    UnitDependencyMask, UnitIdx, UnitMountDependencyType, unit_add_dependency_by_name,
    unit_add_mounts_for,
};
use crate::unit_printf::{unit_full_printf, unit_name_printf, unit_path_printf};

pub fn contains_instance_specifier_superset(s: &str) -> bool {
    let Some((_, p)) = s.split_once('@') else {
        return false;
    };
    let p = p.rsplit_once('.').map_or(p, |(p, _)| p);
    // Exactly the instance is not a superset of it.
    if p == "%i" {
        return false;
    }
    let mut percent = false;
    for b in p.bytes() {
        if b == b'%' {
            percent = !percent;
        } else if percent {
            if matches!(b, b'n' | b'N' | b'i') {
                return true;
            }
            percent = false;
        }
    }
    false
}

/// Whether a template depends on an instance of itself whose name includes the own one, which would
/// instantiate units without end. `name` is `format` with the specifiers replaced.
pub fn unit_is_likely_recursive_template_dependency(
    m: &Manager,
    u: UnitIdx,
    name: &str,
    format: &str,
) -> Result<bool> {
    if !unit_name_is_valid(name, UnitNameFlags::INSTANCE)
        || !unit_name_prefix_equal(&m[u].id, name)
        || Some(m[u].unit_type()) != unit_name_to_type(name)
    {
        return Ok(false);
    }
    // With a unit file of its own the instance need not have the same dependency.
    let (Some(ids), Some(names)) = (&m.unit_id_map, &m.unit_name_map) else {
        return Ok(false);
    };
    let (fragment_path, _) = unit_file_find_fragment(ids, names, name, false)?;
    Ok(
        path_equal_or_unset(m[u].fragment_path.as_deref(), fragment_path)
            && contains_instance_specifier_superset(format),
    )
}

fn path_equal_or_unset(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => path_equal(a, b),
        (a, b) => a == b,
    }
}

/// `ltype` is the type of the dependency.
pub fn config_parse_unit_deps(c: &ParseContext<'_>, m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let d = UnitDependency::ALL[c.ltype as usize];
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p, ExtractFlags::RETAIN_ESCAPE, INVALID_SYNTAX) {
        let Some(k) = expanded(c, unit_name_printf(m, u, &word), &word) else {
            continue;
        };
        match unit_is_likely_recursive_template_dependency(m, u, &k, &word) {
            Err(e) => {
                conf_log_errno!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to determine if '{k}' is a recursive dependency, ignoring"
                );
                continue;
            }
            Ok(true) => {
                conf_log!(
                    c,
                    LOG_DEBUG,
                    "Dropping dependency {d}={word} that likely leads to infinite recursion."
                );
                continue;
            }
            Ok(false) => {}
        }
        if let Err(e) = unit_add_dependency_by_name(m, u, d, &k, true, UnitDependencyMask::FILE) {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to add dependency on {k}, ignoring"
            );
        }
    }
    Ok(false)
}

pub fn config_parse_obsolete_unit_deps(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let d = UnitDependency::ALL[c.ltype as usize];
    conf_log!(
        c,
        LOG_WARNING,
        "Unit dependency type {}= is obsolete, replacing by {d}=, please update your unit file",
        c.lvalue
    );
    config_parse_unit_deps(c, m, u)
}

pub fn config_parse_unit_string_printf(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Option<String>>,
) -> Result<bool> {
    let Some(k) = expanded(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    config_parse_string(&ParseContext { rvalue: &k, ..*c }, field(&mut m[u]))
}

pub fn config_parse_reboot_parameter(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Option<String>>,
) -> Result<bool> {
    let Some(k) = expanded(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    if !reboot_parameter_is_valid(&k) {
        conf_log!(c, LOG_WARNING, "Invalid reboot parameter '{k}', ignoring.");
        return Ok(false);
    }
    config_parse_string(&ParseContext { rvalue: &k, ..*c }, field(&mut m[u]))
}

pub fn config_parse_unit_strv_printf(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    let Some(k) = expanded(c, unit_full_printf(m, u, c.rvalue), c.rvalue) else {
        return Ok(false);
    };
    config_parse_strv(&ParseContext { rvalue: &k, ..*c }, field(&mut m[u]))
}

/// `ltype` tells whether a bad value is an error, `ENOEXEC`.
pub fn config_parse_unit_path_printf(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Option<String>>,
) -> Result<bool> {
    let k = match unit_path_printf(m, u, c.rvalue) {
        Ok(k) => k,
        Err(e) if c.ltype != 0 => {
            conf_log_errno!(
                c,
                LOG_ERR,
                e,
                "Failed to resolve unit specifiers in '{}'",
                c.rvalue
            );
            return Err(Errno::ENOEXEC);
        }
        e => {
            expanded(c, e, c.rvalue);
            return Ok(false);
        }
    };
    config_parse_path(&ParseContext { rvalue: &k, ..*c }, field(&mut m[u]))
}

pub fn config_parse_colon_separated_paths(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    loop {
        let word =
            match extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS) {
                Ok(Some(word)) => word,
                Ok(None) => return Ok(false),
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to extract first word, ignoring: {}",
                        c.rvalue
                    );
                    return Ok(false);
                }
            };
        let Some(k) = expanded(c, unit_path_printf(m, u, &word), &word) else {
            return Ok(false);
        };
        let Ok(k) = path_simplify_and_warn(&k, PathSimplifyWarnFlags::CHECK_ABSOLUTE, c, c.lvalue)
        else {
            return Ok(false);
        };
        field(&mut m[u]).push(k);
    }
}

pub fn config_parse_unit_path_strv_printf(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<String>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p, ExtractFlags::UNQUOTE, INVALID_SYNTAX) {
        let Some(k) = expanded(c, unit_path_printf(m, u, &word), &word) else {
            break;
        };
        let Ok(k) = path_simplify_and_warn(&k, PathSimplifyWarnFlags::CHECK_ABSOLUTE, c, c.lvalue)
        else {
            break;
        };
        field(&mut m[u]).push(k);
    }
    Ok(false)
}

pub(super) fn patch_var_run(c: &ParseContext<'_>, path: String) -> String {
    let Some(e) = path_startswith(&path, "/var/run/") else {
        return path;
    };
    let z = path_join(&["/run/", e]);
    conf_log!(
        c,
        LOG_NOTICE,
        "{}= references a path below legacy directory /var/run/, updating {path} → {z}; please update the unit file accordingly.",
        c.lvalue
    );
    z
}

/// `ltype` is the type of the condition, as for the following one.
pub fn config_parse_unit_condition_path(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<Condition>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let (trigger, rvalue) = c
        .rvalue
        .strip_prefix('|')
        .map_or((false, c.rvalue), |s| (true, s));
    let (negate, rvalue) = rvalue
        .strip_prefix('!')
        .map_or((false, rvalue), |s| (true, s));

    let Some(p) = expanded_unquoted(c, unit_path_printf(m, u, rvalue), rvalue) else {
        return Ok(false);
    };
    let Ok(p) = path_simplify_and_warn(&p, PathSimplifyWarnFlags::CHECK_ABSOLUTE, c, c.lvalue)
    else {
        return Ok(false);
    };
    let condition = Condition::new(ConditionType::ALL[c.ltype as usize], &p, trigger, negate);
    field(&mut m[u]).insert(0, condition);
    Ok(false)
}

pub fn config_parse_unit_condition_string(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
    field: Field<Vec<Condition>>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        field(&mut m[u]).clear();
        return Ok(false);
    }
    let strip = |s: &'_ str, prefix| {
        s.strip_prefix(prefix)
            .map(|rest| s.len() - rest.trim_start_matches(|b| WHITESPACE.contains(b)).len())
    };
    let mut rvalue = c.rvalue;
    let trigger = strip(rvalue, '|');
    rvalue = &rvalue[trigger.unwrap_or(0)..];
    let negate = strip(rvalue, '!');
    rvalue = &rvalue[negate.unwrap_or(0)..];

    let Some(s) = expanded(c, unit_full_printf(m, u, rvalue), rvalue) else {
        return Ok(false);
    };
    let condition = Condition::new(
        ConditionType::ALL[c.ltype as usize],
        &s,
        trigger.is_some(),
        negate.is_some(),
    );
    field(&mut m[u]).insert(0, condition);
    Ok(false)
}

pub fn config_parse_unit_mounts_for(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    let kind = UnitMountDependencyType::from_string(c.lvalue).ok_or(Errno::EINVAL)?;
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p, ExtractFlags::UNQUOTE, INVALID_SYNTAX) {
        let Some(resolved) = expanded(c, unit_path_printf(m, u, &word), &word) else {
            continue;
        };
        let flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
        let Ok(resolved) = path_simplify_and_warn(&resolved, flags, c, c.lvalue) else {
            continue;
        };
        if let Err(e) = unit_add_mounts_for(m, u, &resolved, UnitDependencyMask::FILE, kind) {
            conf_log_errno!(
                c,
                LOG_WARNING,
                e,
                "Failed to add requested mount '{resolved}', ignoring"
            );
        }
    }
    Ok(false)
}

pub fn config_parse_documentation(
    c: &ParseContext<'_>,
    m: &mut Manager,
    u: UnitIdx,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        m[u].documentation.clear();
        return Ok(false);
    }
    config_parse_unit_strv_printf(c, m, u, |u| &mut u.documentation)?;
    m[u].documentation.retain(|url| {
        let valid = documentation_url_is_valid(url);
        if !valid {
            conf_log!(c, LOG_WARNING, "Invalid URL, ignoring: {url}");
        }
        valid
    });
    Ok(false)
}
