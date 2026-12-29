//! `src/core/manager.c`: the state of PID 1 and of the user manager.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::ops::{Index, IndexMut};
use std::os::fd::OwnedFd;
use std::rc::{Rc, Weak};

use indexmap::{IndexMap, IndexSet};
use sd_basic::cgroup_util::CGroupMask;
use sd_basic::id128::Id128;
use sd_basic::log::LogTarget;
use sd_basic::path_lookup::LookupPaths;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_table;
use sd_basic::time::{DualTimestamp, RateLimit, Usec};
use sd_basic::unit_def::{ExecDirectoryType, UnitType};
use sd_event::{EventLoop, HasEventLoop, SourceId};

use crate::arena::Arena;
use crate::cgroup::{CGroupPressure, CGroupTasksMax, PressureResource};
use crate::dbus::BusState;
use crate::dynamic_user::DynamicUser;
use crate::emergency_action::EmergencyAction;
use crate::execute::{ExecOutput, ExecSharedRuntime, RLIMIT_MAX};
use crate::job::{Job, JobIdx};
use crate::queue::Queue;
use crate::unit::{OomPolicy, Unit, UnitIdx, UnitMountDependencyType};
use crate::unit_dependency_atom::UnitDependencyAtom;
use crate::varlink::VarlinkState;

/// Upstream's `MANAGER_MAX_NAMES`.
pub const MANAGER_MAX_NAMES: usize = 131_072;
pub const MANAGER_MAX_PATTERNS_PER_CALL: usize = 4096;
pub const MANAGER_MAX_STATES_PER_CALL: usize = 256;

// Priorities of the event sources, lower values first. The order matters: a
// notification has to be processed before the death of its sender, and that
// before the cgroup running empty. Whoever enqueues jobs goes before running
// them.
pub const EVENT_PRIORITY_USER_LOOKUP: i64 = -12;
pub const EVENT_PRIORITY_MOUNT_TABLE: i64 = -11;
pub const EVENT_PRIORITY_SWAP_TABLE: i64 = -11;
pub const EVENT_PRIORITY_CGROUP_INOTIFY: i64 = -10;
pub const EVENT_PRIORITY_CGROUP_OOM: i64 = -9;
pub const EVENT_PRIORITY_PIDREF: i64 = -8;
pub const EVENT_PRIORITY_HANDOFF_TIMESTAMP: i64 = -7;
pub const EVENT_PRIORITY_EXEC_FD: i64 = -6;
pub const EVENT_PRIORITY_NOTIFY: i64 = -5;
pub const EVENT_PRIORITY_SIGCHLD: i64 = -4;
pub const EVENT_PRIORITY_SIGNALS: i64 = -3;
pub const EVENT_PRIORITY_CGROUP_EMPTY: i64 = -2;
pub const EVENT_PRIORITY_TIME_CHANGE: i64 = -1;
pub const EVENT_PRIORITY_TIME_ZONE: i64 = -1;
pub const EVENT_PRIORITY_IPC: i64 = 0;
pub const EVENT_PRIORITY_SERVICE_WATCHDOG: i64 = sd_event::PRIORITY_IDLE;
pub const EVENT_PRIORITY_RUN_QUEUE: i64 = sd_event::PRIORITY_IDLE + 1;

string_table! {
    pub enum ManagerState {
        Initializing = "initializing",
        Starting = "starting",
        Running = "running",
        Degraded = "degraded",
        Maintenance = "maintenance",
        Stopping = "stopping",
    }
}

string_table! {
    pub enum ManagerObjective {
        Ok = "ok",
        Exit = "exit",
        Reload = "reload",
        Reexecute = "reexecute",
        Reboot = "reboot",
        SoftReboot = "soft-reboot",
        Poweroff = "poweroff",
        Halt = "halt",
        Kexec = "kexec",
        SwitchRoot = "switch-root",
    }
}

