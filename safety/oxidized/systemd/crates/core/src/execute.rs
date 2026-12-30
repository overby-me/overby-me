//! `src/core/execute.c`: what a unit wants its processes to run like, and
//! handing that to the executor.

use std::fmt::Write as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::rc::{Rc, Weak};

use bitflags::bitflags;
use indexmap::{IndexMap, IndexSet};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::af_list::af_to_name;
use sd_basic::async_util::asynchronous_rm_rf;
use sd_basic::capability_util::{
    CAP_MASK_UNSET, capability_ambient_set_apply, capability_set_to_string,
};
use sd_basic::cgroup_util::{cg_attach, cg_create};
use sd_basic::coredump_util::COREDUMP_FILTER_MASK_DEFAULT;
use sd_basic::cpu_set_util::{CpuSet, cpu_set_to_range_string};
use sd_basic::creds_util::credential_name_valid;
use sd_basic::env_file::load_env_file;
use sd_basic::env_util::{
    ENVIRONMENT_ASSIGNMENTS_MAX, strv_env_clean_with_callback, strv_env_get, strv_env_is_valid,
    strv_env_merge,
};
use sd_basic::errno::{errno_is_device_absent, errno_is_privilege};
use sd_basic::escape::{ShellEscapeFlags, cescape, quote_command_line};
use sd_basic::fd_util::{AT_FDCWD, borrow_fd, fd_cloexec, format_proc_fd_path, safe_close};
use sd_basic::fdset::FdSet;
use sd_basic::fileio::read_one_line_file;
use sd_basic::fs_util::fchmod_and_chown;
use sd_basic::glob_util::safe_glob;
use sd_basic::hexdecoct::{base64mem, hexmem};
use sd_basic::id128::Id128;
use sd_basic::image_policy::ImagePolicy;
use sd_basic::io_util::loop_write;
use sd_basic::ioprio_util::{
    ioprio_class_to_string_alloc, ioprio_normalize, ioprio_prio_class, ioprio_prio_data,
};
use sd_basic::log::{
    LOG_DEBUG, LOG_ERR, LOG_WARNING, LogContext, log_enabled, log_get_max_level,
    log_max_levels_to_string, log_pri, log_set_max_level,
};
use sd_basic::mkdir::mkdir_p;
use sd_basic::mount_options::{MountOptions, mount_options_to_string};
use sd_basic::namespace_util::{NamespaceType, namespace_type_supported};
use sd_basic::nsflags::{NAMESPACE_FLAGS_ALL, namespace_flags_to_string};
use sd_basic::numa_util::{NumaPolicy, numa_policy_get_type};
use sd_basic::open_file::{OpenFile, OpenFileFlags};
use sd_basic::osc_context::{osc_context_close, osc_context_id_from_invocation_id};
use sd_basic::parse_util::safe_atoux64;
use sd_basic::path_util::{
    empty_or_root, empty_to_root, path_compare, path_equal, path_is_absolute, path_join,
    path_startswith, prefixed_path_strv_contains, skip_dev_prefix,
};
use sd_basic::pidref::PidRef;
use sd_basic::process_util::{
    get_oom_score_adjust, personality_to_string, posix_spawn_wrapper, prctl_safe,
    sched_policy_to_string_alloc, sigchld_code_to_string,
};
use sd_basic::rlimit_util::rlimit_to_string;
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::seccomp_util::{seccomp_arch_to_string, seccomp_errno_or_action_to_string};
use sd_basic::securebits_util::secure_bits_to_string;
use sd_basic::serialize::{deserialize_fd, finish_serialization_fd, open_serialization_fd};
use sd_basic::socket_util::socketpair;
use sd_basic::specifier::specifier_escape;
use sd_basic::string_util::{strna, strnull, yes_no};
use sd_basic::syscall_list::{SCMP_ARCH_NATIVE, seccomp_syscall_resolve_num_arch};
use sd_basic::syslog_util::{log_facility_unshifted_to_string_alloc, log_level_to_string_alloc};
use sd_basic::terminal_util::{
    TTY_MODE, TerminalResetFlags, isatty_safe, lock_dev_console, open_terminal,
    proc_cmdline_tty_size, resolve_dev_console, terminal_get_size, terminal_reset_defensive,
    terminal_set_size_fd, terminal_vhangup_fd, tty_is_vc, vt_disallocate,
};
use sd_basic::time::{
    DualTimestamp, NSEC_INFINITY, Nsec, RateLimit, TimestampStyle, USEC_INFINITY, USEC_PER_SEC,
    Usec, format_timespan, format_timestamp_style,
};
use sd_basic::tmpfile_util::tempfn_random_child;
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::utmp_wtmp::utmp_put_dead_process;
use sd_basic::vpick::path_uses_vpick;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_full_errno, log_warning, log_warning_errno,
    string_table,
};

use crate::cgroup::CGroupContext;
use crate::dynamic_user::{DynamicCreds, dynamic_creds_destroy, dynamic_creds_unref};
use crate::exec_credential::{
    ExecImportCredential, ExecLoadCredential, ExecSetCredential, exec_context_put_set_credential,
};
use crate::execute_serialize::exec_serialize_invocation;
use crate::log_unit::{unit_get_log_level_max, unit_invocation_log_field, unit_log_field};
use crate::manager::{Manager, manager_get_executor_log_target};
use crate::namespace::{
    BindMount, MountImage, PrivateBPF, PrivatePIDs, PrivateTmp, PrivateUsers, ProcSubset,
    ProtectControlGroups, ProtectHome, ProtectHostname, ProtectProc, ProtectSystem,
    RUN_SYSTEMD_EMPTY, TemporaryFileSystem, bpf_delegate_attachments_to_string,
    bpf_delegate_commands_to_string, bpf_delegate_maps_to_string, bpf_delegate_programs_to_string,
    namespace_cleanup_tmpdir, setup_tmp_dir_one,
};
use crate::unit::{UnitIdx, UnitWriteFlags, unit_concat_strv, unit_write_setting};

pub const EXEC_STDIN_DATA_MAX: usize = 64 * 1024 * 1024;
/// Resources of getrlimit(), `RLIM_NLIMITS`.
pub const RLIMIT_MAX: usize = 16;
pub const CAP_MASK_ALL: u64 = 0x7fff_ffff_ffff_ffff;
pub const NAMESPACE_FLAGS_INITIAL: u64 = u64::MAX;
/// `ioprio_prio_value(IOPRIO_CLASS_BE, 4)`
pub const IOPRIO_DEFAULT: i32 = 2 << 13 | 4;
/// Marks a personality that was not configured.
pub const PERSONALITY_INVALID: u64 = 0xffff_ffff;
pub use sd_basic::config::TTY_GID;

string_table! {
    pub enum ExecUtmpMode {
        Init = "init",
        Login = "login",
        User = "user",
    }
}

string_table! {
    pub enum ExecInput {
        Null = "null",
        Tty = "tty",
        TtyForce = "tty-force",
        TtyFail = "tty-fail",
        Socket = "socket",
        NamedFd = "fd",
        Data = "data",
        File = "file",
    }
}

string_table! {
    pub enum ExecOutput {
        Inherit = "inherit",
        Null = "null",
        Tty = "tty",
        Kmsg = "kmsg",
        KmsgAndConsole = "kmsg+console",
        Journal = "journal",
        JournalAndConsole = "journal+console",
        Socket = "socket",
        NamedFd = "fd",
        File = "file",
        FileAppend = "append",
        FileTruncate = "truncate",
    }
}

string_table! {
    pub enum ExecPreserveMode {
        No = "no",
        Yes = "yes",
        Restart = "restart",
        OnSuccess = "on-success",
    }
}

string_table! {
    pub enum ExecKeyringMode {
        Inherit = "inherit",
        Private = "private",
        Shared = "shared",
    }
}

string_table! {
    pub enum ExecMemoryThp {
        Inherit = "inherit",
        Disable = "disable",
        Madvise = "madvise",
        System = "system",
    }
}

