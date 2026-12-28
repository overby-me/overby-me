//! Where unit files and generators are.

use crate::config::{LIBDIR, SYSTEM_DATA_UNIT_DIR, USER_DATA_UNIT_DIR};
use crate::env_util::{getenv, secure_getenv};
use crate::errno::{Errno, Result};
use crate::path_util::{
    empty_or_root, filename_is_valid, path_in_set, path_join, path_split_and_make_absolute,
    path_strv_make_absolute_cwd,
};
use crate::runtime_scope::RuntimeScope;
use crate::sd_path::{SdPath, sd_path_lookup, sd_path_lookup_strv};
use crate::stat_util::is_dir;
use crate::strv::{strv_extend_strv, strv_join, strv_uniq};
use crate::tmpfile_util::mkdtemp_malloc;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct LookupPathsFlags: u32 {
        const EXCLUDE_GENERATED = 1 << 0;
        const TEMPORARY_GENERATED = 1 << 1;
        /// Only for images that might be old.
        const SPLIT_USR = 1 << 2;
    }
}

/// All paths include the root directory.
#[derive(Debug, Default)]
pub struct LookupPaths {
    /// Where to look for unit files, by priority. This includes the special paths below.
    pub search_path: Vec<String>,

    /// Where symlinks are created and removed, and the administrator puts unit files.
    pub persistent_config: Option<String>,
    pub runtime_config: Option<String>,

    /// For the units of portable services.
    pub persistent_attached: Option<String>,
    pub runtime_attached: Option<String>,

    /// For the output of generators, which is removed whenever they run again.
    pub generator: Option<String>,
    pub generator_early: Option<String>,
    pub generator_late: Option<String>,

    /// For units created through the API. The files are removed when the unit is unloaded.
    pub transient: Option<String>,

    /// For drop-ins created by "systemctl set-property", except those of transient units.
    pub persistent_control: Option<String>,
    pub runtime_control: Option<String>,

    pub root_dir: Option<String>,

    /// Removed together with this object, if it is empty by then.
    pub temporary_dir: Option<String>,
}

