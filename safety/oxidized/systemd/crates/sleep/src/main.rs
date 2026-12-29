//! systemd-sleep: `src/sleep/sleep.c`

sd_basic::link_shared_library!();

mod battery_capacity;

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;
use std::sync::Once;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::sys::time::TimeSpec;
use nix::sys::timer::{Expiration, TimerSetTimeFlags};
use nix::sys::timerfd::{ClockId, TimerFd, TimerFlags};
use sd_basic::battery_util::on_ac_power;
use sd_basic::blockdev_util::block_get_originating;
use sd_basic::config::SYSTEM_SLEEP_PATH;
use sd_basic::constants::DEFAULT_TIMEOUT_USEC;
use sd_basic::efivars::{efi_set_variable_string, efi_systemd_variable, is_efi_boot};
use sd_basic::env_util::getenv_bool;
use sd_basic::exec_util::{ExecDirFlags, execute_directories};
use sd_basic::fileio::{WriteStringFileFlags, read_full_virtual_file, write_string_file};
use sd_basic::hibernate_util::{
    HibernationDevice, clear_efi_hibernate_location_and_warn, find_suitable_hibernation_device,
    write_resume_config,
};
use sd_basic::id128::sd_id128_from_string;
use sd_basic::io_util::{fd_wait_for_event, loop_write};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING};
use sd_basic::os_util::parse_os_release;
use sd_basic::sd_messages::{SD_MESSAGE_SLEEP_START, SD_MESSAGE_SLEEP_STOP};
use sd_basic::sleep_config::{
    SleepConfig, SleepOperation, parse_sleep_config, sleep_needs_mem_sleep,
};
use sd_basic::special::SPECIAL_USER_SLICE;
use sd_basic::time::{
    USEC_INFINITY, USEC_PER_HOUR, USEC_PER_SEC, Usec, format_timespan, now, usec_add,
    usec_sub_unsigned,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field,
    log_full_errno, log_notice, log_notice_errno, log_struct, log_struct_errno, log_warning,
    log_warning_errno,
};
use sd_bus::Bus;
use sd_bus::bus_util::bus_error_is_unknown_service;
use sd_bus_shared::bus_locator::{BUS_HOME_MGR, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::{unit_freezer_freeze, unit_freezer_new, unit_freezer_thaw};
use sd_device::Device;
use sd_shared::battery_util::battery_is_discharging_and_low;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_varlink::json::{self, Builder, FormatFlags};

use battery_capacity::{
    battery_trip_point_alarm_exists, estimate_battery_discharge_rate_per_hour,
    fetch_batteries_capacity_by_name, get_total_suspend_interval,
};

const DEFAULT_HIBERNATE_DELAY_USEC_NO_BATTERY: Usec = 2 * USEC_PER_HOUR;

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<SleepConfig> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-sleep"],
            abstract_: "Suspend the system, hibernate the system, or both.",
            man_pages: &["systemd-suspend.service(8)"],
            ..CommandDescription::EMPTY
        }),
        verb(verb_operate, "suspend", &[], VERB_ANY, 1, VerbFlags::empty(), "Suspend the system")
            .data(SleepOperation::Suspend as usize),
        verb(verb_operate, "hibernate", &[], VERB_ANY, 1, VerbFlags::empty(), "Hibernate the system")
            .data(SleepOperation::Hibernate as usize),
        verb(
            verb_operate,
            "hybrid-sleep",
            &[],
            VERB_ANY,
            1,
            VerbFlags::empty(),
            "Both hibernate and suspend the system",
        )
        .data(SleepOperation::HybridSleep as usize),
        verb(
            verb_operate,
            "suspend-then-hibernate",
            &[],
            VERB_ANY,
            1,
            VerbFlags::empty(),
            "Initially suspend and then hibernate the system after a fixed period of time or when battery is low",
        )
        .data(SleepOperation::SuspendThenHibernate as usize),
    ],
    options: OPTIONS,
};

