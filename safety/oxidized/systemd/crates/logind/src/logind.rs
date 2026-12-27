//! `src/login/logind.h`: the state of the daemon.

use std::collections::HashMap;
use std::ops::{Index, IndexMut};
use std::os::fd::OwnedFd;

use indexmap::IndexMap;
use nix::sys::stat::FileStat;
use sd_basic::calendarspec::CalendarSpec;
use sd_basic::time::{DualTimestamp, USEC_INFINITY, Usec, now};
use sd_basic::{Errno, Result, log_debug_errno};
use sd_bus::Bus;
use sd_daemon_shared::daemon::set_signal_exit;
use sd_daemon_shared::event_source::{add_memory_pressure, add_sigrtmin18};
use sd_daemon_shared::{AttachedServer, Daemon, application};
use sd_device::DeviceMonitor;
use sd_event::SourceId;

use crate::logind_action::{HandleAction, HandleActionData, HandleActionSleepMask};
use crate::logind_brightness::BrightnessWriter;
use crate::logind_button::Button;
use crate::logind_core::manager_reset_config;
use crate::logind_dbus::BusObject;
use crate::logind_device::Device;
use crate::logind_inhibit::Inhibitor;
use crate::logind_seat::Seat;
use crate::logind_session::Session;
use crate::logind_user::User;
use crate::table::{Id, Keyed, Table};

pub type DeviceId = Id<Device>;
pub type SeatId = Id<Seat>;
pub type SessionId = Id<Session>;
pub type UserId = Id<User>;
pub type InhibitorId = Id<Inhibitor>;
pub type ButtonId = Id<Button>;

pub type BusTrack = sd_daemon_shared::BusTrack<Manager>;
pub type VarlinkLink = sd_daemon_shared::VarlinkLink<Manager>;

/// Pressing a key for long is the manager's business, but known to be over when the button goes away.
pub type LongPress = Option<(ButtonId, SourceId)>;

pub struct Manager {
    pub daemon: Daemon<Manager>,
    pub bus: Option<Bus>,

    pub devices: Table<Device>,
    pub seats: Table<Seat>,
    pub sessions: Table<Session>,
    /// By PID only, the caller compares the rest.
    pub sessions_by_leader: HashMap<libc::pid_t, Vec<SessionId>>,
    pub users: Table<User>,
    pub inhibitors: Table<Inhibitor>,
    pub buttons: Table<Button>,
    pub brightness_writers: HashMap<String, BrightnessWriter>,

    pub seat_gc_queue: Vec<SeatId>,
    pub session_gc_queue: Vec<SessionId>,
    pub user_gc_queue: Vec<UserId>,

    pub device_seat_monitor: Option<DeviceMonitor>,
    pub device_monitor: Option<DeviceMonitor>,
    pub device_vcsa_monitor: Option<DeviceMonitor>,
    pub device_button_monitor: Option<DeviceMonitor>,
    pub device_uaccess_monitor: Option<DeviceMonitor>,

    pub utmp_event_source: Option<SourceId>,

    pub console_active_fd: Option<OwnedFd>,

    pub n_autovts: u32,

    pub reserve_vt: u32,
    pub reserve_vt_fd: Option<OwnedFd>,

    pub seat0: Option<SeatId>,

    pub kill_only_users: Vec<String>,
    /// `None` is the default, i.e. only root is excluded. An empty list means that nobody is.
    pub kill_exclude_users: Option<Vec<String>>,
    pub kill_user_processes: bool,

    pub session_counter: u64,
    pub inhibit_counter: u64,

    pub session_units: IndexMap<String, SessionId>,
    pub user_units: IndexMap<String, UserId>,

    pub inhibit_delay_max: Usec,
    pub user_stop_delay: Usec,

    /// What to do once a delay due to an inhibitor is over.
    pub delayed_action: Option<&'static HandleActionData>,

    /// The job of the shutdown or suspend that is going on.
    pub action_job: Option<String>,
    pub inhibit_timeout_source: Option<SourceId>,

    pub scheduled_shutdown_action: Option<HandleAction>,
    pub scheduled_shutdown_timeout: Usec,
    pub scheduled_shutdown_timeout_source: Option<SourceId>,
    pub scheduled_shutdown_uid: u32,
    pub scheduled_shutdown_tty: Option<String>,
    pub nologin_timeout_source: Option<SourceId>,
    pub unlink_nologin: bool,