impl ExecInput {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Tty | Self::TtyForce | Self::TtyFail)
    }

    /// Whether `inherit` for the outputs can refer to this input.
    pub fn is_inheritable(self) -> bool {
        self.is_terminal() || matches!(self, Self::Socket | Self::NamedFd)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecStatus {
    pub start_timestamp: DualTimestamp,
    pub exit_timestamp: DualTimestamp,
    pub handoff_timestamp: DualTimestamp,
    pub pid: i32,
    /// As in `siginfo_t.si_code`.
    pub code: i32,
    /// As in `siginfo_t.si_status`.
    pub status: i32,
}

pub use sd_basic::exec_util::ExecCommandFlags;

#[derive(Clone, Debug, Default)]
pub struct ExecCommand {
    pub path: String,
    pub argv: Vec<String>,
    pub exec_status: ExecStatus,
    pub flags: ExecCommandFlags,
}

/// Namespaces and temporary directories that several units can share.
pub struct ExecSharedRuntime {
    /// Of the unit that set it up first.
    pub id: String,
    pub tmp_dir: Option<String>,
    pub var_tmp_dir: Option<String>,
    /// Socket pairs that hold the namespace once somebody created it. Both
    /// ends are needed: a reader puts the namespace back.
    pub netns_storage_socket: Option<[OwnedFd; 2]>,
    pub ipcns_storage_socket: Option<[OwnedFd; 2]>,
    pub userns_storage_socket: Option<[OwnedFd; 2]>,
    /// The ends of `netns_storage_socket`, when they are restored from an old version one by one.
    pub compat_netns_socket: [Option<OwnedFd>; 2],
}

#[derive(Default)]
pub struct ExecRuntime {
    pub shared: Option<Rc<ExecSharedRuntime>>,
    pub dynamic_creds: Option<DynamicCreds>,
    /// The ephemeral copy of the root directory or image.
    pub ephemeral_copy: Option<String>,
    pub ephemeral_storage_socket: Option<[OwnedFd; 2]>,
}

/// All but the configuration directory belong to the user of the service.
pub fn exec_directory_type_shall_chown(t: ExecDirectoryType) -> bool {
    t != ExecDirectoryType::Configuration
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ExecDirectoryFlags: u32 {
        const READ_ONLY = 1 << 0;
        /// Only the private directory is created, not the symlink to it.
        const ONLY_CREATE = 1 << 1;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecQuotaLimit {
    /// `u64::MAX` for a relative limit.
    pub quota_absolute: u64,
    /// Relative to the size of the file system, `u32::MAX` standing for 100%.
    pub quota_scale: u32,
    pub quota_enforce: bool,
    pub quota_accounting: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecDirectoryItem {
    pub path: String,
    pub symlinks: Vec<String>,
    pub flags: ExecDirectoryFlags,
    pub idmapped: bool,
}

#[derive(Clone, Debug)]
pub struct ExecDirectory {
    pub mode: u32,
    pub items: Vec<ExecDirectoryItem>,
    pub exec_quota: ExecQuotaLimit,
}

impl Default for ExecDirectory {
    fn default() -> Self {
        Self {
            mode: 0o755,
            items: Vec::new(),
            exec_quota: ExecQuotaLimit::default(),
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ExecCleanMask: u32 {
        const RUNTIME = 1 << ExecDirectoryType::Runtime as u32;
        const STATE = 1 << ExecDirectoryType::State as u32;
        const CACHE = 1 << ExecDirectoryType::Cache as u32;
        const LOGS = 1 << ExecDirectoryType::Logs as u32;
        const CONFIGURATION = 1 << ExecDirectoryType::Configuration as u32;
        const FDSTORE = 1 << ExecDirectoryType::COUNT as u32;
    }
}

/// The settings of [Service], [Socket], [Mount] and [Swap] about execution,
/// systemd.exec(5).
#[derive(Clone, Debug)]
pub struct ExecContext {
    pub environment: Vec<String>,
    pub environment_files: Vec<String>,
    pub pass_environment: Vec<String>,
    pub unset_environment: Vec<String>,

    pub rlimit: [Option<libc::rlimit>; RLIMIT_MAX],
    pub working_directory: Option<String>,
    pub root_directory: Option<String>,
    pub root_image: Option<String>,
    pub root_verity: Option<String>,
    pub root_hash_path: Option<String>,
    pub root_hash_sig_path: Option<String>,
    pub root_hash: Vec<u8>,
    pub root_hash_sig: Vec<u8>,
    /// Boxed, since it is large, hardly ever there, and each mount has an `ExecContext`.
    pub root_image_options: Option<Box<MountOptions>>,
    pub root_mstack: Option<String>,
    pub root_ephemeral: bool,
    pub working_directory_missing_ok: bool,
    /// The home directory of the user, instead of a path.
    pub working_directory_home: bool,

    pub oom_score_adjust_set: bool,
    pub coredump_filter_set: bool,
    pub nice_set: bool,
    pub ioprio_is_set: bool,
    pub cpu_sched_set: bool,

    /// Do not make the process the leader of a session and process group.
    pub same_pgrp: bool,
    pub cpu_sched_reset_on_fork: bool,
    pub non_blocking: bool,

    pub umask: u32,
    pub oom_score_adjust: i32,
    pub nice: i32,
    pub ioprio: i32,
    pub cpu_sched_policy: i32,
    pub cpu_sched_priority: i32,
    pub coredump_filter: u64,

    pub cpu_set: CpuSet,
    pub numa_policy: NumaPolicy,
    pub cpu_affinity_from_numa: bool,

    pub std_input: ExecInput,
    pub std_output: ExecOutput,
    pub std_error: ExecOutput,
    /// At least one of standard input, output and error was passed in as a
    /// descriptor, through D-Bus.
    pub stdio_as_fds: bool,
    pub root_directory_as_fd: bool,
    pub stdio_fdname: [Option<String>; 3],
    pub stdio_file: [Option<String>; 3],
    pub stdin_data: Vec<u8>,

    pub timer_slack_nsec: Nsec,

    pub tty_path: Option<String>,
    pub tty_reset: bool,
    pub tty_vhangup: bool,
    pub tty_vt_disallocate: bool,
    /// `u32::MAX` if not set.
    pub tty_rows: u32,
    pub tty_cols: u32,

    pub ignore_sigpipe: bool,
    pub keyring_mode: ExecKeyringMode,

    pub user: Option<String>,
    pub group: Option<String>,
    pub supplementary_groups: Vec<String>,
    pub set_login_environment: Option<bool>,
    pub pam_name: Option<String>,
    pub utmp_id: Option<String>,
    pub utmp_mode: ExecUtmpMode,
    pub no_new_privileges: bool,

    pub selinux_context_ignore: bool,
    pub apparmor_profile_ignore: bool,
    pub smack_process_label_ignore: bool,
    pub selinux_context: Option<String>,
    pub apparmor_profile: Option<String>,
    pub smack_process_label: Option<String>,

    pub read_write_paths: Vec<String>,
    pub read_only_paths: Vec<String>,
    pub inaccessible_paths: Vec<String>,
    pub exec_paths: Vec<String>,
    pub no_exec_paths: Vec<String>,
    pub exec_search_path: Vec<String>,
    /// `MS_SHARED`, `MS_SLAVE`, `MS_PRIVATE`, or 0 if not set.
    pub mount_propagation_flag: u64,
    pub bind_mounts: Vec<BindMount>,
    pub temporary_filesystems: Vec<TemporaryFileSystem>,
    pub mount_images: Vec<MountImage>,
    pub extension_images: Vec<MountImage>,
    pub extension_directories: Vec<String>,

    pub capability_bounding_set: u64,
    pub capability_ambient_set: u64,
    pub secure_bits: i32,

    pub syslog_priority: i32,
    pub syslog_level_prefix: bool,
    pub syslog_identifier: Option<String>,
    /// As `NAME=value`.
    pub log_extra_fields: Vec<Vec<u8>>,
    pub log_filter_allowed_patterns: IndexSet<String>,
    pub log_filter_denied_patterns: IndexSet<String>,
    pub log_ratelimit: RateLimit,
    /// `None` if not set.
    pub log_level_max: Option<i32>,
    pub log_namespace: Option<String>,

    pub protect_proc: ProtectProc,
    pub proc_subset: ProcSubset,
    pub private_bpf: PrivateBPF,
    pub bpf_delegate_commands: u64,
    pub bpf_delegate_maps: u64,
    pub bpf_delegate_programs: u64,
    pub bpf_delegate_attachments: u64,

    pub private_mounts: Option<bool>,
    pub mount_apivfs: Option<bool>,
    pub bind_log_sockets: Option<bool>,
    pub memory_ksm: Option<bool>,
    pub memory_thp: ExecMemoryThp,
    pub private_tmp: PrivateTmp,
    /// Derived from `private_tmp` when the unit is loaded.
    pub private_var_tmp: Option<PrivateTmp>,
    pub private_network: bool,
    pub private_devices: bool,
    pub private_users: PrivateUsers,
    pub private_ipc: bool,
    pub protect_kernel_tunables: bool,
    pub protect_kernel_modules: bool,
    pub protect_kernel_logs: bool,
    pub protect_clock: bool,
    pub protect_control_groups: ProtectControlGroups,
    pub protect_system: ProtectSystem,
    pub protect_home: ProtectHome,
    pub private_pids: PrivatePIDs,
    pub protect_hostname: ProtectHostname,
    pub private_hostname: Option<String>,

    pub dynamic_user: bool,
    pub remove_ipc: bool,

    pub memory_deny_write_execute: bool,
    pub restrict_realtime: bool,
    pub restrict_suid_sgid: bool,
    pub lock_personality: bool,
    /// `PERSONALITY_INVALID` if not set.
    pub personality: u64,

    /// The namespaces that are permitted, or `NAMESPACE_FLAGS_INITIAL`.
    pub restrict_namespaces: u64,
    pub delegate_namespaces: u64,

    pub restrict_filesystems: IndexSet<String>,
    pub restrict_filesystems_allow_list: bool,
    /// The first assignment decides on the kind of the list. This tells whether there was one, also
    /// if nothing is left of the list; the same goes for `syscall_filter_set` and `syscall_log_set`.
    pub restrict_filesystems_set: bool,

    /// System call number to the error to return, -1 for the default action.
    pub syscall_filter: IndexMap<i32, i32>,
    pub syscall_archs: IndexSet<u32>,
    pub syscall_errno: i32,
    pub syscall_allow_list: bool,
    pub syscall_filter_set: bool,
    pub syscall_log: IndexMap<i32, i32>,
    pub syscall_log_allow_list: bool,
    pub syscall_log_set: bool,

    pub address_families_allow_list: bool,
    pub address_families: IndexSet<i32>,

    pub user_namespace_path: Option<String>,
    pub network_namespace_path: Option<String>,
    pub ipc_namespace_path: Option<String>,

    pub directories: [ExecDirectory; ExecDirectoryType::COUNT],
    pub runtime_directory_preserve_mode: ExecPreserveMode,
    pub timeout_clean_usec: Usec,

    /// By credential name.
    pub set_credentials: IndexMap<String, ExecSetCredential>,
    pub load_credentials: IndexMap<String, ExecLoadCredential>,
    pub import_credentials: IndexSet<ExecImportCredential>,

    pub root_image_policy: Option<ImagePolicy>,
    pub mount_image_policy: Option<ImagePolicy>,
    pub extension_image_policy: Option<ImagePolicy>,
}

/// `SECCOMP_ERROR_NUMBER_KILL`
pub const SECCOMP_ERROR_NUMBER_KILL: i32 = i32::MAX - 1;

impl Default for ExecContext {
    /// `exec_context_init()`
    #[expect(
        clippy::too_many_lines,
        reason = "one line for each of the settings there are"
    )]
    fn default() -> Self {
        Self {
            environment: Vec::new(),
            environment_files: Vec::new(),
            pass_environment: Vec::new(),
            unset_environment: Vec::new(),
            rlimit: [None; RLIMIT_MAX],
            working_directory: None,
            root_directory: None,
            root_image: None,
            root_verity: None,
            root_hash_path: None,
            root_hash_sig_path: None,
            root_hash: Vec::new(),
            root_hash_sig: Vec::new(),
            root_image_options: None,
            root_mstack: None,
            root_ephemeral: false,
            working_directory_missing_ok: false,
            working_directory_home: false,
            oom_score_adjust_set: false,
            coredump_filter_set: false,
            nice_set: false,
            ioprio_is_set: false,
            cpu_sched_set: false,
            same_pgrp: false,
            cpu_sched_reset_on_fork: false,
            non_blocking: false,
            umask: 0o022,
            oom_score_adjust: 0,
            nice: 0,
            ioprio: IOPRIO_DEFAULT,
            cpu_sched_policy: libc::SCHED_OTHER,
            cpu_sched_priority: 0,
            coredump_filter: 0,
            cpu_set: CpuSet::default(),
            numa_policy: NumaPolicy::default(),
            cpu_affinity_from_numa: false,
            std_input: ExecInput::Null,
            std_output: ExecOutput::Inherit,
            std_error: ExecOutput::Inherit,
            stdio_as_fds: false,
            root_directory_as_fd: false,
            stdio_fdname: [const { None }; 3],
            stdio_file: [const { None }; 3],
            stdin_data: Vec::new(),
            timer_slack_nsec: NSEC_INFINITY,
            tty_path: None,
            tty_reset: false,
            tty_vhangup: false,
            tty_vt_disallocate: false,
            tty_rows: u32::MAX,
            tty_cols: u32::MAX,
            ignore_sigpipe: true,
            keyring_mode: ExecKeyringMode::Inherit,
            user: None,
            group: None,
            supplementary_groups: Vec::new(),
            set_login_environment: None,
            pam_name: None,
            utmp_id: None,
            utmp_mode: ExecUtmpMode::Init,
            no_new_privileges: false,
            selinux_context_ignore: false,
            apparmor_profile_ignore: false,
            smack_process_label_ignore: false,
            selinux_context: None,
            apparmor_profile: None,
            smack_process_label: None,
            read_write_paths: Vec::new(),
            read_only_paths: Vec::new(),
            inaccessible_paths: Vec::new(),
            exec_paths: Vec::new(),
            no_exec_paths: Vec::new(),
            exec_search_path: Vec::new(),
            mount_propagation_flag: 0,
            bind_mounts: Vec::new(),
            temporary_filesystems: Vec::new(),
            mount_images: Vec::new(),
            extension_images: Vec::new(),
            extension_directories: Vec::new(),
            capability_bounding_set: CAP_MASK_ALL,
            capability_ambient_set: 0,
            secure_bits: 0,
            syslog_priority: libc::LOG_DAEMON | libc::LOG_INFO,
            syslog_level_prefix: true,
            syslog_identifier: None,
            log_extra_fields: Vec::new(),
            log_filter_allowed_patterns: IndexSet::new(),
            log_filter_denied_patterns: IndexSet::new(),
            log_ratelimit: RateLimit::default(),
            log_level_max: None,
            log_namespace: None,
            protect_proc: ProtectProc::Default,
            proc_subset: ProcSubset::All,
            private_bpf: PrivateBPF::No,
            bpf_delegate_commands: 0,
            bpf_delegate_maps: 0,
            bpf_delegate_programs: 0,
            bpf_delegate_attachments: 0,
            private_mounts: None,
            mount_apivfs: None,
            bind_log_sockets: None,
            memory_ksm: None,
            memory_thp: ExecMemoryThp::Inherit,
            private_tmp: PrivateTmp::No,
            private_var_tmp: None,
            private_network: false,
            private_devices: false,
            private_users: PrivateUsers::No,
            private_ipc: false,
            protect_kernel_tunables: false,
            protect_kernel_modules: false,
            protect_kernel_logs: false,
            protect_clock: false,
            protect_control_groups: ProtectControlGroups::No,
            protect_system: ProtectSystem::No,
            protect_home: ProtectHome::No,
            private_pids: PrivatePIDs::No,
            protect_hostname: ProtectHostname::No,
            private_hostname: None,
            dynamic_user: false,
            remove_ipc: false,
            memory_deny_write_execute: false,
            restrict_realtime: false,
            restrict_suid_sgid: false,
            lock_personality: false,
            personality: PERSONALITY_INVALID,
            restrict_namespaces: NAMESPACE_FLAGS_INITIAL,
            delegate_namespaces: NAMESPACE_FLAGS_INITIAL,
            restrict_filesystems: IndexSet::new(),
            restrict_filesystems_allow_list: false,
            restrict_filesystems_set: false,
            syscall_filter: IndexMap::new(),
            syscall_archs: IndexSet::new(),
            syscall_errno: SECCOMP_ERROR_NUMBER_KILL,
            syscall_allow_list: false,
            syscall_filter_set: false,
            syscall_log: IndexMap::new(),
            syscall_log_allow_list: false,
            syscall_log_set: false,
            address_families_allow_list: false,
            address_families: IndexSet::new(),
            user_namespace_path: None,
            network_namespace_path: None,
            ipc_namespace_path: None,
            directories: std::array::from_fn(|_| ExecDirectory::default()),
            runtime_directory_preserve_mode: ExecPreserveMode::No,
            timeout_clean_usec: USEC_INFINITY,
            set_credentials: IndexMap::new(),
            load_credentials: IndexMap::new(),
            import_credentials: IndexSet::new(),
            root_image_policy: None,
            mount_image_policy: None,
            extension_image_policy: None,
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ExecFlags: u32 {
        const APPLY_SANDBOXING = 1 << 0;
        const APPLY_CHROOT = 1 << 1;
        const APPLY_TTY_STDIN = 1 << 2;
        /// Whether to pass the unit name to the journal, for stdout logging.
        const PASS_LOG_UNIT = 1 << 3;
        const CHOWN_DIRECTORIES = 1 << 4;
        /// Do not resolve dynamic users through NSS, for dbus itself.
        const NSS_DYNAMIC_BYPASS = 1 << 5;
        const CGROUP_DELEGATE = 1 << 6;
        const IS_CONTROL = 1 << 7;
        /// Place the process in the `.control` subgroup.
        const CONTROL_CGROUP = 1 << 8;
        const SETUP_CREDENTIALS = 1 << 9;
        const SETUP_CREDENTIALS_FRESH = 1 << 10;
        /// Pass the socket descriptors, for the main process.
        const PASS_FDS = 1 << 11;
        const SETENV_RESULT = 1 << 12;
        const SET_WATCHDOG = 1 << 13;
        const SETENV_MONITOR_RESULT = 1 << 14;
    }
}

/// What a single invocation needs beyond the settings. In the manager all descriptors are borrowed
/// from the unit or the manager itself, in the executor they belong to this.
#[derive(Clone, Debug, Default)]
pub struct ExecParameters {
    pub runtime_scope: Option<RuntimeScope>,
    pub flags: ExecFlags,

    pub environment: Vec<String>,
    pub files_env: Vec<String>,

    pub fds: Vec<RawFd>,
    pub fd_names: Vec<String>,
    /// The first descriptors are sockets, the following ones stashed.
    pub n_socket_fds: usize,
    pub n_stashed_fds: usize,

    pub cgroup_path: Option<String>,
    pub cgroup_id: u64,

    pub prefix: [Option<String>; ExecDirectoryType::COUNT],
    pub received_credentials_directory: Option<String>,
    pub received_encrypted_credentials_directory: Option<String>,

    pub confirm_spawn: Option<String>,
    pub shall_confirm_spawn: bool,

    pub watchdog_usec: Usec,

    pub idle_pipe: Option<[Option<RawFd>; 4]>,

    pub stdin_fd: Option<RawFd>,
    pub stdout_fd: Option<RawFd>,
    pub stderr_fd: Option<RawFd>,
    pub root_directory_fd: Option<RawFd>,

    /// Closed by execve(), to learn when that succeeded.
    pub exec_fd: Option<RawFd>,

    pub notify_socket: Option<String>,

    pub open_files: Vec<OpenFile>,

    pub fallback_smack_process_label: Option<String>,

    pub user_lookup_fd: Option<RawFd>,
    pub handoff_timestamp_fd: Option<RawFd>,
    pub pidref_transport_fd: Option<RawFd>,

    pub bpf_restrict_fs_map_fd: Option<RawFd>,

    pub unit_id: Option<String>,
    pub invocation_id: Id128,

    pub debug_invocation: bool,
    pub selinux_context_net: bool,
}

// Terminals

impl ExecContext {
    pub fn has_tty(&self) -> bool {
        self.tty_path.is_some()
            || self.std_input.is_terminal()
            || self.std_output == ExecOutput::Tty
            || self.std_error == ExecOutput::Tty
    }
}

/// `None` if the terminal, if any, was passed in as a descriptor.
pub fn exec_context_tty_path(c: &ExecContext) -> Option<&str> {
    if c.stdio_as_fds {
        None
    } else {
        Some(c.tty_path.as_deref().unwrap_or("/dev/console"))
    }
}

pub fn exec_context_apply_tty_size(
    c: &ExecContext,
    input_fd: BorrowedFd<'_>,
    output_fd: BorrowedFd<'_>,
    tty_path: Option<&str>,
) -> Result {
    if !isatty_safe(output_fd) {
        return Ok(());
    }
    let tty_path = tty_path.or_else(|| exec_context_tty_path(c));

    // In order of preference: what is configured, the kernel command line, and what the terminal says.
    let (mut rows, mut cols) = (c.tty_rows, c.tty_cols);
    if let Some(tty_path) = tty_path
        && (rows == u32::MAX || cols == u32::MAX)
        && let Ok(Some((r, c))) = proc_cmdline_tty_size(tty_path)
    {
        rows = if rows == u32::MAX { r } else { rows };
        cols = if cols == u32::MAX { c } else { cols };
    }
    // Asking the terminal takes ANSI sequences, which are not always wanted.
    if rows == u32::MAX
        && cols == u32::MAX
        && exec_context_shall_ansi_seq_reset(c)
        && isatty_safe(input_fd)
    {
        match terminal_get_size(input_fd, output_fd, true, false) {
            Ok(size) => (rows, cols) = size,
            Err(e) => {
                log_debug_errno!(e, "Failed to get terminal size by DSR, ignoring");
            }
        }
    }
    terminal_set_size_fd(output_fd, tty_path, rows, cols)
}

/// Gets rid of what the previous user of the terminal left, potentially with a hangup. Nobody should
/// hence keep it open across this.
pub fn exec_context_tty_reset(c: &ExecContext, p: Option<&ExecParameters>, invocation_id: Id128) {
    let path = exec_context_tty_path(c);
    let stdout_fd = p
        .and_then(|p| p.stdout_fd)
        // SAFETY: the parameters refer to descriptors that the unit keeps open.
        .map(|fd| unsafe { borrow_fd(fd) })
        .filter(|fd| isatty_safe(*fd));
    let mut opened = None;
    let fd = match (stdout_fd, path) {
        (Some(fd), _) => fd,
        (None, Some(path)) if c.has_tty() => {
            let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
            match open_terminal(path, flags) {
                Ok(fd) => OwnedFd::as_fd(opened.insert(fd)),
                Err(e) => {
                    log_debug_errno!(e, "Failed to open terminal '{path}', ignoring");
                    return;
                }
            }
        }
        _ => return,
    };

    // systemd-vconsole-setup.service takes this lock too, so as not to be interrupted.
    let lock_fd = lock_dev_console();
    match &lock_fd {
        Ok(_) => {}
        Err(e) if errno_is_privilege(*e) => {
            log_debug_errno!(
                *e,
                "No privileges to lock /dev/console, proceeding without lock"
            );
        }
        Err(e) if errno_is_device_absent(*e) => {
            log_debug_errno!(
                *e,
                "Device /dev/console does not exist, proceeding without lock"
            );
        }
        Err(e) => {
            log_warning_errno!(*e, "Failed to lock /dev/console, proceeding without lock");
        }
    }

    let ansi = exec_context_shall_ansi_seq_reset(c);
    if c.tty_reset {
        let sequences = if ansi {
            TerminalResetFlags::FORCE_ANSI_SEQ
        } else {
            TerminalResetFlags::AVOID_ANSI_SEQ
        };
        let _ = terminal_reset_defensive(fd, TerminalResetFlags::SWITCH_TO_TEXT | sequences);
    }
    if let Err(e) = exec_context_apply_tty_size(c, fd, fd, path) {
        log_debug_errno!(e, "Failed to configure TTY dimensions, ignoring");
    }
    if !invocation_id.is_null() && ansi {
        match osc_context_id_from_invocation_id(invocation_id) {
            Ok(id) => {
                if let Some(seq) = osc_context_close(id) {
                    let _ = loop_write(fd, seq);
                }
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to derive context ID from invocation ID, ignoring"
                );
            }
        }
    }
    if c.tty_vhangup {
        let _ = terminal_vhangup_fd(fd);
    }
    // The terminal might be hung up by now, and cannot be disallocated while it is open.
    drop(opened);

    if c.tty_vt_disallocate
        && let Some(path) = path
    {
        let _ = vt_disallocate(path);
    }
    drop(lock_fd);
}

fn tty_may_match_dev_console(tty: Option<&str>) -> bool {
    let Some(tty) = tty.map(skip_dev_prefix) else {
        return true;
    };
    if tty == "console" {
        return true;
    }
    // If we do not know we assume that it may.
    let Ok(resolved) = resolve_dev_console() else {
        return true;
    };
    let resolved = skip_dev_prefix(&resolved);
    // "tty0" is the active VC, whichever that is.
    path_equal(resolved, tty) || (resolved == "tty0" && tty_is_vc(tty))
}

fn exec_context_may_touch_tty(c: &ExecContext) -> bool {
    c.tty_reset
        || c.tty_vhangup
        || c.tty_vt_disallocate
        || c.std_input.is_terminal()
        || c.std_output == ExecOutput::Tty
        || c.std_error == ExecOutput::Tty
}

pub fn exec_context_may_touch_console(c: &ExecContext) -> bool {
    exec_context_may_touch_tty(c) && tty_may_match_dev_console(exec_context_tty_path(c))
}

/// Whether to initialize the terminal with ANSI sequences.
pub fn exec_context_shall_ansi_seq_reset(c: &ExecContext) -> bool {
    c.tty_reset && strv_env_get(&c.environment, "TERM") != Some("dumb")
}

/// Resets the terminal and gives it back to root. That is only up to us if we got a path: who passes
/// in a descriptor manages the terminal himself.
pub fn exec_context_revert_tty(c: &ExecContext, invocation_id: Id128) {
    exec_context_tty_reset(c, None, invocation_id);
    if !exec_context_may_touch_tty(c) {
        return;
    }
    let Some(path) = exec_context_tty_path(c) else {
        return;
    };

    let fd = match open(path, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()) {
        Ok(fd) => fd,
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(
                level,
                e,
                "Failed to open TTY inode of '{path}' to adjust ownership/access mode, ignoring"
            );
            return;
        }
    };
    let st = match fstat(&fd) {
        Ok(st) => st,
        Err(e) => {
            log_warning_errno!(e, "Failed to stat TTY '{path}', ignoring");
            return;
        }
    };
    // Finding out whether this really is a terminal would have side effects.
    if st.st_mode & libc::S_IFMT != libc::S_IFCHR {
        log_warning!("Configured TTY '{path}' is not actually a character device, ignoring.");
        return;
    }
    if let Err(e) = fchmod_and_chown(fd.as_fd(), TTY_MODE, 0, TTY_GID) {
        log_warning_errno!(
            e,
            "Failed to reset TTY ownership/access mode of {path} to 0:{TTY_GID}, ignoring"
        );
    }
}

// What an invocation needs

pub fn exec_needs_network_namespace(c: &ExecContext) -> bool {
    c.private_network || c.network_namespace_path.is_some()
}

fn exec_needs_ephemeral(c: &ExecContext) -> bool {
    (c.root_image.is_some() || c.root_directory.is_some()) && c.root_ephemeral
}

pub fn exec_needs_ipc_namespace(c: &ExecContext) -> bool {
    c.private_ipc || c.ipc_namespace_path.is_some()
}

fn needs_cgroup_namespace(i: ProtectControlGroups) -> bool {
    matches!(
        i,
        ProtectControlGroups::Private | ProtectControlGroups::Strict
    )
}

/// The setting, reduced to what works without cgroup namespaces if there are none.
pub fn exec_get_protect_control_groups(c: &ExecContext) -> ProtectControlGroups {
    match c.protect_control_groups {
        i if !needs_cgroup_namespace(i) || namespace_type_supported(NamespaceType::Cgroup) => i,
        ProtectControlGroups::Strict => ProtectControlGroups::Yes,
        _ => ProtectControlGroups::No,
    }
}

pub fn exec_needs_cgroup_namespace(c: &ExecContext) -> bool {
    needs_cgroup_namespace(exec_get_protect_control_groups(c))
}

pub fn exec_needs_cgroup_mount(c: &ExecContext) -> bool {
    exec_get_protect_control_groups(c) != ProtectControlGroups::No
}

pub fn exec_is_cgroup_mount_read_only(c: &ExecContext) -> bool {
    matches!(
        exec_get_protect_control_groups(c),
        ProtectControlGroups::Yes | ProtectControlGroups::Strict
    )
}

/// Never for control processes, for which it would make no sense.
pub fn exec_needs_pid_namespace(c: &ExecContext, p: Option<&ExecParameters>) -> bool {
    !p.is_some_and(|p| p.flags.contains(ExecFlags::IS_CONTROL))
        && c.private_pids != PrivatePIDs::No
        && namespace_type_supported(NamespaceType::Pid)
}

pub fn exec_needs_mount_namespace(c: &ExecContext, p: Option<&ExecParameters>) -> bool {
    let has_items = |t: ExecDirectoryType| !c.directories[t as usize].items.is_empty();

    if c.root_image.is_some() || c.root_mstack.is_some() || c.root_directory_as_fd {
        return true;
    }
    if !c.read_write_paths.is_empty()
        || !c.read_only_paths.is_empty()
        || !c.inaccessible_paths.is_empty()
        || !c.exec_paths.is_empty()
        || !c.no_exec_paths.is_empty()
        || !c.bind_mounts.is_empty()
        || !c.temporary_filesystems.is_empty()
        || !c.mount_images.is_empty()
        || !c.extension_images.is_empty()
        || !c.extension_directories.is_empty()
    {
        return true;
    }
    if !matches!(c.mount_propagation_flag, 0 | libc::MS_SHARED) {
        return true;
    }
    // private_var_tmp needs no check, as private_tmp is never demoted to "no".
    if c.private_devices
        || c.private_tmp != PrivateTmp::No
        || c.private_mounts
            .unwrap_or_else(|| exec_needs_network_namespace(c))
        || c.protect_system != ProtectSystem::No
        || c.protect_home != ProtectHome::No
        || c.protect_kernel_tunables
        || c.protect_kernel_modules
        || c.protect_kernel_logs
        || exec_needs_cgroup_mount(c)
        || c.protect_proc != ProtectProc::Default
        || c.proc_subset != ProcSubset::All
        || c.private_bpf != PrivateBPF::No
        || exec_needs_ipc_namespace(c)
        || exec_needs_pid_namespace(c, p)
    {
        return true;
    }
    if c.root_directory.is_some()
        && (exec_context_get_effective_mount_apivfs(c)
            || ExecDirectoryType::ALL
                .iter()
                .any(|t| p.is_none_or(|p| p.prefix[*t as usize].is_some()) && has_items(*t)))
    {
        return true;
    }
    if c.dynamic_user
        && [
            ExecDirectoryType::State,
            ExecDirectoryType::Cache,
            ExecDirectoryType::Logs,
        ]
        .into_iter()
        .any(has_items)
    {
        return true;
    }
    exec_context_get_effective_bind_log_sockets(c)
        || c.directories
            .iter()
            .flat_map(|d| &d.items)
            .any(|i| i.flags.contains(ExecDirectoryFlags::READ_ONLY))
}

/// Where the service finds the socket for notifications if it does not see that of the host.
pub fn exec_get_private_notify_socket_path(
    c: &ExecContext,
    p: &ExecParameters,
    needs_sandboxing: bool,
) -> Option<&'static str> {
    (p.notify_socket.is_some()
        && needs_sandboxing
        && exec_context_with_rootfs(c)
        && exec_context_get_effective_mount_apivfs(c)
        && p.flags.contains(ExecFlags::APPLY_CHROOT))
    .then_some("/run/host/notify")
}

pub fn exec_log_level_max_with_exec_params(c: &ExecContext, p: &ExecParameters) -> i32 {
    if p.debug_invocation {
        LOG_DEBUG
    } else {
        exec_log_level_max(c)
    }
}

pub fn exec_log_level_max(c: &ExecContext) -> i32 {
    c.log_level_max.unwrap_or_else(log_get_max_level)
}

/// Whether the directory is below `private/`, where other users cannot get at it while the UID may be
/// in use by something else.
pub fn exec_directory_is_private(c: &ExecContext, t: ExecDirectoryType) -> bool {
    c.dynamic_user
        && exec_directory_type_shall_chown(t)
        && (t != ExecDirectoryType::Runtime
            || c.runtime_directory_preserve_mode != ExecPreserveMode::No)
}

pub fn exec_params_needs_control_subcgroup(p: &ExecParameters) -> bool {
    p.flags
        .contains(ExecFlags::CGROUP_DELEGATE | ExecFlags::CONTROL_CGROUP | ExecFlags::IS_CONTROL)
}

/// The cgroup for the process, and whether that is a subgroup.
///
/// With delegation the payload likely made the main cgroup an inner one, which may not have processes.
/// Hence control processes that run after the main one was started, for which `CONTROL_CGROUP` is
/// set, go to `.control`.
pub fn exec_params_get_cgroup_path(
    p: &ExecParameters,
    c: &CGroupContext,
    prefix: &str,
) -> (String, bool) {
    let subgroup = if p.flags.contains(ExecFlags::CGROUP_DELEGATE)
        && (p.flags.contains(ExecFlags::CONTROL_CGROUP) || c.delegate_subgroup.is_some())
    {
        if p.flags.contains(ExecFlags::IS_CONTROL) {
            Some(".control")
        } else {
            c.delegate_subgroup.as_deref()
        }
    } else {
        None
    };
    match subgroup {
        Some(subgroup) => (path_join(&[prefix, subgroup]), true),
        None => (prefix.into(), false),
    }
}

// Running commands

fn log_command_line(m: &Manager, u: UnitIdx, msg: &str, executable: &str, argv: &[String]) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let cmdline = quote_command_line(argv, ShellEscapeFlags::EMPTY);
    let id = &m[u].id;
    log_unit_struct!(m, u, LOG_DEBUG, ["EXECUTABLE" => executable], "{id}: {msg}: {cmdline}");
}

/// The variables of all files of EnvironmentFile=, of which later ones win.
fn exec_context_load_environment(m: &Manager, u: UnitIdx, c: &ExecContext) -> Result<Vec<String>> {
    let mut v: Vec<String> = Vec::new();
    for file in &c.environment_files {
        let (ignore, file) = match file.strip_prefix('-') {
            Some(file) => (true, file),
            None => (false, file.as_str()),
        };
        if !path_is_absolute(file) {
            if ignore {
                continue;
            }
            return Err(Errno::EINVAL);
        }

        let paths = match safe_glob(file, 0) {
            Err(_) if ignore => continue,
            r => r?,
        };
        for path in &paths {
            let mut p = match load_env_file(path) {
                Err(_) if ignore => continue,
                r => r?,
            };
            strv_env_clean_with_callback(&mut p, |assignment| {
                log_unit_error!(
                    m,
                    u,
                    "Ignoring invalid environment assignment '{assignment}': {path}"
                );
            });
            v = if v.is_empty() {
                p
            } else {
                strv_env_merge(&[&v, &p])
            };
        }
    }
    Ok(v)
}

/// Applies the maximum level of a unit to all messages until dropped, see `LOG_CONTEXT_PUSH_UNIT()`.
struct MaxLevelGuard(i32);

impl MaxLevelGuard {
    fn new(level: i32) -> Self {
        Self(log_set_max_level(level))
    }
}

impl Drop for MaxLevelGuard {
    fn drop(&mut self) {
        log_set_max_level(self.0);
    }
}

fn log_context_push_unit(m: &Manager, u: UnitIdx) -> (LogContext, MaxLevelGuard) {
    let unit = &m[u];
    let mut fields = vec![
        format!("{}={}", unit_log_field(m), unit.id).into_bytes(),
        format!("{}={}", unit_invocation_log_field(m), unit.invocation_id).into_bytes(),
    ];
    fields.extend(
        unit.exec_context
            .iter()
            .flat_map(|c| c.log_extra_fields.iter().cloned()),
    );
    (
        LogContext::push(fields),
        MaxLevelGuard::new(unit_get_log_level_max(unit)),
    )
}

/// Runs `command` through the executor with the settings of the unit, and notes PID and time in
/// `command.exec_status`. If `command` is a copy, that has to be put back.
///
/// All that the new process needs is passed in a memfd, so that it does not have to share our memory:
/// that could be more than its cgroup is allowed to have.
pub fn exec_spawn(
    m: &mut Manager,
    u: UnitIdx,
    command: &mut ExecCommand,
    params: &ExecParameters,
) -> Result<PidRef> {
    let _context = log_context_push_unit(m, u);
    let m = &*m;
    let context = m[u].exec();

    let files_env = exec_context_load_environment(m, u, context)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to load environment files"))?;
    let params = &ExecParameters {
        files_env,
        ..params.clone()
    };

    // The real path is not known until the mount namespace exists.
    log_command_line(m, u, "About to execute", &command.path, &command.argv);

    // The main process has to start in the main cgroup, since that shall become the root of its cgroup
    // namespace. A control process of a running service must not: there may be controllers enabled
    // for subgroups by now, which rules out processes in the main one.
    let mut cgtarget = params.cgroup_path.clone();
    if exec_params_needs_control_subcgroup(params) {
        let prefix = params.cgroup_path.as_deref().unwrap_or_default();
        let (path, is_subcgroup) = exec_params_get_cgroup_path(params, m[u].cgroup(), prefix);
        if is_subcgroup {
            cg_create(&path).map_err(|e| {
                log_unit_error_errno!(m, u, e, "Failed to create subcgroup '{path}'")
            })?;
        }
        cgtarget = Some(path);
    }

    let mut f = Vec::new();
    let mut fdset = FdSet::new();
    exec_serialize_invocation(
        &mut f,
        &mut fdset,
        context,
        command,
        params,
        m[u].exec_runtime.as_deref(),
        Some(m[u].cgroup()),
    )
    .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to serialize parameters"))?;

    let fd = open_serialization_fd("sd-executor-state")
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to open serialization stream"))?;
    loop_write(fd.as_fd(), &f)
        .and_then(|()| finish_serialization_fd(fd.as_fd()))
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to finish serialization stream"))?;
    fd_cloexec(fd.as_fd(), false).map_err(|e| {
        log_unit_error_errno!(m, u, e, "Failed to set O_CLOEXEC on serialization fd")
    })?;
    fdset
        .cloexec(false)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to set O_CLOEXEC on serialized fds"))?;

    // The executor shall use the level of the unit from the start, before it has read the settings.
    let max_log_levels =
        log_max_levels_to_string(context.log_level_max.unwrap_or_else(log_get_max_level));
    let argv = [
        "systemd-executor",
        "--deserialize",
        &fd.as_raw_fd().to_string(),
        "--log-level",
        &max_log_levels,
        "--log-target",
        manager_get_executor_log_target(m).as_str(),
    ]
    .map(String::from);
    let environ: Vec<String> = std::env::vars_os()
        .filter_map(|(name, value)| Some(format!("{}={}", name.to_str()?, value.to_str()?)))
        .collect();
    let executor = m.executor_fd.as_ref().ok_or(Errno::EBADF)?;

    // The set we were started with, which nobody else but the executor gets.
    capability_ambient_set_apply(m.saved_ambient_set, false)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to apply the starting ambient set"))?;
    // Taken before the fork, so that it is earlier than the handoff timestamp.
    let start_timestamp = DualTimestamp::now();
    // The binary is pinned, so that it is not replaced by an incompatible one during an upgrade.
    let r = posix_spawn_wrapper(
        &format_proc_fd_path(executor.as_fd()),
        &argv,
        &environ,
        cgtarget.as_deref(),
    );
    let _ = capability_ambient_set_apply(0, false);

    let (pidref, in_cgroup) = match (r, &cgtarget) {
        (Err(e @ Errno::EUCLEAN), Some(cgtarget)) => {
            return Err(log_unit_full_errno_field!(
                m,
                u,
                LOG_ERR,
                e,
                "Failed to spawn process into cgroup '{cgtarget}', because the cgroup \
                 or one of its parents or siblings is in the threaded mode."
            ));
        }
        (r, _) => r.map_err(|e| log_unit_error_errno!(m, u, e, "Failed to spawn executor"))?,
    };
    // The child does this as well, so that nothing of the user ever runs outside of the cgroup. We do
    // it so that killing the cgroup from now on includes the process.
    if !in_cgroup && let Some(cgtarget) = &cgtarget {
        let _ = cg_attach(cgtarget, pidref.pid);
    }

    log_unit_debug!(
        m,
        u,
        "Forked {} as {} ({} CLONE_INTO_CGROUP)",
        command.path,
        pidref.pid,
        if in_cgroup { "via" } else { "without" }
    );
    exec_status_start(&mut command.exec_status, pidref.pid, Some(&start_timestamp));
    Ok(pidref)
}

/// For the executor, where the parameters own their descriptors.
pub fn exec_params_deep_clear(p: &mut ExecParameters) {
    let idle_pipe = p.idle_pipe.iter().flatten().copied();
    let single = [
        p.stdin_fd,
        p.stdout_fd,
        p.stderr_fd,
        p.root_directory_fd,
        p.exec_fd,
    ];
    for fd in p
        .fds
        .iter()
        .copied()
        .map(Some)
        .chain(idle_pipe)
        .chain(single)
        .flatten()
    {
        // SAFETY: the parameters own them, and are reset below.
        unsafe { safe_close(fd) };
    }
    *p = ExecParameters::default();
}

// Changes through D-Bus

pub fn exec_context_apply_environment(
    m: &mut Manager,
    u: UnitIdx,
    env: &[String],
    flags: UnitWriteFlags,
) -> Result {
    if env.len() > ENVIRONMENT_ASSIGNMENTS_MAX {
        return Err(Errno::E2BIG);
    }
    if !strv_env_is_valid(env) {
        return Err(Errno::EINVAL);
    }
    if flags.is_noop() {
        return Ok(());
    }

    let c = m[u].exec_mut();
    let data = if env.is_empty() {
        c.environment.clear();
        "Environment=".into()
    } else {
        c.environment = strv_env_merge(&[&c.environment, env]);
        let escape = UnitWriteFlags::ESCAPE_SPECIFIERS | UnitWriteFlags::ESCAPE_C;
        format!("Environment={}", unit_concat_strv(env, escape))
    };
    let _ = unit_write_setting(m, u, flags, "Environment", &data);
    Ok(())
}

/// The error comes with a message if the client is to blame.
pub fn exec_context_apply_set_credential(
    m: &mut Manager,
    u: UnitIdx,
    id: &str,
    data: &[u8],
    encrypted: bool,
    flags: UnitWriteFlags,
) -> std::result::Result<(), (Errno, Option<&'static str>)> {
    if !credential_name_valid(id) {
        return Err((Errno::EINVAL, Some("Credential ID is invalid")));
    }
    if flags.is_noop() {
        return Ok(());
    }
    exec_context_put_set_credential(m[u].exec_mut(), id, data.to_vec(), encrypted)
        .map_err(|e| (e, None))?;

    let name = if encrypted {
        "SetCredentialEncrypted"
    } else {
        "SetCredential"
    };
    let setting = format!("{name}={}:{}", specifier_escape(id), cescape(data));
    let _ = unit_write_setting(m, u, flags, name, &setting);
    Ok(())
}

// Cleaning up

/// Synchronously, since it has to be gone when the service is started next time.
pub fn exec_context_destroy_runtime_directory(
    c: &ExecContext,
    runtime_prefix: Option<&str>,
) -> Result {
    let Some(prefix) = runtime_prefix else {
        return Ok(());
    };
    let private = if exec_directory_is_private(c, ExecDirectoryType::Runtime) {
        "private"
    } else {
        ""
    };
    for i in &c.directories[ExecDirectoryType::Runtime as usize].items {
        let _ = rm_rf(&path_join(&[prefix, private, &i.path]), RemoveFlags::ROOT);
        for symlink in &i.symlinks {
            let _ = nix::unistd::unlink(path_join(&[prefix, private, symlink]).as_str());
        }
    }
    Ok(())
}

pub fn exec_context_destroy_mount_ns_dir(m: &Manager, u: UnitIdx) -> Result {
    if !m.is_system() {
        return Ok(());
    }
    // Only used for an instant, so it is empty, or was never created.
    let p = path_join(&["/run/systemd/propagate/", &m[u].id]);
    match rmdir(&p) {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(e) => {
            log_unit_debug_errno!(m, u, e, "Unable to remove propagation dir '{p}', ignoring");
        }
    }
    Ok(())
}

fn rmdir(path: &str) -> Result {
    nix::unistd::unlinkat(AT_FDCWD, path, nix::unistd::UnlinkatFlags::RemoveDir)
}

pub fn exec_context_get_clean_directories(
    c: &ExecContext,
    prefix: &[Option<String>],
    mask: ExecCleanMask,
) -> Vec<String> {
    let mut l = Vec::new();
    for t in ExecDirectoryType::ALL {
        let Some(prefix) = prefix[*t as usize]
            .as_deref()
            .filter(|_| mask.bits() >> *t as u32 & 1 != 0)
        else {
            continue;
        };
        for i in &c.directories[*t as usize].items {
            l.push(path_join(&[prefix, &i.path]));
            // No matter whether DynamicUser= is set now.
            if exec_directory_type_shall_chown(*t) {
                l.push(path_join(&[prefix, "private", &i.path]));
            }
            l.extend(
                i.symlinks
                    .iter()
                    .map(|symlink| path_join(&[prefix, symlink])),
            );
        }
    }
    l
}

pub fn exec_context_get_clean_mask(c: &ExecContext) -> ExecCleanMask {
    let used = ExecDirectoryType::ALL
        .iter()
        .filter(|t| !c.directories[**t as usize].items.is_empty());
    ExecCleanMask::from_bits_truncate(used.fold(0, |mask, t| mask | 1 << *t as u32))
}

/// Not the shared directories of units without a sandbox.
fn destroy_tree(path: Option<&str>) {
    if let Some(path) = path
        && !path_equal(path, RUN_SYSTEMD_EMPTY)
    {
        log_debug!("Spawning process to nuke '{path}'");
        let _ = asynchronous_rm_rf(
            path,
            RemoveFlags::ROOT | RemoveFlags::SUBVOLUME | RemoveFlags::PHYSICAL,
        );
    }
}

// Getters. What is not configured is what we have ourselves, as the process will inherit it.

pub fn exec_context_fdname(c: &ExecContext, fd_index: usize) -> Option<&str> {
    let (named, default) = match fd_index {
        0 => (c.std_input == ExecInput::NamedFd, "stdin"),
        1 => (c.std_output == ExecOutput::NamedFd, "stdout"),
        2 => (c.std_error == ExecOutput::NamedFd, "stderr"),
        _ => return None,
    };
    named.then(|| c.stdio_fdname[fd_index].as_deref().unwrap_or(default))
}

/// Whether the process runs with our UID or as root.
pub fn exec_context_maintains_privileges(c: &ExecContext) -> bool {
    matches!(c.user.as_deref(), None | Some("root" | "0"))
}

pub fn exec_context_get_effective_ioprio(c: &ExecContext) -> i32 {
    const IOPRIO_WHO_PROCESS: libc::c_int = 1;
    if c.ioprio_is_set {
        return c.ioprio;
    }
    // SAFETY: takes no pointers.
    match Errno::result(unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0) }) {
        Ok(p) => ioprio_normalize(p as i32),
        Err(_) => IOPRIO_DEFAULT,
    }
}

