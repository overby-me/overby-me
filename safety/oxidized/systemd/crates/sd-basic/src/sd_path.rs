//! `src/libsystemd/sd-path/sd-path.c`: directories of the system and the user, file-hierarchy(7).

use crate::config::SPLIT_BIN;
use crate::config::{
    LIBDIR, LIBEXECDIR, SYSTEM_DATA_UNIT_DIR, SYSTEM_ENV_GENERATOR_DIR, SYSTEM_GENERATOR_DIR,
    USER_DATA_UNIT_DIR, USER_ENV_GENERATOR_DIR, USER_GENERATOR_DIR,
};
use crate::const_concat;
use crate::constants::{CONF_PATHS, conf_paths};
use crate::env_util::secure_getenv;
use crate::errno::{Errno, Result, errno_of};
use crate::fileio::{LONG_LINE_MAX, read_stripped_line};
use crate::fs_util::{tmp_dir, var_tmp_dir};
use crate::path_lookup::{LookupPathsFlags, generator_binary_paths_internal, lookup_paths_init};
use crate::path_util::{default_path, path_is_absolute, path_join, path_simplify_full};
use crate::runtime_scope::RuntimeScope;
use crate::string_util::{WHITESPACE, skip_leading_chars};
use crate::strv::{strv_join, strv_new, strv_split};
use crate::user_util::get_home_dir;

/// Debian's name for the architecture, `LIB_ARCH_TUPLE`.
const LIB_ARCH_TUPLE: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-gnu"
} else if cfg!(target_arch = "riscv64") {
    "riscv64-linux-gnu"
} else {
    "x86_64-linux-gnu"
};

crate::string_table! {
    /// The names are those of systemd-path(1).
    pub enum SdPath {
        Temporary = "temporary",
        TemporaryLarge = "temporary-large",
        SystemSearchConfiguration = "system-search-configuration",
        SystemBinaries = "system-binaries",
        SystemInclude = "system-include",
        SystemLibraryPrivate = "system-library-private",
        SystemLibraryArch = "system-library-arch",
        SystemShared = "system-shared",
        SystemConfigurationFactory = "system-configuration-factory",
        SystemStateFactory = "system-state-factory",
        SystemConfiguration = "system-configuration",
        SystemRuntime = "system-runtime",
        SystemRuntimeLogs = "system-runtime-logs",
        SystemStatePrivate = "system-state-private",
        SystemStateLogs = "system-state-logs",
        SystemStateCache = "system-state-cache",
        SystemStateSpool = "system-state-spool",
        UserBinaries = "user-binaries",
        UserLibraryPrivate = "user-library-private",
        UserLibraryArch = "user-library-arch",
        UserShared = "user-shared",
        UserConfiguration = "user-configuration",
        UserRuntime = "user-runtime",
        UserStateCache = "user-state-cache",
        UserStatePrivate = "user-state-private",
        User = "user",
        UserDocuments = "user-documents",
        UserMusic = "user-music",
        UserPictures = "user-pictures",
        UserVideos = "user-videos",
        UserDownload = "user-download",
        UserPublic = "user-public",
        UserTemplates = "user-templates",
        UserDesktop = "user-desktop",
        UserProjects = "user-projects",
        SearchBinaries = "search-binaries",
        SearchBinariesDefault = "search-binaries-default",
        SearchLibraryPrivate = "search-library-private",
        SearchLibraryArch = "search-library-arch",
        SearchShared = "search-shared",
        SearchConfigurationFactory = "search-configuration-factory",
        SearchStateFactory = "search-state-factory",
        SearchConfiguration = "search-configuration",
        SystemdUtil = "systemd-util",
        SystemdSystemUnit = "systemd-system-unit",
        SystemdSystemPreset = "systemd-system-preset",
        SystemdSystemConf = "systemd-system-conf",
        SystemdUserUnit = "systemd-user-unit",
        SystemdUserPreset = "systemd-user-preset",
        SystemdUserConf = "systemd-user-conf",
        SystemdInitrdPreset = "systemd-initrd-preset",
        SystemdSearchSystemUnit = "systemd-search-system-unit",
        SystemdSearchUserUnit = "systemd-search-user-unit",
        SystemdSystemGenerator = "systemd-system-generator",
        SystemdUserGenerator = "systemd-user-generator",
        SystemdSearchSystemGenerator = "systemd-search-system-generator",
        SystemdSearchUserGenerator = "systemd-search-user-generator",
        SystemdSleep = "systemd-sleep",
        SystemdShutdown = "systemd-shutdown",
        Tmpfiles = "tmpfiles",
        Sysusers = "sysusers",
        Sysctl = "sysctl",
        Binfmt = "binfmt",
        ModulesLoad = "modules-load",
        Catalog = "catalog",
        SystemdSearchNetwork = "systemd-search-network",
        SystemdSystemEnvironmentGenerator = "systemd-system-environment-generator",
        SystemdUserEnvironmentGenerator = "systemd-user-environment-generator",
        SystemdSearchSystemEnvironmentGenerator = "systemd-search-system-environment-generator",
        SystemdSearchUserEnvironmentGenerator = "systemd-search-user-environment-generator",
        SystemCredentialStore = "system-credential-store",
        SystemSearchCredentialStore = "system-search-credential-store",
        SystemCredentialStoreEncrypted = "system-credential-store-encrypted",
        SystemSearchCredentialStoreEncrypted = "system-search-credential-store-encrypted",
        UserCredentialStore = "user-credential-store",
        UserSearchCredentialStore = "user-search-credential-store",
        UserCredentialStoreEncrypted = "user-credential-store-encrypted",
        UserSearchCredentialStoreEncrypted = "user-search-credential-store-encrypted",
    }
}