    pub wall_message: Option<String>,
    pub wall_messages: bool,
    pub wall_message_timeout_source: Option<SourceId>,

    pub shutdown_dry_run: bool,

    pub idle_action_event_source: Option<SourceId>,
    pub idle_action_usec: Usec,
    pub idle_action_not_before_usec: Usec,
    pub idle_action: HandleAction,
    pub was_idle: bool,

    pub stop_idle_session_usec: Usec,

    pub handle_action_sleep_mask: HandleActionSleepMask,

    pub handle_power_key: HandleAction,
    pub handle_power_key_long_press: HandleAction,
    pub handle_reboot_key: HandleAction,
    pub handle_reboot_key_long_press: HandleAction,
    pub handle_suspend_key: HandleAction,
    pub handle_suspend_key_long_press: HandleAction,
    pub handle_hibernate_key: HandleAction,
    pub handle_hibernate_key_long_press: HandleAction,
    pub handle_secure_attention_key: HandleAction,

    pub handle_lid_switch: HandleAction,
    pub handle_lid_switch_ep: Option<HandleAction>,
    pub handle_lid_switch_docked: HandleAction,

    pub power_key_ignore_inhibited: bool,
    pub suspend_key_ignore_inhibited: bool,
    pub hibernate_key_ignore_inhibited: bool,
    pub lid_switch_ignore_inhibited: bool,
    pub reboot_key_ignore_inhibited: bool,

    pub remove_ipc: bool,

    pub holdoff_timeout_usec: Usec,
    pub lid_switch_ignore_event_source: Option<SourceId>,

    pub power_key_long_press_event_source: LongPress,
    pub reboot_key_long_press_event_source: LongPress,
    pub suspend_key_long_press_event_source: LongPress,
    pub hibernate_key_long_press_event_source: LongPress,

    pub runtime_dir_size: u64,
    pub runtime_dir_inodes: u64,
    pub sessions_max: u64,
    pub inhibitors_max: u64,

    pub efi_boot_loader_entries: Vec<String>,
    pub efi_boot_loader_entries_set: bool,

    pub efi_loader_entry_one_shot: Option<String>,
    pub efi_loader_entry_one_shot_stat: Option<FileStat>,

    pub maintenance_time: Option<CalendarSpec>,

    pub init_ts: DualTimestamp,

    pub varlink_server: Option<AttachedServer<Manager>>,
}

application!(Manager, daemon, Object = BusObject);

macro_rules! tables {
    ($($field:ident $object:ty;)*) => {$(
        impl Index<Id<$object>> for Manager {
            type Output = $object;
            fn index(&self, id: Id<$object>) -> &$object {
                &self.$field[id]
            }
        }
        impl IndexMut<Id<$object>> for Manager {
            fn index_mut(&mut self, id: Id<$object>) -> &mut $object {
                &mut self.$field[id]
            }
        }
    )*};
}

tables! {
    devices Device;
    seats Seat;
    sessions Session;
    users User;
    inhibitors Inhibitor;
    buttons Button;
}

macro_rules! keys {
    ($($object:ty, $field:ident: $key:ty;)*) => {$(
        impl Keyed for $object {
            type Key = $key;
            fn key(&self) -> &$key {
                &self.$field
            }
        }
    )*};
}

keys! {
    Device, sysfs: String;
    Seat, id: String;
    Session, id: String;
    User, uid: u32;
    Inhibitor, id: String;
    Button, name: String;
}

impl Manager {
    /// `manager_new()`
    pub fn new() -> Result<Self> {
        let mut m = Self::empty()?;

        set_signal_exit(&mut m)?;
        add_sigrtmin18(&mut m.daemon.event)?;
        if let Err(e) = add_memory_pressure(&mut m.daemon.event) {
            log_debug_errno!(
                e,
                "Failed to allocate memory pressure event source, ignoring"
            );
        }
        m.daemon.set_watchdog();
        m.init_ts = DualTimestamp::now();
        manager_reset_config(&mut m);
        Ok(m)
    }

