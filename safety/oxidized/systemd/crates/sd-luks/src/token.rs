//! Tokens of LUKS2 that say where a passphrase comes from: section 3.6 of the description of the format, and the plugins that libcryptsetup
//! has for them.
//!
//! A plugin is a library `libcryptsetup-token-TYPE.so` with functions of the version `CRYPTSETUP_TOKEN_1.0`, those of systemd for example. It
//! calls functions of libcryptsetup in turn, with the context that it was given. The few that make sense for that are in
//! [`crate::plugin_api`], and are exported by the program. A plugin that comes with libcryptsetup itself is refused: it would hand our
//! context to functions that take it for one of theirs.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::sync::RwLock;

use sd_basic::memory_util::{Erased, explicit_bzero_safe};
use sd_basic::path_util::filename_is_valid;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error};

use crate::plugin_api::PluginContext;
use sd_crypt::keyring::{read_key, request_key};

type Cd = *const PluginContext;
type OpenPin = unsafe extern "C" fn(
    Cd,
    c_int,
    *const c_char,
    usize,
    *mut *mut c_char,
    *mut usize,
    *mut c_void,
) -> c_int;
type Open = unsafe extern "C" fn(Cd, c_int, *mut *mut c_char, *mut usize, *mut c_void) -> c_int;
type BufferFree = unsafe extern "C" fn(*mut c_void, usize);
type Validate = unsafe extern "C" fn(Cd, *const c_char) -> c_int;

const VERSION: &CStr = c"CRYPTSETUP_TOKEN_1.0";

/// Where the plugins are. `None` stands for the search path of the dynamic linker.
static PATH: RwLock<Option<String>> = RwLock::new(None);

/// `crypt_token_set_external_path()`
pub fn set_external_path(path: &str) {
    if let Ok(mut p) = PATH.write() {
        *p = Some(path.to_owned());
    }
}

/// `crypt_token_external_path()`
pub fn external_path() -> String {
    let path = PATH.read().ok().and_then(|p| p.clone());
    path.unwrap_or_else(|| sd_basic::config::CRYPTSETUP_TOKEN_PATH.to_owned())
}

/// A plugin that is loaded. It stays so: some of them start threads or hold on to other libraries.
struct Plugin {
    handle: *mut c_void,
    name: String,
}

fn dl_error() -> String {
    // SAFETY: returns NULL or a string that is valid until the next call for a library.
    let e = unsafe { libc::dlerror() };
    if e.is_null() {
        return "unknown error".to_owned();
    }
    // SAFETY: as above, and it is copied at once.
    unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
}

