// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/test-udev-rule-runner.c`: applies the rules to one device of a made-up sysfs, for `test/test-udev.py`.

sd_basic::link_shared_library!();

use std::process::ExitCode;

use nix::mount::MsFlags;
use nix::sys::stat::{Mode, SFlag, mknod};
use nix::unistd::unlink;
use sd_basic::fs_util::rmdir_parents;
use sd_basic::label_util::mac_init;
use sd_basic::log::{LOG_ERR, LOG_NOTICE, log_open, log_parse_environment, log_set_max_level};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::mount_util::mount_nofollow_verbose;
use sd_basic::namespace_util::detach_mount_namespace;
use sd_basic::parse_util::safe_atou;
use sd_basic::signal_util::sigprocmask_many;
use sd_basic::time::usleep_safe;
use sd_basic::{Errno, Result, log_debug_errno, log_error, log_error_errno};
use sd_device::{Device, DeviceAction};
use systemd_udev::udev_def::{EventMode, ResolveNameTiming};
use systemd_udev::udev_event::{UdevEvent, udev_event_execute_rules};
use systemd_udev::udev_rules::udev_rules_load;
use systemd_udev::udev_spawn::udev_event_execute_run;

fn device_new_from_synthetic_event(syspath: &str, action: &str) -> Result<Device> {
    let action = DeviceAction::from_string(action).ok_or(Errno::EINVAL)?;
    let dev = Device::new_from_syspath(syspath)?;
    dev.set_action(action)?;
    Ok(dev)
}

fn fake_filesystems() -> Result {
    detach_mount_namespace()
        .map_err(|e| log_error_errno!(e, "Failed to detach mount namespace"))?;
    for (source, target, ignore_mount_error) in [
        ("tmpfs/sys", "/sys", false),
        ("tmpfs/dev", "/dev", false),
        ("run", "/run", false),
        ("run", "/etc/udev/rules.d", true),
        ("run", "/usr/lib/udev/rules.d", true),
    ] {
        let level = if ignore_mount_error {
            LOG_NOTICE
        } else {
            LOG_ERR
        };
        let r = mount_nofollow_verbose(level, Some(source), target, None, MsFlags::MS_BIND, None);
        if !ignore_mount_error {
            r?;
        }
    }
    Ok(())
}

/// Does what devtmpfs would do.
fn update_device_node(dev: &Device, action: &str) -> Result {
    let Ok(devname) = dev.devname() else {
        return Ok(());
    };
    if action == "remove" {
        unlink(devname.as_str()).map_err(|e| log_error_errno!(e, "unlink('{devname}') failed"))?;
        let _ = rmdir_parents(&devname, "/dev");
        return Ok(());
    }
    let kind = if dev.in_subsystem(&["block"])? {
        SFlag::S_IFBLK
    } else {
        SFlag::S_IFCHR
    };
    let _ = mkdir_parents_label(&devname, 0o755);
    mknod(
        devname.as_str(),
        kind,
        Mode::S_IRUSR | Mode::S_IWUSR,
        dev.devnum().unwrap_or(0),
    )
    .map_err(|e| log_error_errno!(e, "mknod() failed for '{devname}'"))
}

fn run(args: &[String]) -> Result {
    log_set_max_level(sd_basic::log::LOG_INFO);
    log_parse_environment();
    let _ = log_open();

    if !(1..=3).contains(&args.len()) {
        log_error!(
            "This program needs between one and three arguments, {} given",
            args.len()
        );
        return Err(Errno::EINVAL);
    }

    fake_filesystems()?;

    let [action, devpath, delay @ ..] = args else {
        if args[0] == "check" {
            return Ok(());
        }
        log_error!("Unknown argument: {}", args[0]);
        return Err(Errno::EINVAL);
    };

    mac_init()?;

    if let Some(delay) = delay.first() {
        let usec = safe_atou(delay).map_err(|e| log_error_errno!(e, "Invalid delay '{delay}'"))?;
        let _ = usleep_safe(usec.into());
    }

    let rules = udev_rules_load(ResolveNameTiming::Early, &[])?;
    let dev = device_new_from_synthetic_event(&format!("/sys{devpath}"), action)
        .map_err(|e| log_debug_errno!(e, "Failed to open device '{devpath}'"))?;
    let mut event = UdevEvent::new(&dev, None, EventMode::TestRuleRunner);
    sigprocmask_many(
        libc::SIG_BLOCK,
        &[libc::SIGTERM, libc::SIGINT, libc::SIGHUP],
    )?;

    update_device_node(&dev, action)?;

    let _ = udev_event_execute_rules(&mut event, &rules);
    udev_event_execute_run(&mut event);
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if run(&args).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
