//! `src/analyze/analyze-dump.c`

use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_message_util::{bus_message_dump_fd, bus_message_dump_string};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;

use crate::analyze::{Args, acquire_bus};

fn dump_string(bus: &Bus) -> Result {
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "Dump", &())
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to call Dump: {e}"))?;
    bus_message_dump_string(&reply)
}

fn dump_fd(bus: &Bus) -> Result {
    match bus_call_method(bus, &BUS_SYSTEMD_MGR, "DumpByFileDescriptor", &()) {
        Ok(reply) => bus_message_dump_fd(&reply),
        // Old managers do not have this, whatever the bus can do.
        Err(e) if matches!(e.errno(), Errno::EACCES | Errno::EBADR) => dump_string(bus),
        Err(e) => Err(log_error_synthetic!(
            e.errno(),
            "Failed to call DumpByFileDescriptor: {e}"
        )),
    }
}

fn dump_patterns(bus: &Bus, patterns: &[String], by_fd: bool) -> Result {
    let method = if by_fd {
        "DumpUnitsMatchingPatternsByFileDescriptor"
    } else {
        "DumpUnitsMatchingPatterns"
    };
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, method, &(patterns,))
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to call {method}: {e}"))?;
    if by_fd {
        bus_message_dump_fd(&reply)
    } else {
        bus_message_dump_string(&reply)
    }
}

fn mangle_patterns(args: &[String]) -> Result<Vec<String>> {
    args.iter()
        .map(|arg| {
            unit_name_mangle_with_suffix(arg, None, UnitNameMangle::GLOB, ".service")
                .map_err(|e| log_error_errno!(e, "Failed to mangle name '{arg}'"))
        })
        .collect()
}

pub fn verb_dump(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    let patterns = mangle_patterns(argv.get(1..).unwrap_or_default())?;
    let by_fd = bus.can_send(b'h').map_err(|e| {
        log_error_errno!(
            e,
            "Unable to determine if bus connection supports fd passing"
        )
    })?;

    pager_open(args.pager_flags);

    match (patterns.is_empty(), by_fd) {
        (true, true) => dump_fd(&bus),
        (true, false) => dump_string(&bus),
        (false, _) => dump_patterns(&bus, &patterns, by_fd),
    }
    .map(|()| 0)
}
