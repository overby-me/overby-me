//! `src/core/ipe-setup.c`: loading the policies of the integrity policy enforcement module.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;

use nix::unistd::{AccessFlags, access};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::errno::errno_of;
use sd_basic::fileio::{ReadFullFileFlags, WriteStringFileFlags, read_full_fd, write_string_file};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{filename_is_valid, path_extract_filename};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error, log_error_errno, log_full_errno_field, log_info,
};

const IPE_SECFS_DIR: &str = "/sys/kernel/security/ipe";
const IPE_SECFS_NEW_POLICY: &str = "/sys/kernel/security/ipe/new_policy";
const IPE_SECFS_POLICIES: &str = "/sys/kernel/security/ipe/policies";

fn open_for_writing(path: &str) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| errno_of(&e))
}

pub fn ipe_setup() -> Result {
    if let Err(e) = access(IPE_SECFS_DIR, AccessFlags::F_OK) {
        log_debug_errno!(e, "IPE support is disabled in the kernel, ignoring");
        return Ok(());
    }

    let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN;
    let policies = conf_files_list_strv(Some(".p7b"), None, flags, &conf_paths("ipe"))
        .map_err(|e| log_error_errno!(e, "Failed to assemble list of IPE policies"))?;

    for policy in policies {
        let file_name = path_extract_filename(&policy).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to extract filename from IPE policy path {policy}"
            )
        })?;
        let policy_name = file_name.strip_suffix(".p7b").unwrap_or(&file_name);
        if !filename_is_valid(policy_name) {
            log_error!("Invalid IPE policy name {policy_name}");
            return Err(Errno::EINVAL);
        }

        let input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&policy)
            .map_err(|e| log_error_errno!(e, "Failed to open the IPE policy file {policy}"))?;

        // If it is not installed yet, install and activate it.
        let output_path = format!("{IPE_SECFS_POLICIES}/{policy_name}/update");
        let output = match open_for_writing(&output_path) {
            Err(Errno::ENOENT) => open_for_writing(IPE_SECFS_NEW_POLICY),
            r => r,
        };
        let mut output = output
            .map_err(|e| log_error_errno!(e, "Failed to open the IPE policy handle for writing"))?;

        // The kernel checks the signature of each write(), so there can be only one.
        read_full_fd(input.as_fd(), None, None, ReadFullFileFlags::empty())
            .and_then(|data| output.write(&data).map_err(|e| errno_of(&e)))
            .map_err(|e| {
                log_error_errno!(e, "Failed to copy the IPE policy {policy} to {output_path}")
            })?;
        drop(output);

        let activate_path = format!("{IPE_SECFS_POLICIES}/{policy_name}/active");
        match write_string_file(&activate_path, "1", WriteStringFileFlags::DISABLE_BUFFER) {
            Ok(()) => log_info!("Successfully loaded and activated the IPE policy {policy_name}."),
            Err(Errno::ESTALE) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    Errno::ESTALE,
                    "IPE policy {policy_name} is already loaded with a version that is equal or higher, skipping."
                );
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to activate the IPE policy {policy_name}"
                ));
            }
        }
    }
    Ok(())
}