    /// Without connections, signals and configuration.
    pub fn empty() -> Result<Self> {
        Ok(Self {
            daemon: Daemon::new()?,
            bus: None,
            devices: Table::default(),
            seats: Table::default(),
            sessions: Table::default(),
            sessions_by_leader: HashMap::new(),
            users: Table::default(),
            inhibitors: Table::default(),
            buttons: Table::default(),
            brightness_writers: HashMap::new(),
            seat_gc_queue: Vec::new(),
            session_gc_queue: Vec::new(),
            user_gc_queue: Vec::new(),
            device_seat_monitor: None,
            device_monitor: None,
            device_vcsa_monitor: None,
            device_button_monitor: None,
            device_uaccess_monitor: None,
            utmp_event_source: None,
            console_active_fd: None,
            n_autovts: 0,
            reserve_vt: 0,
            reserve_vt_fd: None,
            seat0: None,
            kill_only_users: Vec::new(),
            kill_exclude_users: None,
            kill_user_processes: false,
            session_counter: 0,
            inhibit_counter: 0,
            session_units: IndexMap::new(),
            user_units: IndexMap::new(),
            inhibit_delay_max: 0,
            user_stop_delay: 0,
            delayed_action: None,
            action_job: None,
            inhibit_timeout_source: None,
            scheduled_shutdown_action: None,
            scheduled_shutdown_timeout: 0,
            scheduled_shutdown_timeout_source: None,
            scheduled_shutdown_uid: 0,
            scheduled_shutdown_tty: None,
            nologin_timeout_source: None,
            unlink_nologin: false,
            wall_message: None,
            wall_messages: false,
            wall_message_timeout_source: None,
            shutdown_dry_run: false,
            idle_action_event_source: None,
            idle_action_usec: 0,
            idle_action_not_before_usec: now(libc::CLOCK_MONOTONIC),
            idle_action: HandleAction::Ignore,
            was_idle: false,
            stop_idle_session_usec: USEC_INFINITY,
            handle_action_sleep_mask: HandleActionSleepMask::default(),
            handle_power_key: HandleAction::Ignore,
            handle_power_key_long_press: HandleAction::Ignore,
            handle_reboot_key: HandleAction::Ignore,
            handle_reboot_key_long_press: HandleAction::Ignore,
            handle_suspend_key: HandleAction::Ignore,
            handle_suspend_key_long_press: HandleAction::Ignore,
            handle_hibernate_key: HandleAction::Ignore,
            handle_hibernate_key_long_press: HandleAction::Ignore,
            handle_secure_attention_key: HandleAction::Ignore,
            handle_lid_switch: HandleAction::Ignore,
            handle_lid_switch_ep: None,
            handle_lid_switch_docked: HandleAction::Ignore,
            power_key_ignore_inhibited: false,
            suspend_key_ignore_inhibited: false,
            hibernate_key_ignore_inhibited: false,
            lid_switch_ignore_inhibited: false,
            reboot_key_ignore_inhibited: false,
            remove_ipc: false,
            holdoff_timeout_usec: 0,
            lid_switch_ignore_event_source: None,
            power_key_long_press_event_source: None,
            reboot_key_long_press_event_source: None,
            suspend_key_long_press_event_source: None,
            hibernate_key_long_press_event_source: None,
            runtime_dir_size: 0,
            runtime_dir_inodes: 0,
            sessions_max: 0,
            inhibitors_max: 0,
            efi_boot_loader_entries: Vec::new(),
            efi_boot_loader_entries_set: false,
            efi_loader_entry_one_shot: None,
            efi_loader_entry_one_shot_stat: None,
            maintenance_time: None,
            init_ts: DualTimestamp::NULL,
            varlink_server: None,
        })
    }

    pub fn bus(&self) -> Result<Bus> {
        self.bus.clone().ok_or(Errno::ENOTCONN)
    }

    /// `sd_event_get_state()` says that the loop is over: nothing that happens later will ever be looked at.
    pub fn is_exiting(&self) -> bool {
        self.daemon.exit_code().is_some()
    }
}

/// An error a D-Bus call came back with: with its text, and its errno for the journal.
#[macro_export]
macro_rules! log_bus_error {
    ($level:expr, $error:expr, $($arg:tt)+) => {{
        let error: &sd_bus::Error = &$error;
        sd_basic::log_struct!(
            $level, ["ERRNO" => error.errno() as i32], "{}: {}", format_args!($($arg)+), error.bus_error_message());
        error.errno()
    }};
}