/// Whether the device is the swap partition that the system finds by itself, going down through dm-crypt.
fn determine_auto_swap(devno: libc::dev_t) -> Result<bool> {
    let devno = match block_get_originating(devno, false) {
        Err(Errno::ENOENT) => devno,
        r => r?,
    };
    match Device::new_from_devnum('b', devno)?.property_value("ID_DISSECT_PART_DESIGNATOR") {
        Err(Errno::ENOENT) => Ok(false),
        r => Ok(r? == "swap"),
    }
}

/// Tells the next boot where to resume from. The boot loader drops it if another system is chosen.
fn write_efi_hibernate_location(hibernation_device: &HibernationDevice, required: bool) -> Result {
    let (log_level, log_level_ignore) = if required {
        (LOG_ERR, LOG_WARNING)
    } else {
        (LOG_DEBUG, LOG_DEBUG)
    };
    let path = &hibernation_device.path;

    if !is_efi_boot() {
        return Err(log_full_synthetic!(
            log_level,
            Errno::EOPNOTSUPP,
            "Not an EFI boot, passing HibernateLocation via EFI variable is not possible."
        ));
    }

    let device = Device::new_from_devnum('b', hibernation_device.devno).map_err(|e| {
        log_full_errno!(
            log_level,
            e,
            "Failed to create sd-device object for '{path}'"
        )
    })?;
    let uuid_str = device.property_value("ID_FS_UUID").map_err(|e| {
        log_full_errno!(
            log_level,
            e,
            "Failed to get filesystem UUID for device '{path}'"
        )
    })?;
    let uuid = sd_id128_from_string(&uuid_str).map_err(|e| {
        log_full_errno!(
            log_level,
            e,
            "Failed to parse ID_FS_UUID '{uuid_str}' for device '{path}'"
        )
    })?;
    let auto_swap = determine_auto_swap(hibernation_device.devno)
        .map_err(|e| {
            log_full_errno!(
                log_level_ignore,
                e,
                "Failed to get partition designator of '{path}', ignoring"
            )
        })
        .ok();
    let release = nix::sys::utsname::uname()
        .map_err(|e| log_full_errno!(log_level_ignore, e, "Failed to get kernel info, ignoring"))
        .map(|uts| uts.release().to_string_lossy().into_owned())
        .unwrap_or_default();
    let [id, image_id, version_id, image_version] =
        parse_os_release(None, ["ID", "IMAGE_ID", "VERSION_ID", "IMAGE_VERSION"]).unwrap_or_else(
            |e| {
                log_full_errno!(log_level_ignore, e, "Failed to parse os-release, ignoring");
                Default::default()
            },
        );

    let string = |s: &Option<String>| s.as_deref().unwrap_or_default().to_owned();
    let v = Builder::new()
        .string("uuid", uuid.to_uuid_string().as_str())
        .pair("offset", hibernation_device.offset)
        .pair_condition(
            auto_swap.is_some(),
            "autoSwap",
            auto_swap.unwrap_or_default(),
        )
        .string_non_empty("kernelVersion", release.as_str())
        .pair_condition(id.is_some(), "osReleaseId", string(&id))
        .pair_condition(image_id.is_some(), "osReleaseImageId", string(&image_id))
        .pair_condition(
            version_id.is_some(),
            "osReleaseVersionId",
            string(&version_id),
        )
        .pair_condition(
            image_version.is_some(),
            "osReleaseImageVersion",
            string(&image_version),
        )
        .build();
    let formatted = json::format(&v, FormatFlags::empty())
        .map_err(|e| log_full_errno!(log_level, e, "Failed to format JSON object"))?;
    efi_set_variable_string(&efi_systemd_variable("HibernateLocation"), &formatted).map_err(
        |e| log_full_errno!(log_level, e, "Failed to set EFI variable HibernateLocation"),
    )?;
    log_debug!("Set EFI variable HibernateLocation to '{formatted}'.");
    Ok(())
}

