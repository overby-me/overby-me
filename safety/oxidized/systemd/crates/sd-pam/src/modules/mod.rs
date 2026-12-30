//! Modules of Linux-PAM in Rust and upstream's, which take the place of those in C if the build wants it (`$SYSTEMD_OPTION_PAM_MODULES=rust`). As nixpkgs builds
//! them: without libeconf, and with logind to count sessions.
//!
//! They only have the functions that a [`Transaction`](crate::Transaction) calls, so nothing here reads a password. The sources of
//! pam_loginuid and pam_keyinit are under the GPL, so these two are written from their manual pages.

mod env;
mod keyinit;
mod limits;
mod loginuid;
mod mkhomedir;
mod nologin;
mod umask;
pub(crate) mod unix;

use std::ffi::{CStr, CString, c_int, c_long};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use sd_basic::Errno;
use sd_basic::config::LIBDIR;
use sd_basic::log::LOG_NOTICE;
use sd_basic::pam_util::*;
use sd_basic::user_util::{Group, Passwd, getgrouplist_malloc, getpwnam_malloc};

use sd_pam_modules::{home, systemd};

use crate::capi::{OURS, say};
use crate::dispatch::Choice;
use crate::handle::Handle;

/// What a module is called with.
pub(crate) struct Call<'a> {
    handle: &'a Handle,
    choice: Choice,
    flags: c_int,
    args: &'a [CString],
}

type Function = fn(&Call) -> Result<(), c_int>;

pub(crate) struct Builtin {
    name: &'static str,
    /// The functions that the module in C has, also those that nobody calls here.
    symbols: &'static [&'static CStr],
    run: Function,
}

const AUTH: [&CStr; 2] = [c"pam_sm_authenticate", c"pam_sm_setcred"];
const ACCOUNT: &CStr = c"pam_sm_acct_mgmt";
const SESSION: [&CStr; 2] = [c"pam_sm_open_session", c"pam_sm_close_session"];
const PASSWORD: &CStr = c"pam_sm_chauthtok";
const ALL: &[&CStr] = &[AUTH[0], AUTH[1], ACCOUNT, SESSION[0], SESSION[1], PASSWORD];

static BUILTINS: [Builtin; 13] = [
    Builtin {
        name: "pam_deny.so",
        symbols: ALL,
        run: |call| {
            Err(match call.choice {
                Choice::SetCred => PAM_CRED_ERR,
                Choice::Account => PAM_AUTH_ERR,
                Choice::OpenSession | Choice::CloseSession => PAM_SESSION_ERR,
            })
        },
    },
    Builtin {
        name: "pam_permit.so",
        symbols: ALL,
        run: |_| Ok(()),
    },
    Builtin {
        name: "pam_env.so",
        symbols: ALL,
        run: env::run,
    },
    Builtin {
        name: "pam_keyinit.so",
        symbols: &[AUTH[0], AUTH[1], SESSION[0], SESSION[1]],
        run: keyinit::run,
    },
    Builtin {
        name: "pam_limits.so",
        symbols: &SESSION,
        run: limits::run,
    },
    Builtin {
        name: "pam_loginuid.so",
        symbols: &SESSION,
        run: loginuid::run,
    },
    Builtin {
        name: "pam_mkhomedir.so",
        symbols: &SESSION,
        run: mkhomedir::run,
    },
    Builtin {
        name: "pam_nologin.so",
        symbols: &[AUTH[0], AUTH[1], ACCOUNT],
        run: nologin::run,
    },
    Builtin {
        name: "pam_umask.so",
        symbols: &SESSION,
        run: umask::run,
    },
    Builtin {
        name: "pam_unix.so",
        symbols: ALL,
        run: unix::run,
    },
    // Upstream's own.
    Builtin {
        name: "pam_systemd.so",
        symbols: &SESSION,
        run: |call| match call.choice {
            Choice::OpenSession => call.hook(systemd::open_session),
            Choice::CloseSession => call.hook(systemd::close_session),
            Choice::SetCred | Choice::Account => Err(PAM_MODULE_UNKNOWN),
        },
    },
    Builtin {
        name: "pam_systemd_home.so",
        symbols: ALL,
        run: |call| match call.choice {
            Choice::SetCred => Ok(()),
            Choice::Account => call.hook(home::acct_mgmt),
            Choice::OpenSession => call.hook(home::open_session),
            Choice::CloseSession => call.hook(home::close_session),
        },
    },
    Builtin {
        name: "pam_systemd_loadkey.so",
        symbols: &AUTH,
        run: |_| Ok(()),
    },
];

