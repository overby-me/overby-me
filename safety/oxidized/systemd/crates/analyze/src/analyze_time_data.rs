//! `src/analyze/analyze-time-data.c`: when the manager and the units did what, on a time axis that starts with the boot.

use std::fmt::Write;

use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::special::SPECIAL_DEFAULT_TARGET;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, Usec, format_timespan, timestamp_is_set};
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::{Errno, Result, log_error_errno_field, log_warning_errno, log_warning_errno_field};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_util::bus_parse_unit_info;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::log_error_synthetic;

use crate::analyze::{Args, SYSTEMD1, UNIT_INTERFACE, get_property};

#[derive(Debug, Default)]
pub struct BootTimes {
    pub firmware_time: Usec,
    pub loader_time: Usec,
    pub kernel_time: Usec,
    pub kernel_done_time: Usec,
    pub initrd_time: Usec,
    pub userspace_time: Usec,
    pub finish_time: Usec,
    pub previous_shutdown_start_time: Usec,
    pub previous_shutdown_finish_time: Usec,
    pub previous_shutdown_late_start_time: Usec,
    pub previous_shutdown_late_finish_time: Usec,
    pub security_start_time: Usec,
    pub security_finish_time: Usec,
    pub generators_start_time: Usec,
    pub generators_finish_time: Usec,
    pub unitsload_start_time: Usec,
    pub unitsload_finish_time: Usec,
    pub initrd_security_start_time: Usec,
    pub initrd_security_finish_time: Usec,
    pub initrd_generators_start_time: Usec,
    pub initrd_generators_finish_time: Usec,
    pub initrd_unitsload_start_time: Usec,
    pub initrd_unitsload_finish_time: Usec,
    pub soft_reboots_count: u32,

    /// A user manager may have been started long after the boot, and a plot would be mostly empty. So its own start is
    /// the beginning, and this is what was subtracted from the times above, and has to be from those of units.
    pub reverse_offset: Usec,
}

static BOOT_PROPERTIES: &[BusPropertiesMap<BootTimes>] = &[
    bus_property!("FirmwareTimestampMonotonic", "t", firmware_time),
    bus_property!("LoaderTimestampMonotonic", "t", loader_time),
    bus_property!("KernelTimestamp", "t", kernel_time),
    bus_property!("InitRDTimestampMonotonic", "t", initrd_time),
    bus_property!("UserspaceTimestampMonotonic", "t", userspace_time),
    bus_property!("FinishTimestampMonotonic", "t", finish_time),
    bus_property!("SecurityStartTimestampMonotonic", "t", security_start_time),
    bus_property!(
        "SecurityFinishTimestampMonotonic",
        "t",
        security_finish_time
    ),
    bus_property!(
        "PreviousShutdownStartTimestampMonotonic",
        "t",
        previous_shutdown_start_time
    ),
    bus_property!(
        "PreviousShutdownFinishTimestampMonotonic",
        "t",
        previous_shutdown_finish_time
    ),
    bus_property!(
        "PreviousShutdownLateStartTimestampMonotonic",
        "t",
        previous_shutdown_late_start_time
    ),
    bus_property!(
        "PreviousShutdownLateFinishTimestampMonotonic",
        "t",
        previous_shutdown_late_finish_time
    ),
    bus_property!(
        "GeneratorsStartTimestampMonotonic",
        "t",
        generators_start_time
    ),
    bus_property!(
        "GeneratorsFinishTimestampMonotonic",
        "t",
        generators_finish_time
    ),
    bus_property!(
        "UnitsLoadStartTimestampMonotonic",
        "t",
        unitsload_start_time
    ),
    bus_property!(
        "UnitsLoadFinishTimestampMonotonic",
        "t",
        unitsload_finish_time
    ),
    bus_property!(
        "InitRDSecurityStartTimestampMonotonic",
        "t",
        initrd_security_start_time
    ),
    bus_property!(
        "InitRDSecurityFinishTimestampMonotonic",
        "t",
        initrd_security_finish_time
    ),
    bus_property!(
        "InitRDGeneratorsStartTimestampMonotonic",
        "t",
        initrd_generators_start_time
    ),
    bus_property!(
        "InitRDGeneratorsFinishTimestampMonotonic",
        "t",
        initrd_generators_finish_time
    ),
    bus_property!(
        "InitRDUnitsLoadStartTimestampMonotonic",
        "t",
        initrd_unitsload_start_time
    ),
    bus_property!(
        "InitRDUnitsLoadFinishTimestampMonotonic",
        "t",
        initrd_unitsload_finish_time
    ),
    bus_property!("SoftRebootsCount", "u", soft_reboots_count),
];

