//! `src/bootctl/bootctl-cleanup.c`

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use nix::unistd::{UnlinkatFlags, unlinkat};
use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::path_util::{path_join, skip_leading_slash};
use sd_basic::recurse_dir::{RecurseDirEvent, RecurseDirFlags, RecurseDirResult, recurse_dir};
use sd_basic::{Errno, Result, log_error_errno, log_full_errno, log_info};
use sd_boot_shared::bootspec::{BootConfig, BootEntrySource};

use crate::bootctl_unlink::boot_config_count_known_files;
use crate::bootctl_util::{gather, settle_entry_token};
use crate::bootspec_util::boot_config_load_and_select;
use crate::{Args, acquire_esp, acquire_xbootldr};

fn cleanup_orphaned_files(
    args: &mut Args,
    config: &BootConfig,
    source: BootEntrySource,
    root: &str,
) -> Result {
    log_info!("Cleaning {root}");
    let entry_token = settle_entry_token(args)?;
    let known_files = boot_config_count_known_files(config, source);

    let flags =
        ChaseFlags::PREFIX_ROOT | ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::TRIGGER_AUTOFS;
    let dir_fd = match chase_and_open(
        &entry_token,
        Some(root),
        flags,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    ) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| {
            log_error_errno!(
                e,
                "Failed to open '{root}/{}'",
                skip_leading_slash(&entry_token)
            )
        })?,
    };
    let dry_run = args.dry_run;
    // The paths are those that boot entries use.
    recurse_dir(
        dir_fd.as_fd(),
        Some(&path_join(&["/", &entry_token])),
        0,
        None,
        RecurseDirFlags::SORT,
        &mut |event, item| {
            let (RecurseDirEvent::Entry, Some(path), Some(dir_fd), Some(de)) =
                (event, item.path, item.dir_fd, item.de)
            else {
                return Ok(RecurseDirResult::Continue);
            };
            if known_files.contains_key(path) {
                return Ok(RecurseDirResult::Continue);
            }
            if dry_run {
                log_info!("Would remove {path}");
                return Ok(RecurseDirResult::Continue);
            }
            match unlinkat(dir_fd, de.name.as_c_str(), UnlinkatFlags::NoRemoveDir) {
                Ok(()) => log_info!("Removed {path}"),
                Err(e) => {
                    let level = if e == Errno::ENOENT {
                        LOG_DEBUG
                    } else {
                        LOG_WARNING
                    };
                    log_full_errno!(level, e, "Failed to remove \"{path}\", ignoring");
                }
            }
            Ok(RecurseDirResult::Continue)
        },
    )
    .map_err(|e| log_error_errno!(e, "Failed to cleanup {}", path_join(&[root, &entry_token])))
    .map(drop)
}

/// Removes files of this installation that no boot entry refers to.
pub fn verb_cleanup(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let esp_devid = acquire_esp(args, Some(false), false)?.devid;
    let xbootldr_devid = acquire_xbootldr(args, Some(false))?.map_or(0, |p| p.devid);
    let (esp_path, xbootldr_path) = (args.esp_path.clone(), args.xbootldr_path.clone());
    let config = boot_config_load_and_select(
        args.root.as_deref(),
        (esp_path.as_deref(), esp_devid),
        (xbootldr_path.as_deref(), xbootldr_devid),
    )?;

    let mut r = Ok(());
    if let Some(esp_path) = esp_path {
        gather(
            &mut r,
            cleanup_orphaned_files(args, &config, BootEntrySource::Esp, &esp_path),
        );
    }
    if let Some(xbootldr_path) = xbootldr_path
        && xbootldr_devid != esp_devid
    {
        gather(
            &mut r,
            cleanup_orphaned_files(args, &config, BootEntrySource::Xbootldr, &xbootldr_path),
        );
    }
    r.map(|()| 0)
}
