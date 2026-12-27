//! pam_systemd_loadkey.so: `src/login/pam_systemd_loadkey.c`

sd_basic::dlopen_notes! {
    required: "libpam.so.0";
}

use std::ffi::{CStr, CString};
use std::panic::catch_unwind;

use libc::{c_char, c_int};
use sd_basic::Errno;
use sd_basic::ask_password_api::keyring_read;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::nulstr_util::strv_parse_nulstr;
use sd_basic::pam_util::{
    PAM_AUTHINFO_UNAVAIL, PAM_AUTHTOK, PAM_SERVICE_ERR, PAM_SUCCESS, PamHandle, PamModule,
    pam_log_setup,
};

/// What systemd-cryptsetup stores the password under.
const DEFAULT_KEYNAME: &str = "cryptsetup";

/// request_key(2) for a key of the type "user".
fn request_key(name: &str) -> Result<i32, Errno> {
    let name = CString::new(name).map_err(|_nul| Errno::EINVAL)?;
    let no_callout = std::ptr::null::<c_char>();
    // SAFETY: takes two strings, and nothing is to be made if there is no such key.
    let r = unsafe {
        libc::syscall(
            libc::SYS_request_key,
            c"user".as_ptr(),
            name.as_ptr(),
            no_callout,
            0,
        )
    };
    Errno::result(r).map(|serial| serial as i32)
}

fn authenticate(pam: &PamModule, args: &[String]) -> Result<(), c_int> {
    let mut keyname = DEFAULT_KEYNAME;
    let mut debug = false;
    for arg in args {
        if let Some(p) = arg.strip_prefix("keyname=") {
            keyname = p;
        } else if arg == "debug" {
            debug = true;
        } else {
            pam.syslog(
                LOG_WARNING,
                &format!("Unknown parameter '{arg}', ignoring."),
            );
        }
    }
    let debug = |message: &str| {
        if debug {
            pam.syslog(LOG_DEBUG, message);
        }
    };
    debug("pam-systemd-loadkey: initializing...");

    let serial = request_key(keyname).map_err(|e| match e {
        Errno::ENOKEY => {
            debug(&format!("Key not found: {keyname}"));
            PAM_AUTHINFO_UNAVAIL
        }
        Errno::EKEYEXPIRED => {
            debug(&format!("Key expired: {keyname}"));
            PAM_AUTHINFO_UNAVAIL
        }
        e => pam.syslog_errno(LOG_ERR, e, "Failed to look up the key: %m"),
    })?;
    let key = keyring_read(serial)
        .map_err(|e| pam.syslog_errno(LOG_ERR, e, "Failed to read the key: %m"))?;

    let passwords = strv_parse_nulstr(&key);
    let Some(password) = passwords.last() else {
        debug("Key is empty.");
        return Err(PAM_AUTHINFO_UNAVAIL);
    };
    if passwords.len() > 1 {
        debug("Multiple passwords found in the key. Using the last one.");
    }
    let mut password = CString::new(*password)
        .map_err(|_nul| PAM_SERVICE_ERR)?
        .into_bytes_with_nul();
    let r = CStr::from_bytes_with_nul(&password)
        .map_err(|_nul| PAM_SERVICE_ERR)
        .and_then(|p| pam.set_item(PAM_AUTHTOK, p));
    explicit_bzero_safe(&mut password);
    r.map_err(|e| pam.syslog_pam_error(LOG_ERR, e, "Failed to set PAM auth token: @PAMERR@"))
}

/// # Safety
///
/// libpam calls this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_authenticate(
    pamh: *mut PamHandle,
    _flags: c_int,
    argc: c_int,
    argv: *const *const c_char,
) -> c_int {
    catch_unwind(|| {
        // SAFETY: the handle is valid during the call.
        let Ok(pam) = (unsafe { PamModule::new(pamh) }) else {
            return PAM_SERVICE_ERR;
        };
        pam_log_setup();
        let args: Vec<String> = (0..argc.max(0) as usize)
            .map(|i| {
                // SAFETY: libpam passes an array of `argc` pointers.
                let arg = unsafe { argv.add(i) };
                // SAFETY: it is inside of that array.
                let arg = unsafe { *arg };
                // SAFETY: each of them is a string that lives as long as the call.
                unsafe { CStr::from_ptr(arg) }
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        authenticate(&pam, &args).err().unwrap_or(PAM_SUCCESS)
    })
    .unwrap_or(PAM_SERVICE_ERR)
}

/// # Safety
///
/// libpam calls this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pam_sm_setcred(
    _pamh: *mut PamHandle,
    _flags: c_int,
    _argc: c_int,
    _argv: *const *const c_char,
) -> c_int {
    PAM_SUCCESS
}
