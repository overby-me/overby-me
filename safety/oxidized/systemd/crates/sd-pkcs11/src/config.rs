//! `conf.c`, `lexer.c`: which modules are configured, and how.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use sd_basic::config::{P11_MODULE_CONFIGS, P11_MODULE_PATH};
use sd_basic::env_util::secure_getenv_bytes;
use sd_basic::errno::errno_of;
use sd_basic::user_util::getpwuid_malloc;
use sd_basic::{Errno, Result, log_debug};

pub type Settings = BTreeMap<Vec<u8>, Vec<u8>>;

/// More than this is no configuration. C has no limit.
const MAX_FILE: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Directories {
    /// `pkcs11.conf` and `modules/` of the administrator
    pub system: PathBuf,
    /// The same of the user. `~` in front is the home directory.
    pub user: PathBuf,
    /// The modules that packages bring along
    pub package_modules: PathBuf,
    /// Where modules are that have no absolute path: the first of these that has it.
    pub libraries: Vec<PathBuf>,
}

impl Default for Directories {
    fn default() -> Self {
        let libraries = if P11_MODULE_PATH.is_empty() {
            vec![
                PathBuf::from("/usr/lib64/pkcs11"),
                PathBuf::from(format!(
                    "/usr/lib/{}-linux-gnu/pkcs11",
                    std::env::consts::ARCH
                )),
                PathBuf::from("/usr/lib/pkcs11"),
            ]
        } else {
            vec![PathBuf::from(P11_MODULE_PATH)]
        };
        Self {
            system: PathBuf::from("/etc/pkcs11"),
            user: PathBuf::from("~/.config/pkcs11"),
            package_modules: PathBuf::from(P11_MODULE_CONFIGS),
            libraries,
        }
    }
}

/// Whether the files of the user count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UserConfig {
    None,
    /// In addition to those of the system, and before them
    Merge,
    /// Instead of those of the system
    Only,
}

/// `_p11_conf_parse_boolean()`
pub fn parse_boolean(value: Option<&Vec<u8>>, default: bool) -> bool {
    match value.map(Vec::as_slice) {
        None => default,
        Some(b"yes") => true,
        Some(b"no") => false,
        Some(other) => {
            log_debug!(
                "invalid setting '{}' defaulting to '{}'",
                String::from_utf8_lossy(other),
                if default { "yes" } else { "no" }
            );
            default
        }
    }
}

/// `isspace()`
pub fn is_space(b: u8) -> bool {
    b.is_ascii_whitespace() || b == 0x0b
}

fn trim(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s
        && is_space(*first)
    {
        s = rest;
    }
    while let [rest @ .., last] = s
        && is_space(*last)
    {
        s = rest;
    }
    s
}

/// `_p11_conf_parse_file()` for the contents of a file. Certificates and sections, which other files of p11-kit have, are errors.
pub fn parse(data: &[u8], filename: &str) -> Result<Settings> {
    // C keeps names and values as strings.
    let string = |s: &[u8]| s.split(|b| *b == 0).next().unwrap_or_default().to_vec();
    let mut settings = Settings::new();
    for (i, line) in data.split(|b| *b == b'\n').enumerate() {
        let invalid = |what: &str| {
            log_debug!("{filename}:{}: {what}", i + 1);
            Errno::EINVAL
        };
        if line.starts_with(b"-----BEGIN ") {
            return Err(invalid("unexpected pem block"));
        }
        let line = trim(line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if line[0] == b'[' {
            return Err(invalid("unexpected section header"));
        }
        let colon = line
            .iter()
            .position(|b| *b == b':')
            .ok_or_else(|| invalid("invalid field line: no colon"))?;
        settings.insert(
            string(trim(&line[..colon])),
            string(trim(&line[colon + 1..])),
        );
    }
    Ok(settings)
}

/// Whose files these are, which decides what may be wrong with them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Owner {
    System,
    /// A policy may deny access to them.
    User,
}

