//! `src/core/unit-printf.c`: specifiers in unit files.

use sd_basic::Result;
use sd_basic::env_util::sc_arg_max;
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::specifier::{
    Specifier, SpecifierData, common_creds_specifiers, common_system_specifiers,
    common_tmp_specifiers, specifier_printf, specifier_real_directory, specifier_real_path,
    specifier_string, specifier_user_home, specifier_user_shell,
};
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::unit_name::{
    UNIT_NAME_MAX, unit_name_path_unescape, unit_name_to_path, unit_name_to_prefix,
    unit_name_to_prefix_and_instance, unit_name_unescape,
};

use crate::cgroup::unit_get_cgroup_path_with_fallback;
use crate::manager::Manager;
use crate::unit::UnitIdx;

/// `LONG_LINE_MAX`
const LONG_LINE_MAX: usize = 1024 * 1024;
/// `FDNAME_MAX`, and `CREDENTIAL_NAME_MAX` as well.
const FDNAME_MAX: usize = 255;

type Data<'a> = (&'a Manager, UnitIdx);
type Expansion = Result<Option<String>>;

fn specifier_prefix_and_instance(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    (m, u): &Data,
) -> Expansion {
    unit_name_to_prefix_and_instance(&m[*u].id).map(Some)
}

fn specifier_prefix(_: char, _: SpecifierData, _: Option<&str>, (m, u): &Data) -> Expansion {
    unit_name_to_prefix(&m[*u].id).map(Some)
}

fn specifier_prefix_unescaped(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    (m, u): &Data,
) -> Expansion {
    unit_name_unescape(&unit_name_to_prefix(&m[*u].id)?).map(Some)
}

fn specifier_instance_unescaped(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    (m, u): &Data,
) -> Expansion {
    unit_name_unescape(m[*u].instance.as_deref().unwrap_or("")).map(Some)
}

fn last_component((m, u): &Data) -> Result<String> {
    let prefix = unit_name_to_prefix(&m[*u].id)?;
    Ok(match prefix.rsplit_once('-') {
        Some((_, last)) => last.to_owned(),
        None => prefix,
    })
}

fn specifier_last_component(_: char, _: SpecifierData, _: Option<&str>, data: &Data) -> Expansion {
    last_component(data).map(Some)
}

fn specifier_last_component_unescaped(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    data: &Data,
) -> Expansion {
    unit_name_unescape(&last_component(data)?).map(Some)
}

fn specifier_filename(_: char, _: SpecifierData, _: Option<&str>, (m, u): &Data) -> Expansion {
    match &m[*u].instance {
        Some(instance) => unit_name_path_unescape(instance).map(Some),
        None => unit_name_to_path(&m[*u].id).map(Some),
    }
}

fn bad_specifier((m, u): &Data, specifier: char) {
    log_unit_warning!(
        m,
        *u,
        "Specifier '%{specifier}' used in unit configuration, which is deprecated. \
         Please update your unit file, as it does not work as intended."
    );
}

fn specifier_cgroup(c: char, _: SpecifierData, _: Option<&str>, data: &Data) -> Expansion {
    bad_specifier(data, c);
    unit_get_cgroup_path_with_fallback(data.0, data.1).map(Some)
}

fn specifier_cgroup_root(c: char, _: SpecifierData, _: Option<&str>, data: &Data) -> Expansion {
    bad_specifier(data, c);
    Ok(Some(data.0.cgroup_root.clone()))
}

fn specifier_cgroup_slice(c: char, _: SpecifierData, _: Option<&str>, data: &Data) -> Expansion {
    bad_specifier(data, c);
    let (m, u) = *data;
    match m[u].slice_idx() {
        Some(slice) => unit_get_cgroup_path_with_fallback(m, slice).map(Some),
        None => Ok(Some(m.cgroup_root.clone())),
    }
}

/// `T` is an [`ExecDirectoryType`].
fn specifier_special_directory<const T: usize>(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    (m, _): &Data,
) -> Expansion {
    Ok(m.prefix[T].clone())
}

fn specifier_credentials_dir(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    (m, u): &Data,
) -> Expansion {
    let prefix = m.prefix[ExecDirectoryType::Runtime as usize]
        .as_deref()
        .unwrap_or("");
    Ok(Some(format!("{prefix}/credentials/{}", m[*u].id)))
}

