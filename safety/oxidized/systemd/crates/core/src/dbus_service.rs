//! `src/core/dbus-service.c`

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::stat::{fstat, major, minor};
use sd_basic::async_util::asynchronous_close;
use sd_basic::constants::NOTIFY_FD_MAX;
use sd_basic::errno::strerror;
use sd_basic::exit_status::ExitStatusSet;
use sd_basic::fd_util::{RAW_O_LARGEFILE, fd_get_path, fd_vet_accmode, fdname_is_valid};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::LOG_DEBUG;
use sd_basic::log_full_errno_field;
use sd_basic::luo_util::luo_session_name_is_valid;
use sd_basic::mount_util::mount_fd_clone;
use sd_basic::open_file::{OpenFile, OpenFileFlags, open_file_to_string, open_file_validate};
use sd_basic::path_util::{
    path_is_absolute, path_is_normalized, path_join, path_make_absolute, path_simplify,
    path_startswith,
};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::stat_util::fd_verify_directory;
use sd_basic::strv::{strv_extend_strv, strv_sort_uniq};
use sd_basic::unit_def::{ExecDirectoryType, NotifyAccess, UnitLoadState};
use sd_bus::bus_internal::service_name_is_valid;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_HIDDEN as HIDDEN, SD_BUS_VTABLE_PROPERTY_CONST as CONST,
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE,
    SD_BUS_VTABLE_PROPERTY_EMITS_INVALIDATION as EMITS_INVALIDATION,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED,
};
use sd_bus::names::{
    BUS_ERROR_FILE_DESCRIPTOR_STORE_DISABLED, SD_BUS_ERROR_INVALID_ARGS,
    SD_BUS_ERROR_LIMITS_EXCEEDED, SD_BUS_ERROR_NOT_SUPPORTED,
};
use sd_bus::{BusResult, Error, Message};

use crate::cgroup::unit_realize_cgroup;
use crate::dbus_cgroup::bus_cgroup_set_property;
use crate::dbus_execute::{
    bus_exec_context_set_transient_property, bus_property_get_exec_command_list,
    bus_property_get_exec_ex_command_list, bus_set_transient_exec_command,
    bus_set_transient_exec_preserve_mode,
};
use crate::dbus_kill::{bus_kill_context_set_transient_property, signal_to_string_with_check};
use crate::dbus_util::{
    BusVtable, bus_read_mount_options, bus_set_transient_bool, bus_set_transient_parse,
    bus_set_transient_path, bus_set_transient_string_with_check, bus_set_transient_to_string,
    bus_set_transient_unsigned, bus_set_transient_usec, bus_verify_manage_units_async_full,
    unit_method, unit_property,
};
use crate::manager::Manager;
use crate::selinux_access::mac_selinux_unit_access_check;
use crate::service::{
    SERVICE_REFRESH_ON_RELOAD_DEFAULT, Service, ServiceExecCommand, ServiceExitType,
    ServiceExtraFd, ServiceRestart, ServiceRestartMode, ServiceTimeoutFailureMode, ServiceType,
    service_refresh_on_reload_flag_from_string, service_refresh_on_reload_to_strv,
    service_restart_usec_next,
};
use crate::unit::{
    LiveMount, OomPolicy, UnitIdx, UnitWriteFlags, unit_can_live_mount, unit_live_mount,
    unit_write_setting,
};

fn invalid_args(message: impl Into<String>) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

/// Signature `(aiai)`: exit codes and signals.
fn property_get_exit_status_set(set: &ExitStatusSet) -> (Vec<i32>, Vec<i32>) {
    let status = set.status.iter().map(|n| n as i32).collect();
    let signal = set
        .signal
        .iter()
        .map(|n| n as i32)
        .filter(|n| signal_to_string_with_check(n).is_some())
        .collect();
    (status, signal)
}

