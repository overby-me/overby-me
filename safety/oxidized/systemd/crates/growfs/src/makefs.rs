//! systemd-makefs: `src/growfs/makefs.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libblkid.so.1";
}

use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::id128::sd_id128_randomize;
use sd_basic::log::LOG_ERR;
use sd_basic::path_util::path_extract_filename;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info};
use sd_dissect::blockdev_util::lock_whole_block_device;
use sd_dissect::dissect_image::probe_filesystem;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::mkfs_util::{MakeFileSystemFlags, make_filesystem};

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let [_, fstype, device] = argv.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program expects two arguments."
        ));
    };
    let (fstype, device) = (fstype.to_string_lossy(), device.to_string_lossy());

    let st = std::fs::metadata(&*device)
        .map_err(|e| log_error_errno!(e, "Failed to stat \"{device}\""))?;
    let _lock_fd = if st.file_type().is_block_device() {
        // So that udev does not interfere with our work.
        let fd =
            lock_whole_block_device(st.rdev(), OFlag::O_WRONLY, libc::LOCK_EX).map_err(|e| {
                log_error_errno!(e, "Failed to lock whole block device of \"{device}\"")
            })?;
        Some(fd)
    } else {
        log_debug!("{device} is not a block device, no need to lock.");
        None
    };

    let detected = probe_filesystem(&device).map_err(|e| match e {
        Errno::EUCLEAN => log_full_errno_field!(
            LOG_ERR,
            e,
            "Ambiguous results of probing for file system on \"{device}\", refusing to proceed."
        ),
        e => log_error_errno!(e, "Failed to probe \"{device}\""),
    })?;
    if let Some(detected) = detected {
        log_info!("'{device}' is not empty (contains file system of type {detected}), exiting.");
        return Ok(0);
    }

    let label = path_extract_filename(&device)
        .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{device}'"))?;
    make_filesystem(
        &device,
        &fstype,
        &label,
        None,
        sd_id128_randomize(),
        MakeFileSystemFlags::DISCARD | MakeFileSystemFlags::QUIET,
        0,
        None,
        None,
        &[],
    )?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
