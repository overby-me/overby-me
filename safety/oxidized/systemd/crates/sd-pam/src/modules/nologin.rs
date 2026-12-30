//! `pam_nologin.c`: while there is a file, only root gets in.

use std::ffi::c_int;
use std::fs::File;
use std::io::Read;

use sd_basic::log::{LOG_CRIT, LOG_ERR};
use sd_basic::pam_util::*;

use super::{Call, account};
use crate::dispatch::Choice;

const DEFAULT_PATHS: [&str; 2] = ["/var/run/nologin", "/etc/nologin"];

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    let mut otherwise = Err(PAM_IGNORE);
    let mut file = None;
    for arg in call.args() {
        if arg == "successok" {
            otherwise = Ok(());
        } else if let Some(path) = arg.strip_prefix("file=") {
            file = Some(path.to_owned());
        } else {
            call.log(LOG_ERR, &format!("unknown option: {arg}"));
        }
    }
    if call.choice == Choice::SetCred {
        return otherwise;
    }

    let user = call.user_or_log().map_err(|_e| PAM_USER_UNKNOWN)?;
    let opened = match file {
        Some(path) => File::open(path).ok(),
        None => DEFAULT_PATHS.iter().find_map(|p| File::open(p).ok()),
    };
    let Some(mut file) = opened else {
        return otherwise;
    };
    let (style, r) = match account(&user) {
        None => (PAM_ERROR_MSG, Err(PAM_USER_UNKNOWN)),
        Some(a) if a.uid != 0 => (PAM_ERROR_MSG, Err(PAM_AUTH_ERR)),
        Some(_) => (PAM_TEXT_INFO, otherwise),
    };

    let Ok(metadata) = file.metadata() else {
        return r;
    };
    if metadata.is_dir() {
        return Err(PAM_SYSTEM_ERR);
    }
    let size = metadata.len();
    if size == 0 {
        return r;
    }
    if size > i32::MAX as u64 {
        call.log(LOG_CRIT, "file too large");
        return Err(PAM_SYSTEM_ERR);
    }
    let mut message = Vec::new();
    match (&mut file).take(size).read_to_end(&mut message) {
        Ok(n) if n as u64 == size => {}
        _ => return Err(PAM_SYSTEM_ERR),
    }
    call.say(style, &String::from_utf8_lossy(&message));
    r
}