impl Drop for LookupPaths {
    fn drop(&mut self) {
        if let Some(dir) = &self.temporary_dir {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

pub fn xdg_user_runtime_dir(suffix: Option<&str>) -> Result<String> {
    sd_path_lookup(SdPath::UserRuntime, suffix)
}

pub fn xdg_user_config_dir(suffix: Option<&str>) -> Result<String> {
    sd_path_lookup(SdPath::UserConfiguration, suffix)
}

pub fn xdg_user_data_dir(suffix: Option<&str>) -> Result<String> {
    sd_path_lookup(SdPath::UserShared, suffix)
}

pub fn xdg_user_state_dir(suffix: Option<&str>) -> Result<String> {
    sd_path_lookup(SdPath::UserStatePrivate, suffix)
}

/// The directories for configuration and for data. /etc/xdg/systemd/ is not one of them, unlike the
/// XDG base directory specification suggests, assuming that it is a symlink to /etc/systemd/.
pub fn user_search_dirs(suffix: Option<&str>) -> Result<(Vec<String>, Vec<String>)> {
    Ok((
        sd_path_lookup_strv(SdPath::SearchConfiguration, suffix)?,
        sd_path_lookup_strv(SdPath::SearchShared, suffix)?,
    ))
}

/// Of any service, since `$CONFIGURATION_DIRECTORY` is not looked at.
pub fn config_directory_generic(scope: RuntimeScope, suffix: &str) -> Result<String> {
    match scope {
        RuntimeScope::User => xdg_user_config_dir(Some(suffix)),
        RuntimeScope::System => Ok(path_join(&["/etc", suffix])),
        RuntimeScope::Global => Err(Errno::EINVAL),
    }
}

/// Of any service, since `$RUNTIME_DIRECTORY` is not looked at.
pub fn runtime_directory_generic(scope: RuntimeScope, suffix: &str) -> Result<String> {
    match scope {
        RuntimeScope::User => xdg_user_runtime_dir(Some(suffix)),
        RuntimeScope::System => Ok(path_join(&["/run", suffix])),
        RuntimeScope::Global => Err(Errno::EINVAL),
    }
}

/// Of any service, since `$STATE_DIRECTORY` is not looked at.
pub fn state_directory_generic(scope: RuntimeScope, suffix: &str) -> Result<String> {
    match scope {
        RuntimeScope::User => xdg_user_state_dir(Some(suffix)),
        RuntimeScope::System => Ok(path_join(&["/var/lib", suffix])),
        RuntimeScope::Global => Err(Errno::EINVAL),
    }
}

/// The one of our own service, from `$RUNTIME_DIRECTORY`, or else made with the suffix. Also tells
/// whether that was applied.
pub fn runtime_directory(scope: RuntimeScope, fallback_suffix: &str) -> Result<(String, bool)> {
    match secure_getenv("RUNTIME_DIRECTORY") {
        Some(e) => Ok((e, false)),
        None => Ok((runtime_directory_generic(scope, fallback_suffix)?, true)),
    }
}

/// A subdirectory of [`runtime_directory`], so that several instances do not collide.
pub fn runtime_directory_resolve(
    scope: RuntimeScope,
    suffix: &str,
    identifier: &str,
) -> Result<String> {
    if !filename_is_valid(identifier) {
        return Err(Errno::EINVAL);
    }
    Ok(path_join(&[
        &runtime_directory(scope, suffix)?.0,
        identifier,
    ]))
}

/// Also creates the directory, which the caller has to remove: the service manager only takes care
/// of the one above.
pub fn runtime_directory_make(
    scope: RuntimeScope,
    suffix: &str,
    identifier: &str,
) -> Result<String> {
    let dir = runtime_directory_resolve(scope, suffix, identifier)?;
    crate::mkdir::mkdir_p(&dir, 0o755)?;
    Ok(dir)
}

const USER_DATA_UNIT_PATHS: [&str; 5] = [
    "/usr/local/lib/systemd/user",
    "/usr/local/share/systemd/user",
    USER_DATA_UNIT_DIR,
    "/usr/lib/systemd/user",
    "/usr/share/systemd/user",
];
const USER_CONFIG_UNIT_PATHS: [&str; 1] = ["/etc/systemd/user"];

pub fn path_is_user_data_dir(path: &str) -> bool {
    path_in_set(path, &USER_DATA_UNIT_PATHS)
}

pub fn path_is_user_config_dir(path: &str) -> bool {
    path_in_set(path, &USER_CONFIG_UNIT_PATHS)
}

/// The base directory for what is generated or transient, `None` if there is none.
fn volatile_prefix(scope: RuntimeScope, tempdir: Option<&str>) -> Result<Option<String>> {
    let r = match (scope, tempdir) {
        (RuntimeScope::Global, _) => return Ok(None),
        (_, Some(dir)) => Ok(dir.into()),
        (RuntimeScope::System, None) => Ok("/run/systemd".into()),
        (RuntimeScope::User, None) => xdg_user_runtime_dir(Some("/systemd")),
    };
    match r {
        // There is no $XDG_RUNTIME_DIR.
        Err(Errno::ENXIO) => Ok(None),
        r => r.map(Some),
    }
}

/// The persistent and the runtime directory of a kind, which is appended to the name. Neither
/// exists for some, and the latter is missing if `$XDG_RUNTIME_DIR` is not set.
fn acquire_lookup_dirs(
    kind: &str,
    scope: RuntimeScope,
) -> Result<(Option<String>, Option<String>)> {
    match scope {
        RuntimeScope::System => Ok((
            Some(format!("/etc/systemd/system{kind}")),
            Some(format!("/run/systemd/system{kind}")),
        )),
        RuntimeScope::Global if kind.is_empty() => Ok((
            Some("/etc/systemd/user".into()),
            Some("/run/systemd/user".into()),
        )),
        RuntimeScope::Global => Ok((None, None)),
        RuntimeScope::User => {
            let suffix = format!("systemd/user{kind}");
            let persistent = xdg_user_config_dir(Some(&suffix))?;
            let runtime = match xdg_user_runtime_dir(Some(&suffix)) {
                Err(Errno::ENXIO) => None,
                r => Some(r?),
            };
            Ok((Some(persistent), runtime))
        }
    }
}

pub fn path_is_valid_search_path(path: &str) -> bool {
    path.is_empty() || !(path.starts_with(':') && path.len() > 1 || path.contains("::"))
}

/// The paths in the variable if it is set, and whether the usual ones shall follow, which a colon
/// at the end asks for.
fn get_paths_from_environ(var: &str) -> Result<Option<(Vec<String>, bool)>> {
    let Some(e) = getenv(var) else {
        return Ok(None);
    };
    if !path_is_valid_search_path(&e) {
        return Err(Errno::EINVAL);
    }
    Ok(Some((path_split_and_make_absolute(&e)?, e.ends_with(':'))))
}

pub fn lookup_paths_init(
    scope: RuntimeScope,
    flags: LookupPathsFlags,
    root_dir: Option<&str>,
) -> Result<LookupPaths> {
    let mut lp = LookupPaths::default();

    if let Some(root) = root_dir.filter(|_| !empty_or_root(root_dir)) {
        if scope == RuntimeScope::User {
            return Err(Errno::EINVAL);
        }
        if !is_dir(root, true)? {
            return Err(Errno::ENOTDIR);
        }
        lp.root_dir = Some(root.into());
    }

    if flags.contains(LookupPathsFlags::TEMPORARY_GENERATED) {
        let dir = mkdtemp_malloc(Some("/tmp/systemd-temporary-XXXXXX"))
            .map_err(|e| crate::log_debug_errno!(e, "Failed to create temporary directory"))?;
        lp.temporary_dir = Some(dir);
    }

    (lp.persistent_config, lp.runtime_config) = acquire_lookup_dirs("", scope)?;
    (lp.persistent_control, lp.runtime_control) = acquire_lookup_dirs(".control", scope)?;
    (lp.persistent_attached, lp.runtime_attached) = acquire_lookup_dirs(".attached", scope)?;

    if let Some(prefix) = volatile_prefix(scope, lp.temporary_dir.as_deref())? {
        if !flags.contains(LookupPathsFlags::EXCLUDE_GENERATED) {
            lp.generator = Some(path_join(&[&prefix, "generator"]));
            lp.generator_early = Some(path_join(&[&prefix, "generator.early"]));
            lp.generator_late = Some(path_join(&[&prefix, "generator.late"]));
        }
        lp.transient = Some(path_join(&[&prefix, "transient"]));
    }

    let (mut paths, append) =
        get_paths_from_environ("SYSTEMD_UNIT_PATH")?.unwrap_or((Vec::new(), true));
    if append {
        let special = |p: &Option<String>| p.clone();
        let fixed = |p: &str| Some(p.to_owned());
        // For user units we include share/ to comply with the XDG base directory specification, but
        // for the system lib/ only.
        match scope {
            RuntimeScope::System => paths.extend(
                [
                    special(&lp.persistent_control),
                    special(&lp.runtime_control),
                    special(&lp.transient),
                    special(&lp.generator_early),
                    special(&lp.persistent_config),
                    fixed("/etc/systemd/system"),
                    special(&lp.persistent_attached),
                    special(&lp.runtime_config),
                    fixed("/run/systemd/system"),
                    special(&lp.runtime_attached),
                    special(&lp.generator),
                    fixed("/usr/local/lib/systemd/system"),
                    fixed(SYSTEM_DATA_UNIT_DIR),
                    fixed("/usr/lib/systemd/system"),
                    fixed("/lib/systemd/system")
                        .filter(|_| flags.contains(LookupPathsFlags::SPLIT_USR)),
                    special(&lp.generator_late),
                ]
                .into_iter()
                .flatten(),
            ),
            RuntimeScope::Global => paths.extend(
                [
                    special(&lp.persistent_config),
                    fixed("/etc/systemd/user"),
                    special(&lp.runtime_config),
                    fixed("/run/systemd/user"),
                    fixed("/usr/local/share/systemd/user"),
                    fixed("/usr/share/systemd/user"),
                    fixed("/usr/local/lib/systemd/user"),
                    fixed(USER_DATA_UNIT_DIR),
                    fixed("/usr/lib/systemd/user"),
                ]
                .into_iter()
                .flatten(),
            ),
            RuntimeScope::User => {
                let (global_persistent_config, global_runtime_config) =
                    acquire_lookup_dirs("", RuntimeScope::Global)?;
                let (config_dirs, data_dirs) = user_search_dirs(Some("/systemd/user"))?;
                let mut add: Vec<String> = [
                    special(&lp.persistent_control),
                    special(&lp.runtime_control),
                    special(&lp.transient),
                    special(&lp.generator_early),
                    special(&lp.persistent_config),
                    special(&lp.persistent_attached),
                ]
                .into_iter()
                .flatten()
                .collect();
                add.extend(config_dirs);
                add.extend(global_persistent_config);
                add.extend(USER_CONFIG_UNIT_PATHS.map(Into::into));
                add.extend(special(&lp.runtime_config));
                add.extend(special(&lp.runtime_attached));
                add.extend(global_runtime_config);
                add.extend(special(&lp.generator));
                add.extend(data_dirs);
                add.extend(USER_DATA_UNIT_PATHS.map(Into::into));
                add.extend(special(&lp.generator_late));
                path_strv_make_absolute_cwd(&mut add)?;
                paths.extend(add);
            }
        }
    }

    if let Some(root) = lp.root_dir.clone() {
        let special = [
            &mut lp.persistent_config,
            &mut lp.runtime_config,
            &mut lp.generator,
            &mut lp.generator_early,
            &mut lp.generator_late,
            &mut lp.transient,
            &mut lp.persistent_control,
            &mut lp.runtime_control,
            &mut lp.persistent_attached,
            &mut lp.runtime_attached,
        ];
        for p in special.into_iter().flatten().chain(&mut paths) {
            *p = path_join(&[&root, p]);
        }
    }

    strv_uniq(&mut paths);
    lp.search_path = paths;
    Ok(lp)
}

pub fn lookup_paths_init_or_warn(
    scope: RuntimeScope,
    flags: LookupPathsFlags,
    root_dir: Option<&str>,
) -> Result<LookupPaths> {
    lookup_paths_init(scope, flags, root_dir).map_err(|e| {
        let (what, root) = match root_dir {
            Some(root) if !root.is_empty() => (" for root directory ", root),
            _ => ("", ""),
        };
        crate::log_error_errno!(e, "Failed to initialize unit search paths{what}{root}")
    })
}

pub fn lookup_paths_log(lp: &LookupPaths) {
    if lp.search_path.is_empty() {
        crate::log_debug!("Ignoring unit files.");
    } else {
        crate::log_debug!(
            "Looking for unit files in (higher priority first):\n\t{}",
            strv_join(&lp.search_path, "\n\t")
        );
    }
}

pub fn generator_binary_paths_internal(
    scope: RuntimeScope,
    env_generator: bool,
) -> Result<Vec<String>> {
    let var = if env_generator {
        "SYSTEMD_ENVIRONMENT_GENERATOR_PATH"
    } else {
        "SYSTEMD_GENERATOR_PATH"
    };
    let kind = match scope {
        RuntimeScope::System => "system",
        RuntimeScope::User => "user",
        RuntimeScope::Global => return Err(Errno::EINVAL),
    };
    let suffix = if env_generator {
        "-environment-generators"
    } else {
        "-generators"
    };

    let (mut paths, append) = get_paths_from_environ(var)?.unwrap_or((Vec::new(), true));
    if append {
        // Here /run/ takes precedence.
        let add = ["/run", "/etc", "/usr/local/lib", LIBDIR]
            .map(|dir| format!("{dir}/systemd/{kind}{suffix}"));
        strv_extend_strv(&mut paths, &add, true);
    }
    Ok(paths)
}

pub fn generator_binary_paths(scope: RuntimeScope) -> Result<Vec<String>> {
    generator_binary_paths_internal(scope, false)
}

pub fn env_generator_binary_paths(scope: RuntimeScope) -> Result<Vec<String>> {
    generator_binary_paths_internal(scope, true)
}

pub fn credential_store_path(scope: RuntimeScope) -> Result<Vec<String>> {
    let path = match scope {
        RuntimeScope::System => SdPath::SystemSearchCredentialStore,
        _ => SdPath::UserSearchCredentialStore,
    };
    sd_path_lookup_strv(path, None)
}

pub fn credential_store_path_encrypted(scope: RuntimeScope) -> Result<Vec<String>> {
    let path = match scope {
        RuntimeScope::System => SdPath::SystemSearchCredentialStoreEncrypted,
        _ => SdPath::UserSearchCredentialStoreEncrypted,
    };
    sd_path_lookup_strv(path, None)
}

#[cfg(test)]
#[path = "tests/path_lookup.rs"]
mod tests;