/// The first of the values that the kernel takes. Fails with the first error if there is none.
fn write_first(values: &[String], mut write: impl FnMut(&str) -> Result) -> Result {
    let mut ret = Ok(());
    for value in values {
        match write(value) {
            Ok(()) => return Ok(()),
            Err(e) => ret = ret.and(Err(e)),
        }
    }
    ret
}

/// Returns when the system is awake again.
fn write_state(fd: BorrowedFd<'_>, states: &[String]) -> Result {
    write_first(states, |state| {
        loop_write(fd, format!("{state}\n"))
            .map_err(|e| log_debug_errno!(e, "Failed to write '{state}' to /sys/power/state"))?;
        log_debug!("Using sleep state '{state}'.");
        Ok(())
    })
}

fn write_mode(path: &str, modes: &[String]) -> Result {
    write_first(modes, |mode| {
        write_string_file(path, mode, WriteStringFileFlags::DISABLE_BUFFER)
            .map_err(|e| log_debug_errno!(e, "Failed to write '{mode}' to {path}"))?;
        log_debug!("Using sleep mode '{mode}' for {path}.");
        Ok(())
    })
}

/// Locks the home directories that are to be locked, and waits for it. If homed is not running, none is active.
fn lock_all_homes() -> Result {
    let bus =
        Bus::open_system().map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
    let mut m = bus_message_new_method_call(&bus, &BUS_HOME_MGR, "LockAllHomes")
        .map_err(|e| log_error_errno!(e, "Failed to create bus message"))?;
    m.set_auto_start(false).map_err(|e| {
        log_error_errno!(e, "Failed to disable auto-start of LockAllHomes() message")
    })?;
    match bus.call(m, DEFAULT_TIMEOUT_USEC) {
        Ok(_) => log_debug!("Successfully requested locking of all home directories."),
        Err(e) if bus_error_is_unknown_service(&e) => {
            log_debug!("systemd-homed is not running, locking of home directories skipped.");
        }
        Err(e) => {
            return Err(log_error_errno_field!(
                e.errno(),
                "Failed to lock home directories: {}",
                e.bus_error_message()
            ));
        }
    }
    Ok(())
}

/// What `execute()` is called with. The programs and the log hear about the main operation, which is made of others in
/// the case of suspend-then-hibernate.
struct Execution<'a> {
    sleep_config: &'a SleepConfig,
    main_operation: SleepOperation,
}

fn run_sleep_programs(stage: &str, main_operation: SleepOperation, action: &str) {
    let arguments = [String::new(), stage.to_owned(), main_operation.to_string()];
    let env = [format!("SYSTEMD_SLEEP_ACTION={action}")];
    let flags = ExecDirFlags::PARALLEL | ExecDirFlags::IGNORE_ERRORS;
    let dirs = [SYSTEM_SLEEP_PATH];
    let _ = execute_directories(
        "system-sleep",
        &dirs,
        DEFAULT_TIMEOUT_USEC,
        None,
        &arguments,
        &env,
        flags,
    );
}

fn configure_hibernation(sleep_config: &SleepConfig, operation: SleepOperation) -> Result {
    let suitable = find_suitable_hibernation_device()
        .map_err(|e| log_error_errno!(e, "Failed to find location to hibernate to"))?;
    let device = &suitable.device;
    let r = write_efi_hibernate_location(device, !suitable.resume_set);
    if !suitable.resume_set {
        r.map_err(|e| match e {
            Errno::EOPNOTSUPP => {
                log_error_errno_field!(e, "No valid 'resume=' option found, refusing to hibernate.")
            }
            e => e,
        })?;
    }

    let configure = || {
        if !suitable.resume_set {
            write_resume_config(device.devno, device.offset, &device.path)?;
        }
        write_mode("/sys/power/disk", &sleep_config.modes[operation as usize])
            .map_err(|e| log_error_errno!(e, "Failed to write mode to /sys/power/disk"))
    };
    configure().inspect_err(|_| {
        let _ = clear_efi_hibernate_location_and_warn();
    })
}

