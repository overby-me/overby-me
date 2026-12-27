//! `src/core/unit.c`: what all unit types have in common.

use std::collections::BTreeMap;

use bitflags::bitflags;
use indexmap::{IndexMap, IndexSet};
use sd_basic::condition::Condition;
use sd_basic::id128::Id128;
use sd_basic::install::{PresetAction, UnitFileState};
use sd_basic::pidref::PidRef;
use sd_basic::string_table;
use sd_basic::time::{DualTimestamp, RateLimit, USEC_INFINITY, USEC_PER_SEC, Usec};
use sd_basic::unit_def::{
    FreezerState, JobMode, UnitActiveState, UnitDependency, UnitLoadState, UnitType,
};
use sd_basic::{Errno, Result};
use sd_event::SourceId;

use crate::arena::Idx;
use crate::automount::Automount;
use crate::cgroup::{CGroupContext, CGroupRuntime, FreezerAction};
use crate::dbus::{BusSlot, BusTrack};
use crate::device::Device;
use crate::emergency_action::EmergencyAction;
use crate::execute::{ExecCleanMask, ExecContext, ExecRuntime};
use crate::job::{JobIdx, JobResult, JobType};
use crate::kill::KillContext;
use crate::manager::{Manager, UnitDefaults};
use crate::mount::Mount;
use crate::path::Path;
use crate::scope::Scope;
use crate::service::Service;
use crate::slice::Slice;
use crate::socket::Socket;
use crate::swap::Swap;
use crate::target::Target;
use crate::timer::Timer;
use crate::unit_dependency_atom::{UnitDependencyAtom, unit_dependency_to_atom};
use sd_basic::fdset::FdSet;

mod activation_details;
mod bus_names;
mod deps;
mod freezer;
mod life;
mod load;
mod messages;
mod operations;
mod processes;
mod queues;
mod settings;
mod state;
#[cfg(test)]
mod tests;

pub use activation_details::*;
pub use bus_names::*;
pub use deps::*;
pub use freezer::*;
pub use life::*;
pub use load::*;
pub use messages::*;
pub use operations::*;
pub use processes::*;
pub use queues::*;
pub use settings::*;
pub use state::*;

pub type UnitIdx = Idx<Unit>;

string_table! {
    pub enum UnitMountDependencyType {
        Wants = "WantsMountsFor",
        Requires = "RequiresMountsFor",
    }
}

string_table! {
    pub enum CollectMode {
        Inactive = "inactive",
        InactiveOrFailed = "inactive-or-failed",
    }
}

string_table! {
    /// What happens after the kernel or systemd-oomd killed a process.
    pub enum OomPolicy {
        Continue = "continue",
        /// Stop the unit.
        Stop = "stop",
        /// Kill all that is left of the unit, and stop it.
        Kill = "kill",
    }
}

/// By severity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusType {
    Ephemeral,
    Normal,
    Notice,
    Emergency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillOperation {
    Terminate,
    TerminateAndLog,
    Restart,
    Kill,
    Watchdog,
}

bitflags! {
    /// Which configuration a dependency came from. When that is read again,
    /// exactly the dependencies made by it are dropped first.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UnitDependencyMask: u16 {
        /// The unit file, a drop-in, or a symlink in .wants/ or .requires/.
        const FILE = 1 << 0;
        /// Regardless of the configuration.
        const IMPLICIT = 1 << 1;
        /// DefaultDependencies=yes
        const DEFAULT = 1 << 2;
        const UDEV = 1 << 3;
        /// RequiresMountsFor= and the like.
        const PATH = 1 << 4;
        /// The unit file of a mount, to be replaced by `MOUNTINFO`.
        const MOUNT_FILE = 1 << 5;
        const MOUNTINFO = 1 << 6;
        const PROC_SWAP = 1 << 7;
        /// Slice=
        const SLICE_PROPERTY = 1 << 8;
    }
}

/// Both ends of a dependency can have made it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UnitDependencyInfo {
    pub origin_mask: UnitDependencyMask,
    pub destination_mask: UnitDependencyMask,
}

/// Why a unit was activated, for $TRIGGER_UNIT and the like.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivationDetails {
    pub trigger_unit_name: String,
    pub kind: ActivationDetailsKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivationDetailsKind {
    Path {
        trigger_path_filename: Option<String>,
    },
    Timer {
        last_trigger: DualTimestamp,
    },
}