fn from_environment(name: &str) -> Option<String> {
    secure_getenv(name).filter(|e| path_is_absolute(e))
}

fn from_home_dir(envname: Option<&str>, suffix: &str) -> Result<String> {
    match envname.and_then(from_environment) {
        Some(e) => Ok(e),
        None => Ok(path_join(&[&get_home_dir()?, suffix])),
    }
}

/// Reads `user-dirs.dirs` the way xdg-user-dirs does.
fn from_xdg_user_dir(field: &str) -> Result<String> {
    let user_dirs = sd_path_lookup(SdPath::UserConfiguration, Some("user-dirs.dirs"))?;
    let mut f = match std::fs::File::open(user_dirs) {
        Ok(f) => Some(std::io::BufReader::new(f)),
        Err(e) if errno_of(&e) == Errno::ENOENT => None,
        Err(e) => return Err(errno_of(&e)),
    };
    while let Some(f) = &mut f {
        let Some(line) = read_stripped_line(f, LONG_LINE_MAX)? else {
            break;
        };
        let value = line
            .strip_prefix(field)
            .and_then(|p| skip_leading_chars(p, WHITESPACE).strip_prefix('='))
            .and_then(|p| skip_leading_chars(p, WHITESPACE).strip_prefix('"'))
            .and_then(|p| p.rsplit_once('"'));
        let Some((p, _)) = value else { continue };
        if p == "$HOME" {
            return get_home_dir();
        }
        if let Some(s) = p.strip_prefix("$HOME/") {
            return from_home_dir(None, s);
        }
        if path_is_absolute(p) {
            return Ok(p.into());
        }
    }
    if field == "XDG_DESKTOP_DIR" {
        from_home_dir(None, "Desktop")
    } else {
        get_home_dir()
    }
}