pub fn exec_context_get_effective_mount_apivfs(c: &ExecContext) -> bool {
    c.mount_apivfs
        .unwrap_or_else(|| exec_context_with_rootfs(c))
}

pub fn exec_context_get_effective_bind_log_sockets(c: &ExecContext) -> bool {
    // LogNamespace= mounts something over /run/systemd/journal/, which amounts to the same.
    if c.log_namespace.is_some() {
        return true;
    }
    // With PrivateDevices= /dev/log is a symlink into /run/systemd/journal/.
    c.bind_log_sockets.unwrap_or_else(|| {
        exec_context_get_effective_mount_apivfs(c)
            || (exec_context_with_rootfs(c) && c.private_devices)
    })
}

pub fn exec_context_get_oom_score_adjust(c: &ExecContext) -> i32 {
    if c.oom_score_adjust_set {
        return c.oom_score_adjust;
    }
    get_oom_score_adjust().unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to read /proc/self/oom_score_adj, ignoring");
        0
    })
}

pub fn exec_context_get_coredump_filter(c: &ExecContext) -> u64 {
    if c.coredump_filter_set {
        return c.coredump_filter;
    }
    match read_one_line_file("/proc/self/coredump_filter") {
        Ok(t) => safe_atoux64(&t).unwrap_or_else(|e| {
            log_debug_errno!(
                e,
                "Failed to parse \"{t}\" from /proc/self/coredump_filter, ignoring"
            );
            COREDUMP_FILTER_MASK_DEFAULT
        }),
        Err(e) => {
            log_debug_errno!(e, "Failed to read /proc/self/coredump_filter, ignoring");
            COREDUMP_FILTER_MASK_DEFAULT
        }
    }
}