impl ActivationDetails {
    pub fn trigger_unit_type(&self) -> UnitType {
        match self.kind {
            ActivationDetailsKind::Path { .. } => UnitType::Path,
            ActivationDetailsKind::Timer { .. } => UnitType::Timer,
        }
    }
}

/// The part of a unit that depends on its type.
pub enum UnitKind {
    Service(Box<Service>),
    Mount(Box<Mount>),
    Swap(Box<Swap>),
    Socket(Box<Socket>),
    Target(Box<Target>),
    Device(Box<Device>),
    Automount(Box<Automount>),
    Timer(Box<Timer>),
    Path(Box<Path>),
    Slice(Box<Slice>),
    Scope(Box<Scope>),
}

impl UnitKind {
    pub fn unit_type(&self) -> UnitType {
        match self {
            Self::Service(_) => UnitType::Service,
            Self::Mount(_) => UnitType::Mount,
            Self::Swap(_) => UnitType::Swap,
            Self::Socket(_) => UnitType::Socket,
            Self::Target(_) => UnitType::Target,
            Self::Device(_) => UnitType::Device,
            Self::Automount(_) => UnitType::Automount,
            Self::Timer(_) => UnitType::Timer,
            Self::Path(_) => UnitType::Path,
            Self::Slice(_) => UnitType::Slice,
            Self::Scope(_) => UnitType::Scope,
        }
    }
}

/// The fields through which a unit refers to another one, such that the
/// other one is kept, and replaced if it is merged into a third one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefField {
    /// `Socket::service`
    SocketService,
    /// `Service::accept_socket`
    ServiceAcceptSocket,
}

/// The unit file being written for a transient unit, `Unit::fragment_path`.
pub struct TransientFile {
    pub file: std::io::BufWriter<std::fs::File>,
}

/// Fields for the D-Bus and Varlink clients, and settings, all as in
/// systemd.unit(5) and org.freedesktop.systemd1(5).
pub struct Unit {
    pub load_state: UnitLoadState,
    /// Set together with `UnitLoadState::Merged`.
    pub merged_into: Option<UnitIdx>,

    /// The one name that is used for identification.
    pub id: String,
    pub instance: Option<String>,
    /// All other names.
    pub aliases: IndexSet<String>,

    /// Use [`Manager::unit_dependencies`] to act on them.
    pub dependencies: BTreeMap<UnitDependency, IndexMap<UnitIdx, UnitDependencyInfo>>,
    /// Changes with every change of the former.
    pub dependency_generation: u64,

    /// By path, as `dependencies`.
    pub mounts_for: [IndexMap<String, UnitDependencyInfo>; UnitMountDependencyType::COUNT],

    pub description: Option<String>,
    pub documentation: Vec<String>,

    /// For checking access to the unit, unlike `ExecContext::selinux_context`.
    pub access_selinux_context: Option<String>,

    pub fragment_path: Option<String>,
    /// Of the file the unit file was generated from.
    pub source_path: Option<String>,
    pub dropin_paths: Vec<String>,

    pub fragment_not_found_timestamp_hash: u64,
    pub fragment_mtime: Usec,
    pub source_mtime: Usec,
    pub dropin_mtime: Usec,

    pub transient_file: Option<TransientFile>,

    /// The D-Bus call to answer once the unit is frozen or thawed.
    pub pending_freezer_invocation: Option<sd_bus::Message>,
    pub freezer_state: FreezerState,

    pub job_timeout_action: EmergencyAction,
    pub job_timeout: Usec,
    pub job_running_timeout: Usec,
    pub job_timeout_reboot_arg: Option<String>,

    pub job: Option<JobIdx>,
    /// `JobType::Nop` can be installed besides the real job.
    pub nop_job: Option<JobIdx>,

    pub match_bus_slot: Option<BusSlot>,
    pub get_name_owner_slot: Option<BusSlot>,

    /// Clients that reference the unit.
    pub bus_track: Option<BusTrack>,
    pub varlink_unit_change: Option<crate::varlink::VarlinkLink>,
    pub deserialized_refs: Vec<String>,

    /// Who refers to this unit, see [`unit_ref_set`].
    pub refs_by_target: Vec<(UnitIdx, RefField)>,

    pub conditions: Vec<Condition>,
    pub asserts: Vec<Condition>,
    pub condition_timestamp: DualTimestamp,
    pub assert_timestamp: DualTimestamp,

