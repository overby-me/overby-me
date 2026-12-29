//! `src/core/selinux-access.c`: whether the policy lets a client do something with a unit or the manager.
//!
//! The checks are macros, since the denial names the function that they are in.

use std::ffi::{CStr, CString, VaList, c_char, c_int, c_ushort, c_void};
use std::os::fd::BorrowedFd;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use sd_basic::config::HAVE_SELINUX;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING};
use sd_basic::selinux_util::{
    LibSelinux, SelinuxCallback, dlopen_libselinux, mac_selinux_enforcing, mac_selinux_use,
};
use sd_basic::string_util::empty_to_na;
use sd_basic::{Errno, log_debug, log_debug_errno, log_full, log_selinux_enforcing_errno};
use sd_bus::bus_creds::{
    Creds, SD_BUS_CREDS_AUDIT_LOGIN_UID, SD_BUS_CREDS_AUGMENT, SD_BUS_CREDS_CMDLINE,
    SD_BUS_CREDS_EGID, SD_BUS_CREDS_EUID, SD_BUS_CREDS_PID, SD_BUS_CREDS_SELINUX_CONTEXT,
};
use sd_bus::names::SD_BUS_ERROR_ACCESS_DENIED;
use sd_bus::{BusResult, Message};

use crate::audit_fd::{audit_log_user_avc_message, get_core_audit_fd};
use crate::manager::Manager;
use crate::unit::UnitIdx;
use crate::varlink::VarlinkLink;

const SELINUX_CB_LOG: c_int = 0;
const SELINUX_CB_AUDIT: c_int = 1;

const SELINUX_ERROR: c_int = 0;
const SELINUX_WARNING: c_int = 1;
const SELINUX_INFO: c_int = 2;
const SELINUX_AVC: c_int = 3;

const AUDIT_USER_AVC: i32 = 1107;
const AUDIT_USER_SELINUX_ERR: i32 = 1122;

unsafe extern "C" {
    fn vasprintf(strp: *mut *mut c_char, fmt: *const c_char, ap: VaList<'_>) -> c_int;
}

/// `__func__`, taken from the name of the type of `f`, a function in the one that is meant.
#[doc(hidden)]
pub fn function_of<F>(_f: &F) -> &'static str {
    std::any::type_name::<F>()
        .rsplit("::")
        .skip(1)
        .find(|name| !name.starts_with('{'))
        .unwrap_or_default()
}

macro_rules! function_name {
    () => {{
        fn f() {}
        $crate::selinux_access::function_of(&f)
    }};
}

macro_rules! mac_selinux_access_check {
    ($m:expr, $message:expr, $permission:expr) => {
        $crate::selinux_access::access_check_bus(
            $m,
            None,
            $message,
            $permission,
            $crate::selinux_access::function_name!(),
        )
    };
}

macro_rules! mac_selinux_unit_access_check {
    ($m:expr, $u:expr, $message:expr, $permission:expr) => {
        $crate::selinux_access::access_check_bus(
            $m,
            Some($u),
            $message,
            $permission,
            $crate::selinux_access::function_name!(),
        )
    };
}

macro_rules! mac_selinux_access_check_varlink {
    ($m:expr, $link:expr, $permission:expr) => {
        $crate::selinux_access::access_check_varlink(
            $m,
            None,
            $link,
            $permission,
            $crate::selinux_access::function_name!(),
        )
    };
}

macro_rules! mac_selinux_unit_access_check_varlink {
    ($m:expr, $u:expr, $link:expr, $permission:expr) => {
        $crate::selinux_access::access_check_varlink(
            $m,
            Some($u),
            $link,
            $permission,
            $crate::selinux_access::function_name!(),
        )
    };
}

pub(crate) use {
    function_name, mac_selinux_access_check, mac_selinux_access_check_varlink,
    mac_selinux_unit_access_check, mac_selinux_unit_access_check_varlink,
};

struct AuditInfo<'a> {
    /// One of the two.
    creds: Option<&'a Creds>,
    link: Option<&'a VarlinkLink>,
    path: Option<&'a str>,
    cmdline: Option<&'a str>,
    function: &'a str,
}