fn bus_service_method_mount(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    is_image: bool,
) -> BusResult {
    if m.runtime_scope != RuntimeScope::System {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Adding bind mounts at runtime is only supported by system manager",
        ));
    }

    if let Err(e) = unit_can_live_mount(m, u) {
        log_unit_debug_errno_field!(
            m,
            u,
            e,
            "Cannot schedule live mount operation: {}",
            e.bus_error_message()
        );
        return Err(e);
    }

    mac_selinux_unit_access_check!(m, u, message, "start")?;

    let (src, dest, read_only, make_file_or_directory) =
        message.read_args::<(&str, &str, bool, bool)>()?;

    if !path_is_absolute(src) || !path_is_normalized(src) {
        return Err(invalid_args("Source path must be absolute and normalized"));
    }
    let dest = if !is_image && dest.is_empty() {
        src
    } else if !path_is_absolute(dest) || !path_is_normalized(dest) {
        return Err(invalid_args(
            "Destination path must be absolute and normalized",
        ));
    } else {
        dest
    };

    let options = if is_image {
        bus_read_mount_options(message, None)?
    } else {
        None
    };

    let verb = if is_image {
        "mount-image"
    } else {
        "bind-mount"
    };
    let polkit_message = "Authentication is required to mount on '$(unit)'.";
    if !bus_verify_manage_units_async_full(m, u, verb, polkit_message, message)? {
        return Ok(());
    }

    let mount = LiveMount {
        source: src,
        destination: dest,
        message,
        read_only,
        make_file_or_directory,
        is_image,
        options: options.as_ref(),
    };
    unit_live_mount(m, u, &mount)
}

pub fn bus_service_method_bind_mount(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    bus_service_method_mount(m, u, message, false)
}

pub fn bus_service_method_mount_image(m: &mut Manager, u: UnitIdx, message: &Message) -> BusResult {
    bus_service_method_mount(m, u, message, true)
}

/// Mode, device and inode, device node, path, flags.
type FdStoreEntry<'a> = (&'a str, u32, u32, u32, u64, u32, u32, Option<String>, u32);

pub fn bus_service_method_dump_file_descriptor_store(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
) -> BusResult {
    mac_selinux_unit_access_check!(m, u, message, "status")?;

    let s = m[u].service();
    if s.n_fd_store_max == 0 && s.fd_store.is_empty() {
        let text = format!("File descriptor store not enabled for {}.", m[u].id);
        return Err(Error::new(BUS_ERROR_FILE_DESCRIPTOR_STORE_DISABLED, text));
    }

    let mut entries: Vec<FdStoreEntry<'_>> = Vec::new();
    for i in &s.fd_store {
        let st = match fstat(&i.fd) {
            Ok(st) => st,
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Failed to stat() file descriptor entry '{}', skipping.",
                    i.fdname
                );
                continue;
            }
        };
        let flags = match fcntl(&i.fd, FcntlArg::F_GETFL) {
            Ok(flags) => flags & !RAW_O_LARGEFILE,
            Err(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "Failed to issue F_GETFL on file descriptor entry '{}', skipping.",
                    i.fdname
                );
                continue;
            }
        };
        entries.push((
            &i.fdname,
            st.st_mode,
            major(st.st_dev) as u32,
            minor(st.st_dev) as u32,
            st.st_ino,
            major(st.st_rdev) as u32,
            minor(st.st_rdev) as u32,
            fd_get_path(i.fd.as_fd()).ok(),
            flags as u32,
        ));
    }
    Ok(message.reply_method_return(&(entries,))?)
}

macro_rules! service_property {
    ($name:literal, $signature:literal, |$s:ident| $value:expr, $flags:expr) => {
        unit_property!(
            $name,
            $signature,
            |m, u| {
                let $s: &Service = m[u].service();
                $value
            },
            $flags
        )
    };
}

macro_rules! exec_command_list {
    ($name:literal, $command:ident) => {
        unit_property!(
            $name,
            "a(sasbttttuii)",
            |m, u, reply| bus_property_get_exec_command_list(
                reply,
                &m[u].service().exec_command[ServiceExecCommand::$command as usize]
            ),
            EMITS_INVALIDATION
        )
    };
}

macro_rules! exec_ex_command_list {
    ($name:literal, $command:ident) => {
        unit_property!(
            $name,
            "a(sasasttttuii)",
            |m, u, reply| bus_property_get_exec_ex_command_list(
                reply,
                &m[u].service().exec_command[ServiceExecCommand::$command as usize]
            ),
            EMITS_INVALIDATION
        )
    };
}