    /// When the state of the unit type changed.
    pub state_change_timestamp: DualTimestamp,
    /// When the active state changed.
    pub inactive_exit_timestamp: DualTimestamp,
    pub active_enter_timestamp: DualTimestamp,
    pub active_exit_timestamp: DualTimestamp,
    pub inactive_enter_timestamp: DualTimestamp,

    /// The processes whose SIGCHLD matters to the unit.
    pub pids: Vec<PidRef>,
    /// The last event of [`Manager`]'s counters that the unit has seen, since
    /// it may be watching for it in several ways.
    pub sigchldgen: u32,
    pub notifygen: u32,

    pub gc_marker: u32,

    pub load_error: Option<Errno>,

    pub start_ratelimit: RateLimit,
    pub start_limit_action: EmergencyAction,

    /// Bits, by [`sd_basic::unit_def::UnitMarker`].
    pub markers: u32,

    pub success_action: EmergencyAction,
    pub failure_action: EmergencyAction,
    pub success_action_exit_status: Option<u8>,
    pub failure_action_exit_status: Option<u8>,
    pub reboot_arg: Option<String>,

    /// Against endless loops of StopWhenUnneeded=, BindsTo= and Upholds=.
    pub auto_start_stop_ratelimit: RateLimit,
    pub auto_start_stop_event_source: Option<SourceId>,

    /// The user and group that are kept as long as the unit runs.
    pub ref_uid: Option<u32>,
    pub ref_gid: Option<u32>,

    /// Cached, `None` if not known yet.
    pub unit_file_state: Option<UnitFileState>,
    pub unit_file_preset: Option<PresetAction>,

    pub on_success_job_mode: JobMode,
    pub on_failure_job_mode: JobMode,

    pub activation_details: Option<ActivationDetails>,

    pub collect_mode: CollectMode,

    /// Null while there is none.
    pub invocation_id: Id128,

    pub stop_when_unneeded: bool,
    pub default_dependencies: bool,
    pub survive_final_kill_signal: bool,
    pub refuse_manual_start: bool,
    pub refuse_manual_stop: bool,
    pub allow_isolate: bool,
    pub ignore_on_isolate: bool,

    pub condition_result: bool,
    pub assert_result: bool,

    pub transient: bool,
    /// Always active, like the root slice.
    pub perpetual: bool,
    /// Log at debug level, no matter what the maximum is.
    pub debug_invocation: bool,

    pub sent_dbus_new_signal: bool,
    pub job_running_timeout_set: bool,
    pub in_audit: bool,
    pub on_console: bool,
    pub start_limit_hit: bool,
    pub coldplugged: bool,
    /// Add a reference for the client that creates this transient unit.
    pub bus_track_add: bool,

    /// Which files of /run/systemd/units/ exist.
    pub exported_invocation_id: bool,
    pub exported_log_level_max: bool,
    pub exported_log_extra_fields: bool,
    pub exported_log_ratelimit_interval: bool,
    pub exported_log_ratelimit_burst: bool,

    /// Whether the last section written to `transient_file` is the one of the
    /// unit type, `None` before the first one.
    pub last_section_private: Option<bool>,

    // Upstream keeps these in the types that have them.
    pub exec_context: Option<Box<ExecContext>>,
    pub kill_context: Option<Box<KillContext>>,
    pub cgroup_context: Option<Box<CGroupContext>>,
    pub exec_runtime: Option<Box<ExecRuntime>>,
    pub cgroup_runtime: Option<Box<CGroupRuntime>>,

    pub kind: UnitKind,
}

macro_rules! kind_accessors {
    ($($get:ident $get_mut:ident $kind:ident)*) => {
        $(
            /// Panics if the unit is of another type.
            pub fn $get(&self) -> &$kind {
                match &self.kind {
                    UnitKind::$kind(x) => x,
                    _ => panic!(concat!("{} is not a ", stringify!($get)), self.id),
                }
            }

            /// Panics if the unit is of another type.
            pub fn $get_mut(&mut self) -> &mut $kind {
                match &mut self.kind {
                    UnitKind::$kind(x) => x,
                    _ => panic!(concat!("{} is not a ", stringify!($get)), self.id),
                }
            }
        )*
    };
}