impl Builtin {
    /// Only a module that comes with the system: another path means another module, whatever its name.
    pub(crate) fn find(handle: &Handle, path: &[u8]) -> Option<&'static Self> {
        let ours = format!("{LIBDIR}/security");
        let directories = [
            handle.directories.modules.as_os_str().as_bytes(),
            ours.as_bytes(),
        ];
        let name = directories
            .iter()
            .find_map(|d| path.strip_prefix(*d)?.strip_prefix(b"/"))?;
        BUILTINS.iter().find(|b| b.name.as_bytes() == name)
    }

    pub(crate) fn has(&self, symbol: &CStr) -> bool {
        self.symbols.contains(&symbol)
    }

    pub(crate) fn call(
        &self,
        handle: &Handle,
        choice: Choice,
        flags: c_int,
        args: &[CString],
    ) -> c_int {
        let call = Call {
            handle,
            choice,
            flags,
            args,
        };
        // As if it was in a process of its own: a mistake there must not become a good result here.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.run)(&call)));
        r.map_or(PAM_SERVICE_ERR, |r| r.err().unwrap_or(PAM_SUCCESS))
    }
}

impl Call<'_> {
    fn log(&self, level: c_int, message: &str) {
        self.handle.log(level, message);
    }

    /// `pam_error()`, `pam_info()`: whether anybody hears it does not matter.
    fn say(&self, style: c_int, message: &str) {
        let end = message.find('\0').unwrap_or(message.len());
        if let Ok(message) = CString::new(&message[..end]) {
            say(self.handle, style, &message);
        }
    }

    fn args(&self) -> impl Iterator<Item = String> {
        self.args.iter().map(|a| a.to_string_lossy().into_owned())
    }

    fn hook(&self, f: PamHook) -> Result<(), c_int> {
        let args: Vec<String> = self.args().collect();
        // SAFETY: the handle is the one for these functions.
        let module = unsafe { PamModule::with_library(&OURS, self.handle.as_ptr()) };
        f(module, self.flags, &args)
    }

    /// A file of the administrator in `/etc/security`, or else that of the distribution.
    fn settings(&self, name: &str) -> PathBuf {
        let d = &self.handle.directories;
        let vendor = d.vendor.as_ref().map(|v| v.join("security").join(name));
        or_vendor(d.settings.join(name), vendor)
    }

    /// `pam_get_user()`: asks for the name if there is none.
    fn user(&self) -> Result<String, c_int> {
        self.handle.user(None)?;
        Ok(self.handle.item_text(PAM_USER).unwrap_or_default())
    }

    fn user_or_log(&self) -> Result<String, c_int> {
        self.user()
            .inspect_err(|_| self.log(LOG_NOTICE, "cannot determine user name"))
    }
}

fn or_vendor(path: PathBuf, vendor: Option<PathBuf>) -> PathBuf {
    match vendor {
        Some(v) if matches!(nix::sys::stat::stat(&path), Err(Errno::ENOENT)) => v,
        _ => path,
    }
}

fn account(name: &str) -> Option<Passwd> {
    getpwnam_malloc(name).ok()
}

/// `pam_modutil_user_in_group_common()`
fn in_group(user: &Passwd, group: Option<&Group>) -> bool {
    group.is_some_and(|g| {
        user.gid == g.gid
            || g.mem.contains(&user.name)
            || getgrouplist_malloc(&user.name, user.gid).is_ok_and(|l| l.contains(&g.gid))
    })
}

/// `strtol()`: the number, what is left behind it, and whether it fits.
fn strtol(s: &str, base: c_int) -> (c_long, &str, bool) {
    let digits = CString::new(s.split('\0').next().unwrap_or_default()).unwrap_or_default();
    let mut end = std::ptr::null_mut();
    Errno::clear();
    // SAFETY: a string, and room for a pointer into it.
    let value = unsafe { libc::strtol(digits.as_ptr(), &raw mut end, base) };
    let fits = Errno::last() != Errno::ERANGE;
    (value, &s[end.addr() - digits.as_ptr().addr()..], fits)
}

/// The same with `strtoul()`.
fn strtoul(s: &str, base: c_int) -> (u64, &str, bool) {
    let digits = CString::new(s.split('\0').next().unwrap_or_default()).unwrap_or_default();
    let mut end = std::ptr::null_mut();
    Errno::clear();
    // SAFETY: a string, and room for a pointer into it.
    let value = unsafe { libc::strtoul(digits.as_ptr(), &raw mut end, base) };
    let fits = Errno::last() != Errno::ERANGE;
    (value, &s[end.addr() - digits.as_ptr().addr()..], fits)
}