pub static BUS_SERVICE_VTABLE: BusVtable = BusVtable::new(
    0,
    &[
        service_property!("Type", "s", |s| s.kind.map(ServiceType::as_str), CONST),
        service_property!("ExitType", "s", |s| s.exit_type.as_str(), CONST),
        service_property!("Restart", "s", |s| s.restart.as_str(), CONST),
        service_property!("RestartMode", "s", |s| s.restart_mode.as_str(), CONST),
        service_property!("PIDFile", "s", |s| &s.pid_file, CONST),
        service_property!(
            "NotifyAccess",
            "s",
            |s| s.effective_notify_access().as_str(),
            EMITS_CHANGE
        ),
        service_property!("RestartUSec", "t", |s| s.restart_usec, CONST),
        service_property!("RestartSteps", "u", |s| s.restart_steps, CONST),
        service_property!(
            "RestartMaxDelayUSec",
            "t",
            |s| s.restart_max_delay_usec,
            CONST
        ),
        service_property!(
            "RestartRandomizedDelayUSec",
            "t",
            |s| s.restart_randomized_delay_usec,
            CONST
        ),
        service_property!("RestartUSecNext", "t", |s| service_restart_usec_next(s), 0),
        service_property!("TimeoutStartUSec", "t", |s| s.timeout_start_usec, CONST),
        service_property!("TimeoutStopUSec", "t", |s| s.timeout_stop_usec, CONST),
        service_property!("TimeoutAbortUSec", "t", |s| s.timeout_abort_usec(), 0),
        service_property!(
            "TimeoutStartFailureMode",
            "s",
            |s| s.timeout_start_failure_mode.as_str(),
            CONST
        ),
        service_property!(
            "TimeoutStopFailureMode",
            "s",
            |s| s.timeout_stop_failure_mode.as_str(),
            CONST
        ),
        service_property!("RuntimeMaxUSec", "t", |s| s.runtime_max_usec, CONST),
        service_property!(
            "RuntimeRandomizedExtraUSec",
            "t",
            |s| s.runtime_rand_extra_usec,
            CONST
        ),
        service_property!("WatchdogUSec", "t", |s| s.effective_watchdog_usec(), 0),
        service_property!(
            "WatchdogTimestamp",
            "t",
            |s| s.watchdog_timestamp.realtime,
            0
        ),
        service_property!(
            "WatchdogTimestampMonotonic",
            "t",
            |s| s.watchdog_timestamp.monotonic,
            0
        ),
        // Deprecated
        service_property!(
            "PermissionsStartOnly",
            "b",
            |s| s.permissions_start_only,
            CONST | HIDDEN
        ),
        service_property!(
            "RootDirectoryStartOnly",
            "b",
            |s| s.root_directory_start_only,
            CONST
        ),
        service_property!("RemainAfterExit", "b", |s| s.remain_after_exit, CONST),
        service_property!("GuessMainPID", "b", |s| s.guess_main_pid, CONST),
        service_property!(
            "RestartPreventExitStatus",
            "(aiai)",
            |s| property_get_exit_status_set(&s.restart_prevent_status),
            CONST
        ),
        service_property!(
            "RestartForceExitStatus",
            "(aiai)",
            |s| property_get_exit_status_set(&s.restart_force_status),
            CONST
        ),
        service_property!(
            "SuccessExitStatus",
            "(aiai)",
            |s| property_get_exit_status_set(&s.success_status),
            CONST
        ),
        service_property!("MainPID", "u", |s| s.main_pid.pid as u32, EMITS_CHANGE),
        service_property!(
            "ControlPID",
            "u",
            |s| s.control_pid.pid as u32,
            EMITS_CHANGE
        ),
        service_property!("BusName", "s", |s| &s.bus_name, CONST),
        service_property!("FileDescriptorStoreMax", "u", |s| s.n_fd_store_max, CONST),
        service_property!(
            "NFileDescriptorStore",
            "u",
            |s| u32::try_from(s.fd_store.len()).unwrap_or(u32::MAX),
            0
        ),
        service_property!(
            "FileDescriptorStorePreserve",
            "s",
            |s| s.fd_store_preserve_mode.as_str(),
            0
        ),
        service_property!("LUOSession", "as", |s| &s.luo_sessions, CONST),
        service_property!("StatusText", "s", |s| &s.status_text, EMITS_CHANGE),
        service_property!("StatusErrno", "i", |s| s.status_errno, EMITS_CHANGE),
        service_property!("StatusBusError", "s", |s| &s.status_bus_error, EMITS_CHANGE),
        service_property!(
            "StatusVarlinkError",
            "s",
            |s| &s.status_varlink_error,
            EMITS_CHANGE
        ),
        service_property!("Result", "s", |s| s.result.as_str(), EMITS_CHANGE),
        service_property!(
            "ReloadResult",
            "s",
            |s| s.reload_result.as_str(),
            EMITS_CHANGE
        ),
        service_property!(
            "CleanResult",
            "s",
            |s| s.clean_result.as_str(),
            EMITS_CHANGE
        ),
        service_property!(
            "LiveMountResult",
            "s",
            |s| s.live_mount_result.as_str(),
            EMITS_CHANGE
        ),
        service_property!(
            "USBFunctionDescriptors",
            "s",
            |s| &s.usb_function_descriptors,
            CONST
        ),
        service_property!(
            "USBFunctionStrings",
            "s",
            |s| &s.usb_function_strings,
            CONST
        ),
        unit_property!(
            "UID",
            "u",
            |m, u| m[u].ref_uid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        unit_property!(
            "GID",
            "u",
            |m, u| m[u].ref_gid.unwrap_or(u32::MAX),
            EMITS_CHANGE
        ),
        service_property!("NRestarts", "u", |s| s.n_restarts, EMITS_CHANGE),
        service_property!(
            "OOMPolicy",
            "s",
            |s| s.oom_policy.map(OomPolicy::as_str),
            CONST
        ),
        service_property!(
            "OpenFile",
            "a(sst)",
            |s| s
                .open_files
                .iter()
                .map(|of| (&of.path, &of.fdname, u64::from(of.flags.bits())))
                .collect::<Vec<_>>(),
            CONST
        ),
        service_property!(
            "ExtraFileDescriptorNames",
            "as",
            |s| s.extra_fds.iter().map(|i| &i.fdname).collect::<Vec<_>>(),
            CONST
        ),
        service_property!("ReloadSignal", "i", |s| s.reload_signal, CONST),
        service_property!(
            "RefreshOnReload",
            "as",
            |s| service_refresh_on_reload_to_strv(s.refresh_on_reload_flags),
            CONST
        ),
        service_property!(
            "ExecMainStartTimestamp",
            "t",
            |s| s.main_exec_status.start_timestamp.realtime,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainStartTimestampMonotonic",
            "t",
            |s| s.main_exec_status.start_timestamp.monotonic,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainExitTimestamp",
            "t",
            |s| s.main_exec_status.exit_timestamp.realtime,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainExitTimestampMonotonic",
            "t",
            |s| s.main_exec_status.exit_timestamp.monotonic,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainHandoffTimestamp",
            "t",
            |s| s.main_exec_status.handoff_timestamp.realtime,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainHandoffTimestampMonotonic",
            "t",
            |s| s.main_exec_status.handoff_timestamp.monotonic,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainPID",
            "u",
            |s| s.main_exec_status.pid as u32,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainCode",
            "i",
            |s| s.main_exec_status.code,
            EMITS_CHANGE
        ),
        service_property!(
            "ExecMainStatus",
            "i",
            |s| s.main_exec_status.status,
            EMITS_CHANGE
        ),
        exec_command_list!("ExecCondition", Condition),
        exec_ex_command_list!("ExecConditionEx", Condition),
        exec_command_list!("ExecStartPre", StartPre),
        exec_ex_command_list!("ExecStartPreEx", StartPre),
        exec_command_list!("ExecStart", Start),
        exec_ex_command_list!("ExecStartEx", Start),
        exec_command_list!("ExecStartPost", StartPost),
        exec_ex_command_list!("ExecStartPostEx", StartPost),
        exec_command_list!("ExecReload", Reload),
        exec_ex_command_list!("ExecReloadEx", Reload),
        exec_command_list!("ExecReloadPost", ReloadPost),
        exec_ex_command_list!("ExecReloadPostEx", ReloadPost),
        exec_command_list!("ExecStop", Stop),
        exec_ex_command_list!("ExecStopEx", Stop),
        exec_command_list!("ExecStopPost", StopPost),
        exec_ex_command_list!("ExecStopPostEx", StopPost),
        unit_method!(
            "BindMount",
            [
                ("s", "source"),
                ("s", "destination"),
                ("b", "read_only"),
                ("b", "mkdir")
            ],
            [],
            bus_service_method_bind_mount,
            UNPRIVILEGED
        ),
        unit_method!(
            "MountImage",
            [
                ("s", "source"),
                ("s", "destination"),
                ("b", "read_only"),
                ("b", "mkdir"),
                ("a(ss)", "options")
            ],
            [],
            bus_service_method_mount_image,
            UNPRIVILEGED
        ),
        unit_method!(
            "DumpFileDescriptorStore",
            [],
            [("a(suuutuusu)", "entries")],
            bus_service_method_dump_file_descriptor_store,
            UNPRIVILEGED
        ),
        // Obsolete, these moved to the Unit interface.
        unit_property!(
            "StartLimitInterval",
            "t",
            |m, u| m[u].start_ratelimit.interval,
            CONST | HIDDEN
        ),
        unit_property!(
            "StartLimitBurst",
            "u",
            |m, u| m[u].start_ratelimit.burst,
            CONST | HIDDEN
        ),
        unit_property!(
            "StartLimitAction",
            "s",
            |m, u| m[u].start_limit_action.as_str(),
            CONST | HIDDEN
        ),
        unit_property!(
            "FailureAction",
            "s",
            |m, u| m[u].failure_action.as_str(),
            CONST | HIDDEN
        ),
        unit_property!(
            "RebootArgument",
            "s",
            |m, u| m[u].reboot_arg,
            CONST | HIDDEN
        ),
    ],
);

fn bus_set_transient_exit_status(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut Service) -> &mut ExitStatusSet,
) -> BusResult<bool> {
    let (status, signal): (Vec<i32>, Vec<i32>) = message.read()?;

    if status.is_empty() && signal.is_empty() && !flags.is_noop() {
        field(m[u].service_mut()).clear();
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}="));
        return Ok(true);
    }

    for n in status {
        if !(0..=255).contains(&n) {
            return Err(invalid_args(format!("Invalid status code in {name}: {n}")));
        }
        if !flags.is_noop() {
            field(m[u].service_mut()).status.set(n as u32)?;
            let _ = unit_write_setting(m, u, flags, name, &format!("{name}={n}"));
        }
    }

    for n in signal {
        let str = signal_to_string_with_check(&n)
            .ok_or_else(|| invalid_args(format!("Invalid signal in {name}: {n}")))?;
        if !flags.is_noop() {
            field(m[u].service_mut()).signal.set(n as u32)?;
            let _ = unit_write_setting(m, u, flags, name, &format!("{name}={str}"));
        }
    }
    Ok(true)
}