fn get_path(path: SdPath) -> Result<Option<String>> {
    use SdPath as P;
    let fixed = match path {
        P::SystemBinaries => "/usr/bin",
        P::SystemInclude => "/usr/include",
        P::SystemLibraryPrivate => "/usr/lib",
        P::SystemLibraryArch => LIBDIR,
        P::SystemShared => "/usr/share",
        P::SystemConfigurationFactory => "/usr/share/factory/etc",
        P::SystemStateFactory => "/usr/share/factory/var",
        P::SystemConfiguration => "/etc",
        P::SystemRuntime => "/run",
        P::SystemRuntimeLogs => "/run/log",
        P::SystemStatePrivate => "/var/lib",
        P::SystemStateLogs => "/var/log",
        P::SystemStateCache => "/var/cache",
        P::SystemStateSpool => "/var/spool",
        P::SystemdUtil => LIBEXECDIR,
        P::SystemdSystemUnit => SYSTEM_DATA_UNIT_DIR,
        P::SystemdSystemPreset => const_concat!(LIBEXECDIR, "/system-preset"),
        P::SystemdUserUnit => USER_DATA_UNIT_DIR,
        P::SystemdUserPreset => const_concat!(LIBEXECDIR, "/user-preset"),
        P::SystemdInitrdPreset => const_concat!(LIBEXECDIR, "/initrd-preset"),
        P::SystemdSystemConf => "/etc/systemd/system",
        P::SystemdUserConf => "/etc/systemd/user",
        P::SystemdSystemGenerator => SYSTEM_GENERATOR_DIR,
        P::SystemdUserGenerator => USER_GENERATOR_DIR,
        P::SystemdSleep => const_concat!(LIBEXECDIR, "/system-sleep"),
        P::SystemdShutdown => const_concat!(LIBEXECDIR, "/system-shutdown"),
        P::Tmpfiles => "/usr/lib/tmpfiles.d",
        P::Sysusers => const_concat!(LIBDIR, "/sysusers.d"),
        P::Sysctl => const_concat!(LIBDIR, "/sysctl.d"),
        P::Binfmt => const_concat!(LIBDIR, "/binfmt.d"),
        P::ModulesLoad => const_concat!(LIBDIR, "/modules-load.d"),
        P::Catalog => "/usr/lib/systemd/catalog",
        P::SystemdSystemEnvironmentGenerator => SYSTEM_ENV_GENERATOR_DIR,
        P::SystemdUserEnvironmentGenerator => USER_ENV_GENERATOR_DIR,
        P::SystemCredentialStore => "/etc/credstore",
        P::SystemCredentialStoreEncrypted => "/etc/credstore.encrypted",
        _ => "",
    };
    if !fixed.is_empty() {
        return Ok(Some(fixed.into()));
    }
    match path {
        P::Temporary => tmp_dir(),
        P::TemporaryLarge => var_tmp_dir(),
        P::UserBinaries => from_home_dir(None, ".local/bin"),
        P::UserLibraryPrivate => from_home_dir(None, ".local/lib"),
        P::UserLibraryArch => from_home_dir(None, &format!(".local/lib/{LIB_ARCH_TUPLE}")),
        P::UserShared => from_home_dir(Some("XDG_DATA_HOME"), ".local/share"),
        P::UserConfiguration => from_home_dir(Some("XDG_CONFIG_HOME"), ".config"),
        P::UserRuntime => from_environment("XDG_RUNTIME_DIR").ok_or(Errno::ENXIO),
        P::UserStateCache => from_home_dir(Some("XDG_CACHE_HOME"), ".cache"),
        P::UserStatePrivate => from_home_dir(Some("XDG_STATE_HOME"), ".local/state"),
        P::User => get_home_dir(),
        P::UserDocuments => from_xdg_user_dir("XDG_DOCUMENTS_DIR"),
        P::UserMusic => from_xdg_user_dir("XDG_MUSIC_DIR"),
        P::UserPictures => from_xdg_user_dir("XDG_PICTURES_DIR"),
        P::UserVideos => from_xdg_user_dir("XDG_VIDEOS_DIR"),
        P::UserDownload => from_xdg_user_dir("XDG_DOWNLOAD_DIR"),
        P::UserPublic => from_xdg_user_dir("XDG_PUBLICSHARE_DIR"),
        P::UserTemplates => from_xdg_user_dir("XDG_TEMPLATES_DIR"),
        P::UserDesktop => from_xdg_user_dir("XDG_DESKTOP_DIR"),
        P::UserProjects => from_xdg_user_dir("XDG_PROJECTS_DIR"),
        P::UserCredentialStore => sd_path_lookup(P::UserConfiguration, Some("credstore")),
        P::UserCredentialStoreEncrypted => {
            sd_path_lookup(P::UserConfiguration, Some("credstore.encrypted"))
        }
        _ => return Ok(None),
    }
    .map(Some)
}

fn append_suffix(p: String, suffix: Option<&str>) -> String {
    match suffix.filter(|s| !s.is_empty()) {
        Some(s) => path_simplify_full(&path_join(&[&p, s]), true),
        None => p,
    }
}

/// One path; of a search path all directories, joined by colons.
pub fn sd_path_lookup(path: SdPath, suffix: Option<&str>) -> Result<String> {
    match get_path(path)? {
        Some(p) => Ok(append_suffix(p, suffix)),
        None => Ok(strv_join(&sd_path_lookup_strv(path, suffix)?, ":")),
    }
}