impl Plugin {
    /// `ENOENT` if there is none for this type.
    fn load(kind: &str) -> Result<Self> {
        let name = format!("libcryptsetup-token-{kind}.so");
        if !filename_is_valid(&name) {
            return Err(Errno::ENOENT);
        }
        let dir = external_path();
        let path = if dir.is_empty() {
            name.clone()
        } else {
            format!("{}/{name}", dir.trim_end_matches('/'))
        };
        log_debug!("Trying to load {path}.");
        let c_path = CString::new(path.as_str()).map_err(|_e| Errno::EINVAL)?;
        // SAFETY: the path is a string. The library is one for this purpose, by its name and its place.
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_LAZY) };
        if handle.is_null() {
            log_debug!("{}", dl_error());
            return Err(Errno::ENOENT);
        }
        // SAFETY: the name is a string, and nothing is loaded for this.
        let theirs = unsafe {
            libc::dlopen(
                c"libcryptsetup.so.12".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_NOLOAD,
            )
        };
        if !theirs.is_null() {
            log_error!(
                "The token plugin {name} needs libcryptsetup, which this program does not use, not using it."
            );
            return Err(Errno::ENOTSUP);
        }
        let plugin = Self { handle, name };
        if plugin.symbol(c"cryptsetup_token_open").is_none() {
            log_debug!("{} has no function to open a token.", plugin.name);
            return Err(Errno::ENOENT);
        }
        Ok(plugin)
    }

    fn symbol(&self, name: &CStr) -> Option<*mut c_void> {
        // SAFETY: the library is open, and both names are strings.
        let p = unsafe { libc::dlvsym(self.handle, name.as_ptr(), VERSION.as_ptr()) };
        (!p.is_null()).then_some(p)
    }

    /// Whether the plugin takes the token for one that it understands. Without a function for that it takes all.
    fn validate(&self, cd: &PluginContext, json: &str) -> bool {
        let Some(f) = self.symbol(c"cryptsetup_token_validate") else {
            return true;
        };
        let Ok(json) = CString::new(json) else {
            return false;
        };
        // SAFETY: this is the type of the function, by its name and version.
        let f = unsafe { std::mem::transmute::<*mut c_void, Validate>(f) };
        // SAFETY: the context and the string are valid during the call.
        unsafe { f(std::ptr::from_ref(cd), json.as_ptr()) == 0 }
    }

    /// # Safety
    /// `usrptr` is what the plugin expects, or NULL.
    unsafe fn open(
        &self,
        cd: &PluginContext,
        token: c_int,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
    ) -> Result<Erased> {
        let (mut buffer, mut size) = (null_mut::<c_char>(), 0usize);
        let cd = std::ptr::from_ref(cd);
        let r = if let Some(f) = self.symbol(c"cryptsetup_token_open_pin") {
            // SAFETY: this is the type of the function, by its name and version.
            let f = unsafe { std::mem::transmute::<*mut c_void, OpenPin>(f) };
            let (p, n) = pin.map_or((null(), 0), |p| (p.as_ptr().cast(), p.len()));
            // SAFETY: all pointers are valid during the call, the size is that of the PIN, and the rest is up to the caller.
            unsafe { f(cd, token, p, n, &raw mut buffer, &raw mut size, usrptr) }
        } else {
            if pin.is_some() {
                return Err(Errno::ENOENT);
            }
            let f = self.symbol(c"cryptsetup_token_open").ok_or(Errno::ENOENT)?;
            // SAFETY: as above.
            let f = unsafe { std::mem::transmute::<*mut c_void, Open>(f) };
            // SAFETY: as above.
            unsafe { f(cd, token, &raw mut buffer, &raw mut size, usrptr) }
        };
        if r < 0 {
            return Err(Errno::from_raw(-r));
        }
        if buffer.is_null() {
            return Err(Errno::EINVAL);
        }
        // SAFETY: the function succeeded, so that this is a buffer of this size, which is ours now.
        let secret = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), size) };
        let copy = Erased::from(secret.to_vec());
        match self.symbol(c"cryptsetup_token_buffer_free") {
            Some(f) => {
                // SAFETY: this is the type of the function, by its name and version.
                let f = unsafe { std::mem::transmute::<*mut c_void, BufferFree>(f) };
                // SAFETY: the buffer comes from this plugin, and is not used again.
                unsafe { f(buffer.cast(), size) };
            }
            None => {
                explicit_bzero_safe(secret);
                // SAFETY: a plugin without a function for this has it from malloc().
                unsafe { libc::free(buffer.cast()) };
            }
        }
        Ok(copy)
    }
}

/// `luks2-keyring`: the passphrase is a key of the type `user` in the kernel's keyring.
fn open_keyring_token(json: &str) -> Result<Erased> {
    let json: serde_json::Value = serde_json::from_str(json).map_err(|_e| Errno::EINVAL)?;
    let description = json
        .get("key_description")
        .and_then(serde_json::Value::as_str)
        .ok_or(Errno::EINVAL)?;
    request_key("user", description)
        .and_then(read_key)
        .map_err(|e| {
            log_debug_errno!(e, "There is no key {description} for the token");
            Errno::ENOENT
        })
}

/// Whether there is something that knows what to do with tokens of this type.
pub fn is_known(kind: &str) -> bool {
    if kind.starts_with("luks2-") {
        return kind == "luks2-keyring";
    }
    Plugin::load(kind).is_ok()
}

/// The passphrase that a token stands for.
///
/// # Safety
/// `usrptr` is what the plugin for this type expects, or NULL.
pub unsafe fn open(
    cd: &PluginContext,
    token: c_int,
    kind: &str,
    json: &str,
    pin: Option<&[u8]>,
    usrptr: *mut c_void,
) -> Result<Erased> {
    if kind == "luks2-keyring" {
        return open_keyring_token(json);
    }
    if kind.starts_with("luks2-") {
        return Err(Errno::ENOENT);
    }
    let plugin = Plugin::load(kind)?;
    if !plugin.validate(cd, json) {
        log_debug!("Token {token} ({kind}) is not valid for its plugin.");
        return Err(Errno::ENOENT);
    }
    // SAFETY: as the caller says.
    unsafe { plugin.open(cd, token, pin, usrptr) }
        .map_err(|e| log_debug_errno!(e, "Token {token} ({kind}) could not be opened"))
}

#[cfg(test)]
#[path = "tests/token.rs"]
mod tests;