string_table! {
    pub enum ManagerTimestamp {
        Firmware = "firmware",
        Loader = "loader",
        Kernel = "kernel",
        Initrd = "initrd",
        Userspace = "userspace",
        Finish = "finish",
        SecurityStart = "security-start",
        SecurityFinish = "security-finish",
        GeneratorsStart = "generators-start",
        GeneratorsFinish = "generators-finish",
        UnitsLoadStart = "units-load-start",
        UnitsLoadFinish = "units-load-finish",
        UnitsLoad = "units-load",
        InitrdSecurityStart = "initrd-security-start",
        InitrdSecurityFinish = "initrd-security-finish",
        InitrdGeneratorsStart = "initrd-generators-start",
        InitrdGeneratorsFinish = "initrd-generators-finish",
        InitrdUnitsLoadStart = "initrd-units-load-start",
        InitrdUnitsLoadFinish = "initrd-units-load-finish",
        ShutdownStart = "shutdown-start",
        ShutdownFinish = "shutdown-finish",
        PreviousShutdownStart = "previous-shutdown-start",
        PreviousShutdownFinish = "previous-shutdown-finish",
        PreviousShutdownLateStart = "previous-shutdown-late-start",
        PreviousShutdownLateFinish = "previous-shutdown-late-finish",
    }
}

string_table! {
    pub enum ShowStatus {
        No = "no",
        Error = "error",
        Auto = "auto",
        Temporary = "temporary",
        Yes = "yes",
    }
}