fn specifier_shared_data_dir(
    _: char,
    _: SpecifierData,
    _: Option<&str>,
    (m, _): &Data,
) -> Expansion {
    let path = if m.is_system() {
        SdPath::SystemShared
    } else {
        SdPath::UserShared
    };
    sd_path_lookup(path, None).map(Some)
}

/// Only the specifiers that make sense in unit names.
///
/// * `%n`: the full ID of the unit, `foo-aaa@bar.service`
/// * `%N`: the ID without the suffix, `foo-aaa@bar`
/// * `%p`: the prefix, `foo-aaa`
/// * `%i`: the instance, `bar`
/// * `%j`: the last component of the prefix, `aaa`
pub fn unit_name_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    let mut table = vec![
        Specifier::new('i', specifier_string, m[u].instance.as_deref()),
        Specifier::plain('j', specifier_last_component),
        Specifier::new('n', specifier_string, m[u].id.as_str()),
        Specifier::plain('N', specifier_prefix_and_instance),
        Specifier::plain('p', specifier_prefix),
    ];
    table.extend(common_system_specifiers());
    table.extend(common_creds_specifiers(m.runtime_scope));
    specifier_printf(text, UNIT_NAME_MAX, &table, None, &(m, u))
}

/// Like [`unit_name_printf`], plus the specifiers with unescaped strings and
/// with directories. Fails with `ENAMETOOLONG` if the result is longer than
/// `max_length`.
///
/// There can be no specifier for something that another setting of the unit
/// changes, as its meaning would depend on the order of the two.
pub fn unit_full_printf_full(
    m: &Manager,
    u: UnitIdx,
    text: &str,
    max_length: usize,
) -> Result<String> {
    const CACHE: usize = ExecDirectoryType::Cache as usize;
    const CONFIGURATION: usize = ExecDirectoryType::Configuration as usize;
    const LOGS: usize = ExecDirectoryType::Logs as usize;
    const STATE: usize = ExecDirectoryType::State as usize;
    const RUNTIME: usize = ExecDirectoryType::Runtime as usize;

    let fragment_path = m[u].fragment_path.as_deref();
    let mut table = vec![
        Specifier::new('i', specifier_string, m[u].instance.as_deref()),
        Specifier::plain('I', specifier_instance_unescaped),
        Specifier::plain('j', specifier_last_component),
        Specifier::plain('J', specifier_last_component_unescaped),
        Specifier::new('n', specifier_string, m[u].id.as_str()),
        Specifier::plain('N', specifier_prefix_and_instance),
        Specifier::plain('p', specifier_prefix),
        Specifier::plain('P', specifier_prefix_unescaped),
        Specifier::plain('f', specifier_filename),
        Specifier::new('y', specifier_real_path, fragment_path),
        Specifier::new('Y', specifier_real_directory, fragment_path),
        Specifier::plain('c', specifier_cgroup),
        Specifier::plain('r', specifier_cgroup_slice),
        Specifier::plain('R', specifier_cgroup_root),
        Specifier::plain('C', specifier_special_directory::<CACHE>),
        Specifier::plain('d', specifier_credentials_dir),
        Specifier::plain('D', specifier_shared_data_dir),
        Specifier::plain('E', specifier_special_directory::<CONFIGURATION>),
        Specifier::plain('L', specifier_special_directory::<LOGS>),
        Specifier::plain('S', specifier_special_directory::<STATE>),
        Specifier::plain('t', specifier_special_directory::<RUNTIME>),
        Specifier::plain('h', specifier_user_home),
        Specifier::plain('s', specifier_user_shell),
    ];
    table.extend(common_system_specifiers());
    table.extend(common_creds_specifiers(m.runtime_scope));
    table.extend(common_tmp_specifiers());
    specifier_printf(text, max_length, &table, None, &(m, u))
}

pub fn unit_full_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    unit_full_printf_full(m, u, text, LONG_LINE_MAX)
}

pub fn unit_path_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    unit_full_printf_full(m, u, text, libc::PATH_MAX as usize - 1)
}

pub fn unit_fd_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    unit_full_printf_full(m, u, text, FDNAME_MAX)
}

pub fn unit_cred_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    unit_full_printf_full(m, u, text, FDNAME_MAX)
}

/// For what becomes the environment or arguments of a process.
pub fn unit_env_printf(m: &Manager, u: UnitIdx, text: &str) -> Result<String> {
    unit_full_printf_full(m, u, text, sc_arg_max())
}