pub fn exec_context_get_nice(c: &ExecContext) -> i32 {
    if c.nice_set {
        return c.nice;
    }
    // -1 can be the priority, so only errno tells about errors.
    Errno::clear();
    // SAFETY: takes no pointers.
    let n = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    if Errno::last_raw() > 0 {
        log_debug_errno!(Errno::last(), "Failed to get process nice value, ignoring");
        return 0;
    }
    n
}

pub fn exec_context_get_cpu_sched_policy(c: &ExecContext) -> i32 {
    if c.cpu_sched_set {
        return c.cpu_sched_policy;
    }
    // SAFETY: takes no pointers.
    Errno::result(unsafe { libc::sched_getscheduler(0) }).unwrap_or_else(|e| {
        log_debug_errno!(e, "Failed to get scheduler policy, ignoring");
        libc::SCHED_OTHER
    })
}

pub fn exec_context_get_cpu_sched_priority(c: &ExecContext) -> i32 {
    if c.cpu_sched_set {
        return c.cpu_sched_priority;
    }
    let mut p = libc::sched_param { sched_priority: 0 };
    // SAFETY: the kernel only writes to `p`, which is one structure of that type.
    if let Err(e) = Errno::result(unsafe { libc::sched_getparam(0, &raw mut p) }) {
        log_debug_errno!(e, "Failed to get scheduler priority, ignoring");
        return 0;
    }
    p.sched_priority
}

