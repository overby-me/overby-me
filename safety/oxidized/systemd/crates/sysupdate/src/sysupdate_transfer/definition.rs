//! Reading and checking the files `*.transfer`.

use sd_basic::conf_log;
use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_bool, config_parse_enum,
    config_parse_enum_with_default, config_parse_many_full, config_parse_strv,
    config_parse_tristate, config_parse_uint64, config_parse_value,
};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::gpt::SD_GPT_LINUX_GENERIC;
use sd_basic::id128::sd_id128_from_string;
use sd_basic::log::{LOG_ERR, LOG_INFO, LOG_WARNING, SyntaxLocation};
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_mode, safe_atou64, safe_atoux64};
use sd_basic::path_util::{
    filename_is_valid, path_extract_filename, path_is_absolute, path_is_normalized, path_startswith,
};
use sd_basic::string_util::{VersionFlags, version_is_valid};
use sd_basic::strv::strv_uniq;
use sd_basic::web_util::{file_url_is_valid, http_url_is_valid};
use sd_basic::{Errno, Result, conf_log_errno_field, log_error_errno};
use sd_shared::gpt::{gpt_partition_type_from_string, gpt_partition_type_from_uuid};

use crate::sysupdate_config::{config_parse_url_specifiers_many, expand_specifiers};
use crate::sysupdate_feature::Features;
use crate::sysupdate_pattern::{pattern_skip_glob_directory_prefix, pattern_valid};
use crate::sysupdate_resource::{
    PathRelativeTo, Resource, ResourceSide, ResourceType, resource_has_glob_directory_pattern,
    resource_resolve_path,
};

use super::Transfer;

const DEFAULT_FILE_INSTANCES_MAX: u64 = 3;

const NAME_MAX: usize = libc::NAME_MAX as usize;
const PATH_MAX: usize = libc::PATH_MAX as usize;

/// What a file is read into.
struct Definition<'a> {
    t: &'a mut Transfer,
    root: Option<&'a str>,
    source_type: Option<ResourceType>,
    target_type: Option<ResourceType>,
}

/// `ProtectVersion=` and `MinVersion=`. `None` if it is not valid, which was logged then.
fn parse_version(c: &ParseContext<'_>, root: Option<&str>) -> Option<String> {
    let resolved = expand_specifiers(c, root, c.rvalue, NAME_MAX, c.rvalue)?;
    if !version_is_valid(
        &resolved,
        VersionFlags::ALLOW_UNDERSCORE | VersionFlags::ALLOW_PLUS,
    ) {
        conf_log!(
            c,
            LOG_WARNING,
            "{}= string is not valid, ignoring: {resolved}",
            c.lvalue
        );
        return None;
    }
    Some(resolved)
}

fn config_parse_protect_version(
    c: &ParseContext<'_>,
    protected_versions: &mut Vec<String>,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        protected_versions.clear();
    } else {
        protected_versions.extend(parse_version(c, root));
    }
    Ok(false)
}

fn config_parse_min_version(
    c: &ParseContext<'_>,
    version: &mut Option<String>,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *version = None;
    } else if let Some(v) = parse_version(c, root) {
        *version = Some(v);
    }
    Ok(false)
}

fn config_parse_current_symlink(
    c: &ParseContext<'_>,
    current_symlink: &mut Option<String>,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *current_symlink = None;
    } else if let Some(resolved) = expand_specifiers(c, root, c.rvalue, PATH_MAX - 1, c.rvalue)
        && let Ok(path) =
            path_simplify_and_warn(&resolved, PathSimplifyWarnFlags::empty(), c, c.lvalue)
    {
        *current_symlink = Some(path);
    }
    Ok(false)
}

fn config_parse_instances_max(c: &ParseContext<'_>, instances_max: &mut u64) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        // Back to the default, see transfer_read_definition().
        *instances_max = 0;
        return Ok(false);
    }
    match safe_atou64(rvalue) {
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse InstancesMax= value, ignoring: {rvalue}"
            );
        }
        Ok(i) if i < 2 => {
            conf_log!(
                c,
                LOG_WARNING,
                "InstancesMax= value must be at least 2, bumping: {rvalue}"
            );
            *instances_max = 2;
        }
        Ok(i) => *instances_max = i,
    }
    Ok(false)
}