impl Unit {
    /// `unit_new()`. The contexts are created with it if the type has them.
    pub fn new(kind: UnitKind, start_limit: RateLimit) -> Self {
        let unit_type = kind.unit_type();
        let has_exec = matches!(
            unit_type,
            UnitType::Service | UnitType::Socket | UnitType::Mount | UnitType::Swap
        );
        let has_cgroup = has_exec || matches!(unit_type, UnitType::Slice | UnitType::Scope);
        Self {
            load_state: UnitLoadState::Stub,
            merged_into: None,
            id: String::new(),
            instance: None,
            aliases: IndexSet::new(),
            dependencies: BTreeMap::new(),
            dependency_generation: 0,
            mounts_for: Default::default(),
            description: None,
            documentation: Vec::new(),
            access_selinux_context: None,
            fragment_path: None,
            source_path: None,
            dropin_paths: Vec::new(),
            fragment_not_found_timestamp_hash: 0,
            fragment_mtime: 0,
            source_mtime: 0,
            dropin_mtime: 0,
            transient_file: None,
            pending_freezer_invocation: None,
            freezer_state: FreezerState::Running,
            job_timeout_action: EmergencyAction::None,
            job_timeout: USEC_INFINITY,
            job_running_timeout: USEC_INFINITY,
            job_timeout_reboot_arg: None,
            job: None,
            nop_job: None,
            match_bus_slot: None,
            get_name_owner_slot: None,
            bus_track: None,
            varlink_unit_change: None,
            deserialized_refs: Vec::new(),
            refs_by_target: Vec::new(),
            conditions: Vec::new(),
            asserts: Vec::new(),
            condition_timestamp: DualTimestamp::NULL,
            assert_timestamp: DualTimestamp::NULL,
            state_change_timestamp: DualTimestamp::NULL,
            inactive_exit_timestamp: DualTimestamp::NULL,
            active_enter_timestamp: DualTimestamp::NULL,
            active_exit_timestamp: DualTimestamp::NULL,
            inactive_enter_timestamp: DualTimestamp::NULL,
            pids: Vec::new(),
            sigchldgen: 0,
            notifygen: 0,
            gc_marker: 0,
            load_error: None,
            start_ratelimit: start_limit,
            start_limit_action: EmergencyAction::None,
            markers: 0,
            success_action: EmergencyAction::None,
            failure_action: EmergencyAction::None,
            success_action_exit_status: None,
            failure_action_exit_status: None,
            reboot_arg: None,
            auto_start_stop_ratelimit: RateLimit::new(10 * USEC_PER_SEC, 16),
            auto_start_stop_event_source: None,
            ref_uid: None,
            ref_gid: None,
            unit_file_state: None,
            unit_file_preset: None,
            on_success_job_mode: JobMode::Fail,
            on_failure_job_mode: JobMode::Replace,
            activation_details: None,
            collect_mode: CollectMode::Inactive,
            invocation_id: Id128::NULL,
            stop_when_unneeded: false,
            default_dependencies: true,
            survive_final_kill_signal: false,
            refuse_manual_start: false,
            refuse_manual_stop: false,
            allow_isolate: false,
            ignore_on_isolate: false,
            condition_result: false,
            assert_result: false,
            transient: false,
            perpetual: false,
            debug_invocation: false,
            sent_dbus_new_signal: false,
            job_running_timeout_set: false,
            in_audit: false,
            on_console: false,
            start_limit_hit: false,
            coldplugged: false,
            bus_track_add: false,
            exported_invocation_id: false,
            exported_log_level_max: false,
            exported_log_extra_fields: false,
            exported_log_ratelimit_interval: false,
            exported_log_ratelimit_burst: false,
            last_section_private: None,
            exec_context: has_exec.then(Default::default),
            kill_context: (has_exec || unit_type == UnitType::Scope).then(Default::default),
            cgroup_context: has_cgroup.then(Default::default),
            exec_runtime: None,
            cgroup_runtime: None,
            kind,
        }
    }

    pub fn unit_type(&self) -> UnitType {
        self.kind.unit_type()
    }

    kind_accessors! {
        service service_mut Service
        mount mount_mut Mount
        swap swap_mut Swap
        socket socket_mut Socket
        target target_mut Target
        device device_mut Device
        automount automount_mut Automount
        timer timer_mut Timer
        path path_mut Path
        slice slice_mut Slice
        scope scope_mut Scope
    }

    /// # Panics
    ///
    /// If units of this type have none.
    #[expect(clippy::expect_used, reason = "asked only of types that have one")]
    pub fn exec(&self) -> &ExecContext {
        self.exec_context
            .as_deref()
            .expect("unit type without ExecContext")
    }