pub fn exec_context_get_timer_slack_nsec(c: &ExecContext) -> u64 {
    if c.timer_slack_nsec != NSEC_INFINITY {
        return c.timer_slack_nsec;
    }
    match prctl_safe(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0) {
        Ok(r) => r.max(0) as u64,
        Err(e) => {
            log_debug_errno!(e, "Failed to get timer slack, ignoring");
            0
        }
    }
}

pub fn exec_context_get_set_login_environment(c: &ExecContext) -> bool {
    c.set_login_environment
        .unwrap_or(c.user.is_some() || c.dynamic_user || c.pam_name.is_some())
}

pub fn exec_context_get_cpu_affinity_from_numa(c: &ExecContext) -> bool {
    c.cpu_affinity_from_numa
}

/// `:EPERM` or `:kill`, or nothing for the default action.
fn syscall_action_suffix(num: i32) -> String {
    if num < 0 {
        return String::new();
    }
    seccomp_errno_or_action_to_string(num).map_or_else(|| format!(":{num}"), |e| format!(":{e}"))
}

/// By name, sorted, with errors appended like `name:EPERM`.
pub fn exec_context_get_syscall_filter(c: &ExecContext) -> Vec<String> {
    let mut l: Vec<String> = c
        .syscall_filter
        .iter()
        // With an action in an allow list the system call is denied.
        .filter(|(_, num)| !c.syscall_allow_list || **num < 0)
        .filter_map(|(id, num)| {
            let name = seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, *id)?;
            Some(format!("{name}{}", syscall_action_suffix(*num)))
        })
        .collect();
    l.sort();
    l
}

pub fn exec_context_get_syscall_archs(c: &ExecContext) -> Vec<String> {
    let mut l: Vec<String> = c
        .syscall_archs
        .iter()
        .filter_map(|a| seccomp_arch_to_string(*a))
        .map(Into::into)
        .collect();
    l.sort();
    l
}

pub fn exec_context_get_syscall_log(c: &ExecContext) -> Vec<String> {
    let names = c
        .syscall_log
        .keys()
        .filter_map(|id| seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, *id));
    let mut l: Vec<String> = names.map(Into::into).collect();
    l.sort();
    l
}

pub fn exec_context_get_address_families(c: &ExecContext) -> Vec<String> {
    let mut l: Vec<String> = c
        .address_families
        .iter()
        .filter_map(|af| af_to_name(*af))
        .map(Into::into)
        .collect();
    l.sort();
    l
}

pub fn exec_context_get_restrict_filesystems(c: &ExecContext) -> Vec<String> {
    let mut l: Vec<String> = c.restrict_filesystems.iter().cloned().collect();
    l.sort();
    l
}

pub fn exec_context_restrict_namespaces_set(c: &ExecContext) -> bool {
    c.restrict_namespaces & NAMESPACE_FLAGS_ALL != NAMESPACE_FLAGS_ALL
}

pub fn exec_context_restrict_filesystems_set(c: &ExecContext) -> bool {
    c.restrict_filesystems_allow_list || !c.restrict_filesystems.is_empty()
}

/// Whether there is a root file system other than ours.
pub fn exec_context_with_rootfs(c: &ExecContext) -> bool {
    !empty_or_root(c.root_directory.as_deref())
        || c.root_image.is_some()
        || c.root_directory_as_fd
        || c.root_mstack.is_some()
}

/// Also if RootDirectory=/ says explicitly that it is ours.
pub fn exec_context_with_rootfs_strict(c: &ExecContext) -> bool {
    c.root_directory.is_some()
        || c.root_image.is_some()
        || c.root_directory_as_fd
        || c.root_mstack.is_some()
}