impl Owner {
    fn ignores(self, e: Errno) -> bool {
        matches!(e, Errno::ENOENT | Errno::ENOTDIR)
            || self == Self::User && matches!(e, Errno::EPERM | Errno::EACCES)
    }
}

fn read(path: &Path) -> Result<Vec<u8>> {
    let mut file = File::open(path).map_err(|e| errno_of(&e))?;
    if file.metadata().map_err(|e| errno_of(&e))?.is_dir() {
        return Err(Errno::EISDIR);
    }
    let mut data = Vec::new();
    file.by_ref()
        .take(MAX_FILE + 1)
        .read_to_end(&mut data)
        .map_err(|e| errno_of(&e))?;
    if data.len() as u64 > MAX_FILE {
        return Err(Errno::E2BIG);
    }
    Ok(data)
}

/// A file that is not there has no settings, it is no error.
fn parse_file(path: &Path, owner: Owner) -> Result<Settings> {
    match read(path) {
        Ok(data) => parse(&data, &path.to_string_lossy()),
        Err(e) if owner.ignores(e) => Ok(Settings::new()),
        Err(e) => {
            log_debug!("couldn't open config file: {}: {e}", path.display());
            Err(e)
        }
    }
}

/// `_p11_conf_merge_defaults()`
pub fn merge_defaults(settings: &mut Settings, defaults: Settings) {
    for (name, value) in defaults {
        settings.entry(name).or_insert(value);
    }
}

fn user_config(settings: &Settings, default: UserConfig) -> Result<UserConfig> {
    match settings.get(b"user-config".as_slice()).map(Vec::as_slice) {
        None => Ok(default),
        Some(b"none") => Ok(UserConfig::None),
        Some(b"merge") => Ok(UserConfig::Merge),
        Some(b"only" | b"override") => Ok(UserConfig::Only),
        Some(other) => {
            log_debug!(
                "invalid mode for 'user-config': {}",
                String::from_utf8_lossy(other)
            );
            Err(Errno::EINVAL)
        }
    }
}