    /// # Panics
    ///
    /// If units of this type have none.
    #[expect(clippy::expect_used, reason = "asked only of types that have one")]
    pub fn exec_mut(&mut self) -> &mut ExecContext {
        self.exec_context
            .as_deref_mut()
            .expect("unit type without ExecContext")
    }

    /// # Panics
    ///
    /// If units of this type have none.
    #[expect(clippy::expect_used, reason = "asked only of types that have one")]
    pub fn kill(&self) -> &KillContext {
        self.kill_context
            .as_deref()
            .expect("unit type without KillContext")
    }

    /// # Panics
    ///
    /// If units of this type have none.
    #[expect(clippy::expect_used, reason = "asked only of types that have one")]
    pub fn kill_mut(&mut self) -> &mut KillContext {
        self.kill_context
            .as_deref_mut()
            .expect("unit type without KillContext")
    }

    /// # Panics
    ///
    /// If units of this type have none.
    #[expect(clippy::expect_used, reason = "asked only of types that have one")]
    pub fn cgroup(&self) -> &CGroupContext {
        self.cgroup_context
            .as_deref()
            .expect("unit type without CGroupContext")
    }

    /// # Panics
    ///
    /// If units of this type have none.
    #[expect(clippy::expect_used, reason = "asked only of types that have one")]
    pub fn cgroup_mut(&mut self) -> &mut CGroupContext {
        self.cgroup_context
            .as_deref_mut()
            .expect("unit type without CGroupContext")
    }

    pub fn has_name(&self, name: &str) -> bool {
        self.id == name || self.aliases.contains(name)
    }

    /// The other ends of all dependencies with one of the atoms, in the order
    /// in which they were added per type. A snapshot, so it can be iterated
    /// over while dependencies change.
    pub fn dependencies_with(&self, atom: UnitDependencyAtom) -> Vec<UnitIdx> {
        self.dependencies
            .iter()
            .filter(|(d, _)| unit_dependency_to_atom(**d).intersects(atom))
            .flat_map(|(_, others)| others.keys().copied())
            .collect()
    }

    pub fn has_dependency(&self, atom: UnitDependencyAtom, other: UnitIdx) -> bool {
        self.dependencies.iter().any(|(d, others)| {
            unit_dependency_to_atom(*d).intersects(atom) && others.contains_key(&other)
        })
    }

    /// `unit_has_dependency()` without a particular unit to look for.
    pub fn first_dependency(&self, atom: UnitDependencyAtom) -> Option<UnitIdx> {
        self.dependencies
            .iter()
            .filter(|(d, _)| unit_dependency_to_atom(**d).intersects(atom))
            .find_map(|(_, others)| others.keys().next().copied())
    }

    /// `UNIT_TRIGGER()`: what this path, socket, timer or automount activates.
    pub fn trigger(&self) -> Option<UnitIdx> {
        self.first_dependency(UnitDependencyAtom::TRIGGERS)
    }

    /// `UNIT_GET_SLICE()`
    pub fn slice_idx(&self) -> Option<UnitIdx> {
        self.first_dependency(UnitDependencyAtom::IN_SLICE)
    }
}

impl Manager {
    /// `m[u]`, along with the defaults for its settings.
    #[expect(clippy::expect_used, reason = "m[u] panics for a freed unit as well")]
    fn unit_and_defaults(&mut self, u: UnitIdx) -> (&mut Unit, &UnitDefaults) {
        let unit = self.unit_arena.get_mut(u).expect("access to a freed unit");
        (unit, &self.defaults)
    }
}

/// Overrides of the generic messages about jobs. `{}` stands for the unit.
#[derive(Clone, Copy)]
#[allow(clippy::type_complexity)]
pub struct UnitStatusMessageFormats {
    pub starting: Option<&'static str>,
    pub stopping: Option<&'static str>,
    pub finished_start_job: &'static [(JobResult, &'static str)],
    pub finished_stop_job: &'static [(JobResult, &'static str)],
    /// Asked first, for a format that depends on the state of the unit.
    pub finished_job: Option<fn(&Manager, UnitIdx, JobType, JobResult) -> Option<&'static str>>,
}

impl UnitStatusMessageFormats {
    pub const DEFAULT: Self = Self {
        starting: None,
        stopping: None,
        finished_start_job: &[],
        finished_stop_job: &[],
        finished_job: None,
    };
}