pub fn exec_context_has_vpicked_extensions(c: &ExecContext) -> Result<bool> {
    let images = c.extension_images.iter().map(|i| &i.source);
    for path in images.chain(&c.extension_directories) {
        if path_uses_vpick(path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

// Dumping the state

/// Writes a line to a string, which cannot fail.
macro_rules! put {
    ($f:expr, $($arg:tt)+) => { let _ = writeln!($f, $($arg)+); };
}

fn strv_dump(f: &mut String, prefix: &str, name: &str, l: &[String]) {
    if !l.is_empty() {
        put!(f, "{prefix}{name}: {}", l.join(" "));
    }
}

fn or_empty(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or_default()
}

pub fn exec_params_dump(p: &ExecParameters, f: &mut String, prefix: &str) {
    put!(
        f,
        "{prefix}RuntimeScope: {}",
        strnull(p.runtime_scope.map(RuntimeScope::as_str))
    );
    put!(f, "{prefix}ExecFlags: {}", p.flags.bits());
    put!(
        f,
        "{prefix}SELinuxContextNetwork: {}",
        yes_no(p.selinux_context_net)
    );
    put!(
        f,
        "{prefix}CgroupPath: {}",
        strnull(p.cgroup_path.as_deref())
    );
    put!(
        f,
        "{prefix}CrededentialsDirectory: {}",
        or_empty(&p.received_credentials_directory)
    );
    put!(
        f,
        "{prefix}EncryptedCredentialsDirectory: {}",
        or_empty(&p.received_encrypted_credentials_directory)
    );
    put!(f, "{prefix}ConfirmSpawn: {}", or_empty(&p.confirm_spawn));
    put!(
        f,
        "{prefix}ShallConfirmSpawn: {}",
        yes_no(p.shall_confirm_spawn)
    );
    put!(f, "{prefix}WatchdogUSec: {}", p.watchdog_usec);
    put!(f, "{prefix}NotifySocket: {}", or_empty(&p.notify_socket));
    put!(f, "{prefix}DebugInvocation: {}", yes_no(p.debug_invocation));
    put!(
        f,
        "{prefix}FallbackSmackProcessLabel: {}",
        or_empty(&p.fallback_smack_process_label)
    );

    strv_dump(f, prefix, "FdNames", &p.fd_names);
    strv_dump(f, prefix, "Environment", &p.environment);
    // Upstream's list ends at the first prefix that is not set.
    let prefixes: Vec<String> = p.prefix.iter().map_while(Clone::clone).collect();
    strv_dump(f, prefix, "Prefix", &prefixes);
    for file in &p.open_files {
        // Upstream has names for single flags only.
        let flags = match file.flags {
            OpenFileFlags::READ_ONLY => "read-only",
            OpenFileFlags::APPEND => "append",
            OpenFileFlags::TRUNCATE => "truncate",
            OpenFileFlags::GRACEFUL => "graceful",
            _ => "(null)",
        };
        let _ = write!(f, "{prefix}OpenFile: {} {}", file.path, flags);
    }
    strv_dump(f, prefix, "FilesEnv", &p.files_env);
}

#[expect(
    clippy::too_many_lines,
    reason = "a list of all settings, mirrors exec_context_dump(), which is as long"
)]
pub fn exec_context_dump(c: &ExecContext, f: &mut String, prefix: &str) {
    put!(f, "{prefix}UMask: {:04o}", c.umask);
    put!(
        f,
        "{prefix}WorkingDirectory: {}",
        empty_to_root(c.working_directory.as_deref())
    );
    put!(
        f,
        "{prefix}RootDirectory: {}",
        empty_to_root(c.root_directory.as_deref())
    );
    put!(f, "{prefix}RootEphemeral: {}", yes_no(c.root_ephemeral));
    put!(f, "{prefix}NonBlocking: {}", yes_no(c.non_blocking));
    put!(f, "{prefix}PrivateTmp: {}", c.private_tmp);
    put!(f, "{prefix}PrivateDevices: {}", yes_no(c.private_devices));
    put!(
        f,
        "{prefix}ProtectKernelTunables: {}",
        yes_no(c.protect_kernel_tunables)
    );
    put!(
        f,
        "{prefix}ProtectKernelModules: {}",
        yes_no(c.protect_kernel_modules)
    );
    put!(
        f,
        "{prefix}ProtectKernelLogs: {}",
        yes_no(c.protect_kernel_logs)
    );
    put!(f, "{prefix}ProtectClock: {}", yes_no(c.protect_clock));
    put!(
        f,
        "{prefix}ProtectControlGroups: {}",
        c.protect_control_groups
    );
    put!(f, "{prefix}PrivateNetwork: {}", yes_no(c.private_network));
    put!(f, "{prefix}PrivateUsers: {}", c.private_users);
    put!(f, "{prefix}PrivatePIDs: {}", c.private_pids);
    put!(f, "{prefix}ProtectHome: {}", c.protect_home);
    put!(f, "{prefix}ProtectSystem: {}", c.protect_system);
    put!(
        f,
        "{prefix}MountAPIVFS: {}",
        yes_no(exec_context_get_effective_mount_apivfs(c))
    );
    put!(
        f,
        "{prefix}BindLogSockets: {}",
        yes_no(exec_context_get_effective_bind_log_sockets(c))
    );
    put!(f, "{prefix}IgnoreSIGPIPE: {}", yes_no(c.ignore_sigpipe));
    put!(
        f,
        "{prefix}MemoryDenyWriteExecute: {}",
        yes_no(c.memory_deny_write_execute)
    );
    put!(
        f,
        "{prefix}RestrictRealtime: {}",
        yes_no(c.restrict_realtime)
    );
    put!(
        f,
        "{prefix}RestrictSUIDSGID: {}",
        yes_no(c.restrict_suid_sgid)
    );
    put!(f, "{prefix}KeyringMode: {}", c.keyring_mode);
    let hostname = c
        .private_hostname
        .as_ref()
        .map(|h| format!(":{h}"))
        .unwrap_or_default();
    put!(
        f,
        "{prefix}ProtectHostname: {}{hostname}",
        c.protect_hostname
    );
    put!(f, "{prefix}ProtectProc: {}", c.protect_proc);
    put!(f, "{prefix}ProcSubset: {}", c.proc_subset);
    put!(f, "{prefix}MemoryTHP: {}", c.memory_thp);
    put!(f, "{prefix}PrivateBPF: {}", c.private_bpf);
    if c.private_bpf == PrivateBPF::Yes {
        put!(
            f,
            "{prefix}BPFDelegateCommands: {}",
            bpf_delegate_commands_to_string(c.bpf_delegate_commands)
        );
        put!(
            f,
            "{prefix}BPFDelegateMaps: {}",
            bpf_delegate_maps_to_string(c.bpf_delegate_maps)
        );
        put!(
            f,
            "{prefix}BPFDelegatePrograms: {}",
            bpf_delegate_programs_to_string(c.bpf_delegate_programs)
        );
        put!(
            f,
            "{prefix}BPFDelegateAttachments: {}",
            bpf_delegate_attachments_to_string(c.bpf_delegate_attachments)
        );
    }
    if let Some(b) = c.set_login_environment {
        put!(f, "{prefix}SetLoginEnvironment: {}", yes_no(b));
    }

    if let Some(image) = &c.root_image {
        put!(f, "{prefix}RootImage: {image}");
    }
    if let Some(options) = c
        .root_image_options
        .as_deref()
        .and_then(mount_options_to_string)
    {
        put!(f, "{prefix}RootImageOptions: {options}");
    }
    if !c.root_hash.is_empty() {
        put!(f, "{prefix}RootHash: {}", hexmem(&c.root_hash));
    }
    if let Some(path) = &c.root_hash_path {
        put!(f, "{prefix}RootHash: {path}");
    }
    if !c.root_hash_sig.is_empty() {
        put!(
            f,
            "{prefix}RootHashSignature: base64:{}",
            base64mem(&c.root_hash_sig)
        );
    }
    if let Some(path) = &c.root_hash_sig_path {
        put!(f, "{prefix}RootHashSignature: {path}");
    }
    if let Some(path) = &c.root_verity {
        put!(f, "{prefix}RootVerity: {path}");
    }
    if let Some(path) = &c.root_mstack {
        put!(f, "{prefix}RootMStack: {path}");
    }

    for (name, l) in [
        ("Environment", &c.environment),
        ("EnvironmentFile", &c.environment_files),
        ("PassEnvironment", &c.pass_environment),
        ("UnsetEnvironment", &c.unset_environment),
    ] {
        for e in l {
            put!(f, "{prefix}{name}: {e}");
        }
    }

    put!(
        f,
        "{prefix}RuntimeDirectoryPreserve: {}",
        c.runtime_directory_preserve_mode
    );
    for t in ExecDirectoryType::ALL {
        let d = &c.directories[*t as usize];
        put!(f, "{prefix}{t}Mode: {:04o}", d.mode);
        for i in &d.items {
            let ro = if i.flags.contains(ExecDirectoryFlags::READ_ONLY) {
                " (ro)"
            } else {
                ""
            };
            put!(f, "{prefix}{t}: {}{ro}", i.path);
            for link in &i.symlinks {
                put!(f, "{prefix}{}: {}:{link}", t.symlink_property(), i.path);
            }
        }
    }
    put!(
        f,
        "{prefix}TimeoutCleanSec: {}",
        format_timespan(c.timeout_clean_usec, USEC_PER_SEC)
    );

    if let Some(b) = c.memory_ksm {
        put!(f, "{prefix}MemoryKSM: {}", yes_no(b));
    }
    if c.nice_set {
        put!(f, "{prefix}Nice: {}", c.nice);
    }
    if c.oom_score_adjust_set {
        put!(f, "{prefix}OOMScoreAdjust: {}", c.oom_score_adjust);
    }
    if c.coredump_filter_set {
        put!(f, "{prefix}CoredumpFilter: 0x{:x}", c.coredump_filter);
    }
    for (i, limit) in c.rlimit.iter().enumerate() {
        if let Some(limit) = limit {
            let name = strnull(rlimit_to_string(i as u32));
            put!(f, "{prefix}Limit{name}: {}", limit.rlim_max);
            put!(f, "{prefix}Limit{name}Soft: {}", limit.rlim_cur);
        }
    }
    if c.ioprio_is_set {
        if let Ok(class) = ioprio_class_to_string_alloc(ioprio_prio_class(c.ioprio)) {
            put!(f, "{prefix}IOSchedulingClass: {class}");
        }
        put!(f, "{prefix}IOPriority: {}", ioprio_prio_data(c.ioprio));
    }
    if c.cpu_sched_set {
        if let Ok(policy) = sched_policy_to_string_alloc(c.cpu_sched_policy) {
            put!(f, "{prefix}CPUSchedulingPolicy: {policy}");
        }
        put!(f, "{prefix}CPUSchedulingPriority: {}", c.cpu_sched_priority);
        put!(
            f,
            "{prefix}CPUSchedulingResetOnFork: {}",
            yes_no(c.cpu_sched_reset_on_fork)
        );
    }
    if c.cpu_set.is_set() {
        put!(
            f,
            "{prefix}CPUAffinity: {}",
            cpu_set_to_range_string(&c.cpu_set)
        );
    }
    if let Some(policy) = numa_policy_get_type(&c.numa_policy) {
        put!(f, "{prefix}NUMAPolicy: {policy}");
        put!(
            f,
            "{prefix}NUMAMask: {}",
            cpu_set_to_range_string(&c.numa_policy.nodes)
        );
    }
    if c.timer_slack_nsec != NSEC_INFINITY {
        put!(f, "{prefix}TimerSlackNSec: {}", c.timer_slack_nsec);
    }

    put!(f, "{prefix}StandardInput: {}", c.std_input);
    put!(f, "{prefix}StandardOutput: {}", c.std_output);
    put!(f, "{prefix}StandardError: {}", c.std_error);
    let fd_name = |i: usize| strnull(c.stdio_fdname[i].as_deref());
    let file = |i: usize| strnull(c.stdio_file[i].as_deref());
    if c.std_input == ExecInput::NamedFd {
        put!(f, "{prefix}StandardInputFileDescriptorName: {}", fd_name(0));
    }
    if c.std_output == ExecOutput::NamedFd {
        put!(
            f,
            "{prefix}StandardOutputFileDescriptorName: {}",
            fd_name(1)
        );
    }
    if c.std_error == ExecOutput::NamedFd {
        put!(f, "{prefix}StandardErrorFileDescriptorName: {}", fd_name(2));
    }
    if c.std_input == ExecInput::File {
        put!(f, "{prefix}StandardInputFile: {}", file(0));
    }
    for (name, output, i) in [("Output", c.std_output, 1), ("Error", c.std_error, 2)] {
        let how = match output {
            ExecOutput::File => "File",
            ExecOutput::FileAppend => "FileToAppend",
            ExecOutput::FileTruncate => "FileToTruncate",
            _ => continue,
        };
        put!(f, "{prefix}Standard{name}{how}: {}", file(i));
    }

    if let Some(path) = &c.tty_path {
        put!(f, "{prefix}TTYPath: {path}");
        put!(f, "{prefix}TTYReset: {}", yes_no(c.tty_reset));
        put!(f, "{prefix}TTYVHangup: {}", yes_no(c.tty_vhangup));
        put!(
            f,
            "{prefix}TTYVTDisallocate: {}",
            yes_no(c.tty_vt_disallocate)
        );
        put!(f, "{prefix}TTYRows: {}", c.tty_rows);
        put!(f, "{prefix}TTYColumns: {}", c.tty_cols);
    }

    let logs = |o| {
        matches!(
            o,
            ExecOutput::Kmsg
                | ExecOutput::Journal
                | ExecOutput::KmsgAndConsole
                | ExecOutput::JournalAndConsole
        )
    };
    if logs(c.std_output) || logs(c.std_error) {
        if let Ok(facility) = log_facility_unshifted_to_string_alloc(c.syslog_priority >> 3) {
            put!(f, "{prefix}SyslogFacility: {facility}");
        }
        if let Ok(level) = log_level_to_string_alloc(log_pri(c.syslog_priority)) {
            put!(f, "{prefix}SyslogLevel: {level}");
        }
    }
    if let Some(level) = c.log_level_max {
        put!(
            f,
            "{prefix}LogLevelMax: {}",
            strna(log_level_to_string_alloc(level).ok().as_deref())
        );
    }
    if c.log_ratelimit.interval > 0 {
        let interval = format_timespan(c.log_ratelimit.interval, USEC_PER_SEC);
        put!(f, "{prefix}LogRateLimitIntervalSec: {interval}");
    }
    if c.log_ratelimit.burst > 0 {
        put!(f, "{prefix}LogRateLimitBurst: {}", c.log_ratelimit.burst);
    }
    if !c.log_filter_allowed_patterns.is_empty() || !c.log_filter_denied_patterns.is_empty() {
        let _ = write!(f, "{prefix}LogFilterPatterns:");
        for pattern in &c.log_filter_allowed_patterns {
            let _ = write!(f, " {pattern}");
        }
        for pattern in &c.log_filter_denied_patterns {
            let _ = write!(f, " ~{pattern}");
        }
        f.push('\n');
    }
    for field in &c.log_extra_fields {
        put!(
            f,
            "{prefix}LogExtraFields: {}",
            String::from_utf8_lossy(field)
        );
    }
    if let Some(namespace) = &c.log_namespace {
        put!(f, "{prefix}LogNamespace: {namespace}");
    }

    if c.secure_bits != 0 {
        put!(
            f,
            "{prefix}Secure Bits: {}",
            secure_bits_to_string(c.secure_bits)
        );
    }
    if c.capability_bounding_set != CAP_MASK_UNSET {
        put!(
            f,
            "{prefix}CapabilityBoundingSet: {}",
            capability_set_to_string(c.capability_bounding_set)
        );
    }
    if c.capability_ambient_set != 0 {
        put!(
            f,
            "{prefix}AmbientCapabilities: {}",
            capability_set_to_string(c.capability_ambient_set)
        );
    }
    if let Some(user) = &c.user {
        put!(f, "{prefix}User: {user}");
    }
    if let Some(group) = &c.group {
        put!(f, "{prefix}Group: {group}");
    }
    put!(f, "{prefix}DynamicUser: {}", yes_no(c.dynamic_user));
    strv_dump(f, prefix, "SupplementaryGroups", &c.supplementary_groups);
    if let Some(name) = &c.pam_name {
        put!(f, "{prefix}PAMName: {name}");
    }

    strv_dump(f, prefix, "ReadWritePaths", &c.read_write_paths);
    strv_dump(f, prefix, "ReadOnlyPaths", &c.read_only_paths);
    strv_dump(f, prefix, "InaccessiblePaths", &c.inaccessible_paths);
    strv_dump(f, prefix, "ExecPaths", &c.exec_paths);
    strv_dump(f, prefix, "NoExecPaths", &c.no_exec_paths);
    strv_dump(f, prefix, "ExecSearchPath", &c.exec_search_path);
    for mount in &c.bind_mounts {
        put!(
            f,
            "{prefix}{}: {}{}:{}:{}",
            if mount.read_only {
                "BindReadOnlyPaths"
            } else {
                "BindPaths"
            },
            if mount.ignore_enoent { "-" } else { "" },
            mount.source,
            mount.destination,
            if mount.recursive { "rbind" } else { "norbind" }
        );
    }
    for tmpfs in &c.temporary_filesystems {
        let options = tmpfs
            .options
            .as_deref()
            .filter(|o| !o.is_empty())
            .map(|o| format!(":{o}"));
        put!(
            f,
            "{prefix}TemporaryFileSystem: {}{}",
            tmpfs.path,
            options.unwrap_or_default()
        );
    }

    if let Some(id) = &c.utmp_id {
        put!(f, "{prefix}UtmpIdentifier: {id}");
    }
    for (name, ignore, label) in [
        (
            "SELinuxContext",
            c.selinux_context_ignore,
            &c.selinux_context,
        ),
        (
            "AppArmorProfile",
            c.apparmor_profile_ignore,
            &c.apparmor_profile,
        ),
        (
            "SmackProcessLabel",
            c.smack_process_label_ignore,
            &c.smack_process_label,
        ),
    ] {
        if let Some(label) = label {
            put!(
                f,
                "{prefix}{name}: {}{label}",
                if ignore { "-" } else { "" }
            );
        }
    }
    if c.personality != PERSONALITY_INVALID {
        put!(
            f,
            "{prefix}Personality: {}",
            strna(personality_to_string(c.personality))
        );
    }
    put!(f, "{prefix}LockPersonality: {}", yes_no(c.lock_personality));

    let syscall_name = |id: &i32| strna(seccomp_syscall_resolve_num_arch(SCMP_ARCH_NATIVE, *id));
    if c.syscall_filter_set || !c.syscall_filter.is_empty() {
        let items: Vec<String> = c
            .syscall_filter
            .iter()
            .map(|(id, num)| format!("{}{}", syscall_name(id), syscall_action_suffix(*num)))
            .collect();
        let invert = if c.syscall_allow_list { "" } else { "~" };
        put!(f, "{prefix}SystemCallFilter: {invert}{}", items.join(" "));
    }
    if !c.syscall_archs.is_empty() {
        let _ = write!(f, "{prefix}SystemCallArchitectures:");
        for id in &c.syscall_archs {
            let _ = write!(f, " {}", strna(seccomp_arch_to_string(*id)));
        }
        f.push('\n');
    }
    if exec_context_restrict_namespaces_set(c) {
        put!(
            f,
            "{prefix}RestrictNamespaces: {}",
            namespace_flags_to_string(c.restrict_namespaces)
        );
    }
    for fs in &c.restrict_filesystems {
        put!(f, "{prefix}RestrictFileSystems: {fs}");
    }
    if let Some(path) = &c.user_namespace_path {
        put!(f, "{prefix}UserNamespacePath: {path}");
    }
    if let Some(path) = &c.network_namespace_path {
        put!(f, "{prefix}NetworkNamespacePath: {path}");
    }
    if c.syscall_errno > 0 {
        let errno = seccomp_errno_or_action_to_string(c.syscall_errno);
        put!(
            f,
            "{prefix}SystemCallErrorNumber: {}",
            errno.map_or_else(|| c.syscall_errno.to_string(), Into::into)
        );
    }

    let options = |i: &MountImage| {
        i.mount_options
            .as_ref()
            .and_then(mount_options_to_string)
            .map(|o| format!(" {o}"))
            .unwrap_or_default()
    };
    for i in &c.mount_images {
        let minus = if i.ignore_enoent { "-" } else { "" };
        put!(
            f,
            "{prefix}MountImages: {minus}{}:{}{}",
            i.source,
            or_empty(&i.destination),
            options(i)
        );
    }
    for i in &c.extension_images {
        let minus = if i.ignore_enoent { "-" } else { "" };
        put!(
            f,
            "{prefix}ExtensionImages: {minus}{}{}",
            i.source,
            options(i)
        );
    }
    strv_dump(f, prefix, "ExtensionDirectories", &c.extension_directories);
}

pub fn exec_status_dump(s: &ExecStatus, f: &mut String, prefix: &str) {
    if s.pid <= 0 {
        return;
    }
    let timestamp = |t: &DualTimestamp| {
        format_timestamp_style(t.realtime, TimestampStyle::Us).unwrap_or_else(|| "(null)".into())
    };
    let since = |to: &DualTimestamp, from: &DualTimestamp| {
        (to.is_set() && from.is_set() && to.monotonic > from.monotonic)
            .then(|| format_timespan(to.monotonic - from.monotonic, 1))
    };

    put!(f, "{prefix}PID: {}", s.pid);
    if s.start_timestamp.is_set() {
        put!(
            f,
            "{prefix}Start Timestamp: {}",
            timestamp(&s.start_timestamp)
        );
    }
    match since(&s.handoff_timestamp, &s.start_timestamp) {
        Some(span) => {
            put!(f, "{prefix}Handoff Timestamp: {span} since start");
        }
        None => {
            put!(
                f,
                "{prefix}Handoff Timestamp: {}",
                timestamp(&s.handoff_timestamp)
            );
        }
    }
    if s.exit_timestamp.is_set() {
        if let Some(span) = since(&s.exit_timestamp, &s.handoff_timestamp) {
            put!(f, "{prefix}Exit Timestamp: {span} since handoff");
        } else if let Some(span) = since(&s.exit_timestamp, &s.start_timestamp) {
            put!(f, "{prefix}Exit Timestamp: {span} since start");
        } else {
            put!(
                f,
                "{prefix}Exit Timestamp: {}",
                timestamp(&s.exit_timestamp)
            );
        }
        put!(
            f,
            "{prefix}Exit Code: {}",
            sigchld_code_to_string(s.code).unwrap_or("(null)")
        );
        put!(f, "{prefix}Exit Status: {}", s.status);
    }
}

pub fn exec_command_dump(c: &ExecCommand, f: &mut String, prefix: &str) {
    put!(
        f,
        "{prefix}Command Line: {}",
        quote_command_line(&c.argv, ShellEscapeFlags::EMPTY)
    );
    exec_status_dump(&c.exec_status, f, &format!("{prefix}\t"));
}

pub fn exec_command_dump_list(c: &[ExecCommand], f: &mut String, prefix: &str) {
    for i in c {
        exec_command_dump(i, f, prefix);
    }
}

// Commands and their state

pub fn exec_command_reset_status_list_array(c: &mut [Vec<ExecCommand>]) {
    for i in c.iter_mut().flatten() {
        i.exec_status = ExecStatus::default();
    }
}

/// The path is the first argument as well.
pub fn exec_command_set(c: &mut ExecCommand, path: &str, args: &[&str]) {
    c.path = path.into();
    c.argv = std::iter::once(path)
        .chain(args.iter().copied())
        .map(Into::into)
        .collect();
}

pub fn exec_command_append(c: &mut ExecCommand, args: &[&str]) {
    c.argv.extend(args.iter().map(|a| String::from(*a)));
}

/// `ts` defaults to the present.
pub fn exec_status_start(s: &mut ExecStatus, pid: i32, ts: Option<&DualTimestamp>) {
    let start_timestamp = ts.copied().unwrap_or_else(DualTimestamp::now);
    *s = ExecStatus {
        pid,
        start_timestamp,
        ..Default::default()
    };
}

/// Forgets what is there if it is about another process.
fn exec_status_for(s: &mut ExecStatus, pid: i32) {
    if s.pid != pid {
        *s = ExecStatus {
            pid,
            ..Default::default()
        };
    }
}

/// With a context the utmp entry is closed as well.
pub fn exec_status_exit(
    s: &mut ExecStatus,
    context: Option<&ExecContext>,
    pid: i32,
    code: i32,
    status: i32,
) {
    exec_status_for(s, pid);
    s.exit_timestamp = DualTimestamp::now();
    s.code = code;
    s.status = status;
    if let Some(id) = context.and_then(|c| c.utmp_id.as_deref()) {
        let _ = utmp_put_dead_process(id, pid, code, status);
    }
}

pub fn exec_status_handoff(s: &mut ExecStatus, pid: i32, ts: &DualTimestamp) {
    exec_status_for(s, pid);
    s.handoff_timestamp = *ts;
}

// Runtimes

impl ExecSharedRuntime {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            tmp_dir: None,
            var_tmp_dir: None,
            netns_storage_socket: None,
            ipcns_storage_socket: None,
            userns_storage_socket: None,
            compat_netns_socket: [None, None],
        }
    }
}

