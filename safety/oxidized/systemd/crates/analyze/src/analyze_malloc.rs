//! `src/analyze/analyze-malloc.c`

use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus::Bus;
use sd_bus::bus_internal::service_name_is_valid;
use sd_bus_shared::bus_message_util::bus_message_dump_fd;
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;

use crate::analyze::{Args, SYSTEMD1, acquire_bus};

fn dump_malloc_info(bus: &Bus, service: &str) -> Result {
    let reply = bus
        .call_method(
            Some(service),
            "/org/freedesktop/MemoryAllocation1",
            Some("org.freedesktop.MemoryAllocation1"),
            "GetMallocInfo",
            &(),
        )
        .map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Failed to call GetMallocInfo on '{service}': {e}"
            )
        })?;
    bus_message_dump_fd(&reply)
}

pub fn verb_malloc(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let mut services: Vec<&str> = argv.iter().skip(1).map(String::as_str).collect();
    if let Some(service) = services.iter().find(|s| !service_name_is_valid(s)) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "D-Bus service name '{service}' is not valid."
        ));
    }
    if services.is_empty() {
        services.push(SYSTEMD1);
    }

    let bus = acquire_bus(args)?;
    let can_receive = bus.can_send(b'h').map_err(|e| {
        log_error_errno!(
            e,
            "Unable to determine if bus connection supports fd passing"
        )
    })?;
    if !can_receive {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Unable to receive FDs over D-Bus."
        ));
    }

    pager_open(args.pager_flags);

    for service in services {
        dump_malloc_info(&bus, service)?;
    }
    Ok(0)
}