impl Execution<'_> {
    /// `action` is what the programs get to see in the environment.
    fn execute(&self, operation: SleepOperation, action: Option<&str>) -> Result {
        let states = &self.sleep_config.states[operation as usize];
        if states.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No sleep states configured for sleep operation {operation}, can't sleep."
            ));
        }

        // Opened first, so that nothing has been changed yet if that fails.
        let state_fd: OwnedFd = open(
            "/sys/power/state",
            OFlag::O_WRONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| log_error_errno!(e, "Failed to open /sys/power/state"))?;
        if sleep_needs_mem_sleep(self.sleep_config, operation) {
            write_mode("/sys/power/mem_sleep", &self.sleep_config.mem_modes)
                .map_err(|e| log_error_errno!(e, "Failed to write mode to /sys/power/mem_sleep"))?;
        }
        if operation.is_hibernation() {
            configure_hibernation(self.sleep_config, operation)?;
        }

        let main_operation = self.main_operation;
        let action = action.unwrap_or(operation.as_str());
        run_sleep_programs("pre", main_operation, action);
        let _ = lock_all_homes();

        log_struct!(
            LOG_INFO,
            ["MESSAGE_ID" => SD_MESSAGE_SLEEP_START, "SLEEP" => main_operation],
            "Performing sleep operation '{operation}'..."
        );
        let r = write_state(state_fd.as_fd(), states);
        match r {
            Err(e) => {
                log_struct_errno!(
                    LOG_ERR,
                    e,
                    ["MESSAGE_ID" => SD_MESSAGE_SLEEP_STOP, "SLEEP" => main_operation],
                    "Failed to put system to sleep. System resumed again"
                );
            }
            Ok(()) => log_struct!(
                LOG_INFO,
                ["MESSAGE_ID" => SD_MESSAGE_SLEEP_STOP, "SLEEP" => main_operation],
                "System returned from sleep operation '{main_operation}'."
            ),
        }
        run_sleep_programs("post", main_operation, action);

        if r.is_err() && operation.is_hibernation() {
            let _ = clear_efi_hibernate_location_and_warn();
        }
        r
    }
}