fn subtract_timestamp(a: &mut Usec, b: Usec) {
    if *a > 0 {
        assert!(*a >= b, "nothing happened before the manager was started");
        *a -= b;
    }
}

fn log_not_finished(args: &Args, finish_time: Usec) -> Errno {
    let user = if args.runtime_scope == RuntimeScope::System {
        ""
    } else {
        " --user"
    };
    log_error_synthetic!(
        Errno::EINPROGRESS,
        "Bootup is not yet finished (org.freedesktop.systemd1.Manager.FinishTimestampMonotonic={finish_time}).\n\
         Please try again later.\n\
         Hint: Use 'systemctl{user} list-jobs' to see active jobs"
    )
}

impl BootTimes {
    fn adjust(&mut self, is_system: bool) {
        if is_system && self.soft_reboots_count > 0 {
            self.adjust_for_soft_reboot();
        } else if is_system && timestamp_is_set(self.security_start_time) {
            // Only set outside of containers.
            self.kernel_done_time = if self.initrd_time > 0 {
                self.initrd_time
            } else {
                self.userspace_time
            };
        } else {
            self.adjust_for_late_start();
        }
    }

    /// On a soft reboot the times of firmware, kernel and initrd are those of an earlier boot.
    fn adjust_for_soft_reboot(&mut self) {
        self.firmware_time = 0;
        self.loader_time = 0;
        self.kernel_time = 0;
        self.initrd_time = 0;
        self.initrd_security_start_time = 0;
        self.initrd_security_finish_time = 0;
        self.initrd_generators_start_time = 0;
        self.initrd_generators_finish_time = 0;
        self.initrd_unitsload_start_time = 0;
        self.initrd_unitsload_finish_time = 0;
        self.reverse_offset = self.previous_shutdown_start_time;

        if timestamp_is_set(self.finish_time) {
            subtract_timestamp(&mut self.finish_time, self.reverse_offset);
        }
        subtract_timestamp(&mut self.userspace_time, self.reverse_offset);
        self.adjust_start_of_manager();
    }

    /// For the manager of a user or a container.
    fn adjust_for_late_start(&mut self) {
        self.reverse_offset = self.userspace_time;

        self.firmware_time = 0;
        self.loader_time = 0;
        self.kernel_time = 0;
        self.initrd_time = 0;
        self.userspace_time = 0;
        self.security_start_time = 0;
        self.security_finish_time = 0;

        subtract_timestamp(&mut self.finish_time, self.reverse_offset);
        self.adjust_start_of_manager();
    }

    fn adjust_start_of_manager(&mut self) {
        for t in [
            &mut self.generators_start_time,
            &mut self.generators_finish_time,
            &mut self.unitsload_start_time,
            &mut self.unitsload_finish_time,
        ] {
            subtract_timestamp(t, self.reverse_offset);
        }
    }
}

pub fn acquire_boot_times(bus: &Bus, args: &Args, require_finished: bool) -> Result<BootTimes> {
    let mut times = BootTimes::default();
    bus_map_all_properties(
        bus,
        SYSTEMD1,
        "/org/freedesktop/systemd1",
        BOOT_PROPERTIES,
        &mut times,
    )
    .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get timestamp properties: {e}"))?;

    if require_finished && times.finish_time == 0 {
        return Err(log_not_finished(args, times.finish_time));
    }

    times.adjust(args.runtime_scope == RuntimeScope::System);
    Ok(times)
}

/// With the time of the previous shutdown if that was handed over to us, in a live update by kexec. Returns how long
/// it took.
fn append_previous_shutdown(text: &mut String, t: &BootTimes) -> Usec {
    let all = [
        t.previous_shutdown_start_time,
        t.previous_shutdown_finish_time,
        t.previous_shutdown_late_start_time,
        t.previous_shutdown_late_finish_time,
    ];
    if !all.into_iter().all(timestamp_is_set) {
        return 0;
    }
    let mut total = 0;
    for (pair, what) in all.windows(2).zip(["stopping", "exit", "systemd-shutdown"]) {
        let span = pair[1].saturating_sub(pair[0]);
        let _ = write!(text, "{} ({what}) + ", msec(span));
        total += span;
    }
    total
}

