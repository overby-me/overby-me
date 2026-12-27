//! `src/sysupdate/sysupdate-feature.c`: optional parts of an installation, which transfers can depend on.

use indexmap::IndexMap;

use sd_basic::condition::{Condition, ConditionType, condition_test_list};
use sd_basic::conf_parser::{
    ConfigParseFlags, ParseContext, config_item_perf_lookup, config_parse_bool,
    config_parse_many_full, config_parse_string, config_parse_tristate,
};
use sd_basic::path_util::path_extract_filename;
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;

use crate::sysupdate_config::{
    Definition, config_parse_condition, config_parse_url_specifiers,
    config_parse_url_specifiers_many, suggest_on_type_to_string,
};
use crate::sysupdate_util::feature_name_valid;

#[derive(Debug, Default)]
pub struct Feature {
    pub id: String,
    pub description: Option<String>,
    pub documentation: Vec<String>,
    pub appstream: Option<String>,
    pub enabled: bool,
    suggest: Option<bool>,
    suggest_on: Vec<Condition>,
}

/// By ID.
pub type Features = IndexMap<String, Feature>;

type D<'a> = Definition<'a, Feature>;

fn suggest_on(c: &ParseContext<'_>, d: &mut D<'_>, t: ConditionType) -> Result<bool> {
    config_parse_condition(c, &mut d.object.suggest_on, d.root, t)
}

sd_basic::config_items! {
    fn feature_lookup<'a>(d: &mut Definition<'a, Feature>) {
        "Feature.Description": config_parse_string => d.object.description;
        "Feature.Documentation": |c, d| config_parse_url_specifiers_many(c, &mut d.object.documentation, d.root);
        "Feature.AppStream": |c, d| config_parse_url_specifiers(c, &mut d.object.appstream, d.root);
        "Feature.Enabled": config_parse_bool => d.object.enabled;
        "Feature.Suggest": config_parse_tristate => d.object.suggest;
        "Feature.SuggestOnArchitecture": |c, d| suggest_on(c, d, ConditionType::Architecture);
        "Feature.SuggestOnFirmware": |c, d| suggest_on(c, d, ConditionType::Firmware);
        "Feature.SuggestOnVirtualization": |c, d| suggest_on(c, d, ConditionType::Virtualization);
        "Feature.SuggestOnHost": |c, d| suggest_on(c, d, ConditionType::Host);
        "Feature.SuggestOnFraction": |c, d| suggest_on(c, d, ConditionType::Fraction);
        "Feature.SuggestOnKernelCommandLine": |c, d| suggest_on(c, d, ConditionType::KernelCommandLine);
        "Feature.SuggestOnVersion": |c, d| suggest_on(c, d, ConditionType::Version);
        "Feature.SuggestOnCredential": |c, d| suggest_on(c, d, ConditionType::Credential);
        "Feature.SuggestOnSecurity": |c, d| suggest_on(c, d, ConditionType::Security);
        "Feature.SuggestOnOSRelease": |c, d| suggest_on(c, d, ConditionType::OsRelease);
        "Feature.SuggestOnMachineTag": |c, d| suggest_on(c, d, ConditionType::MachineTag);
    }
}

pub fn feature_read_definition(root: Option<&str>, path: &str, dirs: &[&str]) -> Result<Feature> {
    let filename = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{path}'"))?;
    let Some(id) = filename.strip_suffix(".feature") else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Feature file has bad suffix: {filename}"
        ));
    };
    if !feature_name_valid(id) {
        return Err(log_error_errno!(
            Errno::EINVAL,
            "Malformed feature filename '{filename}'"
        ));
    }

    let mut f = Feature::default();
    config_parse_many_full(
        &[path.to_string()],
        dirs,
        &format!("{filename}.d"),
        root,
        None,
        Some(&["Feature"]),
        &config_item_perf_lookup(feature_lookup),
        ConfigParseFlags::WARN,
        &mut Definition {
            object: &mut f,
            root,
        },
    )?;
    f.id = id.to_string();
    Ok(f)
}

/// `Suggest=` and `SuggestOn...=` of a feature or component. Without any it is not suggested.
pub(crate) fn is_suggested(suggest: Option<bool>, suggest_on: &[Condition]) -> Result<bool> {
    if let Some(suggest) = suggest {
        return Ok(suggest);
    }
    if suggest_on.is_empty() {
        return Ok(false);
    }
    let env: Vec<String> = std::env::vars_os()
        .map(|(k, v)| format!("{}={}", k.to_string_lossy(), v.to_string_lossy()))
        .collect();
    condition_test_list(
        &mut suggest_on.to_vec(),
        &env,
        suggest_on_type_to_string,
        None,
    )
}

pub fn feature_is_suggested(f: &Feature) -> Result<bool> {
    is_suggested(f.suggest, &f.suggest_on)
}