/// Removes the directory again unless it is taken out.
struct TmpDir(Option<String>);

impl Drop for TmpDir {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            namespace_cleanup_tmpdir(p);
        }
    }
}

/// `None` if there is nothing to share.
fn exec_shared_runtime_make(c: &ExecContext, id: &str) -> Result<Option<ExecSharedRuntime>> {
    let connected = |t: Option<PrivateTmp>| t == Some(PrivateTmp::Connected);
    if c.user_namespace_path.is_none()
        && !exec_needs_network_namespace(c)
        && !exec_needs_ipc_namespace(c)
        && !connected(Some(c.private_tmp))
        && !connected(c.private_var_tmp)
    {
        return Ok(None);
    }

    let inaccessible = |path| prefixed_path_strv_contains(&c.inaccessible_paths, path);
    let mut tmp_dir = TmpDir(None);
    if connected(Some(c.private_tmp)) && !inaccessible("/tmp") {
        tmp_dir.0 = Some(setup_tmp_dir_one(id, "/tmp")?);
    }
    let mut var_tmp_dir = TmpDir(None);
    if connected(c.private_var_tmp) && !inaccessible("/var/tmp") && !inaccessible("/var") {
        var_tmp_dir.0 = Some(setup_tmp_dir_one(id, "/var/tmp")?);
    }

    let storage_socket = |needed: bool| needed.then(new_storage_socket).transpose();
    let mut rt = ExecSharedRuntime::new(id);
    rt.userns_storage_socket = storage_socket(c.user_namespace_path.is_some())?;
    rt.netns_storage_socket = storage_socket(exec_needs_network_namespace(c))?;
    rt.ipcns_storage_socket = storage_socket(exec_needs_ipc_namespace(c))?;
    rt.tmp_dir = tmp_dir.0.take();
    rt.var_tmp_dir = var_tmp_dir.0.take();
    Ok(Some(rt))
}

fn new_storage_socket() -> Result<[OwnedFd; 2]> {
    socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0).map(|(a, b)| [a, b])
}

/// Returns a reference to the runtime of the unit named `id`. If there is none and `create` is set, a
/// new one is made according to the settings of `u`, unless it would be empty.
pub fn exec_shared_runtime_acquire(
    m: &mut Manager,
    u: UnitIdx,
    id: &str,
    create: bool,
) -> Result<Option<Rc<ExecSharedRuntime>>> {
    if let Some(rt) = m.exec_shared_runtime_by_id.get(id).and_then(Weak::upgrade) {
        m.exec_shared_runtime_unclaimed
            .retain(|r| !Rc::ptr_eq(r, &rt));
        return Ok(Some(rt));
    }
    if !create {
        return Ok(None);
    }
    let Some(rt) = exec_shared_runtime_make(m[u].exec(), id)? else {
        return Ok(None);
    };
    let rt = Rc::new(rt);
    m.exec_shared_runtime_by_id
        .insert(id.into(), Rc::downgrade(&rt));
    Ok(Some(rt))
}

/// Drops the reference, and with the last one the directories go away, too.
fn exec_shared_runtime_destroy(rt: Option<Rc<ExecSharedRuntime>>) {
    if let Some(rt) = rt.and_then(Rc::into_inner) {
        destroy_tree(rt.tmp_dir.as_deref());
        destroy_tree(rt.var_tmp_dir.as_deref());
    }
}

/// Keeps what was deserialized until a unit claims it, or `exec_shared_runtime_vacuum()`.
fn exec_shared_runtime_add_unclaimed(m: &mut Manager, rt: ExecSharedRuntime) {
    let rt = Rc::new(rt);
    m.exec_shared_runtime_by_id
        .insert(rt.id.clone(), Rc::downgrade(&rt));
    m.exec_shared_runtime_unclaimed.push(rt);
}

pub fn exec_shared_runtime_serialize(m: &Manager, f: &mut String, fds: &mut FdSet) -> Result {
    for rt in m
        .exec_shared_runtime_by_id
        .values()
        .filter_map(Weak::upgrade)
    {
        // Added in one piece, so that an error leaves no half of a line behind.
        let mut entry = format!("exec-runtime={}", rt.id);
        if let Some(dir) = &rt.tmp_dir {
            entry += &format!(" tmp-dir={dir}");
        }
        if let Some(dir) = &rt.var_tmp_dir {
            entry += &format!(" var-tmp-dir={dir}");
        }
        for (name, socket) in [
            ("userns", &rt.userns_storage_socket),
            ("netns", &rt.netns_storage_socket),
            ("ipcns", &rt.ipcns_storage_socket),
        ] {
            for (i, fd) in socket.iter().flatten().enumerate() {
                entry += &format!(" {name}-socket-{i}={}", fds.put_dup(fd.as_fd())?);
            }
        }
        f.push_str(&entry);
        f.push('\n');
    }
    Ok(())
}

/// The format of v237 and older, where this was part of the unit. Returns whether the key was
/// understood. Units that shared the runtime get one each.
pub fn exec_shared_runtime_deserialize_compat(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result<bool> {
    if !matches!(
        key,
        "tmp-dir" | "var-tmp-dir" | "netns-socket-0" | "netns-socket-1"
    ) {
        return Ok(false);
    }
    let id = m[u].id.clone();
    if id.is_empty() {
        log_unit_debug!(m, u, "Invocation ID not found. Dropping runtime parameter.");
        return Ok(false);
    }

    let i = match m
        .exec_shared_runtime_unclaimed
        .iter()
        .position(|rt| rt.id == id)
    {
        Some(i) => i,
        None => {
            exec_shared_runtime_add_unclaimed(m, ExecSharedRuntime::new(&id));
            m.exec_shared_runtime_unclaimed.len() - 1
        }
    };
    let weak = m.exec_shared_runtime_by_id.shift_remove(&id);
    // Nobody can have claimed it while units are being deserialized. Rc::get_mut() wants the weak
    // references gone too.
    drop(weak);
    let rc = &mut m.exec_shared_runtime_unclaimed[i];
    let known = match (Rc::get_mut(rc), key) {
        (Some(rt), "tmp-dir") => {
            rt.tmp_dir = Some(value.into());
            true
        }
        (Some(rt), "var-tmp-dir") => {
            rt.var_tmp_dir = Some(value.into());
            true
        }
        (Some(rt), _) => {
            let end = usize::from(key.ends_with('1'));
            rt.compat_netns_socket[end] = deserialize_fd(fds, value).ok();
            let ok = rt.compat_netns_socket[end].is_some();
            if let [a @ Some(_), b @ Some(_)] = &mut rt.compat_netns_socket {
                rt.netns_storage_socket = a.take().zip(b.take()).map(|(a, b)| [a, b]);
            }
            ok
        }
        (None, _) => false,
    };
    let weak = Rc::downgrade(rc);
    m.exec_shared_runtime_by_id.insert(id, weak);
    Ok(known)
}

/// Splits off ` key=value` if that comes next. The fields have a fixed order.
fn next_field<'a>(p: &mut &'a str, key: &str) -> Option<&'a str> {
    let v = p.strip_prefix(key)?;
    let (value, rest) = v.split_once(' ').unwrap_or((v, ""));
    *p = rest;
    Some(value)
}