fn msec(t: Usec) -> String {
    format_timespan(t, USEC_PER_MSEC)
}

pub fn pretty_boot_time(bus: &Bus, t: &BootTimes) -> String {
    let path = unit_dbus_path_from_name(SPECIAL_DEFAULT_TARGET);
    let unit_id = get_property::<String>(bus, &path, UNIT_INTERFACE, "Id")
        .map_err(|e| {
            log_warning_errno_field!(e, "default.target doesn't seem to exist, ignoring: {e}");
        })
        .ok();
    let activated_time =
        get_property::<Usec>(bus, &path, UNIT_INTERFACE, "ActiveEnterTimestampMonotonic")
            .unwrap_or_else(|e| {
                let e = log_error_errno_field!(e.errno(), "Failed to parse reply: {e}");
                log_warning_errno!(e, "Could not get time to reach default.target, ignoring");
                USEC_INFINITY
            });

    let mut text = String::from("Startup finished in ");
    let shutdown_time = append_previous_shutdown(&mut text, t);

    // C calculates with unsigned numbers as well, and has no check either.
    let mut add = |set: bool, span: Usec, what: &str| {
        if set {
            let _ = write!(text, "{} ({what}) + ", msec(span));
        }
    };
    add(
        timestamp_is_set(t.firmware_time),
        t.firmware_time.wrapping_sub(t.loader_time),
        "firmware",
    );
    add(timestamp_is_set(t.loader_time), t.loader_time, "loader");
    add(
        timestamp_is_set(t.kernel_done_time),
        t.kernel_done_time,
        "kernel",
    );
    add(
        timestamp_is_set(t.initrd_time),
        t.userspace_time.wrapping_sub(t.initrd_time),
        "initrd",
    );
    add(
        t.soft_reboots_count > 0,
        t.userspace_time,
        &format!("soft reboot #{}", t.soft_reboots_count),
    );
    let _ = write!(
        text,
        "{} (userspace) ",
        msec(t.finish_time.wrapping_sub(t.userspace_time))
    );
    if timestamp_is_set(t.kernel_done_time) {
        let total = shutdown_time + t.firmware_time + t.finish_time;
        let _ = write!(text, "= {} ", msec(total));
    }

    match unit_id {
        None => text.push_str("\ncould not find default.target."),
        Some(id) if timestamp_is_set(activated_time) => {
            // After a soft reboot the time of userspace has the offset subtracted, but the one of the unit has not.
            let base = if t.soft_reboots_count > 0 && timestamp_is_set(t.userspace_time) {
                t.userspace_time + t.reverse_offset
            } else if timestamp_is_set(t.userspace_time) {
                t.userspace_time
            } else {
                t.reverse_offset
            };
            let span = msec(activated_time.wrapping_sub(base));
            let _ = write!(text, "\n{id} reached after {span} in userspace.");
        }
        Some(id) if activated_time == 0 => {
            let _ = write!(text, "\n{id} was never reached.");
        }
        Some(id) => {
            let _ = write!(text, "\nCould not get time to reach {id}.");
        }
    }
    text
}

#[derive(Debug, Default)]
pub struct UnitTimes {
    pub name: String,
    pub activating: Usec,
    pub activated: Usec,
    pub deactivated: Usec,
    pub deactivating: Usec,
    pub time: Usec,
    pub after: Vec<String>,
    pub before: Vec<String>,
    pub requires: Vec<String>,
    pub requisite: Vec<String>,
    pub wants: Vec<String>,
    pub conflicts: Vec<String>,
    pub upholds: Vec<String>,
}

static UNIT_PROPERTIES: &[BusPropertiesMap<UnitTimes>] = &[
    bus_property!("InactiveExitTimestampMonotonic", "t", activating),
    bus_property!("ActiveEnterTimestampMonotonic", "t", activated),
    bus_property!("ActiveExitTimestampMonotonic", "t", deactivating),
    bus_property!("InactiveEnterTimestampMonotonic", "t", deactivated),
    bus_property!("After", "as", after),
    bus_property!("Before", "as", before),
    bus_property!("Requires", "as", requires),
    bus_property!("Requisite", "as", requisite),
    bus_property!("Wants", "as", wants),
    bus_property!("Conflicts", "as", conflicts),
    bus_property!("Upholds", "as", upholds),
];