/// Whether the firmware says that its timer woke the system up, as it does for the alarm of a battery.
fn parse_wakeup_type(buf: &[u8], path: &str) -> Result<bool> {
    // SMBIOS 3.5.0, 7.2 System Information (Type 1): the size is at 1, the wake-up type at 0x18.
    const WAKEUP_TYPE: usize = 0x18;
    const APM_TIMER: u8 = 3;
    let invalid = |message: String| Err(log_full_synthetic!(LOG_DEBUG, Errno::EINVAL, "{message}"));
    if buf.len() <= WAKEUP_TYPE {
        return invalid(format!(
            "Only read {} bytes from {path} (expected 25)",
            buf.len()
        ));
    }
    if usize::from(buf[1]) <= WAKEUP_TYPE {
        return invalid(
            "Table size less than the index[0x18] where waketype byte is available.".into(),
        );
    }
    match buf[WAKEUP_TYPE] {
        128.. => invalid("Expected value in range 0-127".into()),
        APM_TIMER => {
            log_debug!("DMI BIOS System Information indicates wakeup type is APM Timer");
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn check_wakeup_type() -> Result<bool> {
    const DMI_OBJECT_PATH: &str = "/sys/firmware/dmi/entries/1-0/raw";
    let buf = read_full_virtual_file(DMI_OBJECT_PATH)
        .map_err(|e| log_debug_errno!(e, "Unable to read {DMI_OBJECT_PATH}"))?;
    parse_wakeup_type(&buf, DMI_OBJECT_PATH)
}

/// A timer that wakes the system up.
fn alarm_timer() -> Result<TimerFd> {
    let flags = TimerFlags::TFD_NONBLOCK | TimerFlags::TFD_CLOEXEC;
    TimerFd::new(ClockId::CLOCK_BOOTTIME_ALARM, flags)
        .map_err(|e| log_error_errno!(e, "Error creating timerfd"))
}

fn arm(tfd: &TimerFd, after: Usec) -> Result {
    log_debug!(
        "Set timerfd wake alarm for {}",
        format_timespan(after, USEC_PER_SEC)
    );
    let ts = TimeSpec::new(
        (after / USEC_PER_SEC) as i64,
        (after % USEC_PER_SEC * 1000) as i64,
    );
    tfd.set(Expiration::OneShot(ts), TimerSetTimeFlags::empty())
}

fn has_fired(tfd: &TimerFd) -> Result<bool> {
    fd_wait_for_event(tfd.as_fd(), libc::POLLIN, 0)
        .map(|r| r & libc::POLLIN != 0)
        .map_err(|e| log_error_errno!(e, "Error polling timerfd"))
}

fn timestamp_is_set(t: Usec) -> bool {
    t > 0 && t != USEC_INFINITY
}

/// Suspends for as long as the batteries are expected to last, again and again to learn how long that is. Returns whether
/// to hibernate now.
fn custom_timer_suspend(x: &Execution<'_>) -> Result<bool> {
    let sleep_config = x.sleep_config;
    let hibernate_at = || usec_add(now(libc::CLOCK_BOOTTIME), sleep_config.hibernate_delay_usec);
    let mut hibernate_timestamp = hibernate_at();

    while battery_is_discharging_and_low() == Ok(false) {
        let tfd = alarm_timer()?;
        let last_capacity = fetch_batteries_capacity_by_name()
            .map_err(|e| log_error_errno!(e, "Error fetching battery capacity percentage"))?;

        let mut suspend_interval = if !last_capacity.is_empty() {
            get_total_suspend_interval(&last_capacity).unwrap_or_else(|e| {
                log_debug_errno!(
                    e,
                    "Failed to estimate suspend interval using previous discharge rate, ignoring"
                );
                sleep_config.suspend_estimation_usec
            })
        } else if timestamp_is_set(hibernate_timestamp) {
            sleep_config.hibernate_delay_usec
        } else {
            DEFAULT_HIBERNATE_DELAY_USEC_NO_BATTERY
        };

        if !sleep_config.hibernate_on_ac_power {
            static ONCE: Once = Once::new();
            if last_capacity.is_empty() {
                // Else it would never hibernate.
                ONCE.call_once(|| {
                    log_warning!(
                        "HibernateOnACPower=no was ignored because the system does not have a battery."
                    );
                });
            } else if on_ac_power() == Ok(true) {
                hibernate_timestamp = hibernate_at();
            }
        }

        let before_timestamp = now(libc::CLOCK_BOOTTIME);
        suspend_interval =
            suspend_interval.min(usec_sub_unsigned(hibernate_timestamp, before_timestamp));
        if suspend_interval == 0 {
            break;
        }
        arm(&tfd, suspend_interval)
            .map_err(|e| log_error_errno!(e, "Error setting battery estimate timer"))?;

        x.execute(SleepOperation::Suspend, None)?;

        let woken_by_timer = has_fired(&tfd)?;
        let current_capacity = match fetch_batteries_capacity_by_name() {
            Ok(c) if !c.is_empty() => c,
            r => {
                match r {
                    Err(e) => {
                        log_debug_errno!(
                            e,
                            "Battery capacity percentage unavailable, cannot estimate discharge rate"
                        );
                    }
                    Ok(_) => log_debug!("No battery found."),
                }
                return Ok(woken_by_timer);
            }
        };

        let after_timestamp = now(libc::CLOCK_BOOTTIME);
        log_debug!(
            "Attempting to estimate battery discharge rate after wakeup from {} sleep",
            format_timespan(after_timestamp - before_timestamp, USEC_PER_HOUR)
        );
        if after_timestamp == before_timestamp {
            log_debug!("System woke up too early to estimate discharge rate.");
        } else if let Err(e) = estimate_battery_discharge_rate_per_hour(
            &last_capacity,
            &current_capacity,
            before_timestamp,
            after_timestamp,
        ) {
            log_warning_errno!(
                e,
                "Failed to estimate and update battery discharge rate, ignoring"
            );
        }

        if !woken_by_timer {
            // Somebody wants to use the system.
            return Ok(false);
        }
        if check_wakeup_type() == Ok(true) {
            log_debug!("wakeup type is APM timer");
            break;
        }
    }
    Ok(true)
}

/// Suspends until a battery that can do so wakes the system up because it is low. Returns whether to hibernate now.
fn battery_alarm_suspend(x: &Execution<'_>) -> Result<bool> {
    let sleep_config = x.sleep_config;
    let hibernate_at = || usec_add(now(libc::CLOCK_BOOTTIME), sleep_config.hibernate_delay_usec);
    let stay_suspended = || !sleep_config.hibernate_on_ac_power && on_ac_power() == Ok(true);

    let mut timer = match timestamp_is_set(sleep_config.hibernate_delay_usec) {
        true => Some((alarm_timer()?, hibernate_at())),
        false => None,
    };
    loop {
        if let Some((tfd, hibernate_timestamp)) = &mut timer {
            if stay_suspended() {
                log_debug!("On AC power with HibernateOnACPower=no, resetting hibernate timer");
                *hibernate_timestamp = hibernate_at();
            }
            let time_left = usec_sub_unsigned(*hibernate_timestamp, now(libc::CLOCK_BOOTTIME));
            if time_left == 0 {
                return Ok(true);
            }
            arm(tfd, time_left)
                .map_err(|e| log_error_errno!(e, "Error setting hibernate delay timer"))?;
        }

        log_debug!("Attempting to suspend...");
        x.execute(SleepOperation::Suspend, None)?;

        if check_wakeup_type()
            .map_err(|e| log_error_errno!(e, "Failed to check hardware wakeup type"))?
        {
            log_debug!("Woken by APM Timer (battery low), proceeding to hibernate");
            return Ok(true);
        }
        match &timer {
            Some((tfd, _)) if has_fired(tfd)? => {
                if !stay_suspended() {
                    log_debug!("HibernateDelaySec timeout reached, proceeding to hibernate");
                    return Ok(true);
                }
                log_debug!(
                    "Timer fired but on AC power with HibernateOnACPower=no, continuing suspend"
                );
            }
            // Somebody wants to use the system.
            _ => return Ok(false),
        }
    }
}

fn execute_s2h(x: &Execution<'_>) -> Result {
    let has_alarm = check_wakeup_type()
        .map_err(|e| log_warning_errno!(e, "Failed to check hardware wakeup type, ignoring"))
        .and_then(|_| {
            battery_trip_point_alarm_exists().map_err(|e| {
                log_warning_errno!(
                    e,
                    "Failed to check whether acpi_btp support is enabled or not, ignoring"
                )
            })
        })
        .unwrap_or(false);
    let hibernate = if has_alarm {
        battery_alarm_suspend(x)?
    } else {
        custom_timer_suspend(x).map_err(|e| {
            log_debug_errno!(
                e,
                "Suspend cycle with manual battery discharge rate estimation failed"
            )
        })?
    };
    if !hibernate {
        return Ok(());
    }

    log_debug!("Attempting to hibernate");
    if x.execute(SleepOperation::Hibernate, None).is_err() {
        log_notice!("Couldn't hibernate, will try to suspend again.");
        x.execute(
            SleepOperation::Suspend,
            Some("suspend-after-failed-hibernate"),
        )?;
    }
    Ok(())
}

fn verb_operate(_: &[String], data: usize, sleep_config: &mut SleepConfig) -> Result<i32> {
    let operation = [
        SleepOperation::Suspend,
        SleepOperation::Hibernate,
        SleepOperation::HybridSleep,
        SleepOperation::SuspendThenHibernate,
    ][data];
    if !sleep_config.allow[data] {
        return Err(log_error_synthetic!(
            Errno::EACCES,
            "Sleep operation \"{operation}\" is disabled by configuration, refusing."
        ));
    }

    let freeze = getenv_bool("SYSTEMD_SLEEP_FREEZE_USER_SESSIONS").unwrap_or_else(|e| {
        if e != Errno::ENXIO {
            log_warning_errno!(
                e,
                "Cannot parse value of $SYSTEMD_SLEEP_FREEZE_USER_SESSIONS, ignoring"
            );
        }
        true
    });
    let user_slice_freezer = if freeze {
        let f = unit_freezer_new(SPECIAL_USER_SLICE)?;
        let _ = unit_freezer_freeze(&f);
        Some(f)
    } else {
        log_notice!(
            "User sessions remain unfrozen on explicit request ($SYSTEMD_SLEEP_FREEZE_USER_SESSIONS=0).\n\
             This is not recommended, and might result in unexpected behavior, particularly\n\
             in suspend-then-hibernate operations or setups with encrypted home directories."
        );
        None
    };

    let x = Execution {
        sleep_config,
        main_operation: operation,
    };
    let mut r = match operation {
        SleepOperation::SuspendThenHibernate => execute_s2h(&x),
        SleepOperation::HybridSleep => x.execute(operation, None).or_else(|e| {
            // The user wanted both, and it is almost certainly the hibernation that failed.
            log_notice_errno!(e, "Couldn't hybrid sleep, will try to suspend instead");
            x.execute(
                SleepOperation::Suspend,
                Some("suspend-after-failed-hybrid-sleep"),
            )
        }),
        SleepOperation::Suspend | SleepOperation::Hibernate => x.execute(operation, None),
    };
    if let Some(f) = user_slice_freezer {
        r = r.and(unit_freezer_thaw(&f).map(drop));
    }
    r.map(|()| 0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut opts = CLI.option_parser(argv);
    if let Some(option) = opts.option_parse()? {
        match option {
            "help" => {
                CLI.command_print_help(None)?;
            }
            "version" => sd_shared::build::version(),
            "introspect-cli" => {
                CLI.introspect_cli(FormatFlags::OFF)?;
            }
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
        return Ok(0);
    }
    CLI.dispatch_verb(&opts.args(), &mut parse_sleep_config())
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakeup_type() {
        let check = |len: usize, size: u8, type_: u8| {
            let mut buf = vec![0; len];
            buf[1] = size;
            if len > 24 {
                buf[24] = type_;
            }
            parse_wakeup_type(&buf, "test")
        };
        assert_eq!(check(27, 27, 3), Ok(true));
        assert_eq!(check(25, 25, 6), Ok(false));
        assert_eq!(check(24, 27, 3), Err(Errno::EINVAL));
        assert_eq!(check(27, 24, 3), Err(Errno::EINVAL));
        assert_eq!(check(27, 27, 128), Err(Errno::EINVAL));
    }

    #[test]
    fn first_value_that_works() {
        let values = ["a", "b", "c"].map(String::from);
        let mut tried = Vec::new();
        let r = write_first(&values, |v| {
            tried.push(v.to_owned());
            if v == "b" { Ok(()) } else { Err(Errno::EINVAL) }
        });
        assert_eq!((r, tried), (Ok(()), vec!["a".to_owned(), "b".to_owned()]));
        let mut errors = [Errno::EBUSY, Errno::EINVAL, Errno::EIO].into_iter();
        assert_eq!(
            write_first(&values, |_| Err(errors.next().unwrap())),
            Err(Errno::EBUSY)
        );
        assert_eq!(write_first(&[], |_| Err(Errno::EIO)), Ok(()));
    }
}