/// `p11_path_expand()`
fn expand_home(path: &Path) -> Result<PathBuf> {
    let variable = |name| {
        secure_getenv_bytes(name)
            .map(|v| std::ffi::OsString::from_vec(v.into_bytes()))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let Ok(rest) = path.strip_prefix("~") else {
        return Ok(path.to_owned());
    };
    if let Ok(rest) = rest.strip_prefix(".config")
        && let Some(config) = variable("XDG_CONFIG_HOME")
    {
        return Ok(config.join(rest));
    }
    let home = match variable("HOME") {
        Some(home) => home,
        None => PathBuf::from(getpwuid_malloc(nix::unistd::getuid().as_raw())?.dir),
    };
    Ok(home.join(rest))
}

/// Nobody shall make a program with privileges load a library. C has the same variable.
pub fn may_use_user_config() -> bool {
    // SAFETY: any number is allowed.
    let secure = unsafe { libc::getauxval(libc::AT_SECURE) } != 0;
    !secure
        && !nix::unistd::getuid().is_root()
        && secure_getenv_bytes("P11_KIT_NO_USER_CONFIG").is_none()
}

/// `_p11_conf_load_globals()`. The user can turn off their own files as well.
pub fn load_globals(
    d: &Directories,
    allow_user: impl Fn() -> bool,
) -> Result<(Settings, UserConfig)> {
    let system = parse_file(&d.system.join("pkcs11.conf"), Owner::System)?;
    let mut mode = user_config(&system, UserConfig::Merge)?;
    if mode == UserConfig::None || !allow_user() {
        return Ok((system, UserConfig::None));
    }
    let mut user = parse_file(&expand_home(&d.user)?.join("pkcs11.conf"), Owner::User)?;
    mode = user_config(&user, mode)?;
    match mode {
        UserConfig::None => return Ok((system, mode)),
        UserConfig::Merge => merge_defaults(&mut user, system),
        UserConfig::Only => {}
    }
    Ok((user, mode))
}

/// `calc_name_from_filename()`
pub fn module_name(filename: &[u8]) -> Option<&[u8]> {
    let allowed = |b: &u8| b.is_ascii_alphanumeric() || b"_-.".contains(b);
    if !filename.first()?.is_ascii_alphanumeric() || !filename.iter().all(allowed) {
        return None;
    }
    filename
        .strip_suffix(b".module")
        .filter(|name| !name.is_empty())
}

/// `load_configs_from_directory()`. What is there already for a module takes precedence.
fn load_directory(
    directory: &Path,
    owner: Owner,
    modules: &mut BTreeMap<Vec<u8>, Settings>,
) -> Result {
    let entries = std::fs::read_dir(directory)
        .and_then(|entries| {
            entries
                .map(|e| e.map(|e| e.file_name()))
                .collect::<std::io::Result<Vec<_>>>()
        })
        .map_err(|e| errno_of(&e));
    let mut names = match entries {
        Ok(names) => names,
        Err(e) if owner.ignores(e) => return Ok(()),
        Err(e) => {
            log_debug!("couldn't list directory: {}: {e}", directory.display());
            return Err(e);
        }
    };
    names.sort_unstable();
    for filename in names {
        let path = directory.join(&filename);
        let metadata = std::fs::metadata(&path).map_err(|e| {
            log_debug!("couldn't stat path: {}: {e}", path.display());
            errno_of(&e)
        })?;
        if metadata.is_dir() {
            continue;
        }
        let filename = filename.as_bytes();
        let name = module_name(filename).unwrap_or_else(|| {
            log_debug!(
                "invalid config filename, will be ignored in the future: {}",
                path.display()
            );
            filename
        });
        let settings = parse_file(&path, owner)?;
        merge_defaults(modules.entry(name.to_vec()).or_default(), settings);
    }
    Ok(())
}

/// `_p11_conf_load_modules()`: the settings of each module by its name.
pub fn load_modules(d: &Directories, mode: UserConfig) -> Result<BTreeMap<Vec<u8>, Settings>> {
    let mut modules = BTreeMap::new();
    if mode != UserConfig::None {
        let directory = expand_home(&d.user)?.join("modules");
        load_directory(&directory, Owner::User, &mut modules)?;
    }
    if mode != UserConfig::Only {
        load_directory(&d.system.join("modules"), Owner::System, &mut modules)?;
        load_directory(&d.package_modules, Owner::System, &mut modules)?;
    }
    Ok(modules)
}

/// `is_string_in_list()`: a list with commas, blanks, or both
fn is_in_list(list: &[u8], word: &[u8]) -> bool {
    let is_delimiter = |b: &u8| *b == b',' || is_space(*b);
    (0..list.len()).any(|at| {
        let before = at.checked_sub(1).and_then(|i| list.get(i));
        list[at..].strip_prefix(word).is_some_and(|after| {
            before.is_none_or(is_delimiter) && after.first().is_none_or(is_delimiter)
        })
    })
}

/// `is_module_enabled_unlocked()`: whether this program is among those that a module is meant for.
pub fn is_enabled(settings: &Settings, program: &[u8]) -> bool {
    let has = |name: &[u8]| {
        settings
            .get(name)
            .map(|list| !program.is_empty() && is_in_list(list, program))
    };
    match (has(b"enable-in"), has(b"disable-in")) {
        (Some(enabled), _) => enabled,
        (None, Some(disabled)) => !disabled,
        (None, None) => true,
    }
}

/// `getprogname()`: what `$0` says. If that has arguments packed into it, the path of the program counts.
pub fn program_name() -> Vec<u8> {
    let name = std::env::args_os().next().unwrap_or_default();
    let base = |p: &OsStr| {
        p.as_bytes()
            .rsplit(|b| *b == b'/')
            .next()
            .unwrap_or_default()
            .to_vec()
    };
    if name.as_bytes().starts_with(b"/")
        && let Ok(exe) = std::fs::read_link("/proc/self/exe")
        && name.as_bytes().starts_with(exe.as_os_str().as_bytes())
    {
        return base(exe.as_os_str());
    }
    base(&name)
}