string_table! {
    pub enum StatusUnitFormat {
        Name = "name",
        Description = "description",
        Combined = "combined",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogType {
    Runtime,
    Reboot,
    Kexec,
    Pretimeout,
}

pub const WATCHDOG_TYPES: usize = 4;

bitflags::bitflags! {
    /// How much of a manager to set up, for `systemd-analyze verify` and the
    /// like. Empty for normal operation.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ManagerTestRunFlags: u32 {
        /// Basic data structures.
        const MINIMAL = 1 << 0;
        /// Interact with the environment.
        const BASIC = 1 << 1;
        const ENV_GENERATORS = 1 << 2;
        const GENERATORS = 1 << 3;
        const IGNORE_DEPENDENCIES = 1 << 4;
        const DONT_OPEN_EXECUTOR = 1 << 5;
        const FULL = Self::BASIC.bits() | Self::ENV_GENERATORS.bits() | Self::GENERATORS.bits();
    }
}

/// The Default*= settings of system.conf and user.conf.
#[derive(Clone, Debug)]
pub struct UnitDefaults {
    pub std_output: ExecOutput,
    pub std_error: ExecOutput,

    pub restart_usec: Usec,
    pub timeout_start_usec: Usec,
    pub timeout_stop_usec: Usec,
    pub timeout_abort_usec: Usec,
    pub timeout_abort_set: bool,
    pub device_timeout_usec: Usec,

    pub start_limit: RateLimit,

    pub memory_accounting: bool,
    pub io_accounting: bool,
    pub tasks_accounting: bool,
    pub ip_accounting: bool,

    pub tasks_max: CGroupTasksMax,
    pub timer_accuracy_usec: Usec,

    pub restrict_suid_sgid: bool,

    pub oom_policy: OomPolicy,
    pub oom_score_adjust: i32,
    pub oom_score_adjust_set: bool,

    pub memory_zswap_writeback: bool,

    pub pressure: [CGroupPressure; PressureResource::COUNT],

    pub smack_process_label: Option<String>,

    pub rlimit: [Option<libc::rlimit>; RLIMIT_MAX],
}

impl UnitDefaults {
    /// `manager_default_timeout_abort_usec()`
    pub fn default_timeout_abort_usec(&self) -> Usec {
        if self.timeout_abort_set {
            self.timeout_abort_usec
        } else {
            self.timeout_stop_usec
        }
    }
}

/// Which unit a descriptor passed to the manager by a supervisor belongs to.
#[derive(Clone, Debug)]
pub struct ListenFdsTag {
    pub unit_id: String,
    pub fdname: String,
    pub index: u64,
}

pub struct Manager {
    pub(crate) unit_arena: Arena<Unit>,
    pub(crate) job_arena: Arena<Job>,

    /// By every name of a unit, so the same unit can be in there repeatedly.
    pub units: IndexMap<String, UnitIdx>,
    pub units_by_invocation_id: HashMap<Id128, UnitIdx>,
    /// The installed jobs.
    pub jobs: IndexMap<u32, JobIdx>,

    pub units_by_type: [IndexSet<UnitIdx>; UnitType::COUNT],

    pub load_queue: Queue<UnitIdx>,
    /// Sorted when it is popped from, see `job_compare_priority()`.
    pub run_queue: IndexSet<JobIdx>,

    /// What changed and was not announced yet.
    pub dbus_unit_queue: Queue<UnitIdx>,
    pub dbus_job_queue: Queue<JobIdx>,

    pub cleanup_queue: Queue<UnitIdx>,
    pub gc_unit_queue: Queue<UnitIdx>,
    pub gc_job_queue: Queue<JobIdx>,

    pub cgroup_realize_queue: Queue<UnitIdx>,
    pub cgroup_empty_queue: Queue<UnitIdx>,
    pub cgroup_oom_queue: Queue<UnitIdx>,

    /// Targets without their default dependencies.
    pub target_deps_queue: Queue<UnitIdx>,

    pub stop_when_unneeded_queue: Queue<UnitIdx>,
    pub start_when_upheld_queue: Queue<UnitIdx>,
    pub stop_when_bound_queue: Queue<UnitIdx>,
    pub release_resources_queue: Queue<UnitIdx>,
    pub stop_notify_queue: Queue<UnitIdx>,

    pub event: EventLoop<Manager>,

    /// Who is interested in a process. The first one gets to hear of its
    /// messages.
    pub watch_pids: HashMap<i32, Vec<UnitIdx>>,

    /// Units with settings that only apply during startup.
    pub startup_units: IndexSet<UnitIdx>,
    pub failed_units: IndexSet<UnitIdx>,

    pub last_transaction_id: u64,
    pub transactions_with_cycle: IndexSet<u64>,

    pub run_queue_event_source: Option<SourceId>,

    pub notify_socket: Option<String>,
    pub notify_fd: Option<OwnedFd>,
    pub notify_event_source: Option<SourceId>,

    pub signal_fd: Option<OwnedFd>,
    pub signal_event_source: Option<SourceId>,
    pub sigchld_event_source: Option<SourceId>,
    pub time_change_event_source: Option<SourceId>,
    pub timezone_change_event_source: Option<SourceId>,
    pub jobs_in_progress_event_source: Option<SourceId>,

    // Socket pairs through which our children report back.
    pub user_lookup_fds: Option<[OwnedFd; 2]>,
    pub user_lookup_event_source: Option<SourceId>,
    pub handoff_timestamp_fds: Option<[OwnedFd; 2]>,
    pub handoff_timestamp_event_source: Option<SourceId>,
    pub pidref_transport_fds: Option<[OwnedFd; 2]>,
    pub pidref_event_source: Option<SourceId>,

    pub runtime_scope: RuntimeScope,

    pub lookup_paths: LookupPaths,
    /// Unit name to the path of its file, or to the name it is an alias of.
    pub unit_id_map: Option<HashMap<String, String>>,
    /// Main unit name to all its names.
    pub unit_name_map: Option<HashMap<String, Vec<String>>>,
    /// All paths that could contain drop-ins, so that not every possible one
    /// has to be looked up.
    pub unit_path_cache: Option<std::collections::HashSet<String>>,
    pub unit_cache_timestamp_hash: u64,

    /// Enabling or disabling a unit may have failed halfway.
    pub unit_file_state_outdated: bool,

    /// From configuration files, the kernel command line and generators.
    pub transient_environment: Vec<String>,
    /// From clients, takes precedence.
    pub client_environment: Vec<String>,

    pub watchdog: [Usec; WATCHDOG_TYPES],
    /// Set by a client, `USEC_INFINITY` if not.
    pub watchdog_overridden: [Usec; WATCHDOG_TYPES],
    pub watchdog_pretimeout_governor: Option<String>,
    pub watchdog_pretimeout_governor_overridden: Option<String>,

    pub timestamps: [DualTimestamp; ManagerTimestamp::COUNT],

    // Devices
    pub device_monitor: Option<crate::device::DeviceMonitor>,
    pub devices_by_sysfs: HashMap<String, Vec<UnitIdx>>,

    // Mounts
    pub mount_monitor: Option<crate::mount::MountMonitor>,
    pub mount_event_source: Option<SourceId>,

    // Swaps
    pub proc_swaps: Option<File>,
    pub swap_event_source: Option<SourceId>,
    pub swaps_by_devnode: HashMap<String, Vec<UnitIdx>>,

    pub bus: BusState,
    /// Units waiting for a bus name.
    pub watch_bus: IndexMap<String, UnitIdx>,

    pub current_job_id: u32,

    pub dev_autofs_fd: Option<OwnedFd>,

    // Cgroups
    pub cgroup_unit: HashMap<String, UnitIdx>,
    pub cgroup_root: String,
    pub cgroup_supported: CGroupMask,
    pub cgroup_inotify_fd: Option<OwnedFd>,
    pub cgroup_inotify_event_source: Option<SourceId>,
    pub cgroup_control_inotify_wd_unit: HashMap<i32, UnitIdx>,
    pub cgroup_memory_inotify_wd_unit: HashMap<i32, UnitIdx>,
    pub cgroup_empty_event_source: Option<SourceId>,
    pub cgroup_oom_event_source: Option<SourceId>,
    /// Keeps the hierarchy from being unmounted by accident.
    pub pin_cgroupfs_fd: Option<OwnedFd>,

    /// For NFTSet=, opened when it is needed.
    pub nfnl: Option<sd_netlink::Netlink>,

    pub gc_marker: u32,

    pub etc_localtime_mtime: Usec,
    pub etc_localtime_accessible: bool,

    /// What to do when the loop ends. Means nothing before `started`.
    pub objective: ManagerObjective,
    /// Set at the end of the startup, upstream has an invalid objective until then.
    pub started: bool,
    /// The objective that led to this instance.
    pub previous_objective: Option<ManagerObjective>,

    pub dispatching_load_queue: bool,
    /// `None` if that has to be found out.
    pub may_dispatch_stop_notify_queue: Option<bool>,

    pub send_reloading_done: bool,
    pub ready_sent: bool,
    /// Whether the last status sent was "Ready.".
    pub status_ready: bool,
    pub taint_logged: bool,
    pub sysctl_pid_max_changed: bool,

    pub test_run_flags: ManagerTestRunFlags,

    pub return_value: u8,

    pub show_status: ShowStatus,
    pub show_status_overridden: Option<ShowStatus>,
    pub status_unit_format: StatusUnitFormat,
    /// The terminal to ask on.
    pub confirm_spawn: Option<String>,
    pub no_console_output: bool,
    pub service_watchdogs: bool,

    pub defaults: UnitDefaults,

    pub original_log_level: i32,
    pub original_log_target: LogTarget,
    pub log_level_overridden: bool,
    pub log_target_overridden: bool,

    /// Not 0 during a reload, which may be nested.
    pub n_reloading: u32,

    pub n_installed_jobs: u32,
    pub n_failed_jobs: u32,
    pub n_running_jobs: u32,
    pub n_on_console: u32,
    pub jobs_in_progress_iteration: u32,

    /// `None` if that has to be found out.
    pub have_ask_password: Option<bool>,
    pub ask_password_event_source: Option<SourceId>,

    /// Two pipes: services of Type=idle wait for the first to be closed, and
    /// ask for that with the second.
    pub idle_pipe: [Option<OwnedFd>; 4],
    pub idle_pipe_event_source: Option<SourceId>,

    pub switch_root: Option<String>,
    pub switch_root_init: Option<String>,
    /// Before and after doing it.
    pub switching_root: bool,

    /// Every prefix of a path in RequiresMountsFor= and the like.
    pub units_needing_mounts_for:
        [BTreeMap<String, IndexSet<UnitIdx>>; UnitMountDependencyType::COUNT],

    pub dynamic_users: IndexMap<String, Weak<DynamicUser>>,
    /// Like `exec_shared_runtime_unclaimed`.
    pub dynamic_users_unclaimed: Vec<Rc<DynamicUser>>,

    /// Counts the units per UID and GID, with the wish to remove its IPC
    /// objects in the end.
    pub uid_refs: IndexMap<u32, IdRef>,
    pub gid_refs: IndexMap<u32, IdRef>,

    pub exec_shared_runtime_by_id: IndexMap<String, Weak<ExecSharedRuntime>>,
    /// Restored from a serialization and not claimed by a unit yet.
    pub exec_shared_runtime_unclaimed: Vec<Rc<ExecSharedRuntime>>,

    pub ctrl_alt_del_ratelimit: RateLimit,
    pub cad_burst_action: EmergencyAction,

    /// `None` if not known.
    pub first_boot: Option<bool>,

    /// Where RuntimeDirectory= and the like are created.
    pub prefix: [Option<String>; ExecDirectoryType::COUNT],
    pub received_credentials_directory: Option<String>,
    pub received_encrypted_credentials_directory: Option<String>,

    /// Counters of events, see [`Unit::sigchldgen`].
    pub sigchldgen: u32,
    pub notifygen: u32,

    pub varlink: VarlinkState,

    pub bpf: crate::bpf::BpfState,

    pub reload_reexec_ratelimit: RateLimit,
    pub dump_ratelimit: RateLimit,
    pub event_loop_ratelimit: RateLimit,

    pub pressure_event_source: [Option<SourceId>; PressureResource::COUNT],

    /// The executor binary, pinned so that it always fits this manager.
    pub executor_fd: Option<OwnedFd>,

    pub soft_reboots_count: u32,
    pub kexec_count: u32,
    pub reload_count: u64,

    pub fd_store_upstream_next_index: u64,

    pub saved_ambient_set: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IdRef {
    pub n_ref: u32,
    pub destroy_ipc: bool,
}

impl HasEventLoop for Manager {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl Index<UnitIdx> for Manager {
    type Output = Unit;

    /// Panics if the unit is gone.
    #[expect(
        clippy::expect_used,
        reason = "a handle that outlived its unit, C would use the freed memory"
    )]
    fn index(&self, u: UnitIdx) -> &Unit {
        self.unit_arena.get(u).expect("access to a freed unit")
    }
}

impl IndexMut<UnitIdx> for Manager {
    #[expect(
        clippy::expect_used,
        reason = "a handle that outlived its unit, C would use the freed memory"
    )]
    fn index_mut(&mut self, u: UnitIdx) -> &mut Unit {
        self.unit_arena.get_mut(u).expect("access to a freed unit")
    }
}

