//! `src/basic/unit-def.c`: the vocabulary of units, shared by PID 1 and its
//! clients. Variants are in upstream's order, which D-Bus sorting relies on.

use crate::bus_label::{bus_label_escape, bus_label_unescape};
use crate::glyph_util::Glyph;
use crate::{Errno, Result};

string_table! {
    pub enum UnitType {
        Service = "service",
        Mount = "mount",
        Swap = "swap",
        Socket = "socket",
        Target = "target",
        Device = "device",
        Automount = "automount",
        Timer = "timer",
        Path = "path",
        Slice = "slice",
        Scope = "scope",
    }
}

impl UnitType {
    /// E.g. `Service`, the last component of the D-Bus interface.
    pub const fn capitalized(self) -> &'static str {
        match self {
            Self::Service => "Service",
            Self::Mount => "Mount",
            Self::Swap => "Swap",
            Self::Socket => "Socket",
            Self::Target => "Target",
            Self::Device => "Device",
            Self::Automount => "Automount",
            Self::Timer => "Timer",
            Self::Path => "Path",
            Self::Slice => "Slice",
            Self::Scope => "Scope",
        }
    }

    pub const fn dbus_interface(self) -> &'static str {
        match self {
            Self::Service => "org.freedesktop.systemd1.Service",
            Self::Mount => "org.freedesktop.systemd1.Mount",
            Self::Swap => "org.freedesktop.systemd1.Swap",
            Self::Socket => "org.freedesktop.systemd1.Socket",
            Self::Target => "org.freedesktop.systemd1.Target",
            Self::Device => "org.freedesktop.systemd1.Device",
            Self::Automount => "org.freedesktop.systemd1.Automount",
            Self::Timer => "org.freedesktop.systemd1.Timer",
            Self::Path => "org.freedesktop.systemd1.Path",
            Self::Slice => "org.freedesktop.systemd1.Slice",
            Self::Scope => "org.freedesktop.systemd1.Scope",
        }
    }
}

const UNIT_DBUS_PATH_PREFIX: &str = "/org/freedesktop/systemd1/unit/";

pub fn unit_dbus_path_from_name(name: &str) -> String {
    format!("{UNIT_DBUS_PATH_PREFIX}{}", bus_label_escape(name))
}

pub fn unit_name_from_dbus_path(path: &str) -> Result<String> {
    path.strip_prefix(UNIT_DBUS_PATH_PREFIX)
        .map(bus_label_unescape)
        .ok_or(Errno::EINVAL)
}

string_table! {
    pub enum UnitLoadState {
        Stub = "stub",
        Loaded = "loaded",
        NotFound = "not-found",
        /// Some parameter of the unit file is invalid.
        BadSetting = "bad-setting",
        Error = "error",
        Merged = "merged",
        Masked = "masked",
    }
}

impl UnitLoadState {
    /// Upstream's `UNIT_IS_LOAD_COMPLETE()`.
    pub fn is_complete(self) -> bool {
        !matches!(self, Self::Stub | Self::Merged)
    }

    /// Upstream's `UNIT_IS_LOAD_ERROR()`.
    pub fn is_error(self) -> bool {
        matches!(self, Self::NotFound | Self::BadSetting | Self::Error)
    }
}

string_table! {
    pub enum UnitActiveState {
        Active = "active",
        Reloading = "reloading",
        Inactive = "inactive",
        Failed = "failed",
        Activating = "activating",
        Deactivating = "deactivating",
        Maintenance = "maintenance",
        Refreshing = "refreshing",
    }
}

impl UnitActiveState {
    pub fn is_active_or_reloading(self) -> bool {
        matches!(self, Self::Active | Self::Reloading | Self::Refreshing)
    }

    pub fn is_active_or_activating(self) -> bool {
        matches!(
            self,
            Self::Active | Self::Activating | Self::Reloading | Self::Refreshing
        )
    }

    pub fn is_inactive_or_deactivating(self) -> bool {
        matches!(self, Self::Inactive | Self::Failed | Self::Deactivating)
    }

    pub fn is_inactive_or_failed(self) -> bool {
        matches!(self, Self::Inactive | Self::Failed)
    }
}

pub fn unit_active_state_to_glyph(state: UnitActiveState) -> Glyph {
    match state {
        UnitActiveState::Active | UnitActiveState::Activating | UnitActiveState::Deactivating => {
            Glyph::BlackCircle
        }
        UnitActiveState::Reloading | UnitActiveState::Refreshing => Glyph::CircleArrow,
        UnitActiveState::Inactive | UnitActiveState::Maintenance => Glyph::WhiteCircle,
        UnitActiveState::Failed => Glyph::MultiplicationSign,
    }
}