/// The variable `env_search` replaces `defaults`, and the directory of the user precedes them; with
/// `env_search_sufficient` only without that variable.
fn search_from_environment(
    env_home: Option<&str>,
    home_suffix: Option<&str>,
    env_search: Option<&str>,
    env_search_sufficient: bool,
    defaults: &[&str],
) -> Vec<String> {
    let mut l = match env_search.and_then(secure_getenv) {
        Some(e) if env_search_sufficient => return strv_split(&e, Some(":")),
        Some(e) => strv_split(&e, Some(":")),
        None => strv_new(defaults.iter().copied()),
    };
    let home = env_home.and_then(from_environment).or_else(|| {
        home_suffix.and_then(|suffix| Some(path_join(&[&from_environment("HOME")?, suffix])))
    });
    if let Some(home) = home {
        l.insert(0, home);
    }
    l
}

fn get_search(path: SdPath) -> Result<Option<Vec<String>>> {
    use SdPath as P;
    Ok(Some(match path {
        P::SystemSearchConfiguration => strv_new(CONF_PATHS.iter().map(|p| format!("{p}/"))),
        P::SearchBinaries => search_from_environment(
            None,
            Some(".local/bin"),
            Some("PATH"),
            true,
            if SPLIT_BIN {
                &["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin"]
            } else {
                &["/usr/local/bin", "/usr/bin"]
            },
        ),
        P::SearchLibraryPrivate => search_from_environment(
            None,
            Some(".local/lib"),
            None,
            false,
            &["/usr/local/lib", "/usr/lib"],
        ),
        P::SearchLibraryArch => search_from_environment(
            None,
            Some(&format!(".local/lib/{LIB_ARCH_TUPLE}")),
            Some("LD_LIBRARY_PATH"),
            true,
            &[LIBDIR],
        ),
        P::SearchShared => search_from_environment(
            Some("XDG_DATA_HOME"),
            Some(".local/share"),
            Some("XDG_DATA_DIRS"),
            false,
            &["/usr/local/share", "/usr/share"],
        ),
        P::SearchConfigurationFactory => {
            strv_new(["/usr/local/share/factory/etc", "/usr/share/factory/etc"])
        }
        P::SearchStateFactory => {
            strv_new(["/usr/local/share/factory/var", "/usr/share/factory/var"])
        }
        P::SearchConfiguration => search_from_environment(
            Some("XDG_CONFIG_HOME"),
            Some(".config"),
            Some("XDG_CONFIG_DIRS"),
            false,
            &["/etc"],
        ),
        P::SearchBinariesDefault => strv_split(default_path(), Some(":")),
        P::SystemdSearchSystemUnit | P::SystemdSearchUserUnit => {
            let scope = if path == P::SystemdSearchSystemUnit {
                RuntimeScope::System
            } else {
                RuntimeScope::User
            };
            std::mem::take(
                &mut lookup_paths_init(scope, LookupPathsFlags::empty(), None)?.search_path,
            )
        }
        P::SystemdSearchSystemGenerator => {
            generator_binary_paths_internal(RuntimeScope::System, false)?
        }
        P::SystemdSearchUserGenerator => {
            generator_binary_paths_internal(RuntimeScope::User, false)?
        }
        P::SystemdSearchSystemEnvironmentGenerator => {
            generator_binary_paths_internal(RuntimeScope::System, true)?
        }
        P::SystemdSearchUserEnvironmentGenerator => {
            generator_binary_paths_internal(RuntimeScope::User, true)?
        }
        P::SystemdSearchNetwork => conf_paths("systemd/network"),
        P::SystemSearchCredentialStore => conf_paths("credstore"),
        P::SystemSearchCredentialStoreEncrypted => conf_paths("credstore.encrypted"),
        P::UserSearchCredentialStore | P::UserSearchCredentialStoreEncrypted => {
            let suffix = if path == P::UserSearchCredentialStore {
                "credstore"
            } else {
                "credstore.encrypted"
            };
            let mut l = Vec::new();
            for d in [P::UserConfiguration, P::UserRuntime, P::UserLibraryPrivate] {
                match sd_path_lookup(d, Some(suffix)) {
                    Err(Errno::ENXIO) => {}
                    r => l.push(r?),
                }
            }
            l
        }
        _ => return Ok(None),
    }))
}

pub fn sd_path_lookup_strv(path: SdPath, suffix: Option<&str>) -> Result<Vec<String>> {
    match get_search(path)? {
        Some(l) => Ok(l.into_iter().map(|p| append_suffix(p, suffix)).collect()),
        None => {
            let p = get_path(path)?.ok_or(Errno::EOPNOTSUPP)?;
            Ok(vec![append_suffix(p, suffix)])
        }
    }
}

#[cfg(test)]
#[path = "tests/sd_path.rs"]
mod tests;