/// The units that were activated since the boot, or the last soft reboot.
pub fn acquire_time_data(bus: &Bus, boot_times: &BootTimes) -> Result<Vec<UnitTimes>> {
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "ListUnits", &())
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to list units: {e}"))?;
    reply
        .enter_container(b'a', Some("(ssssssouso)"))
        .map_err(bus_log_parse_error)?;

    let soft_rebooted = boot_times.soft_reboots_count > 0;
    let offset = boot_times.reverse_offset;
    let mut unit_times = Vec::new();
    while let Some(u) = bus_parse_unit_info(&reply).map_err(bus_log_parse_error)? {
        let mut t = UnitTimes::default();
        bus_map_all_properties(bus, SYSTEMD1, &u.unit_path, UNIT_PROPERTIES, &mut t).map_err(
            |e| {
                log_error_errno_field!(
                    e.errno(),
                    "Failed to get timestamp properties of unit {}: {e}",
                    u.id
                )
            },
        )?;

        let before_reboot = |t: Usec| t > 0 && t < boot_times.previous_shutdown_start_time;
        if soft_rebooted && (before_reboot(t.activated) || before_reboot(t.activating)) {
            continue;
        }
        subtract_timestamp(&mut t.activating, offset);
        subtract_timestamp(&mut t.activated, offset);
        for a in [&mut t.deactivating, &mut t.deactivated] {
            if soft_rebooted && *a < offset {
                *a = 0;
            }
            subtract_timestamp(a, offset);
        }

        t.time = if t.activated >= t.activating {
            t.activated - t.activating
        } else {
            t.deactivated.saturating_sub(t.activating)
        };
        if t.activating == 0 {
            continue;
        }
        t.name = u.id;
        unit_times.push(t);
    }
    Ok(unit_times)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn boot() -> BootTimes {
        BootTimes {
            firmware_time: 9,
            loader_time: 8,
            initrd_time: 50,
            userspace_time: 100,
            generators_start_time: 110,
            generators_finish_time: 120,
            unitsload_start_time: 130,
            unitsload_finish_time: 0,
            finish_time: 200,
            security_start_time: 101,
            ..Default::default()
        }
    }

    #[test]
    fn times_of_a_real_boot() {
        let mut t = boot();
        t.adjust(true);
        assert_eq!((t.kernel_done_time, t.reverse_offset), (50, 0));
        t = BootTimes {
            initrd_time: 0,
            ..boot()
        };
        t.adjust(true);
        assert_eq!(t.kernel_done_time, 100);
    }

    #[test]
    fn a_user_or_container_starts_at_zero() {
        for (is_system, security_start_time) in [(false, 101), (true, 0)] {
            let mut t = BootTimes {
                security_start_time,
                ..boot()
            };
            t.adjust(is_system);
            assert_eq!((t.reverse_offset, t.userspace_time), (100, 0));
            assert_eq!((t.finish_time, t.kernel_done_time), (100, 0));
            assert_eq!((t.firmware_time, t.loader_time, t.initrd_time), (0, 0, 0));
            assert_eq!(
                (t.generators_start_time, t.generators_finish_time),
                (10, 20)
            );
            // What was never set stays like that.
            assert_eq!((t.unitsload_start_time, t.unitsload_finish_time), (30, 0));
        }
    }

    #[test]
    fn a_soft_reboot_starts_with_the_shutdown_before_it() {
        let mut t = BootTimes {
            soft_reboots_count: 1,
            previous_shutdown_start_time: 60,
            ..boot()
        };
        t.adjust(true);
        assert_eq!((t.reverse_offset, t.userspace_time), (60, 40));
        assert_eq!((t.finish_time, t.kernel_done_time), (140, 0));
        assert_eq!((t.firmware_time, t.initrd_time), (0, 0));
        assert_eq!(t.generators_start_time, 50);
        assert_eq!(t.security_start_time, 101);
    }

    #[test]
    fn previous_shutdown() {
        let mut t = BootTimes {
            previous_shutdown_start_time: 1000,
            previous_shutdown_finish_time: 3000,
            previous_shutdown_late_start_time: 6000,
            ..Default::default()
        };
        let mut text = String::new();
        assert_eq!(append_previous_shutdown(&mut text, &t), 0);
        assert_eq!(text, "");
        t.previous_shutdown_late_finish_time = 10_000;
        assert_eq!(append_previous_shutdown(&mut text, &t), 9000);
        assert_eq!(
            text,
            "2ms (stopping) + 3ms (exit) + 4ms (systemd-shutdown) + "
        );
    }
}