impl Index<JobIdx> for Manager {
    type Output = Job;

    /// Panics if the job is gone.
    #[expect(
        clippy::expect_used,
        reason = "a handle that outlived its job, C would use the freed memory"
    )]
    fn index(&self, j: JobIdx) -> &Job {
        self.job_arena.get(j).expect("access to a freed job")
    }
}

impl IndexMut<JobIdx> for Manager {
    #[expect(
        clippy::expect_used,
        reason = "a handle that outlived its job, C would use the freed memory"
    )]
    fn index_mut(&mut self, j: JobIdx) -> &mut Job {
        self.job_arena.get_mut(j).expect("access to a freed job")
    }
}

impl Manager {
    pub fn is_system(&self) -> bool {
        self.runtime_scope == RuntimeScope::System
    }

    pub fn is_user(&self) -> bool {
        self.runtime_scope == RuntimeScope::User
    }

    pub fn is_reloading(&self) -> bool {
        self.n_reloading > 0
    }

    pub fn is_finished(&self) -> bool {
        self.timestamps[ManagerTimestamp::Finish as usize].is_set()
    }

    pub fn is_running(&self) -> bool {
        self.started && self.objective == ManagerObjective::Ok
    }

    pub fn is_test_run(&self) -> bool {
        !self.test_run_flags.is_empty()
    }

