//! `src/core/ima-setup.c`: loading the policy of the integrity measurement architecture.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Write};

use nix::unistd::{AccessFlags, access};
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::{Result, log_debug_errno, log_error_errno, log_info, log_warning_errno};

const IMA_SECFS_DIR: &str = "/sys/kernel/security/ima";
const IMA_SECFS_POLICY: &str = "/sys/kernel/security/ima/policy";
const IMA_POLICY_PATH: &str = "/etc/ima/ima-policy";

pub fn ima_setup() -> Result {
    if let Err(e) = access(IMA_SECFS_DIR, AccessFlags::F_OK) {
        log_debug_errno!(e, "IMA support is disabled in the kernel, ignoring");
        return Ok(());
    }
    if let Err(e) = access(IMA_SECFS_POLICY, AccessFlags::W_OK) {
        log_warning_errno!(
            e,
            "Another IMA custom policy has already been loaded, ignoring"
        );
        return Ok(());
    }
    if let Err(e) = access(IMA_POLICY_PATH, AccessFlags::F_OK) {
        log_debug_errno!(e, "No IMA custom policy file {IMA_POLICY_PATH}, ignoring");
        return Ok(());
    }

    let open = || match OpenOptions::new().write(true).open(IMA_SECFS_POLICY) {
        Ok(f) => Some(f),
        Err(e) => {
            log_error_errno!(
                e,
                "Failed to open the IMA kernel interface {IMA_SECFS_POLICY}, ignoring"
            );
            None
        }
    };

    // The kernel may be able to load it by its name.
    let Some(mut ima) = open() else { return Ok(()) };
    if !ima.write(IMA_POLICY_PATH.as_bytes()).is_ok_and(|n| n > 0) {
        let input = match File::open(IMA_POLICY_PATH) {
            Ok(f) => f,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to open the IMA custom policy file {IMA_POLICY_PATH}, ignoring"
                );
                return Ok(());
            }
        };
        drop(ima);
        let Some(mut ima) = open() else { return Ok(()) };

        let mut input = BufReader::new(input);
        let mut lineno = 0;
        while let Some(line) = read_line(&mut input, LONG_LINE_MAX).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to read the IMA custom policy file {IMA_POLICY_PATH}"
            )
        })? {
            lineno += 1;
            if !line.is_empty()
                && let Err(e) = ima.write(line.as_bytes())
            {
                return Err(log_error_errno!(
                    e,
                    "Failed to load the IMA custom policy file {IMA_POLICY_PATH}{lineno}"
                ));
            }
        }
    }

    log_info!("Successfully loaded the IMA custom policy {IMA_POLICY_PATH}.");
    Ok(())
}
