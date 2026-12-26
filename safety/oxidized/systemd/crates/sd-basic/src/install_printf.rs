//! Specifiers in [Install] sections.

use crate::errno::Result;
use crate::install::InstallInfo;
use crate::runtime_scope::RuntimeScope;
use crate::specifier::{
    Specifier, SpecifierData, common_creds_specifiers, common_system_specifiers, specifier_printf,
};
use crate::unit_name::{
    UNIT_NAME_MAX, UnitNameFlags, unit_name_is_valid, unit_name_replace_instance,
    unit_name_to_instance, unit_name_to_prefix, unit_name_to_prefix_and_instance,
};

type Data<'a> = SpecifierData<'a>;
type Root<'a> = Option<&'a str>;

fn specifier_prefix_and_instance(
    _: char,
    _: Data<'_>,
    _: Root<'_>,
    i: &InstallInfo,
) -> Result<Option<String>> {
    let mut prefix = unit_name_to_prefix_and_instance(&i.name)?;
    if prefix.ends_with('@') {
        prefix.push_str(i.default_instance.as_deref().unwrap_or_default());
    }
    Ok(Some(prefix))
}

fn specifier_name(_: char, _: Data<'_>, _: Root<'_>, i: &InstallInfo) -> Result<Option<String>> {
    match &i.default_instance {
        Some(instance) if unit_name_is_valid(&i.name, UnitNameFlags::TEMPLATE) => {
            unit_name_replace_instance(&i.name, instance).map(Some)
        }
        _ => Ok(Some(i.name.clone())),
    }
}

fn specifier_prefix(_: char, _: Data<'_>, _: Root<'_>, i: &InstallInfo) -> Result<Option<String>> {
    unit_name_to_prefix(&i.name).map(Some)
}

fn specifier_instance(
    _: char,
    _: Data<'_>,
    _: Root<'_>,
    i: &InstallInfo,
) -> Result<Option<String>> {
    let (_, instance) = unit_name_to_instance(&i.name)?;
    Ok(instance
        .filter(|s| !s.is_empty())
        .or_else(|| i.default_instance.clone()))
}

fn specifier_last_component(
    _: char,
    _: Data<'_>,
    _: Root<'_>,
    i: &InstallInfo,
) -> Result<Option<String>> {
    let prefix = unit_name_to_prefix(&i.name)?;
    Ok(Some(
        prefix
            .rsplit_once('-')
            .map_or(prefix.as_str(), |(_, last)| last)
            .to_owned(),
    ))
}

pub fn install_name_printf(
    scope: RuntimeScope,
    info: &InstallInfo,
    format: &str,
) -> Result<String> {
    let table: Vec<_> = [
        Specifier::plain('i', specifier_instance),
        Specifier::plain('j', specifier_last_component),
        Specifier::plain('n', specifier_name),
        Specifier::plain('N', specifier_prefix_and_instance),
        Specifier::plain('p', specifier_prefix),
    ]
    .into_iter()
    .chain(common_system_specifiers())
    .chain(common_creds_specifiers(scope))
    .collect();
    specifier_printf(format, UNIT_NAME_MAX, &table, info.root.as_deref(), info)
}

#[cfg(test)]
#[path = "tests/install_printf.rs"]
mod tests;