/// A duplicate that does not take the place of a standard stream.
fn dup_fd(fd: BorrowedFd<'_>) -> sd_basic::Result<OwnedFd> {
    fd.try_clone_to_owned()
        .map_err(|e| sd_basic::errno::errno_of(&e))
}

fn bus_set_transient_exec_context_fd(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
    field: fn(&mut Service) -> &mut Option<OwnedFd>,
    verify_mode: OFlag,
) -> BusResult<bool> {
    let fd: BorrowedFd<'_> = message.read()?;

    fd_vet_accmode(fd, verify_mode).map_err(|e| {
        Error::from_errno(
            e,
            format!("{name} passed is of incompatible type: {}", strerror(e)),
        )
    })?;

    if !flags.is_noop() {
        let copy = dup_fd(fd)?;
        if let Some(old) = field(m[u].service_mut()).replace(copy) {
            asynchronous_close(old);
        }
        m[u].exec_mut().stdio_as_fds = true;
    }
    Ok(true)
}

fn bus_set_transient_pid_file(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let v: &str = message.read()?;
    let mut n = None;

    if !v.is_empty() {
        let prefix = m.prefix[ExecDirectoryType::Runtime as usize]
            .as_deref()
            .unwrap_or("");
        let path = path_simplify(&path_make_absolute(v, prefix));
        if !path_is_normalized(&path) {
            return Err(invalid_args(format!("PIDFile= path '{path}' is not valid")));
        }

        n = Some(match path_startswith(&path, "/var/run/") {
            Some(e) => {
                let z = path_join(&["/run", e]);
                if !flags.is_noop() {
                    log_unit_notice!(
                        m,
                        u,
                        "Transient unit's PIDFile= property references path below legacy directory /var/run, \
                         updating {path} {} {z}; please update client accordingly.",
                        glyph(Glyph::ArrowRight)
                    );
                }
                z
            }
            None => path,
        });
    }

    if !flags.is_noop() {
        let setting = format!("{name}={}", n.as_deref().unwrap_or(""));
        m[u].service_mut().pid_file = n;
        let _ = unit_write_setting(m, u, flags, name, &setting);
    }
    Ok(true)
}