string_table! {
    pub enum FreezerState {
        Running = "running",
        Freezing = "freezing",
        Frozen = "frozen",
        FreezingByParent = "freezing-by-parent",
        FrozenByParent = "frozen-by-parent",
        Thawing = "thawing",
    }
}

impl FreezerState {
    /// Where a transition in progress ends.
    pub fn finish(self) -> Self {
        match self {
            Self::Freezing => Self::Frozen,
            Self::FreezingByParent => Self::FrozenByParent,
            Self::Thawing => Self::Running,
            s => s,
        }
    }

    /// Like [`Self::finish`], no matter who asked for it.
    pub fn objective(self) -> Self {
        match self.finish() {
            Self::FrozenByParent => Self::Frozen,
            s => s,
        }
    }
}

string_table! {
    pub enum UnitMarker {
        NeedsReload = "needs-reload",
        NeedsRestart = "needs-restart",
        NeedsStop = "needs-stop",
        NeedsStart = "needs-start",
    }
}

string_table! {
    pub enum AutomountState {
        Dead = "dead",
        Waiting = "waiting",
        Running = "running",
        Failed = "failed",
    }
}

string_table! {
    pub enum DeviceState {
        Dead = "dead",
        /// Mounted or swapped on, but not (yet) announced by udev.
        Tentative = "tentative",
        Plugged = "plugged",
    }
}

string_table! {
    pub enum MountState {
        Dead = "dead",
        /// /usr/bin/mount is running, but the mount is not done yet.
        Mounting = "mounting",
        /// /usr/bin/mount is running, and the mount is done.
        MountingDone = "mounting-done",
        Mounted = "mounted",
        Remounting = "remounting",
        Unmounting = "unmounting",
        RemountingSigterm = "remounting-sigterm",
        RemountingSigkill = "remounting-sigkill",
        UnmountingSigterm = "unmounting-sigterm",
        UnmountingSigkill = "unmounting-sigkill",
        Failed = "failed",
        Cleaning = "cleaning",
    }
}

string_table! {
    pub enum PathState {
        Dead = "dead",
        Waiting = "waiting",
        Running = "running",
        Failed = "failed",
    }
}

string_table! {
    pub enum ScopeState {
        Dead = "dead",
        StartChown = "start-chown",
        Running = "running",
        Abandoned = "abandoned",
        StopSigterm = "stop-sigterm",
        StopSigkill = "stop-sigkill",
        Failed = "failed",
    }
}

string_table! {
    pub enum ServiceState {
        Dead = "dead",
        Condition = "condition",
        StartPre = "start-pre",
        Start = "start",
        StartPost = "start-post",
        Running = "running",
        RunningRevalidating = "running-revalidating",
        /// Nothing is running anymore, but RemainAfterExit= is set.
        Exited = "exited",
        RefreshExtensions = "refresh-extensions",
        RefreshCredentials = "refresh-credentials",
        Reload = "reload",
        ReloadSignal = "reload-signal",
        ReloadNotify = "reload-notify",
        ReloadPost = "reload-post",
        Mounting = "mounting",
        Stop = "stop",
        StopWatchdog = "stop-watchdog",
        StopSigterm = "stop-sigterm",
        StopSigkill = "stop-sigkill",
        StopPost = "stop-post",
        FinalWatchdog = "final-watchdog",
        FinalSigterm = "final-sigterm",
        FinalSigkill = "final-sigkill",
        Failed = "failed",
        DeadBeforeAutoRestart = "dead-before-auto-restart",
        FailedBeforeAutoRestart = "failed-before-auto-restart",
        DeadResourcesPinned = "dead-resources-pinned",
        AutoRestart = "auto-restart",
        AutoRestartQueued = "auto-restart-queued",
        Cleaning = "cleaning",
    }
}

string_table! {
    pub enum SliceState {
        Dead = "dead",
        Active = "active",
    }
}

string_table! {
    pub enum SocketState {
        Dead = "dead",
        StartPre = "start-pre",
        StartOpen = "start-open",
        StartChown = "start-chown",
        StartPost = "start-post",
        Listening = "listening",
        Deferred = "deferred",
        Running = "running",
        StopPre = "stop-pre",
        StopPreSigterm = "stop-pre-sigterm",
        StopPreSigkill = "stop-pre-sigkill",
        StopPost = "stop-post",
        FinalSigterm = "final-sigterm",
        FinalSigkill = "final-sigkill",
        Failed = "failed",
        Cleaning = "cleaning",
    }
}