pub fn exec_shared_runtime_deserialize_one(
    m: &mut Manager,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    let (id, mut p) = value.split_once(' ').unwrap_or((value, ""));
    let mut rt = ExecSharedRuntime::new(id);
    rt.tmp_dir = next_field(&mut p, "tmp-dir=").map(Into::into);
    rt.var_tmp_dir = next_field(&mut p, "var-tmp-dir=").map(Into::into);

    let mut pair = |keys: [&str; 2]| -> Result<Option<[OwnedFd; 2]>> {
        let mut end = |key| {
            next_field(&mut p, key)
                .map(|v| deserialize_fd(fds, v))
                .transpose()
        };
        let (a, b) = (end(keys[0])?, end(keys[1])?);
        Ok(a.zip(b).map(|(a, b)| [a, b]))
    };
    rt.userns_storage_socket = pair(["userns-socket-0=", "userns-socket-1="])?;
    rt.netns_storage_socket = pair(["netns-socket-0=", "netns-socket-1="])?;
    rt.ipcns_storage_socket = pair(["ipcns-socket-0=", "ipcns-socket-1="])?;

    if m.exec_shared_runtime_by_id
        .get(id)
        .is_some_and(|w| w.strong_count() > 0)
    {
        return Err(log_debug_errno!(
            Errno::EEXIST,
            "Failed to add exec-runtime"
        ));
    }
    exec_shared_runtime_add_unclaimed(m, rt);
    Ok(())
}

/// Drops the runtimes that no unit refers to, after a reload. Their directories stay.
pub fn exec_shared_runtime_vacuum(m: &mut Manager) {
    m.exec_shared_runtime_unclaimed.clear();
    m.exec_shared_runtime_by_id
        .retain(|_, rt| rt.strong_count() > 0);
}

/// `None` if there is nothing in it.
pub fn exec_runtime_make(
    m: &Manager,
    u: UnitIdx,
    shared: Option<Rc<ExecSharedRuntime>>,
    creds: Option<DynamicCreds>,
) -> Result<Option<ExecRuntime>> {
    const EPHEMERAL_TREES: &str = "/var/lib/systemd/ephemeral-trees";
    let mut rt = ExecRuntime::default();
    if exec_needs_ephemeral(m[u].exec()) {
        mkdir_p(EPHEMERAL_TREES, 0o755)?;
        rt.ephemeral_copy = Some(tempfn_random_child(Some(EPHEMERAL_TREES), Some(&m[u].id))?);
        rt.ephemeral_storage_socket = Some(new_storage_socket()?);
    } else if shared.is_none() && creds.is_none() {
        return Ok(None);
    }
    rt.shared = shared;
    rt.dynamic_creds = creds;
    Ok(Some(rt))
}

/// For units that go away without being stopped, as in a reload: only the references are dropped.
pub fn exec_runtime_free(rt: Option<Box<ExecRuntime>>) {
    if let Some(rt) = rt {
        dynamic_creds_unref(rt.dynamic_creds);
        destroy_tree(rt.ephemeral_copy.as_deref());
    }
}

/// Drops the runtime, and removes what nobody else uses anymore.
pub fn exec_runtime_destroy(_m: &mut Manager, rt: Option<Box<ExecRuntime>>) {
    if let Some(mut rt) = rt {
        exec_shared_runtime_destroy(rt.shared.take());
        dynamic_creds_destroy(rt.dynamic_creds.take());
        exec_runtime_free(Some(rt));
    }
}

// Directories

/// For a directory that is there already, adds the symlink and the flags.
pub fn exec_directory_add(
    d: &mut ExecDirectory,
    path: &str,
    symlink: Option<&str>,
    flags: ExecDirectoryFlags,
) -> Result {
    let symlink = symlink.map(String::from);
    match d.items.iter_mut().find(|i| path_equal(&i.path, path)) {
        Some(existing) => {
            existing.symlinks.extend(symlink);
            existing.flags |= flags;
        }
        None => d.items.push(ExecDirectoryItem {
            path: path.into(),
            symlinks: symlink.into_iter().collect(),
            flags,
            idmapped: false,
        }),
    }
    Ok(())
}

/// Puts parents in front of their children, as they have to be created first. The latter only get
/// created: whatever is done to a parent includes them.
pub fn exec_directory_sort(d: &mut ExecDirectory) {
    d.items.sort_by(|a, b| path_compare(&a.path, &b.path));
    for i in 1..d.items.len() {
        let (before, rest) = d.items.split_at_mut(i);
        if before
            .iter()
            .any(|j| path_startswith(&rest[0].path, &j.path).is_some())
        {
            rest[0].flags |= ExecDirectoryFlags::ONLY_CREATE;
        }
    }
}

pub fn exec_clean_mask_from_string(s: &str) -> Option<ExecCleanMask> {
    match s {
        "all" => Some(ExecCleanMask::all()),
        "fdstore" => Some(ExecCleanMask::FDSTORE),
        _ => {
            let t = ExecDirectoryType::ALL
                .iter()
                .find(|t| exec_resource_type_to_string(**t) == s)?;
            Some(ExecCleanMask::from_bits_truncate(1 << *t as u32))
        }
    }
}

/// The name of the resource, e.g. `runtime`. Also used for things that are not directories, such as
/// the timestamp files of timers.
pub fn exec_resource_type_to_string(t: ExecDirectoryType) -> &'static str {
    match t {
        ExecDirectoryType::Runtime => "runtime",
        ExecDirectoryType::State => "state",
        ExecDirectoryType::Cache => "cache",
        ExecDirectoryType::Logs => "logs",
        ExecDirectoryType::Configuration => "configuration",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::{ManagerTestRunFlags, manager_new};
    use crate::unit::unit_new_for_name;

    #[test]
    fn directories_are_sorted_and_merged() {
        let mut d = ExecDirectory::default();
        let none = ExecDirectoryFlags::empty();
        for path in ["foo/bar", "foo", "aaa", "foobar"] {
            exec_directory_add(&mut d, path, None, none).unwrap();
        }
        exec_directory_add(&mut d, "foo/", Some("link"), ExecDirectoryFlags::READ_ONLY).unwrap();
        exec_directory_sort(&mut d);
        let paths: Vec<&str> = d.items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, ["aaa", "foo", "foo/bar", "foobar"]);
        assert_eq!(d.items[1].symlinks, ["link"]);
        assert_eq!(d.items[1].flags, ExecDirectoryFlags::READ_ONLY);
        assert_eq!(d.items[2].flags, ExecDirectoryFlags::ONLY_CREATE);
        assert_eq!(d.items[3].flags, none);
    }

    #[test]
    fn clean_mask() {
        assert_eq!(
            exec_clean_mask_from_string("state"),
            Some(ExecCleanMask::STATE)
        );
        assert_eq!(
            exec_clean_mask_from_string("fdstore"),
            Some(ExecCleanMask::FDSTORE)
        );
        assert_eq!(
            exec_clean_mask_from_string("all").map(|m| m.bits()),
            Some(0x3f)
        );
        assert_eq!(exec_clean_mask_from_string("StateDirectory"), None);
        let mut c = ExecContext::default();
        assert_eq!(exec_context_get_clean_mask(&c), ExecCleanMask::empty());
        let logs = &mut c.directories[ExecDirectoryType::Logs as usize];
        exec_directory_add(logs, "a", Some("b"), ExecDirectoryFlags::empty()).unwrap();
        assert_eq!(exec_context_get_clean_mask(&c), ExecCleanMask::LOGS);
        let prefix = [None, None, None, Some("/var/log".to_string()), None];
        let dirs = exec_context_get_clean_directories(&c, &prefix, ExecCleanMask::all());
        assert_eq!(dirs, ["/var/log/a", "/var/log/private/a", "/var/log/b"]);
    }

    #[test]
    fn control_processes_of_delegated_units() {
        let mut p = ExecParameters::default();
        let mut c = CGroupContext::default();
        let path =
            |p: &ExecParameters, c: &CGroupContext| exec_params_get_cgroup_path(p, c, "/a.slice/b");
        assert_eq!(path(&p, &c), ("/a.slice/b".into(), false));
        c.delegate_subgroup = Some("sub".into());
        p.flags = ExecFlags::CGROUP_DELEGATE;
        assert_eq!(path(&p, &c), ("/a.slice/b/sub".into(), true));
        p.flags |= ExecFlags::IS_CONTROL;
        assert_eq!(path(&p, &c), ("/a.slice/b/.control".into(), true));
        assert!(!exec_params_needs_control_subcgroup(&p));
        c.delegate_subgroup = None;
        assert_eq!(path(&p, &c), ("/a.slice/b".into(), false));
        p.flags |= ExecFlags::CONTROL_CGROUP;
        assert_eq!(path(&p, &c), ("/a.slice/b/.control".into(), true));
        assert!(exec_params_needs_control_subcgroup(&p));
    }

    fn manager() -> Box<Manager> {
        let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
        manager_new(RuntimeScope::System, flags).unwrap()
    }

    fn n_ref(rt: &Rc<ExecSharedRuntime>) -> usize {
        Rc::strong_count(rt)
    }

    #[test]
    fn shared_runtime_lasts_until_the_last_unit_drops_it() {
        let m = &mut *manager();
        let u = unit_new_for_name(m, "a.service").unwrap();
        assert!(
            exec_shared_runtime_acquire(m, u, "a.service", true)
                .unwrap()
                .is_none()
        );
        m[u].exec_mut().private_network = true;
        assert!(
            exec_shared_runtime_acquire(m, u, "a.service", false)
                .unwrap()
                .is_none()
        );

        let a = exec_shared_runtime_acquire(m, u, "a.service", true)
            .unwrap()
            .unwrap();
        assert!(
            a.netns_storage_socket.is_some()
                && a.ipcns_storage_socket.is_none()
                && a.tmp_dir.is_none()
        );
        let b = exec_shared_runtime_acquire(m, u, "a.service", false)
            .unwrap()
            .unwrap();
        assert!(Rc::ptr_eq(&a, &b) && n_ref(&a) == 2);
        exec_shared_runtime_destroy(Some(a));
        assert_eq!(n_ref(&b), 1);
        exec_shared_runtime_destroy(Some(b));
        assert!(
            exec_shared_runtime_acquire(m, u, "a.service", false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn shared_runtime_survives_a_reload_if_a_unit_claims_it() {
        let m = &mut *manager();
        let u = unit_new_for_name(m, "a.service").unwrap();
        m[u].exec_mut().private_ipc = true;
        let mut a = exec_shared_runtime_make(m[u].exec(), "a.service")
            .unwrap()
            .unwrap();
        a.tmp_dir = Some("/tmp/x".into());
        exec_shared_runtime_add_unclaimed(m, a);
        exec_shared_runtime_add_unclaimed(m, ExecSharedRuntime::new("b.service"));

        let (mut f, mut fds) = (String::new(), FdSet::new());
        exec_shared_runtime_serialize(m, &mut f, &mut fds).unwrap();
        exec_shared_runtime_vacuum(m);
        assert!(m.exec_shared_runtime_by_id.is_empty());
        for line in f.lines() {
            exec_shared_runtime_deserialize_one(
                m,
                line.strip_prefix("exec-runtime=").unwrap(),
                &mut fds,
            )
            .unwrap();
        }
        assert!(fds.is_empty());
        assert_eq!(
            exec_shared_runtime_deserialize_one(m, "a.service", &mut fds),
            Err(Errno::EEXIST),
            "there is one already"
        );

        let a = exec_shared_runtime_acquire(m, u, "a.service", false)
            .unwrap()
            .unwrap();
        assert_eq!((n_ref(&a), a.tmp_dir.as_deref()), (1, Some("/tmp/x")));
        assert!(a.ipcns_storage_socket.is_some() && a.netns_storage_socket.is_none());
        exec_shared_runtime_vacuum(m);
        assert_eq!(
            m.exec_shared_runtime_by_id.keys().collect::<Vec<_>>(),
            ["a.service"]
        );
    }

    #[test]
    fn shared_runtime_of_old_versions() {
        let m = &mut *manager();
        let u = unit_new_for_name(m, "a.service").unwrap();
        let [a, b] = new_storage_socket().unwrap();
        let mut fds = FdSet::new();
        let (a, b) = (fds.put(a).to_string(), fds.put(b).to_string());
        let mut set = |m: &mut Manager, key, value| {
            exec_shared_runtime_deserialize_compat(m, u, key, value, &mut fds)
        };
        assert_eq!(set(m, "tmp-dir", "/tmp/x"), Ok(true));
        assert_eq!(set(m, "netns-socket-0", &a), Ok(true));
        assert_eq!(set(m, "netns-socket-1", &b), Ok(true));
        assert_eq!(set(m, "netns-socket-1", "nonsense"), Ok(false));
        assert_eq!(set(m, "something-else", "x"), Ok(false));
        let rt = exec_shared_runtime_acquire(m, u, "a.service", false)
            .unwrap()
            .unwrap();
        assert!(rt.netns_storage_socket.is_some());
        assert_eq!(rt.tmp_dir.as_deref(), Some("/tmp/x"));
    }

    #[test]
    fn status_of_another_process_is_forgotten() {
        let mut s = ExecStatus::default();
        exec_status_start(&mut s, 7, None);
        exec_status_handoff(&mut s, 7, &DualTimestamp::now());
        assert!(s.start_timestamp.is_set() && s.handoff_timestamp.is_set());
        exec_status_exit(&mut s, None, 8, 1, 2);
        assert_eq!(
            (s.pid, s.code, s.status, s.start_timestamp.is_set()),
            (8, 1, 2, false)
        );
    }
}