fn bus_set_transient_open_files(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    for (path, fdname, offlags) in message.read::<Vec<(&str, &str, u64)>>()? {
        let of = OpenFile {
            path: path.into(),
            fdname: fdname.into(),
            // Bits beyond the type are refused as those we do not know are.
            flags: OpenFileFlags::from_bits_retain(u32::try_from(offlags).unwrap_or(u32::MAX)),
        };
        open_file_validate(&of)?;

        if flags.is_noop() {
            continue;
        }

        let ofs = open_file_to_string(&of).map_err(|e| {
            Error::from_errno(
                e,
                format!(
                    "Failed to convert OpenFile= value to string: {}",
                    strerror(e)
                ),
            )
        })?;
        m[u].service_mut().open_files.push(of);
        let setting = format!("OpenFile={ofs}");
        let _ = unit_write_setting(
            m,
            u,
            flags | UnitWriteFlags::ESCAPE_SPECIFIERS,
            name,
            &setting,
        );
    }
    Ok(true)
}

fn bus_set_transient_extra_fds(
    m: &mut Manager,
    u: UnitIdx,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    for (fd, fdname) in message.read::<Vec<(BorrowedFd<'_>, &str)>>()? {
        // Unlike for OpenFile=, StandardInput= and so on there is no sane default for the name.
        if fdname.is_empty() || !fdname_is_valid(fdname) {
            return Err(invalid_args(format!("Invalid extra fd name: {fdname}")));
        }
        if m[u].service().extra_fds.len() >= NOTIFY_FD_MAX {
            return Err(Error::new(
                SD_BUS_ERROR_LIMITS_EXCEEDED,
                "Too many extra fds sent",
            ));
        }
        if !flags.is_noop() {
            let extra = ServiceExtraFd {
                fd: dup_fd(fd)?,
                fdname: fdname.into(),
            };
            m[u].service_mut().extra_fds.push(extra);
        }
    }
    Ok(true)
}