fn config_parse_resource_pattern(
    c: &ParseContext<'_>,
    rr: &mut Resource,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        rr.patterns.clear();
        return Ok(false);
    }

    let refuse = |e: Errno, what: &str, resolved: &str| {
        conf_log!(c, LOG_ERR, "{what}, refusing: {resolved}");
        Err(e)
    };
    let mut rest = Some(c.rvalue);
    loop {
        let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_RELAX;
        let word = match extract_first_word(&mut rest, None, flags) {
            Ok(Some(word)) => word,
            Ok(None) => break,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to extract first pattern from MatchPattern=, ignoring: {}",
                    rest.unwrap_or("(null)")
                );
                return Ok(false);
            }
        };
        // Upstream's message has what follows the word, which is NULL after the last one.
        let complaint = rest.unwrap_or("(null)");
        let Some(resolved) = expand_specifiers(c, root, &word, NAME_MAX, complaint) else {
            return Ok(false);
        };

        let mut body = resolved.as_str();
        if let Some(b) = pattern_skip_glob_directory_prefix(&resolved) {
            if rr.side != ResourceSide::Source {
                return refuse(
                    Errno::EINVAL,
                    "'**/' prefix is only supported in a source MatchPattern=",
                    &resolved,
                );
            }
            // It is matched against the last component of the path.
            if !filename_is_valid(b) {
                return refuse(
                    Errno::EINVAL,
                    "The pattern after a '**/' prefix must be a valid filename",
                    &resolved,
                );
            }
            body = b;
        }

        // This refuses another such prefix in the rest.
        let valid = pattern_valid(body);
        if valid != Ok(true) {
            return refuse(
                valid.err().unwrap_or(Errno::EINVAL),
                "MatchPattern= string is not valid",
                &resolved,
            );
        }
        rr.patterns.push(resolved);
    }

    strv_uniq(&mut rr.patterns);
    Ok(false)
}

fn config_parse_resource_path(
    c: &ParseContext<'_>,
    rr: &mut Resource,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue == "auto" {
        rr.path_auto = true;
        rr.path = None;
        return Ok(false);
    }
    // Whether this should be a path or a URL is not known yet, so transfer_read_definition() validates it.
    if let Some(resolved) = expand_specifiers(c, root, c.rvalue, PATH_MAX - 1, c.rvalue) {
        rr.path_auto = false;
        rr.path = Some(resolved);
    }
    Ok(false)
}