/// `ENTRY_FIELD_COUNT_MAX` of the journal, minus some for the fields that messages have anyway.
pub const LOG_EXTRA_FIELDS_MAX: usize = 1024 - 10;

bitflags! {
    /// For writing drop-ins and transient unit files.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UnitWriteFlags: u32 {
        /// Below /run.
        const RUNTIME = 1 << 0;
        /// Below /etc.
        const PERSISTENT = 1 << 1;
        /// In the section of the unit type instead of [Unit].
        const PRIVATE = 1 << 2;
        const ESCAPE_SPECIFIERS = 1 << 3;
        /// The syntax of ExecStart=, including variables.
        const ESCAPE_EXEC_SYNTAX_ENV = 1 << 4;
        /// The syntax of ExecStart=:, which does not expand variables.
        const ESCAPE_EXEC_SYNTAX = 1 << 5;
        const ESCAPE_C = 1 << 6;
    }
}

impl UnitWriteFlags {
    /// Whether this only is a check of the value.
    pub fn is_noop(self) -> bool {
        !self.intersects(Self::RUNTIME | Self::PERSISTENT)
    }
}

/// The credentials of a process that sent a message, as in SCM_CREDENTIALS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ucred {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

type Op<R> = fn(&mut Manager, UnitIdx) -> R;