string_table! {
    pub enum SwapState {
        Dead = "dead",
        /// /usr/sbin/swapon is running, but the swap is not yet in use.
        Activating = "activating",
        /// /usr/sbin/swapon is running, and the swap is in use.
        ActivatingDone = "activating-done",
        Active = "active",
        Deactivating = "deactivating",
        DeactivatingSigterm = "deactivating-sigterm",
        DeactivatingSigkill = "deactivating-sigkill",
        Failed = "failed",
        Cleaning = "cleaning",
    }
}

string_table! {
    pub enum TargetState {
        Dead = "dead",
        Active = "active",
    }
}

string_table! {
    pub enum TimerState {
        Dead = "dead",
        Waiting = "waiting",
        Running = "running",
        Elapsed = "elapsed",
        Failed = "failed",
    }
}

string_table! {
    pub enum UnitDependency {
        // Positive
        Requires = "Requires",
        Requisite = "Requisite",
        Wants = "Wants",
        BindsTo = "BindsTo",
        PartOf = "PartOf",
        Upholds = "Upholds",
        // Their inverses
        RequiredBy = "RequiredBy",
        RequisiteOf = "RequisiteOf",
        WantedBy = "WantedBy",
        BoundBy = "BoundBy",
        ConsistsOf = "ConsistsOf",
        UpheldBy = "UpheldBy",
        // Negative
        Conflicts = "Conflicts",
        ConflictedBy = "ConflictedBy",
        // Order
        Before = "Before",
        After = "After",
        // On success and failure
        OnSuccess = "OnSuccess",
        OnSuccessOf = "OnSuccessOf",
        OnFailure = "OnFailure",
        OnFailureOf = "OnFailureOf",
        // Triggers
        Triggers = "Triggers",
        TriggeredBy = "TriggeredBy",
        // Propagation
        PropagatesReloadTo = "PropagatesReloadTo",
        ReloadPropagatedFrom = "ReloadPropagatedFrom",
        PropagatesStopTo = "PropagatesStopTo",
        StopPropagatedFrom = "StopPropagatedFrom",
        JoinsNamespaceOf = "JoinsNamespaceOf",
        /// Keeps the other unit from being garbage collected, nothing else.
        References = "References",
        ReferencedBy = "ReferencedBy",
        InSlice = "InSlice",
        SliceOf = "SliceOf",
    }
}

string_table! {
    pub enum NotifyAccess {
        None = "none",
        All = "all",
        Main = "main",
        Exec = "exec",
    }
}

string_table! {
    pub enum JobMode {
        /// Fail if a conflicting job is queued already.
        Fail = "fail",
        /// Fail if any conflicting unit is active or activating.
        Lenient = "lenient",
        /// Replace a job that is queued already.
        Replace = "replace",
        /// Like `Replace`, and make the new jobs irreversible.
        ReplaceIrreversibly = "replace-irreversibly",
        /// Start this unit and stop all others.
        Isolate = "isolate",
        /// Drop all other jobs.
        Flush = "flush",
        /// Ignore both requirement and ordering dependencies.
        IgnoreDependencies = "ignore-dependencies",
        IgnoreRequirements = "ignore-requirements",
        /// Add the units that trigger the unit to be stopped.
        Triggering = "triggering",
        /// A start job for the unit restarts its dependents.
        RestartDependencies = "restart-dependencies",
    }
}

string_table! {
    /// The text is the setting the directory is configured with.
    pub enum ExecDirectoryType {
        Runtime = "RuntimeDirectory",
        State = "StateDirectory",
        Cache = "CacheDirectory",
        Logs = "LogsDirectory",
        Configuration = "ConfigurationDirectory",
    }
}

impl ExecDirectoryType {
    /// The D-Bus property with the symlinks and flags of these directories.
    pub const fn symlink_property(self) -> &'static str {
        match self {
            Self::Runtime => "RuntimeDirectorySymlink",
            Self::State => "StateDirectorySymlink",
            Self::Cache => "CacheDirectorySymlink",
            Self::Logs => "LogsDirectorySymlink",
            Self::Configuration => "ConfigurationDirectorySymlink",
        }
    }
}