fn config_parse_resource_ptype(c: &ParseContext<'_>, rr: &mut Resource) -> Result<bool> {
    if c.rvalue.is_empty() {
        rr.partition_type = None;
        return Ok(false);
    }
    match gpt_partition_type_from_string(c.rvalue) {
        Ok(t) => rr.partition_type = Some(t),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse partition type, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn config_parse_partition_uuid(c: &ParseContext<'_>, t: &mut Transfer) -> Result<bool> {
    if c.rvalue.is_empty() {
        t.partition_uuid = None;
        return Ok(false);
    }
    match sd_id128_from_string(c.rvalue) {
        Ok(id) => t.partition_uuid = Some(id),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse partition UUID, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn config_parse_partition_flags(c: &ParseContext<'_>, t: &mut Transfer) -> Result<bool> {
    if c.rvalue.is_empty() {
        t.partition_flags = None;
        return Ok(false);
    }
    match safe_atoux64(c.rvalue) {
        Ok(flags) => t.partition_flags = Some(flags),
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse partition flags, ignoring: {}",
                c.rvalue
            );
        }
    }
    Ok(false)
}

fn config_parse_resource_type(c: &ParseContext<'_>, t: &mut Option<ResourceType>) -> Result<bool> {
    config_parse_enum(c, t, |s| ResourceType::from_string(s).map(Some))
}

fn config_parse_resource_path_relto(c: &ParseContext<'_>, p: &mut PathRelativeTo) -> Result<bool> {
    config_parse_enum_with_default(c, p, PathRelativeTo::from_string, PathRelativeTo::Root)
}

fn config_parse_mode(c: &ParseContext<'_>, mode: &mut Option<libc::mode_t>) -> Result<bool> {
    config_parse_value(c, mode, |s| parse_mode(s).map(Some))
}

sd_basic::config_items! {
    fn transfer_lookup<'a>(d: &mut Definition<'a>) {
        "Transfer.MinVersion": |c, d| config_parse_min_version(c, &mut d.t.min_version, d.root);
        "Transfer.ProtectVersion": |c, d| config_parse_protect_version(c, &mut d.t.protected_versions, d.root);
        "Transfer.Verify": config_parse_bool => d.t.verify;
        "Transfer.ChangeLog": |c, d| config_parse_url_specifiers_many(c, &mut d.t.changelog, d.root);
        "Transfer.AppStream": |c, d| config_parse_url_specifiers_many(c, &mut d.t.appstream, d.root);
        "Transfer.Features": config_parse_strv => d.t.features;
        "Transfer.RequisiteFeatures": config_parse_strv => d.t.requisite_features;
        "Source.Type": config_parse_resource_type => d.source_type;
        "Source.Path": |c, d| config_parse_resource_path(c, &mut d.t.source, d.root);
        "Source.PathRelativeTo": config_parse_resource_path_relto => d.t.source.path_relative_to;
        "Source.MatchPattern": |c, d| config_parse_resource_pattern(c, &mut d.t.source, d.root);
        "Target.Type": config_parse_resource_type => d.target_type;
        "Target.Path": |c, d| config_parse_resource_path(c, &mut d.t.target, d.root);
        "Target.PathRelativeTo": config_parse_resource_path_relto => d.t.target.path_relative_to;
        "Target.MatchPattern": |c, d| config_parse_resource_pattern(c, &mut d.t.target, d.root);
        "Target.MatchPartitionType": config_parse_resource_ptype => d.t.target;
        "Target.PartitionUUID": |c, d| config_parse_partition_uuid(c, d.t);
        "Target.PartitionFlags": |c, d| config_parse_partition_flags(c, d.t);
        "Target.PartitionNoAuto": config_parse_tristate => d.t.no_auto;
        "Target.PartitionGrowFileSystem": config_parse_tristate => d.t.growfs;
        "Target.PartitionZeroFill": config_parse_tristate => d.t.zero_fill;
        "Target.ReadOnly": config_parse_tristate => d.t.read_only;
        "Target.Mode": config_parse_mode => d.t.mode;
        "Target.TriesLeft": config_parse_uint64 => d.t.tries_left;
        "Target.TriesDone": config_parse_uint64 => d.t.tries_done;
        "Target.InstancesMax": config_parse_instances_max => d.t.instances_max;
        "Target.RemoveTemporary": config_parse_bool => d.t.remove_temporary;
        "Target.CurrentSymlink": |c, d| config_parse_current_symlink(c, &mut d.t.current_symlink, d.root);
    }
}

fn transfer_decide_if_enabled(t: &Transfer, known_features: &Features) -> bool {
    // Missing features are implicitly disabled.
    let enabled = |id: &String| known_features.get(id).is_some_and(|f| f.enabled);
    t.requisite_features.iter().all(enabled)
        && (t.features.is_empty() || t.features.iter().any(enabled))
}

/// The type of a target that has none.
fn default_target_type(source: ResourceType, path: Option<&str>) -> ResourceType {
    match source {
        ResourceType::UrlFile | ResourceType::RegularFile | ResourceType::Partition => {
            if path.is_some_and(|p| path_startswith(p, "/dev/").is_some()) {
                ResourceType::Partition
            } else {
                ResourceType::RegularFile
            }
        }
        ResourceType::UrlTar | ResourceType::Tar | ResourceType::Directory => {
            ResourceType::Directory
        }
        ResourceType::Subvolume => ResourceType::Subvolume,
    }
}

/// Logs what is wrong with the file as a whole.
fn refuse(path: &str, message: &str) -> Errno {
    let at = SyntaxLocation {
        unit: None,
        config_file: Some(path),
        config_line: 1,
    };
    conf_log!(at, LOG_ERR, "{message}");
    Errno::EINVAL
}

fn verify_types(
    t: &mut Transfer,
    source: Option<ResourceType>,
    target: Option<ResourceType>,
    path: &str,
) -> Result {
    use ResourceType as T;
    let Some(source) = source.filter(|t| t.is_source()) else {
        return Err(refuse(
            path,
            "Source Type= must be one of url-file, url-tar, tar, regular-file, directory, subvolume.",
        ));
    };
    t.source.resource_type = source;

    let target = target.unwrap_or_else(|| default_target_type(source, t.target.path.as_deref()));
    if !target.is_target() {
        return Err(refuse(
            path,
            "Target Type= must be one of partition, regular-file, directory, subvolume.",
        ));
    }
    t.target.resource_type = target;
    if target == T::Partition {
        t.target
            .partition_type
            .get_or_insert_with(|| gpt_partition_type_from_uuid(SD_GPT_LINUX_GENERIC));
    }

    let compatible = if matches!(source, T::UrlFile | T::Partition | T::RegularFile) {
        matches!(target, T::Partition | T::RegularFile)
    } else {
        matches!(target, T::Directory | T::Subvolume)
    };
    if !compatible {
        return Err(refuse(
            path,
            &format!(
                "Target type '{target}' is incompatible with source type '{source}', refusing."
            ),
        ));
    }
    Ok(())
}

fn verify_source(rr: &Resource, has_transfer_source: bool, path: &str) -> Result {
    if rr.path.is_none() && !rr.path_auto {
        return Err(refuse(path, "Source specification lacks Path=."));
    }
    if rr.path_relative_to == PathRelativeTo::Explicit && !has_transfer_source {
        return Err(refuse(
            path,
            "PathRelativeTo=explicit requires --transfer-source= to be specified.",
        ));
    }
    Ok(())
}

fn verify_source_path(rr: &Resource, path: &str) -> Result {
    if let Some(p) = &rr.path {
        if rr.resource_type.is_filesystem() && (!path_is_absolute(p) || !path_is_normalized(p)) {
            return Err(refuse(
                path,
                &format!("Source path is not a normalized, absolute path: {p}"),
            ));
        }
        // file:// is not official. It is mostly for tests, which need no HTTP server that way.
        if rr.resource_type.is_url() && !http_url_is_valid(p) && !file_url_is_valid(p) {
            return Err(refuse(
                path,
                &format!("Source path is not a valid HTTP or HTTPS URL: {p}"),
            ));
        }
    }
    if rr.patterns.is_empty() {
        return Err(refuse(path, "Source specification lacks MatchPattern=."));
    }
    if matches!(
        rr.resource_type,
        ResourceType::Directory | ResourceType::Subvolume
    ) && resource_has_glob_directory_pattern(rr)
    {
        return Err(refuse(
            path,
            "MatchPattern= with '**/' prefix is not supported for source Type=directory and Type=subvolume, refusing.",
        ));
    }
    Ok(())
}

fn verify_target_path(rr: &Resource, path: &str) -> Result {
    if rr.path.is_none() && !rr.path_auto {
        return Err(refuse(path, "Target specification lacks Path= field."));
    }
    if let Some(p) = &rr.path
        && (!path_is_absolute(p) || !path_is_normalized(p))
    {
        return Err(refuse(
            path,
            &format!("Target path is not a normalized, absolute path: {p}"),
        ));
    }
    Ok(())
}

pub fn transfer_read_definition(
    t: &mut Transfer,
    root: Option<&str>,
    transfer_source: Option<&str>,
    path: &str,
    dirs: &[&str],
    known_features: &Features,
) -> Result {
    let filename = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{path}'"))?;

    let mut d = Definition {
        t: &mut *t,
        root,
        source_type: None,
        target_type: None,
    };
    config_parse_many_full(
        &[path.to_string()],
        dirs,
        &format!("{filename}.d"),
        root,
        None,
        Some(&["Transfer", "Source", "Target"]),
        &config_item_perf_lookup(transfer_lookup),
        ConfigParseFlags::WARN,
        &mut d,
    )?;
    let (source_type, target_type) = (d.source_type, d.target_type);

    // The caller has looked for files with these suffixes only.
    t.id = filename
        .strip_suffix(".transfer")
        .or_else(|| filename.strip_suffix(".conf"))
        .unwrap_or(&filename)
        .to_string();
    t.enabled = transfer_decide_if_enabled(t, known_features);

    verify_types(t, source_type, target_type, path)?;
    verify_source(&t.source, transfer_source.is_some(), path)?;
    if t.target.path_relative_to == PathRelativeTo::Explicit {
        return Err(refuse(
            path,
            "PathRelativeTo=explicit can only be used in source specifications.",
        ));
    }
    verify_source_path(&t.source, path)?;
    verify_target_path(&t.target, path)?;

    if t.target.patterns.is_empty() {
        let at = SyntaxLocation {
            unit: None,
            config_file: Some(path),
            config_line: 1,
        };
        conf_log!(
            at,
            LOG_INFO,
            "Target specification lacks MatchPattern= expression. Assuming same value as in source specification."
        );
        // The glob directory prefix is for finding files, the layout is not the same at the target. Without it there may
        // be duplicates.
        t.target.patterns = t
            .source
            .patterns
            .iter()
            .map(|p| {
                pattern_skip_glob_directory_prefix(p)
                    .unwrap_or(p)
                    .to_string()
            })
            .collect();
        strv_uniq(&mut t.target.patterns);
    }

    if let Some(symlink) = &t.current_symlink
        && !t.target.resource_type.is_filesystem()
        && !path_is_absolute(symlink)
    {
        return Err(refuse(
            path,
            &format!("Current symlink must be absolute path if target is partition: {symlink}"),
        ));
    }

    // Partitions are limited by their number.
    if t.instances_max == 0 {
        t.instances_max = if t.target.resource_type == ResourceType::Partition {
            u64::MAX
        } else {
            DEFAULT_FILE_INSTANCES_MAX
        };
    }
    Ok(())
}

/// Finds the block device for `Path=auto`, and the one behind a directory where we need a block device, so that users can
/// refer to them by mount point.
pub fn transfer_resolve_paths(
    t: &mut Transfer,
    root: Option<&str>,
    transfer_source: Option<&str>,
    node: Option<&str>,
) -> Result {
    resource_resolve_path(&mut t.source, root, transfer_source, node)?;
    resource_resolve_path(&mut t.target, root, None, node)
}