    /// All units, once each although they are in the table by all their names.
    pub fn all_units(&self) -> Vec<UnitIdx> {
        self.units
            .iter()
            .filter(|(name, u)| self[**u].id == **name)
            .map(|(_, u)| *u)
            .collect()
    }

    pub fn unit_exists(&self, u: UnitIdx) -> bool {
        self.unit_arena.contains(u)
    }

    pub fn job_exists(&self, j: JobIdx) -> bool {
        self.job_arena.contains(j)
    }

    /// `UNIT_FOREACH_DEPENDENCY()`, as a snapshot.
    pub fn unit_dependencies(&self, u: UnitIdx, atom: UnitDependencyAtom) -> Vec<UnitIdx> {
        self[u].dependencies_with(atom)
    }

    /// `manager_get_unit()`
    pub fn unit(&self, name: &str) -> Option<UnitIdx> {
        self.units.get(name).copied()
    }

    /// `manager_get_job()`
    pub fn job(&self, id: u32) -> Option<JobIdx> {
        self.jobs.get(&id).copied()
    }
}

/// An error if a bus client is to be told about it.
type BusResult<T = ()> = std::result::Result<T, sd_bus::Error>;

mod environment;
mod events;
mod jobs;
mod queues;
mod settings;
mod setup;
mod status;
mod units;