impl AuditInfo<'_> {
    fn message(&self) -> String {
        let (mut login_uid, mut uid, mut gid) = (None, None, None);
        if let Some(creds) = self.creds {
            login_uid = creds.audit_login_uid().ok();
            uid = creds.euid().ok();
            gid = creds.egid().ok();
        }
        if let Some(link) = self.link {
            uid = link.peer_uid().ok();
            gid = link.peer_gid().ok();
        }
        let id = |id: Option<u32>| id.map_or_else(|| "n/a".into(), |id| id.to_string());
        let quoted = |name, value: Option<&str>| {
            value.map_or_else(String::new, |v| format!(" {name}=\"{v}\""))
        };
        format!(
            "auid={} uid={} gid={}{}{}{}",
            id(login_uid),
            id(uid),
            id(gid),
            quoted("path", self.path),
            quoted("cmdline", self.cmdline),
            quoted("function", Some(self.function))
        )
    }
}

/// The library asks for more about a denial.
unsafe extern "C" fn audit_callback(
    auditdata: *mut c_void,
    _class: c_ushort,
    msgbuf: *mut c_char,
    msgbufsize: usize,
) -> c_int {
    // SAFETY: what check_access() passes to selinux_check_access(), which has not returned yet.
    let Some(audit) = (unsafe { auditdata.cast::<AuditInfo<'_>>().as_ref() }) else {
        return 0;
    };
    let mut message = audit.message().into_bytes();
    if msgbufsize > 0 {
        message.truncate(msgbufsize - 1);
        message.push(0);
        // SAFETY: the buffer has room for that.
        unsafe { msgbuf.copy_from_nonoverlapping(message.as_ptr().cast(), message.len()) };
    }
    0
}

fn callback_type_to_priority(kind: c_int) -> i32 {
    match kind {
        SELINUX_ERROR => LOG_ERR,
        SELINUX_WARNING => LOG_WARNING,
        SELINUX_INFO => LOG_INFO,
        _ => LOG_NOTICE,
    }
}

/// Messages of the library go to the audit subsystem, or to the log if there is none.
unsafe extern "C" fn log_callback(kind: c_int, fmt: *const c_char, args: ...) -> c_int {
    let mut buf = null_mut();
    // SAFETY: format and arguments belong together, as the library's header says.
    if unsafe { vasprintf(&raw mut buf, fmt, args) } < 0 {
        return 0;
    }
    // SAFETY: vasprintf() has made it.
    let message = unsafe { CStr::from_ptr(buf) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: from malloc(), and nobody has it after this.
    unsafe { libc::free(buf.cast()) };

    if get_core_audit_fd().is_ok() {
        let _ = match kind {
            SELINUX_AVC => audit_log_user_avc_message(AUDIT_USER_AVC, &message),
            SELINUX_ERROR => audit_log_user_avc_message(AUDIT_USER_SELINUX_ERR, &message),
            _ => Ok(()),
        };
        return 0;
    }
    log_full!(
        libc::LOG_AUTH | callback_type_to_priority(kind),
        "selinux: {message}"
    );
    0
}

fn access_denied(message: &str, e: Errno) -> sd_bus::Error {
    let text = sd_basic::errno::strerror(e);
    sd_bus::Error::new(SD_BUS_ERROR_ACCESS_DENIED, format!("{message}: {text}"))
}

/// `None` if there is nothing to check.
fn access_init() -> BusResult<Option<&'static LibSelinux>> {
    static INITIALIZED: AtomicBool = AtomicBool::new(false);

    if !HAVE_SELINUX || !mac_selinux_use() {
        return Ok(None);
    }
    let lib = dlopen_libselinux(LOG_DEBUG)?;
    if INITIALIZED.load(Ordering::Relaxed) {
        return Ok(Some(lib));
    }
    // SAFETY: no options.
    if unsafe { (lib.avc_open)(null(), 0) } != 0 {
        // If the policy is not enforced, the warning is all that the administrator will see of it.
        return log_selinux_enforcing_errno!(Errno::last(), "Failed to open the SELinux AVC")
            .map(|()| None)
            .map_err(|e| access_denied("Failed to open the SELinux AVC", e));
    }
    type AuditCallback = unsafe extern "C" fn(*mut c_void, c_ushort, *mut c_char, usize) -> c_int;
    type LogCallback = unsafe extern "C" fn(c_int, *const c_char, ...) -> c_int;
    let (audit, log): (AuditCallback, LogCallback) = (audit_callback, log_callback);
    // SAFETY: the type of this callback in the library's header.
    unsafe { (lib.selinux_set_callback)(SELINUX_CB_AUDIT, audit as SelinuxCallback) };
    // SAFETY: likewise.
    unsafe { (lib.selinux_set_callback)(SELINUX_CB_LOG, log as SelinuxCallback) };
    INITIALIZED.store(true, Ordering::Relaxed);
    Ok(Some(lib))
}

/// What is accessed: its context and its class.
fn get_our_contexts(
    lib: &LibSelinux,
    m: &Manager,
    u: Option<UnitIdx>,
) -> Result<(String, &'static CStr), Errno> {
    if let Some(context) = u.and_then(|u| m[u].access_selinux_context.as_ref()) {
        return Ok((context.clone(), c"service"));
    }
    // Ours, if nothing is known about the unit.
    let context = lib
        .getcon()
        .map_err(|e| log_debug_errno!(e, "SELinux getcon_raw() failed"))?;
    match context {
        Some(context) => Ok((context, c"system")),
        None => {
            log_debug!("SELinux returned no context of the current process");
            Err(Errno::EOPNOTSUPP)
        }
    }
}

fn check_access(
    lib: &LibSelinux,
    scon: &str,
    (tcon, tclass): (&str, &CStr),
    permission: &str,
    audit_info: &AuditInfo<'_>,
) -> BusResult {
    let enforce = mac_selinux_enforcing();
    let string = |s| CString::new(s).map_err(|_e| Errno::EINVAL);
    let (c_scon, c_tcon, c_permission) = (string(scon)?, string(tcon)?, string(permission)?);
    // SAFETY: strings, and what the callback above takes.
    let r = unsafe {
        (lib.selinux_check_access)(
            c_scon.as_ptr(),
            c_tcon.as_ptr(),
            tclass.as_ptr(),
            c_permission.as_ptr(),
            (&raw const *audit_info).cast_mut().cast(),
        )
    };
    let e = (r < 0).then(Errno::last);

    let message = format!(
        "SELinux access check scon={scon} tcon={tcon} tclass={} perm={permission} state={} function={} path={} cmdline={}",
        tclass.to_string_lossy(),
        if enforce { "enforcing" } else { "permissive" },
        audit_info.function,
        empty_to_na(audit_info.path),
        empty_to_na(audit_info.cmdline)
    );
    let Some(e) = e else {
        log_debug!(
            "{message}: {}",
            sd_basic::errno::strerror(Errno::from_raw(0))
        );
        return Ok(());
    };
    let e = if e == Errno::from_raw(0) {
        Errno::EPERM
    } else {
        e
    };
    log_selinux_enforcing_errno!(e, "{message}").map_err(|e| {
        if enforce {
            access_denied("SELinux policy denies access", e)
        } else {
            e.into()
        }
    })
}

/// If the policy is not enforced, everything is allowed. Denials are reported nevertheless.
pub fn access_check_bus(
    m: &Manager,
    u: Option<UnitIdx>,
    message: &Message,
    permission: &str,
    function: &str,
) -> BusResult {
    let Some(lib) = access_init()? else {
        return Ok(());
    };
    let enforce = mac_selinux_enforcing();

    let creds = message.query_sender_creds(
        SD_BUS_CREDS_PID
            | SD_BUS_CREDS_EUID
            | SD_BUS_CREDS_EGID
            | SD_BUS_CREDS_CMDLINE
            | SD_BUS_CREDS_AUDIT_LOGIN_UID
            | SD_BUS_CREDS_SELINUX_CONTEXT
            | SD_BUS_CREDS_AUGMENT,
    )?;
    // The context has to come from the bus. One from /proc may be that of another process by now.
    if creds.augmented & SD_BUS_CREDS_SELINUX_CONTEXT != 0 {
        return Err(Errno::EPERM.into());
    }
    let scon = creds.selinux_context()?;

    let (acon, tclass) = match get_our_contexts(lib, m, u) {
        Ok(contexts) => contexts,
        Err(e) => {
            let _ = log_selinux_enforcing_errno!(
                e,
                "Failed to retrieves SELinux context of current process (perm={permission}){}",
                if enforce { "" } else { ", ignoring" }
            );
            return if !enforce {
                Ok(())
            } else if e == Errno::EOPNOTSUPP {
                Err(access_denied(
                    "We appear not to have any SELinux context",
                    e,
                ))
            } else {
                Err(access_denied("Failed to get current context", e))
            };
        }
    };

    let cmdline = creds.cmdline().map(|l| l.join(" ")).unwrap_or_default();
    let audit_info = AuditInfo {
        creds: Some(&creds),
        link: None,
        path: u.and_then(|u| m[u].fragment_path.as_deref()),
        cmdline: Some(&cmdline),
        function,
    };
    check_access(lib, scon, (&acon, tclass), permission, &audit_info)
}

pub fn access_check_varlink(
    m: &Manager,
    u: Option<UnitIdx>,
    link: &VarlinkLink,
    permission: &str,
    function: &str,
) -> sd_basic::Result {
    let Some(lib) = access_init().map_err(|e| e.errno())? else {
        return Ok(());
    };
    let enforce = mac_selinux_enforcing();
    let ignoring = if enforce { "" } else { ", ignoring" };

    let fd = match link.fds() {
        Ok((fd, _)) => fd,
        Err(e) => return log_selinux_enforcing_errno!(e, "Failed to get varlink peer fd"),
    };
    // SAFETY: the link keeps it open for the call.
    let scon = match lib.getpeercon(unsafe { BorrowedFd::borrow_raw(fd) }) {
        Ok(Some(scon)) => scon,
        Ok(None) => {
            return if enforce {
                sd_basic::log_error!("Peer does not have SELinux context");
                Err(Errno::EOPNOTSUPP)
            } else {
                sd_basic::log_warning!("Peer does not have SELinux context");
                Ok(())
            };
        }
        Err(e) => {
            return log_selinux_enforcing_errno!(e, "Failed to get peer SELinux context{ignoring}");
        }
    };

    let (acon, tclass) = match get_our_contexts(lib, m, u) {
        Ok(contexts) => contexts,
        Err(e) => {
            return log_selinux_enforcing_errno!(
                e,
                "Failed to retrieves SELinux context of current process (perm={permission}){ignoring}"
            );
        }
    };
    let audit_info = AuditInfo {
        creds: None,
        link: Some(link),
        path: u.and_then(|u| m[u].fragment_path.as_deref()),
        cmdline: None,
        function,
    };
    check_access(lib, &scon, (&acon, tclass), permission, &audit_info).map_err(|e| e.errno())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn functions_are_named() {
        fn method_get_unit() -> &'static str {
            function_name!()
        }
        assert_eq!(method_get_unit(), "method_get_unit");
        let within = || function_name!();
        assert_eq!(within(), "functions_are_named");
    }

    #[test]
    fn audit_data_is_cut_to_the_buffer() {
        let info = AuditInfo {
            creds: None,
            link: None,
            path: Some("/etc/systemd/system/a.service"),
            cmdline: None,
            function: "method_get_unit",
        };
        let whole = "auid=n/a uid=n/a gid=n/a path=\"/etc/systemd/system/a.service\" function=\"method_get_unit\"";
        assert_eq!(info.message(), whole);

        let data = (&raw const info).cast_mut().cast();
        for size in [0, 1, 9, 200] {
            let mut buf = [b'x'; 200];
            // SAFETY: the data is what the callback takes, and the size that of the buffer or less.
            assert_eq!(
                unsafe { audit_callback(data, 0, buf.as_mut_ptr().cast(), size) },
                0
            );
            if size == 0 {
                assert_eq!(buf[0], b'x');
            } else {
                let text = CStr::from_bytes_until_nul(&buf).unwrap().to_str().unwrap();
                assert_eq!(text, &whole[..whole.len().min(size - 1)]);
            }
        }
    }
}
