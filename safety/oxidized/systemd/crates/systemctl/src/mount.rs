//! `src/systemctl/systemctl-mount.c`

use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::time::USEC_INFINITY;
use sd_basic::unit_name::unit_name_mangle;
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call};
use sd_bus_shared::bus_util::bus_log_create_error;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::BusFocus;

pub fn verb_bind(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let n = unit_name_mangle(&args[1], c.mangle_flags())
        .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?;
    let args = (&n, &args[2], args.get(3), c.read_only, c.mkdir);
    bus_call_method(&bus, &BUS_SYSTEMD_MGR, "BindMountUnit", &args)
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to bind mount: {e}"))?;
    Ok(0)
}

pub fn verb_mount_image(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let n = unit_name_mangle(&args[1], c.mangle_flags())
        .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?;

    let mut options = vec![];
    if let Some(o) = args.get(4) {
        let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNESCAPE_SEPARATORS;
        match extract_many_words::<2>(&mut Some(o), Some(":"), flags)? {
            [None, _] => {}
            // Just options, they are for the root partition or the only file system.
            [Some(o), None] => options.push(("root".into(), o)),
            [Some(partition), Some(mount_options)] => {
                if PartitionDesignator::from_string(&partition).is_none() {
                    return Err(bus_log_create_error(Errno::EINVAL));
                }
                options.push((partition, mount_options));
            }
        }
    }

    let mut m = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, "MountImageUnit")
        .map_err(bus_log_create_error)?;
    m.append_args(&(&n, &args[2], args.get(3), c.read_only, c.mkdir, options))
        .map_err(bus_log_create_error)?;
    bus.call(m, USEC_INFINITY)
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to mount image: {e}"))?;
    Ok(0)
}