pub use environment::{
    manager_client_environment_modify, manager_default_environment,
    manager_get_effective_environment, manager_transient_environment_add,
};
pub use jobs::{
    manager_add_job, manager_add_job_by_name, manager_add_job_by_name_or_warn,
    manager_add_job_full, manager_add_jobs, manager_clear_jobs, manager_get_job_from_dbus_path,
    manager_propagate_reload, manager_trigger_run_queue,
};
pub use queues::{manager_dispatch_load_queue, manager_loop};
pub use settings::{
    disable_printk_ratelimit, manager_default_timeout, manager_get_executor_log_target,
    manager_get_watchdog, manager_override_log_level, manager_override_log_target,
    manager_override_watchdog, manager_override_watchdog_pretimeout_governor, manager_ref_console,
    manager_ref_gid, manager_ref_uid, manager_restore_original_log_level,
    manager_restore_original_log_target, manager_set_unit_defaults, manager_set_watchdog,
    manager_set_watchdog_pretimeout_governor, manager_timestamp_initrd_mangle,
    manager_unref_console, manager_unref_gid, manager_unref_uid, unit_defaults_new,
};
pub use setup::{
    manager_allocate_idle_pipe, manager_free, manager_new, manager_recheck_dbus,
    manager_recheck_journal, manager_reload, manager_reloading_start, manager_reloading_stop,
    manager_setup_pressure_event_source, manager_startup,
};
pub use status::{
    manager_check_finished, manager_disable_confirm_spawn, manager_get_confirm_spawn,
    manager_get_progress, manager_get_show_status_on, manager_log_caller,
    manager_override_show_status, manager_send_reloading, manager_send_unit_audit,
    manager_send_unit_plymouth, manager_send_unit_supervisor, manager_set_first_boot,
    manager_set_show_status, manager_set_switching_root, manager_state, manager_status_printf,
    manager_update_failed_units, update_first_boot_file,
};
pub use units::{
    manager_dispatch_external_fd_to_unit, manager_get_units_needing_mounts_for,
    manager_load_startable_unit_or_warn, manager_load_unit, manager_load_unit_from_dbus_path,
    manager_load_unit_prepare, manager_reset_failed, manager_unit_cache_should_retry_load,
    manager_unit_inactive_or_pending, manager_unwatch_pidref,
};

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[path = "tests/engine.rs"]
mod engine_tests;
#[cfg(test)]
pub(crate) use tests::test_manager;
