//! `modules.c`: loads the modules that are configured.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use sd_basic::log_debug;

use crate::capi::{CKR_DEVICE_ERROR, CKR_GENERAL_ERROR};
use crate::config::{
    Directories, Settings, UserConfig, is_enabled, is_space, load_globals, load_modules,
    may_use_user_config, parse_boolean, program_name,
};
#[cfg(not(driver_host))]
use crate::library::Library;
use crate::module::{Calls, Module};
use crate::remote::Remote;
use crate::{Error, Result};

/// The modules that are ready. They are ended when this goes away.
pub struct Modules {
    modules: Vec<Module>,
    pid: u32,
}

enum Backend {
    #[cfg(not(driver_host))]
    Library(Library),
    Remote(Remote),
}

impl Backend {
    /// The same library under another name
    fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            #[cfg(not(driver_host))]
            (Self::Library(a), Self::Library(b)) => a.is_same(b),
            #[cfg(not(driver_host))]
            (Self::Library(_), _) | (_, Self::Library(_)) => false,
            (Self::Remote(a), Self::Remote(b)) => a.is_same(b),
        }
    }
}

struct Loaded {
    name: Vec<u8>,
    settings: Settings,
    critical: bool,
    backend: Backend,
}

/// `atoi()`
fn number(s: &[u8]) -> i32 {
    let blanks = s.iter().take_while(|b| is_space(**b)).count();
    let (negative, digits) = match &s[blanks..] {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    let n = digits
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .fold(0i64, |n, b| {
            n.saturating_mul(10).saturating_add(i64::from(b - b'0'))
        });
    let n = if negative { -n } else { n };
    #[allow(
        clippy::cast_possible_truncation,
        reason = "what C does with a number that is too large"
    )]
    {
        n as i32
    }
}

fn library_path(module: &[u8], directories: &[PathBuf]) -> PathBuf {
    let module = Path::new(OsStr::from_bytes(module));
    if module.is_absolute() {
        return module.to_owned();
    }
    let mut paths = directories.iter().map(|d| d.join(module));
    let first = paths.next().unwrap_or_else(|| module.to_owned());
    if first.exists() {
        return first;
    }
    paths.find(|p| p.exists()).unwrap_or(first)
}

/// `take_config_and_load_module_inlock()`. `None` is a module that is not meant for this program, or has no library.
fn load_one(
    name: &[u8],
    settings: &Settings,
    d: &Directories,
    program: &[u8],
) -> Result<Option<Backend>> {
    if !is_enabled(settings, program) {
        log_debug!(
            "disabled module '{}' running in '{}'",
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(program)
        );
        return Ok(None);
    }
    if let Some(remote) = settings.get(b"remote".as_slice()) {
        return Remote::new(remote, name)
            .map(|r| Some(Backend::Remote(r)))
            .ok_or(Error(CKR_DEVICE_ERROR));
    }
    let Some(module) = settings.get(b"module".as_slice()) else {
        log_debug!(
            "no module path for module, skipping: {}",
            String::from_utf8_lossy(name)
        );
        return Ok(None);
    };
    let path = library_path(module, &d.libraries);
    let address = settings
        .get(b"server-address".as_slice())
        .filter(|a| !a.contains(&0));
    #[cfg(driver_host)]
    return Remote::host(path, address.map(Vec::as_slice), name).map(|r| Some(Backend::Remote(r)));
    #[cfg(not(driver_host))]
    {
        let address = address.and_then(|a| std::ffi::CString::new(a.as_slice()).ok());
        Library::open(&path, address.as_deref()).map(|l| Some(Backend::Library(l)))
    }
}

/// `load_registered_modules_unlocked()`. C goes through the modules in the order of a hash table, this goes by their names.
fn load(d: &Directories, user: bool, program: &[u8]) -> Result<(Settings, Vec<Loaded>)> {
    let invalid = |_logged| Error(CKR_GENERAL_ERROR);
    let (globals, mode): (Settings, UserConfig) = load_globals(d, || user).map_err(invalid)?;
    let mut loaded = Vec::<Loaded>::new();
    for (name, settings) in load_modules(d, mode).map_err(invalid)? {
        let critical = parse_boolean(settings.get(b"critical".as_slice()), false);
        let backend = match load_one(&name, &settings, d, program) {
            Ok(Some(backend)) => backend,
            Ok(None) => continue,
            Err(e) if critical => {
                log_debug!(
                    "aborting initialization because module '{}' was marked as critical",
                    String::from_utf8_lossy(&name)
                );
                return Err(e);
            }
            Err(_) => continue,
        };
        // The last one counts.
        let same = loaded.iter_mut().find(|l| l.backend.is_same(&backend));
        if let Some(same) = same {
            (same.name, same.settings, same.critical) = (name, settings, critical);
        } else {
            loaded.push(Loaded {
                name,
                settings,
                critical,
                backend,
            });
        }
    }
    Ok((globals, loaded))
}

/// `prepare_module_inlock_reentrant()`
fn prepare(globals: &Settings, l: Loaded) -> Option<Module> {
    let option = |name: &[u8]| globals.get(name).or_else(|| l.settings.get(name));
    let managed = parse_boolean(option(b"managed"), true);
    if parse_boolean(option(b"log-calls"), false) {
        log_debug!(
            "{}: 'log-calls' is not supported, ignoring.",
            String::from_utf8_lossy(&l.name)
        );
    }
    let calls: Box<dyn Calls> = match l.backend {
        #[cfg(not(driver_host))]
        Backend::Library(library) => Box::new(library),
        Backend::Remote(remote) if managed || remote.is_host() => Box::new(remote),
        Backend::Remote(_) => return None,
    };
    Some(Module {
        name: l.name,
        settings: l.settings,
        critical: l.critical,
        managed,
        started: false,
        calls,
        sessions: RefCell::default(),
    })
}

impl Modules {
    /// `p11_kit_modules_load_and_initialize()`. Modules that do not work are left out, unless they are marked as critical, or their
    /// configuration cannot be read.
    pub fn load(d: &Directories) -> Result<Self> {
        Self::load_for(d, may_use_user_config(), &program_name())
    }

    #[doc(hidden)]
    pub fn load_for(d: &Directories, user: bool, program: &[u8]) -> Result<Self> {
        let (globals, loaded) = load(d, user, program)?;
        let mut modules: Vec<_> = loaded
            .into_iter()
            .filter_map(|l| prepare(&globals, l))
            .collect();
        modules.sort_by_cached_key(|m| {
            let priority = m.settings.get(b"priority".as_slice());
            (Reverse(priority.map_or(0, |p| number(p))), m.name.clone())
        });

        let mut ready = Self {
            modules: Vec::new(),
            pid: std::process::id(),
        };
        let mut result = Ok(());
        for mut module in modules {
            match module.start() {
                Ok(()) => ready.modules.push(module),
                Err(e) => {
                    log_debug!("{}: module failed to initialize: {e}", module.name());
                    if module.critical {
                        result = Err(e);
                    }
                }
            }
        }
        result.map(|()| ready)
    }

    #[cfg(all(test, not(libc_in_rust)))]
    pub(crate) fn modules_mut(&mut self) -> &mut [Module] {
        &mut self.modules
    }

    pub fn modules(&self) -> &[Module] {
        &self.modules
    }
}

impl Drop for Modules {
    /// `p11_kit_modules_finalize_and_release()`
    fn drop(&mut self) {
        // In a child process the modules still belong to the parent.
        if self.pid == std::process::id() {
            for module in &mut self.modules {
                module.stop();
            }
        }
    }
}
