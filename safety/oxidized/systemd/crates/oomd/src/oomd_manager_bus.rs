//! `src/oom/oomd-manager-bus.c`

use sd_basic::memfd_util::memfd_new_and_seal_string;
use sd_bus::bus_objects::SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED;
use sd_bus::{BusResult, Message, UnixFd, Vtable};
use sd_daemon_shared::bus_log_control_api::log_control_object;
use sd_daemon_shared::bus_object::BusObjectImplementation;

use crate::oomd_manager::{Manager, manager_get_dump_string};

fn bus_method_dump_by_fd(m: &mut Manager, _: &(), message: &Message) -> BusResult {
    let fd = memfd_new_and_seal_string(Some("oomd-dump"), &manager_get_dump_string(m))?;
    Ok(message.reply_method_return(&(UnixFd(fd),))?)
}

static MANAGER_VTABLE: Vtable<Manager, ()> = Vtable::new(
    0,
    &[
        Vtable::method(
            "DumpByFileDescriptor",
            &[],
            &[("h", "fd")],
            bus_method_dump_by_fd,
            UNPRIVILEGED,
        ),
        Vtable::signal("Killed", &[("s", "cgroup"), ("s", "reason")], 0),
    ],
);

pub static BUS_OBJECTS: [BusObjectImplementation<Manager, ()>; 2] = [
    BusObjectImplementation {
        vtables: &[&MANAGER_VTABLE],
        ..BusObjectImplementation::new("/org/freedesktop/oom1", "org.freedesktop.oom1.Manager")
    },
    log_control_object(),
];