/// The implementation of a unit type. What is `None` is not supported by the
/// type, or has nothing to do.
#[derive(Clone, Copy)]
#[allow(clippy::type_complexity)]
pub struct UnitVTable {
    /// The section with the settings of the type, e.g. `Service`.
    pub private_section: Option<&'static str>,
    /// All sections the type understands.
    pub sections: &'static [&'static str],

    /// The type-specific part with its initial values.
    pub new_kind: fn() -> UnitKind,
    /// Sets what depends on the manager, or is not part of the former.
    pub init: Option<fn(&mut Manager, UnitIdx)>,
    pub done: Option<fn(&mut Manager, UnitIdx)>,

    /// Leaves the load state at `Stub` if there is no configuration.
    pub load: fn(&mut Manager, UnitIdx) -> Result,

    /// Puts the deserialized state into effect, exactly as it was before.
    pub coldplug: Option<Op<Result>>,
    /// Catches up with what happened during a reload, after `coldplug` ran for
    /// all units and the manager is not reloading anymore.
    pub catchup: Option<Op<()>>,

    pub dump: Option<fn(&mut Manager, UnitIdx, &mut String, &str)>,

    /// Returns true if something was initiated, like the following ones.
    pub start: Option<Op<Result<bool>>>,
    pub stop: Option<Op<Result<bool>>>,
    pub reload: Option<Op<Result<bool>>>,

    pub clean: Option<fn(&mut Manager, UnitIdx, ExecCleanMask) -> Result>,
    pub can_clean: Option<Op<Result<ExecCleanMask>>>,

    /// Returns true if `unit_freezer_complete()` will be called later.
    pub freezer_action: Option<fn(&mut Manager, UnitIdx, FreezerAction) -> Result<bool>>,

    pub can_freeze: Option<fn(&Manager, UnitIdx) -> bool>,

    pub can_reload: Option<Op<bool>>,

    pub live_mount: Option<
        fn(
            &mut Manager,
            UnitIdx,
            &crate::unit::LiveMount,
        ) -> std::result::Result<(), sd_bus::Error>,
    >,
    pub can_live_mount: Option<fn(&mut Manager, UnitIdx) -> std::result::Result<(), sd_bus::Error>>,

    pub serialize: Option<fn(&mut Manager, UnitIdx, &mut String, &mut FdSet) -> Result>,
    pub deserialize_item: Option<fn(&mut Manager, UnitIdx, &str, &str, &mut FdSet) -> Result>,
    /// Claims descriptors that were passed to the manager.
    pub distribute_fds: Option<fn(&mut Manager, UnitIdx, &mut FdSet)>,
    pub attach_external_fd_to_fdstore:
        Option<fn(&mut Manager, UnitIdx, std::os::fd::OwnedFd, &str, u64) -> Result>,

    /// The state in terms the job engine understands.
    pub active_state: fn(&Manager, UnitIdx) -> UnitActiveState,
    pub sub_state_to_string: fn(&Manager, UnitIdx) -> &'static str,

    /// Whether the unit restarts by itself, for which `None` stands for
    /// `unit_will_restart_default()`.
    pub will_restart: Option<fn(&Manager, UnitIdx) -> bool>,

    pub may_gc: Option<Op<bool>>,
    /// True if somebody else controls the unit, e.g. a mount made outside.
    pub is_extrinsic: Option<fn(&Manager, UnitIdx) -> bool>,
    /// Called when the unit is not running and has no job.
    pub release_resources: Option<Op<()>>,

    /// A process of the unit died: PID, `CLD_*` code, status.
    pub sigchld_event: Option<fn(&mut Manager, UnitIdx, i32, i32, i32)>,
    pub reset_failed: Option<Op<()>>,

    pub notify_cgroup_empty: Option<Op<()>>,
    /// The argument is true if systemd-oomd did it.
    pub notify_cgroup_oom: Option<fn(&mut Manager, UnitIdx, bool)>,
    /// sd_notify(): sender, credentials, assignments, descriptors.
    pub notify_message: Option<fn(&mut Manager, UnitIdx, &PidRef, &Ucred, &[String], &mut FdSet)>,
    pub notify_handoff_timestamp: Option<fn(&mut Manager, UnitIdx, &Ucred, &DualTimestamp)>,
    /// The executor forked: parent, child.
    pub notify_pidref: Option<fn(&mut Manager, UnitIdx, &PidRef, &PidRef)>,

    /// A name passed to `unit_watch_bus_name()` has a new owner. The last
    /// argument is false for the initial query.
    pub bus_name_owner_change: Option<fn(&mut Manager, UnitIdx, Option<&str>, bool)>,

    /// Sets one property of a transient unit. Returns false if there is none
    /// of this name.
    pub bus_set_property: Option<
        fn(
            &mut Manager,
            UnitIdx,
            &str,
            &sd_bus::Message,
            UnitWriteFlags,
        ) -> std::result::Result<bool, sd_bus::Error>,
    >,
    pub bus_commit_properties: Option<Op<Result>>,

    /// The unit whose state this one follows, e.g. for device symlinks.
    pub following: Option<fn(&Manager, UnitIdx) -> Option<UnitIdx>>,
    pub following_set: Option<fn(&Manager, UnitIdx) -> Vec<UnitIdx>>,

    /// A unit this one triggers changed its state or job.
    pub trigger_notify: Option<fn(&mut Manager, UnitIdx, UnitIdx)>,
    /// Some other unit stopped. Returns true once this one can go on.
    pub stop_notify: Option<Op<bool>>,

    /// CLOCK_REALTIME jumped.
    pub time_change: Option<Op<()>>,
    pub timezone_change: Option<Op<()>>,

    /// When the current state times out.
    pub get_timeout: Option<fn(&Manager, UnitIdx) -> Result<Usec>>,
    pub get_timeout_start_usec: Option<fn(&Manager, UnitIdx) -> Usec>,

    /// The second value is true if the process is not our child.
    pub main_pid: Option<fn(&Manager, UnitIdx) -> Option<(&PidRef, bool)>>,
    pub control_pid: Option<fn(&Manager, UnitIdx) -> Option<&PidRef>>,

    pub needs_console: Option<fn(&Manager, UnitIdx) -> bool>,
    /// For FailureAction=exit and SuccessAction=exit.
    pub exit_status: Option<fn(&Manager, UnitIdx) -> Result<u8>>,
    pub status_text: Option<fn(&Manager, UnitIdx) -> Option<&str>>,

    /// Creates the units that always exist, before anything is loaded.
    pub enumerate_perpetual: Option<fn(&mut Manager)>,
    /// Creates units for what exists in the system. Their state is set by
    /// `catchup` only.
    pub enumerate: Option<fn(&mut Manager)>,
    pub shutdown: Option<fn(&mut Manager)>,
    /// `None` if units of the type work everywhere.
    pub supported: Option<fn() -> bool>,

    /// Checks the state and limits before anything else is done about a start.
    /// Returns false if the unit is starting already.
    pub test_startable: Option<Op<Result<bool>>>,
    /// Whether no unit of the type may be started right now.
    pub subsystem_ratelimited: Option<fn(&Manager) -> bool>,

    pub status_message_formats: UnitStatusMessageFormats,

    pub can_transient: bool,
    pub can_delegate: bool,
    /// Whether there can be `Triggers` dependencies.
    pub can_trigger: bool,
    /// Whether there can be `OnFailure` dependencies.
    pub can_fail: bool,
    /// Can be started only once.
    pub once_only: bool,
    pub exclude_from_switch_root_serialization: bool,
    /// Drop queued jobs that nothing waits for.
    pub gc_jobs: bool,
    pub can_set_managed_oom: bool,
    pub notify_plymouth: bool,
    pub notify_supervisor: bool,
    /// Keep a unit that became an alias of another one but still runs.
    pub track_orphaned: bool,

    /// 0 for none.
    pub audit_start_message_type: i32,
    pub audit_stop_message_type: i32,
}