fn bus_set_transient_refresh_on_reload(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    for (invert, t) in message.read::<Vec<(bool, &str)>>()? {
        let f = service_refresh_on_reload_flag_from_string(t)
            .ok_or_else(|| invalid_args(format!("Invalid RefreshOnReload= value: {t}")))?;

        if !flags.is_noop() {
            let s = m[u].service_mut();
            if !s.refresh_on_reload_set {
                s.refresh_on_reload_flags = if invert {
                    SERVICE_REFRESH_ON_RELOAD_DEFAULT - f
                } else {
                    f
                };
            } else {
                s.refresh_on_reload_flags.set(f, !invert);
            }
            s.refresh_on_reload_set = true;
            let setting = format!("{name}={}{t}", if invert { "~" } else { "" });
            let _ = unit_write_setting(m, u, flags, name, &setting);
        }
    }

    // The array was empty.
    if !flags.is_noop() && !m[u].service().refresh_on_reload_set {
        let s = m[u].service_mut();
        s.refresh_on_reload_flags = Default::default();
        s.refresh_on_reload_set = true;
        let _ = unit_write_setting(m, u, flags, name, &format!("{name}=no"));
    }
    Ok(true)
}

#[expect(
    clippy::too_many_lines,
    reason = "a table of all properties, upstream's function of the same name is twice as long"
)]
fn bus_service_set_transient_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    let flags = flags | UnitWriteFlags::PRIVATE;

    macro_rules! set {
        ($set:ident, $field:ident) => {
            $set(m, u, name, message, flags, |u, v| {
                u.service_mut().$field = v
            })
        };
    }
    macro_rules! set_enum {
        ($type:ident, $field:ident) => {
            bus_set_transient_parse(m, u, name, message, flags, $type::from_string, |u, v| {
                u.service_mut().$field = v
            })
        };
        ($type:ident, Some($field:ident)) => {
            bus_set_transient_parse(m, u, name, message, flags, $type::from_string, |u, v| {
                u.service_mut().$field = Some(v)
            })
        };
    }

    match name {
        "PermissionsStartOnly" => set!(bus_set_transient_bool, permissions_start_only),
        "RootDirectoryStartOnly" => set!(bus_set_transient_bool, root_directory_start_only),
        "RemainAfterExit" => set!(bus_set_transient_bool, remain_after_exit),
        "GuessMainPID" => set!(bus_set_transient_bool, guess_main_pid),
        "Type" => set_enum!(ServiceType, Some(kind)),
        "ExitType" => set_enum!(ServiceExitType, exit_type),
        "OOMPolicy" => set_enum!(OomPolicy, Some(oom_policy)),
        "RestartUSec" => set!(bus_set_transient_usec, restart_usec),
        "RestartSteps" => set!(bus_set_transient_unsigned, restart_steps),
        "RestartMaxDelayUSec" => set!(bus_set_transient_usec, restart_max_delay_usec),
        "RestartRandomizedDelayUSec" => set!(bus_set_transient_usec, restart_randomized_delay_usec),
        "TimeoutStartUSec" => bus_set_transient_usec(m, u, name, message, flags, |u, v| {
            u.service_mut().timeout_start_usec = v;
            u.service_mut().start_timeout_defined = true;
        }),
        "TimeoutStopUSec" => set!(bus_set_transient_usec, timeout_stop_usec),
        "TimeoutAbortUSec" => bus_set_transient_usec(m, u, name, message, flags, |u, v| {
            u.service_mut().timeout_abort_usec = v;
            u.service_mut().timeout_abort_set = true;
        }),
        "TimeoutStartFailureMode" => {
            set_enum!(ServiceTimeoutFailureMode, timeout_start_failure_mode)
        }
        "TimeoutStopFailureMode" => set_enum!(ServiceTimeoutFailureMode, timeout_stop_failure_mode),
        "RuntimeMaxUSec" => set!(bus_set_transient_usec, runtime_max_usec),
        "RuntimeRandomizedExtraUSec" => set!(bus_set_transient_usec, runtime_rand_extra_usec),
        "WatchdogUSec" => set!(bus_set_transient_usec, watchdog_usec),
        "FileDescriptorStoreMax" => set!(bus_set_transient_unsigned, n_fd_store_max),
        "FileDescriptorStorePreserve" => {
            set!(bus_set_transient_exec_preserve_mode, fd_store_preserve_mode)
        }

        "LUOSession" => {
            let l = message.read_strv()?;
            if let Some(p) = l.iter().find(|p| !luo_session_name_is_valid(p)) {
                return Err(invalid_args(format!("Invalid LUO session name: {p}")));
            }
            if !flags.is_noop() {
                let sessions = &mut m[u].service_mut().luo_sessions;
                if l.is_empty() {
                    sessions.clear();
                    let _ = unit_write_setting(m, u, flags, name, &format!("{name}="));
                } else {
                    strv_extend_strv(sessions, &l, true);
                    strv_sort_uniq(sessions);
                    for p in l {
                        let _ = unit_write_setting(m, u, flags, name, &format!("{name}={p}"));
                    }
                }
            }
            Ok(true)
        }

        "NotifyAccess" => set_enum!(NotifyAccess, notify_access),
        "PIDFile" => bus_set_transient_pid_file(m, u, name, message, flags),
        "USBFunctionDescriptors" => set!(bus_set_transient_path, usb_function_descriptors),
        "USBFunctionStrings" => set!(bus_set_transient_path, usb_function_strings),
        "BusName" => bus_set_transient_string_with_check(
            m,
            u,
            name,
            message,
            flags,
            service_name_is_valid,
            |u, v| u.service_mut().bus_name = v,
        ),
        "Restart" => set_enum!(ServiceRestart, restart),
        "RestartMode" => set_enum!(ServiceRestartMode, restart_mode),
        "RestartPreventExitStatus" => {
            bus_set_transient_exit_status(m, u, name, message, flags, |s| {
                &mut s.restart_prevent_status
            })
        }
        "RestartForceExitStatus" => {
            bus_set_transient_exit_status(m, u, name, message, flags, |s| {
                &mut s.restart_force_status
            })
        }
        "SuccessExitStatus" => {
            bus_set_transient_exit_status(m, u, name, message, flags, |s| &mut s.success_status)
        }

        "StandardInputFileDescriptor" => bus_set_transient_exec_context_fd(
            m,
            u,
            name,
            message,
            flags,
            |s| &mut s.stdin_fd,
            OFlag::O_RDONLY,
        ),
        "StandardOutputFileDescriptor" => bus_set_transient_exec_context_fd(
            m,
            u,
            name,
            message,
            flags,
            |s| &mut s.stdout_fd,
            OFlag::O_WRONLY,
        ),
        "StandardErrorFileDescriptor" => bus_set_transient_exec_context_fd(
            m,
            u,
            name,
            message,
            flags,
            |s| &mut s.stderr_fd,
            OFlag::O_WRONLY,
        ),

        "OpenFile" => bus_set_transient_open_files(m, u, name, message, flags),
        "ReloadSignal" => bus_set_transient_to_string(
            m,
            u,
            name,
            message,
            flags,
            signal_to_string_with_check,
            |u, v| u.service_mut().reload_signal = v,
        ),
        "ExtraFileDescriptors" => bus_set_transient_extra_fds(m, u, message, flags),

        "RootDirectoryFileDescriptor" => {
            let fd: BorrowedFd<'_> = message.read()?;
            fd_verify_directory(fd).map_err(|e| {
                let text = format!(
                    "RootDirectoryFileDescriptor= is not a directory: {}",
                    strerror(e)
                );
                Error::from_errno(e, text)
            })?;
            if !flags.is_noop() {
                // This makes the descriptor of the client useless, move_mount() will refuse it. And
                // it fails if the client has called that already.
                let clone = mount_fd_clone(fd, true, None)?;
                m[u].service_mut().root_directory_fd = Some(clone);
                m[u].exec_mut().root_directory_as_fd = true;
            }
            Ok(true)
        }

        "RefreshOnReload" => bus_set_transient_refresh_on_reload(m, u, name, message, flags),

        _ => match ServiceExecCommand::from_string(name.strip_suffix("Ex").unwrap_or(name)) {
            Some(c) => bus_set_transient_exec_command(m, u, name, message, flags, |u| {
                &mut u.service_mut().exec_command[c as usize]
            }),
            None => Ok(false),
        },
    }
}

pub fn bus_service_set_property(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    message: &Message,
    flags: UnitWriteFlags,
) -> BusResult<bool> {
    if bus_cgroup_set_property(m, u, name, message, flags)? {
        return Ok(true);
    }
    if m[u].transient && m[u].load_state == UnitLoadState::Stub {
        return Ok(
            bus_service_set_transient_property(m, u, name, message, flags)?
                || bus_exec_context_set_transient_property(m, u, name, message, flags)?
                || bus_kill_context_set_transient_property(m, u, name, message, flags)?,
        );
    }
    Ok(false)
}

pub fn bus_service_commit_properties(m: &mut Manager, u: UnitIdx) -> sd_basic::Result {
    let _ = unit_realize_cgroup(m, u);
    Ok(())
}