impl UnitVTable {
    /// Everything optional left out, for `..UnitVTable::base(...)`.
    pub const fn base(
        sections: &'static [&'static str],
        new_kind: fn() -> UnitKind,
        load: fn(&mut Manager, UnitIdx) -> Result,
        active_state: fn(&Manager, UnitIdx) -> UnitActiveState,
        sub_state_to_string: fn(&Manager, UnitIdx) -> &'static str,
    ) -> Self {
        Self {
            private_section: None,
            sections,
            new_kind,
            init: None,
            done: None,
            load,
            coldplug: None,
            catchup: None,
            dump: None,
            start: None,
            stop: None,
            reload: None,
            clean: None,
            can_clean: None,
            freezer_action: None,
            can_freeze: None,
            can_reload: None,
            live_mount: None,
            can_live_mount: None,
            serialize: None,
            deserialize_item: None,
            distribute_fds: None,
            attach_external_fd_to_fdstore: None,
            active_state,
            sub_state_to_string,
            will_restart: None,
            may_gc: None,
            is_extrinsic: None,
            release_resources: None,
            sigchld_event: None,
            reset_failed: None,
            notify_cgroup_empty: None,
            notify_cgroup_oom: None,
            notify_message: None,
            notify_handoff_timestamp: None,
            notify_pidref: None,
            bus_name_owner_change: None,
            bus_set_property: None,
            bus_commit_properties: None,
            following: None,
            following_set: None,
            trigger_notify: None,
            stop_notify: None,
            time_change: None,
            timezone_change: None,
            get_timeout: None,
            get_timeout_start_usec: None,
            main_pid: None,
            control_pid: None,
            needs_console: None,
            exit_status: None,
            status_text: None,
            enumerate_perpetual: None,
            enumerate: None,
            shutdown: None,
            supported: None,
            test_startable: None,
            subsystem_ratelimited: None,
            status_message_formats: UnitStatusMessageFormats::DEFAULT,
            can_transient: false,
            can_delegate: false,
            can_trigger: false,
            can_fail: false,
            once_only: false,
            exclude_from_switch_root_serialization: false,
            gc_jobs: false,
            can_set_managed_oom: false,
            notify_plymouth: false,
            notify_supervisor: false,
            track_orphaned: false,
            audit_start_message_type: 0,
            audit_stop_message_type: 0,
        }
    }
}

/// A mount to be made inside of a running service.
pub struct LiveMount<'a> {
    pub source: &'a str,
    pub destination: &'a str,
    pub message: &'a sd_bus::Message,
    pub read_only: bool,
    pub make_file_or_directory: bool,
    pub is_image: bool,
    pub options: Option<&'a sd_basic::mount_options::MountOptions>,
}

pub fn unit_vtable(m: &Manager, u: UnitIdx) -> &'static UnitVTable {
    unit_type_vtable(m[u].unit_type())
}

pub fn unit_type_vtable(t: UnitType) -> &'static UnitVTable {
    match t {
        UnitType::Service => &crate::service::SERVICE_VTABLE,
        UnitType::Mount => &crate::mount::MOUNT_VTABLE,
        UnitType::Swap => &crate::swap::SWAP_VTABLE,
        UnitType::Socket => &crate::socket::SOCKET_VTABLE,
        UnitType::Target => &crate::target::TARGET_VTABLE,
        UnitType::Device => &crate::device::DEVICE_VTABLE,
        UnitType::Automount => &crate::automount::AUTOMOUNT_VTABLE,
        UnitType::Timer => &crate::timer::TIMER_VTABLE,
        UnitType::Path => &crate::path::PATH_VTABLE,
        UnitType::Slice => &crate::slice::SLICE_VTABLE,
        UnitType::Scope => &crate::scope::SCOPE_VTABLE,
    }
}
