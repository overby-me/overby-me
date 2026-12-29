//! `src/systemctl/systemctl.c`: the command line.

use std::ffi::OsString;

use sd_basic::argv_util::invoked_as;
use sd_basic::capsule_util::capsule_name_is_valid;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::image_policy::{ImagePolicy, parse_image_policy_argument};
use sd_basic::install::{UnitFilePresetMode, UnitFileState};
use sd_basic::parse_util::{safe_atoi, safe_atou, safe_atou_full};
use sd_basic::path_util::{empty_or_root, path_is_safe, path_simplify};
use sd_basic::proc_cmdline::proc_cmdline;
use sd_basic::string_util::{StringSafeFlags, string_is_safe, strstrip};
use sd_basic::time::{
    TimestampStyle, USEC_INFINITY, Usec, parse_sec, parse_timestamp, timestamp_is_set,
    timestamp_style_from_string, timestamp_style_to_string,
};
use sd_basic::unit_def::*;
use sd_basic::{
    Errno, Result, log_error, log_error_errno, log_error_errno_field, log_info, log_notice,
};
use sd_bus::{Bus, RuntimeScope};
use sd_bus_shared::bus_print_properties::BusPrintPropertyFlags;
use sd_bus_shared::bus_util::BusTransport;
use sd_bus_shared::parse_argument::{parse_machine_argument, parse_signal_argument};
use sd_shared::build::version;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    self, Opt, OptionParser, option, option_long, option_namespace, option_short,
};
use sd_shared::output_mode::OutputMode;
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_boolean_argument, parse_path_argument, parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_group,
};
use sd_varlink::json::FormatFlags;

use crate::add_dependency::verb_add_dependency;
use crate::cancel_job::verb_cancel;
use crate::clean_or_freeze::verb_clean_or_freeze;
use crate::compat_halt::halt_parse_argv;
use crate::compat_shutdown::shutdown_parse_argv;
use crate::daemon_reload::verb_daemon_reload;
use crate::edit::{verb_cat, verb_edit};
use crate::enable::verb_enable;
use crate::is_active::{verb_is_active, verb_is_failed};
use crate::is_enabled::verb_is_enabled;
use crate::is_system_running::verb_is_system_running;
use crate::kill::verb_kill;
use crate::list_dependencies::verb_list_dependencies;
use crate::list_jobs::verb_list_jobs;
use crate::list_machines::verb_list_machines;
use crate::list_unit_files::verb_list_unit_files;
use crate::list_units::{
    verb_list_automounts, verb_list_paths, verb_list_sockets, verb_list_timers, verb_list_units,
};
use crate::log_setting::{verb_log_setting, verb_service_log_setting};
use crate::logind::help_boot_loader_entry;
use crate::mount::{verb_bind, verb_mount_image};
use crate::preset_all::verb_preset_all;
use crate::reset_failed::verb_reset_failed;
use crate::service_watchdogs::verb_service_watchdogs;
use crate::set_default::{verb_get_default, verb_set_default};
use crate::set_environment::{
    verb_import_environment, verb_set_environment, verb_show_environment,
};
use crate::set_property::verb_set_property;
use crate::show::verb_show;
use crate::start_special::{verb_start_special, verb_start_system_special};
use crate::start_unit::verb_start;
use crate::switch_root::verb_switch_root;
use crate::trivial_method::verb_trivial_method;
use crate::whoami::verb_whoami;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Systemctl,
    Halt,
    Poweroff,
    Reboot,
    Kexec,
    SoftReboot,
    Exit,
    Sleep,
    Suspend,
    Hibernate,
    HybridSleep,
    SuspendThenHibernate,
    Rescue,
    Emergency,
    Default,
    CancelShutdown,
    ShowShutdown,
    SystemctlShowShutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dependency {
    Forward,
    Reverse,
    After,
    Before,
}

/// What the command line says, upstream's `arg_*`, and the connections.
pub struct Context {
    pub types: Vec<String>,
    pub states: Vec<String>,
    /// `None` is for all, an empty list for none.
    pub properties: Option<Vec<String>>,
    pub all: bool,
    pub dependency: Dependency,
    pub job_mode: Option<String>,
    pub runtime_scope: RuntimeScope,
    pub wait: bool,
    pub no_block: bool,
    /// `None` is yes, but gives way to --quiet.
    pub legend: Option<bool>,
    pub pager_flags: PagerFlags,
    pub no_wtmp: bool,
    pub no_sync: bool,
    pub no_wall: bool,
    pub no_reload: bool,
    pub print_flags: BusPrintPropertyFlags,
    pub show_types: bool,
    /// `None` is only if there is a terminal.
    pub check_inhibitors: Option<bool>,
    pub dry_run: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub no_warn: bool,
    pub full: bool,
    pub recursive: bool,
    pub with_dependencies: bool,
    pub show_transaction: bool,
    pub force: u32,
    pub ask_password: bool,
    pub runtime: bool,
    pub preset_mode: UnitFilePresetMode,
    pub wall: Vec<String>,
    pub kill_whom: Option<String>,
    pub signal: i32,
    pub kill_value: Option<i32>,
    pub root: Option<String>,
    pub image: Option<String>,
    /// 0 is right away, USEC_INFINITY leaves it to logind.
    pub when: Usec,
    pub stdin: bool,
    pub reboot_argument: Option<String>,
    pub kernel_cmdline: Option<String>,
    pub reuse_kernel_cmdline: Option<String>,
    pub action: Action,
    pub transport: BusTransport,
    pub host: Option<String>,
    pub lines: u32,
    pub output: OutputMode,
    pub plain: bool,
    pub firmware_setup: bool,
    pub boot_loader_menu: Usec,
    pub boot_loader_entry: Option<String>,
    pub now: bool,
    pub jobs_before: bool,
    pub jobs_after: bool,
    pub clean_what: Vec<String>,
    pub timestamp_style: TimestampStyle,
    pub read_only: bool,
    pub mkdir: bool,
    pub marked: bool,
    pub drop_in: Option<String>,
    pub image_policy: Option<ImagePolicy>,
    pub kill_subgroup: Option<String>,

    /// By `BusFocus`.
    pub buses: [Option<Bus>; 2],
    /// Whether the manager can look up units by pidfd, as far as we know.
    pub use_pidfd: bool,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            types: vec![],
            states: vec![],
            properties: None,
            all: false,
            dependency: Dependency::Forward,
            job_mode: None,
            runtime_scope: RuntimeScope::System,
            wait: false,
            no_block: false,
            legend: None,
            pager_flags: PagerFlags::empty(),
            no_wtmp: false,
            no_sync: false,
            no_wall: false,
            no_reload: false,
            print_flags: BusPrintPropertyFlags::empty(),
            show_types: false,
            check_inhibitors: None,
            dry_run: false,
            quiet: false,
            verbose: false,
            no_warn: false,
            full: false,
            recursive: false,
            with_dependencies: false,
            show_transaction: false,
            force: 0,
            ask_password: false,
            runtime: false,
            preset_mode: UnitFilePresetMode::Full,
            wall: vec![],
            kill_whom: None,
            signal: libc::SIGTERM,
            kill_value: None,
            root: None,
            image: None,
            when: 0,
            stdin: false,
            reboot_argument: None,
            kernel_cmdline: None,
            reuse_kernel_cmdline: None,
            action: Action::Systemctl,
            transport: BusTransport::Local,
            host: None,
            lines: 10,
            output: OutputMode::Short,
            plain: false,
            firmware_setup: false,
            boot_loader_menu: USEC_INFINITY,
            boot_loader_entry: None,
            now: false,
            jobs_before: false,
            jobs_after: false,
            clean_what: vec![],
            timestamp_style: TimestampStyle::Pretty,
            read_only: false,
            mkdir: false,
            marked: false,
            drop_in: None,
            image_policy: None,
            kill_subgroup: None,
            buses: [None, None],
            use_pidfd: true,
        }
    }
}

impl Context {
    pub fn job_mode(&self) -> &str {
        self.job_mode.as_deref().unwrap_or("replace")
    }

    pub fn show_legend(&self) -> bool {
        self.legend != Some(false)
    }

    pub fn is_system(&self) -> bool {
        self.runtime_scope == RuntimeScope::System
    }
}

const NONE: VerbFlags = VerbFlags::empty();
const ONLINE: VerbFlags = VerbFlags::ONLINE_ONLY;

const fn compat_command(
    names: &'static [&'static str],
    abstract_: &'static str,
    argspec: &'static [&'static str],
    footer: &'static str,
    man_pages: &'static [&'static str],
    option_namespace: &'static str,
) -> Item<Context> {
    command(CommandDescription {
        names,
        abstract_,
        argspec,
        footer,
        man_pages,
        option_namespace: Some(option_namespace),
        ..CommandDescription::EMPTY
    })
}

pub static CLI: Cli<Context> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

static ITEMS: &[Item<Context>] = &[
    command(CommandDescription {
        names: &["systemctl"],
        abstract_: "Query or send control commands to the system manager.",
        man_pages: &["systemctl(1)"],
        option_namespace: Some("systemctl"),
        ..CommandDescription::EMPTY
    }),
    verb_group("Unit Commands"),
    verb(
        verb_list_units,
        "list-units",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE.union(VerbFlags::DEFAULT),
        "List units currently in memory",
    ),
    verb(
        verb_list_automounts,
        "list-automounts",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "List automount units currently in memory, ordered by path",
    ),
    verb(
        verb_list_paths,
        "list-paths",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "List path units currently in memory, ordered by path",
    ),
    verb(
        verb_list_sockets,
        "list-sockets",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "List socket units currently in memory, ordered by address",
    ),
    verb(
        verb_list_timers,
        "list-timers",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "List timer units currently in memory, ordered by next elapse",
    ),
    verb(
        verb_is_active,
        "is-active",
        &["PATTERN…"],
        2,
        VERB_ANY,
        ONLINE,
        "Check whether units are active",
    ),
    verb(
        verb_is_failed,
        "is-failed",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Check whether units are failed or system is in degraded state",
    ),
    verb(
        verb_show,
        "status",
        &["[PATTERN…|PID…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Show runtime status of one or more units",
    ),
    verb(
        verb_show,
        "show",
        &["[PATTERN…|JOB…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Show properties of one or more units/jobs or the manager",
    ),
    verb(
        verb_cat,
        "cat",
        &["PATTERN…"],
        2,
        VERB_ANY,
        ONLINE,
        "Show files and drop-ins of specified units",
    ),
    verb(
        verb_show,
        "help",
        &["PATTERN…|PID…"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Show manual for one or more units",
    ),
    verb(
        verb_list_dependencies,
        "list-dependencies",
        &["[UNIT…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Recursively show units which are required or wanted by the units or by which those units are required or wanted",
    ),
    verb(
        verb_start,
        "start",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Start (activate) one or more units",
    ),
    verb(
        verb_start,
        "stop",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Stop (deactivate) one or more units",
    ),
    verb(
        verb_start,
        "reload",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Reload one or more units",
    ),
    verb(
        verb_start,
        "restart",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Start or restart one or more units",
    ),
    verb(
        verb_start,
        "try-restart",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Restart one or more units if active",
    ),
    verb(
        verb_start,
        "enqueue-marked",
        &[],
        1,
        1,
        ONLINE,
        "Enqueue jobs for all marked units",
    ),
    verb(
        verb_start,
        "reload-or-restart",
        &["UNIT…"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Reload one or more units if possible, otherwise start or restart",
    ),
    verb(
        verb_start,
        "try-reload-or-restart",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "If active, reload one or more units, if supported, otherwise restart",
    ),
    verb(
        verb_start,
        "isolate",
        &["UNIT"],
        2,
        2,
        ONLINE,
        "Start one unit and stop all others",
    ),
    verb(
        verb_kill,
        "kill",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Send signal to processes of a unit",
    ),
    verb(
        verb_clean_or_freeze,
        "clean",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Clean runtime, cache, state, logs or configuration of unit",
    ),
    verb(
        verb_clean_or_freeze,
        "freeze",
        &["PATTERN…"],
        2,
        VERB_ANY,
        ONLINE,
        "Freeze execution of unit processes",
    ),
    verb(
        verb_clean_or_freeze,
        "thaw",
        &["PATTERN…"],
        2,
        VERB_ANY,
        ONLINE,
        "Resume execution of a frozen unit",
    ),
    verb(
        verb_set_property,
        "set-property",
        &["UNIT PROPERTY=VALUE…"],
        3,
        VERB_ANY,
        ONLINE,
        "Sets one or more properties of a unit",
    ),
    verb(
        verb_bind,
        "bind",
        &["UNIT PATH [PATH]"],
        3,
        4,
        ONLINE,
        "Bind-mount a path from the host into a unit's namespace",
    ),
    verb(
        verb_mount_image,
        "mount-image",
        &["UNIT PATH [PATH [OPTS]]"],
        4,
        5,
        ONLINE,
        "Mount an image from the host into a unit's namespace",
    ),
    verb(
        verb_service_log_setting,
        "service-log-level",
        &["SERVICE [LEVEL]"],
        2,
        3,
        ONLINE,
        "Get/set logging threshold for service",
    ),
    verb(
        verb_service_log_setting,
        "service-log-target",
        &["SERVICE [TARGET]"],
        2,
        3,
        ONLINE,
        "Get/set logging target for service",
    ),
    verb(
        verb_reset_failed,
        "reset-failed",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Reset failed state for all, one, or more units",
    ),
    verb(
        verb_whoami,
        "whoami",
        &["[PID…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Return unit caller or specified PIDs are part of",
    ),
    verb_group("Unit File Commands"),
    verb(
        verb_list_unit_files,
        "list-unit-files",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        NONE,
        "List installed unit files",
    ),
    verb(
        verb_enable,
        "enable",
        &["[UNIT…|PATH…]"],
        2,
        VERB_ANY,
        NONE,
        "Enable one or more unit files",
    ),
    verb(
        verb_enable,
        "disable",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Disable one or more unit files",
    ),
    verb(
        verb_enable,
        "reenable",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Reenable one or more unit files",
    ),
    verb(
        verb_enable,
        "preset",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Enable/disable one or more unit files based on preset configuration",
    ),
    verb(
        verb_preset_all,
        "preset-all",
        &[],
        VERB_ANY,
        1,
        NONE,
        "Enable/disable all unit files based on preset configuration",
    ),
    verb(
        verb_is_enabled,
        "is-enabled",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Check whether unit files are enabled",
    ),
    verb(
        verb_enable,
        "mask",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Mask one or more units",
    ),
    verb(
        verb_enable,
        "unmask",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Unmask one or more units",
    ),
    verb(
        verb_enable,
        "link",
        &["PATH…"],
        2,
        VERB_ANY,
        NONE,
        "Link one or more units files into the search path",
    ),
    verb(
        verb_enable,
        "revert",
        &["UNIT…"],
        2,
        VERB_ANY,
        NONE,
        "Revert one or more unit files to vendor version",
    ),
    verb(
        verb_add_dependency,
        "add-wants",
        &["TARGET UNIT…"],
        3,
        VERB_ANY,
        NONE,
        "Add 'Wants' dependency for the target on specified one or more units",
    ),
    verb(
        verb_add_dependency,
        "add-requires",
        &["TARGET UNIT…"],
        3,
        VERB_ANY,
        NONE,
        "Add 'Requires' dependency for the target on specified one or more units",
    ),
    verb(
        verb_edit,
        "edit",
        &["UNIT…"],
        2,
        VERB_ANY,
        ONLINE,
        "Edit one or more unit files",
    ),
    verb(
        verb_get_default,
        "get-default",
        &[],
        VERB_ANY,
        1,
        NONE,
        "Get the name of the default target",
    ),
    verb(
        verb_set_default,
        "set-default",
        &["TARGET"],
        2,
        2,
        NONE,
        "Set the default target",
    ),
    verb_group("Machine Commands"),
    verb(
        verb_list_machines,
        "list-machines",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "List local containers and host",
    ),
    verb_group("Job Commands"),
    verb(
        verb_list_jobs,
        "list-jobs",
        &["[PATTERN…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "List jobs",
    ),
    verb(
        verb_cancel,
        "cancel",
        &["[JOB…]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Cancel all, one, or more jobs",
    ),
    verb_group("Environment Commands"),
    verb(
        verb_show_environment,
        "show-environment",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Dump environment",
    ),
    verb(
        verb_set_environment,
        "set-environment",
        &["VARIABLE=VALUE…"],
        2,
        VERB_ANY,
        ONLINE,
        "Set one or more environment variables",
    ),
    verb(
        verb_set_environment,
        "unset-environment",
        &["VARIABLE…"],
        2,
        VERB_ANY,
        ONLINE,
        "Unset one or more environment variables",
    ),
    verb(
        verb_import_environment,
        "import-environment",
        &["VARIABLE…"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Import all or some environment variables",
    ),
    verb_group("Manager State Commands"),
    verb(
        verb_daemon_reload,
        "daemon-reload",
        &[],
        1,
        1,
        ONLINE,
        "Reload systemd manager configuration",
    ),
    verb(
        verb_daemon_reload,
        "daemon-reexec",
        &[],
        1,
        1,
        ONLINE,
        "Reexecute systemd manager",
    ),
    verb(
        verb_log_setting,
        "log-level",
        &["[LEVEL]"],
        VERB_ANY,
        2,
        ONLINE,
        "Get/set logging threshold for manager",
    ),
    verb(
        verb_log_setting,
        "log-target",
        &["[TARGET]"],
        VERB_ANY,
        2,
        ONLINE,
        "Get/set logging target for manager",
    ),
    verb(
        verb_service_watchdogs,
        "service-watchdogs",
        &["[BOOL]"],
        VERB_ANY,
        2,
        ONLINE,
        "Get/set service watchdog state",
    ),
    verb_group("System Commands"),
    verb(
        verb_is_system_running,
        "is-system-running",
        &[],
        VERB_ANY,
        1,
        NONE,
        "Check whether system is fully running",
    ),
    verb(
        verb_start_special,
        "default",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Enter system default mode",
    ),
    verb(
        verb_start_system_special,
        "rescue",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Enter system rescue mode",
    ),
    verb(
        verb_start_system_special,
        "emergency",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Enter system emergency mode",
    ),
    verb(
        verb_start_system_special,
        "halt",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Shut down and halt the system",
    ),
    verb(
        verb_start_system_special,
        "poweroff",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Shut down and power-off the system",
    ),
    verb(
        verb_start_system_special,
        "reboot",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Shut down and reboot the system",
    ),
    verb(
        verb_start_system_special,
        "kexec",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Shut down and reboot the system with kexec",
    ),
    verb(
        verb_start_system_special,
        "soft-reboot",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Shut down and reboot userspace",
    ),
    verb(
        verb_start_special,
        "exit",
        &["[EXIT_CODE]"],
        VERB_ANY,
        2,
        ONLINE,
        "Request user instance or container exit",
    ),
    verb(
        verb_switch_root,
        "switch-root",
        &["[ROOT [INIT]]"],
        VERB_ANY,
        VERB_ANY,
        ONLINE,
        "Change to a different root file system",
    ),
    verb(
        verb_start_system_special,
        "sleep",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Put the system to sleep (through one of the operations below)",
    ),
    verb(
        verb_start_system_special,
        "suspend",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Suspend the system",
    ),
    verb(
        verb_start_system_special,
        "hibernate",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Hibernate the system",
    ),
    verb(
        verb_start_system_special,
        "hybrid-sleep",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Hibernate and suspend the system",
    ),
    verb(
        verb_start_system_special,
        "suspend-then-hibernate",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "Suspend the system, wake after a period of time, and hibernate",
    ),
    verb(
        verb_trivial_method,
        "clear-jobs",
        &[],
        VERB_ANY,
        1,
        ONLINE,
        "",
    ),
    verb(verb_start, "condstop", &[], 2, VERB_ANY, ONLINE, ""),
    verb(
        verb_start,
        "reload-or-try-restart",
        &[],
        2,
        VERB_ANY,
        ONLINE,
        "",
    ),
    verb(verb_start, "force-reload", &[], 2, VERB_ANY, ONLINE, ""),
    verb(verb_start, "condreload", &[], 2, VERB_ANY, ONLINE, ""),
    verb(verb_start, "condrestart", &[], 2, VERB_ANY, ONLINE, ""),
    verb(verb_is_active, "check", &[], 2, VERB_ANY, ONLINE, ""),
    compat_command(
        &["halt"],
        "Halt the system.",
        &[],
        "This is a compatibility interface, please use the more powerful 'systemctl halt' command instead.",
        &["halt(8)"],
        "halt",
    ),
    compat_command(
        &["poweroff"],
        "Power off the system.",
        &[],
        "This is a compatibility interface, please use the more powerful 'systemctl poweroff' command instead.",
        &["poweroff(8)"],
        "halt",
    ),
    compat_command(
        &["reboot"],
        "Reboot the system.",
        &["[ARG]"],
        "This is a compatibility interface, please use the more powerful 'systemctl reboot' command instead.",
        &["reboot(8)"],
        "halt",
    ),
    compat_command(
        &["shutdown"],
        "Shut down the system.",
        &["[TIME] [WALL…]"],
        "This is a compatibility interface, please use the more powerful 'systemctl halt', \
         'systemctl poweroff', 'systemctl reboot' commands instead.",
        &["shutdown(8)"],
        "shutdown",
    ),
];

pub static OPTIONS: &[Opt] = &[
    option_namespace("systemctl"),
    options::HELP,
    options::VERSION,
    option_long("system", "", "Connect to the system service manager"),
    option_long("user", "", "Connect to the user service manager"),
    option(
        "C",
        "capsule",
        "NAME",
        "Connect to service manager of specified capsule",
    ),
    options::HOST,
    options::MACHINE,
    option("t", "type", "TYPE", "List units of a particular type"),
    option_long(
        "state",
        "STATE",
        "List units with particular LOAD or SUB or ACTIVE state",
    ),
    option_long("failed", "", "Shortcut for --state=failed"),
    option("p", "property", "NAME", "Show only properties by this name"),
    option_short("P", "NAME", "Equivalent to --value --property=NAME"),
    option(
        "a",
        "all",
        "",
        "Show all properties/all units currently in memory, including dead/empty ones. To list all units installed on the system, use 'list-unit-files' instead",
    ),
    option("l", "full", "", "Don't ellipsize unit names on output"),
    option(
        "r",
        "recursive",
        "",
        "Show unit list of host and local containers",
    ),
    option_long(
        "reverse",
        "",
        "Show reverse dependencies with 'list-dependencies'",
    ),
    option_long(
        "before",
        "",
        "Show units ordered before with 'list-dependencies'",
    ),
    option_long(
        "after",
        "",
        "Show units ordered after with 'list-dependencies'",
    ),
    option_long(
        "with-dependencies",
        "",
        "Show unit dependencies with 'status', 'cat', 'list-units', and 'list-unit-files'",
    ),
    option_long(
        "job-mode",
        "MODE",
        "Specify how to deal with already queued jobs, when queueing a new job",
    ),
    option(
        "T",
        "show-transaction",
        "",
        "When enqueuing a unit job, show full transaction",
    ),
    option_long(
        "show-types",
        "",
        "When showing sockets, explicitly show their type",
    ),
    option_long("value", "", "When showing properties, only print the value"),
    option_long(
        "check-inhibitors",
        "MODE",
        "Whether to check inhibitors before shutting down, sleeping, or hibernating",
    ),
    option_long("ignore-inhibitors", "", ""),
    option_short("i", "", "Shortcut for --check-inhibitors=no"),
    option("s", "signal", "SIGNAL", "Which signal to send"),
    option_long("kill-whom", "WHOM", "Whom to send signal to"),
    option_long("kill-value", "INT", "Signal value to enqueue"),
    option_long(
        "kill-subgroup",
        "PATH",
        "Send signal to sub-control group only",
    ),
    option_long("what", "RESOURCES", "Which types of resources to remove"),
    option_long(
        "now",
        "",
        "Start or stop unit after enabling or disabling it",
    ),
    option_long(
        "dry-run",
        "",
        "Only print what would be done. Currently supported by verbs: halt, poweroff, reboot, kexec, soft-reboot, suspend, hibernate, suspend-then-hibernate, hybrid-sleep, default, rescue, emergency, and exit.",
    ),
    option("q", "quiet", "", "Suppress output"),
    option(
        "v",
        "verbose",
        "",
        "Show unit logs while executing operation",
    ),
    option_long("no-warn", "", "Suppress several warnings shown by default"),
    option_long(
        "wait",
        "",
        "For (re)start, wait until service stopped again. For is-system-running, wait until startup is completed. For kill, wait until service stopped.",
    ),
    option_long("no-block", "", "Do not wait until operation finished"),
    option_long(
        "no-wall",
        "",
        "Don't send wall message before halt/power-off/reboot",
    ),
    option_long(
        "message",
        "MESSAGE",
        "Specify human-readable reason for system shutdown",
    ),
    option_long(
        "no-reload",
        "",
        "Don't reload daemon after en-/dis-abling unit files",
    ),
    option_long(
        "legend",
        "BOOL",
        "Enable/disable the legend (column headers and hints)",
    ),
    options::NO_PAGER,
    options::NO_ASK_PASSWORD,
    option_long(
        "global",
        "",
        "Edit/enable/disable/mask default user unit files globally",
    ),
    option_long(
        "runtime",
        "",
        "Edit/enable/disable/mask unit files temporarily until next reboot",
    ),
    option(
        "f",
        "force",
        "",
        "When enabling unit files, override existing symlinks. When shutting down, execute action immediately.",
    ),
    option_long(
        "preset-mode",
        "MODE",
        "Apply only enable, only disable, or all presets",
    ),
    option_long(
        "root",
        "PATH",
        "Edit/enable/disable/mask unit files in the specified root directory",
    ),
    option_long(
        "image",
        "PATH",
        "Edit/enable/disable/mask unit files in the specified disk image",
    ),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option("n", "lines", "INTEGER", "Number of journal entries to show"),
    option(
        "o",
        "output",
        "STRING",
        "Change journal output mode (short, short-precise, short-iso, short-iso-precise, short-full, short-monotonic, short-unix, short-delta, verbose, export, json, json-pretty, json-sse, cat)",
    ),
    option_long(
        "firmware-setup",
        "",
        "Tell the firmware to show the setup menu on next boot",
    ),
    option_long(
        "boot-loader-menu",
        "TIME",
        "Boot into boot loader menu on next boot",
    ),
    option_long(
        "boot-loader-entry",
        "NAME",
        "Boot into a specific boot loader entry on next boot",
    ),
    option_long(
        "reboot-argument",
        "ARG",
        "Specify argument string to pass to reboot()",
    ),
    option_long(
        "kernel-cmdline",
        "CMDLINE",
        "Append to the kernel command line when loading the kernel from the booted boot loader entry",
    ),
    option_long(
        "kernel-cmdline-reuse",
        "",
        "Like --kernel-cmdline=, but reuse the current kernel command line",
    ),
    option_long(
        "plain",
        "",
        "Print unit dependencies as a list instead of a tree",
    ),
    option_long(
        "timestamp",
        "FORMAT",
        "Change format of printed timestamps (pretty, unix, us, utc, us+utc)",
    ),
    option_long("read-only", "", "Create read-only bind mount"),
    option_long("mkdir", "", "Create directory before mounting, if missing"),
    option_long("marked", "", "Restart/reload previously marked units"),
    option_long(
        "drop-in",
        "NAME",
        "Edit unit files using the specified drop-in file name",
    ),
    option_long(
        "when",
        "TIME",
        "Schedule halt/power-off/reboot/kexec action after a certain timestamp",
    ),
    option_long("stdin", "", "Read new contents of edited file from stdin"),
    option_long("fail", "", ""),
    option_long("irreversible", "", ""),
    option_long("ignore-dependencies", "", ""),
    option_long("no-legend", "", ""),
    option_short(".", "ARG", "").optional_arg(),
    options::INTROSPECT_CLI,
    option_namespace("halt"),
    option_long("help", "", "Show this help"),
    option_long("halt", "", "Halt the machine"),
    option("p", "poweroff", "", "Switch off the machine"),
    option_long("reboot", "", "Reboot the machine"),
    option("f", "force", "", "Force immediate halt/power-off/reboot"),
    option(
        "w",
        "wtmp-only",
        "",
        "Don't halt/power-off/reboot, just write wtmp record",
    ),
    option("d", "no-wtmp", "", "Don't write wtmp record"),
    option_long(
        "no-wall",
        "",
        "Don't send wall message before halt/power-off/reboot",
    ),
    option("n", "no-sync", "", ""),
    option_short("i", "", ""),
    option_short("h", "", ""),
    options::INTROSPECT_CLI,
    option_namespace("shutdown"),
    option_long("help", "", "Show this help"),
    option("H", "halt", "", "Halt the machine"),
    option("P", "poweroff", "", "Power-off the machine"),
    option("r", "reboot", "", "Reboot the machine"),
    option_short("h", "", "Equivalent to --poweroff, overridden by --halt"),
    option_short("k", "", "Don't halt/power-off/reboot, just send warnings"),
    option_long(
        "no-wall",
        "",
        "Don't send wall message before halt/power-off/reboot",
    ),
    option_short("c", "", "Cancel a pending shutdown"),
    option_long("show", "", "Show pending shutdown"),
    option("K", "kexec", "", ""),
    option_short("a", "", ""),
    option_short("f", "", ""),
    option_short("F", "", ""),
    option_short("t", "ARG", ""),
    options::INTROSPECT_CLI,
];

/// Adds the elements of a comma-separated list. `each` returns false if there is nothing else to do.
fn parse_list(
    what: &str,
    value: &str,
    mut each: impl FnMut(String) -> Result<bool>,
) -> Result<bool> {
    let mut p = Some(value);
    while let Some(word) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to parse {what}"))?
    {
        if !each(word)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn parse_property_argument(value: &str, properties: &mut Option<Vec<String>>) -> Result {
    if value.is_empty() {
        // Show no properties, and not all of them.
        properties.get_or_insert_default();
    }
    let mut p = Some(value);
    while let Some(prop) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())
        .map_err(|e| log_error_errno_field!(e, "Failed to parse property: '{value}'"))?
    {
        properties.get_or_insert_default().push(prop);
    }
    Ok(())
}

fn help_states(legend: bool) {
    fn table<T: Copy>(legend: bool, title: &str, all: &[T], name: fn(T) -> &'static str) {
        if legend {
            println!("{title}");
        }
        for t in all {
            println!("{}", name(*t));
        }
    }
    macro_rules! tables {
        ($($title:literal $t:ident,)*) => { $(table(legend, $title, $t::ALL, $t::as_str);)* };
    }
    tables! {
        "Available unit load states:" UnitLoadState,
        "\nAvailable unit active states:" UnitActiveState,
        "\nAvailable unit file states:" UnitFileState,
        "\nAvailable automount unit substates:" AutomountState,
        "\nAvailable device unit substates:" DeviceState,
        "\nAvailable mount unit substates:" MountState,
        "\nAvailable path unit substates:" PathState,
        "\nAvailable scope unit substates:" ScopeState,
        "\nAvailable service unit substates:" ServiceState,
        "\nAvailable slice unit substates:" SliceState,
        "\nAvailable socket unit substates:" SocketState,
        "\nAvailable swap unit substates:" SwapState,
        "\nAvailable target unit substates:" TargetState,
        "\nAvailable timer unit substates:" TimerState,
    }
}

/// The functions that parse a list return false if they printed what is possible instead.
fn parse_states_argument(c: &mut Context, value: &str) -> Result<bool> {
    if value.is_empty() {
        c.states.clear();
        return Ok(true);
    }
    let legend = c.show_legend();
    parse_list("--state=", value, |s| {
        if s == "help" {
            help_states(legend);
            return Ok(false);
        }
        c.states.push(s);
        Ok(true)
    })
}

fn parse_types_argument(c: &mut Context, value: &str) -> Result<bool> {
    if value.is_empty() {
        c.types.clear();
        return Ok(true);
    }
    let legend = c.show_legend();
    parse_list("-t/--type=", value, |type_| {
        if type_ == "help" {
            if legend {
                println!("Available unit types:");
            }
            UnitType::ALL.iter().for_each(|t| println!("{t}"));
            return Ok(false);
        }
        if UnitType::from_string(&type_).is_some() {
            c.types.push(type_);
        } else if UnitLoadState::from_string(&type_).is_some() {
            // It is much nicer to use --state= for load states, but this is how it was once.
            c.states.push(type_);
        } else {
            log_error!("Unknown unit type or load state '{type_}'.");
            log_info!("Use -t help to see a list of allowed values.");
            return Err(Errno::EINVAL);
        }
        Ok(true)
    })
}

fn parse_what_argument(c: &mut Context, value: &str) -> Result<bool> {
    if value.is_empty() {
        c.clean_what.clear();
        return Ok(true);
    }
    parse_list("--what=", value, |k| {
        if k == "help" {
            println!("runtime\nstate\ncache\nlogs\nconfiguration\nfdstore\nall");
            return Ok(false);
        }
        c.clean_what.push(k);
        Ok(true)
    })
}

/// Prefixes such as 0x are only for numbers without a sign.
fn parse_kill_value(s: &str) -> Result<i32> {
    match safe_atou_full(s, 0) {
        Ok(u) => i32::try_from(u).map_err(|_e| Errno::ERANGE),
        Err(_) => safe_atoi(s),
    }
}

const CMDLINE_SAFE: StringSafeFlags = StringSafeFlags::ALLOW_GLOBS
    .union(StringSafeFlags::ALLOW_BACKSLASHES)
    .union(StringSafeFlags::ALLOW_QUOTES);

/// Returns the verb and its arguments, or `None` if there is nothing else to do.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each option, as systemctl_parse_argv() in C"
)]
fn systemctl_parse_argv(
    c: &mut Context,
    argv: Vec<OsString>,
    log_level_shift: i32,
) -> Result<Option<Vec<String>>> {
    // Interactive authorization is not for the legacy commands.
    c.ask_password = true;

    let mut opts = OptionParser::new(OPTIONS, argv)
        .namespace("systemctl")
        .log_level_shift(log_level_shift);
    while let Some(o) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or("");
        match o {
            "help" => {
                return CLI
                    .command_print_help_name("systemctl", Some(c.pager_flags))
                    .map(|_| None);
            }
            "version" => {
                version();
                return Ok(None);
            }
            "system" => c.runtime_scope = RuntimeScope::System,
            "user" => c.runtime_scope = RuntimeScope::User,
            "capsule" => {
                if !capsule_name_is_valid(arg) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid capsule name: {arg}"
                    ));
                }
                c.host = Some(arg.into());
                c.transport = BusTransport::Capsule;
                c.runtime_scope = RuntimeScope::User;
            }
            "host" => {
                c.transport = BusTransport::Remote;
                c.host = Some(arg.into());
            }
            "machine" => {
                c.host = Some(parse_machine_argument(arg)?);
                c.transport = BusTransport::Machine;
            }
            "type" => {
                if !parse_types_argument(c, arg)? {
                    return Ok(None);
                }
            }
            "state" => {
                if !parse_states_argument(c, arg)? {
                    return Ok(None);
                }
            }
            "failed" => c.states.push("failed".into()),
            "property" | "P" => {
                parse_property_argument(arg, &mut c.properties)?;
                // Whoever asks for a particular property wants to see it even if it is empty.
                c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY;
                if o == "P" {
                    c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE;
                }
            }
            "all" => {
                c.print_flags |= BusPrintPropertyFlags::SHOW_EMPTY;
                c.all = true;
            }
            "full" => c.full = true,
            "recursive" => {
                if !nix::unistd::geteuid().is_root() {
                    return Err(log_error_synthetic!(
                        Errno::EPERM,
                        "--recursive requires root privileges"
                    ));
                }
                c.recursive = true;
            }
            "reverse" => c.dependency = Dependency::Reverse,
            "before" => {
                c.dependency = Dependency::Before;
                c.jobs_before = true;
            }
            "after" => {
                c.dependency = Dependency::After;
                c.jobs_after = true;
            }
            "with-dependencies" => c.with_dependencies = true,
            "job-mode" => c.job_mode = Some(arg.into()),
            "show-transaction" => c.show_transaction = true,
            "show-types" => c.show_types = true,
            "value" => c.print_flags |= BusPrintPropertyFlags::ONLY_VALUE,
            "check-inhibitors" => {
                c.check_inhibitors = parse_tristate_argument_with_auto("--check-inhibitors=", arg)?;
            }
            "ignore-inhibitors" | "i" => c.check_inhibitors = Some(false),
            "signal" => match parse_signal_argument(arg)? {
                Some(signal) => c.signal = signal,
                None => return Ok(None),
            },
            "kill-whom" => c.kill_whom = Some(arg.into()),
            "kill-value" => {
                if arg.is_empty() {
                    c.kill_value = None;
                    return Ok(None);
                }
                c.kill_value = Some(parse_kill_value(arg).map_err(|e| {
                    log_error_errno_field!(e, "Unable to parse signal queue value: {arg}")
                })?);
            }
            "kill-subgroup" => {
                c.kill_subgroup = None;
                if !empty_or_root(Some(arg)) {
                    let p = path_simplify(arg);
                    if !path_is_safe(&p) {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Control group sub-path '{p}' is not valid."
                        ));
                    }
                    c.kill_subgroup = Some(p);
                }
            }
            "what" => {
                if !parse_what_argument(c, arg)? {
                    return Ok(None);
                }
            }
            "now" => c.now = true,
            "dry-run" => c.dry_run = true,
            "quiet" => {
                c.quiet = true;
                c.legend.get_or_insert(false);
            }
            "verbose" => c.verbose = true,
            "no-warn" => c.no_warn = true,
            "wait" => c.wait = true,
            "no-block" => c.no_block = true,
            "no-wall" => c.no_wall = true,
            "message" => c.wall.push(arg.into()),
            "no-reload" => c.no_reload = true,
            "legend" => c.legend = Some(parse_boolean_argument("--legend", Some(arg))?),
            "no-pager" => c.pager_flags |= PagerFlags::DISABLE,
            "no-ask-password" => c.ask_password = false,
            "global" => c.runtime_scope = RuntimeScope::Global,
            "runtime" => c.runtime = true,
            "force" => c.force += 1,
            "preset-mode" => {
                if arg == "help" {
                    UnitFilePresetMode::ALL.iter().for_each(|m| println!("{m}"));
                    return Ok(None);
                }
                c.preset_mode = UnitFilePresetMode::from_string(arg).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Failed to parse preset mode: {arg}.")
                })?;
            }
            "root" => c.root = parse_path_argument(arg, false)?,
            "image" => c.image = parse_path_argument(arg, false)?,
            "image-policy" => c.image_policy = Some(parse_image_policy_argument(arg)?),
            "lines" => {
                c.lines = safe_atou(arg).map_err(|_e| {
                    log_error_synthetic!(Errno::EINVAL, "Failed to parse lines '{arg}'")
                })?;
            }
            "output" => {
                if arg == "help" {
                    OutputMode::ALL.iter().for_each(|m| println!("{m}"));
                    return Ok(None);
                }
                c.output = OutputMode::from_string(arg).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Unknown output '{arg}'.")
                })?;
                if c.output.is_json() {
                    c.legend = Some(false);
                    c.plain = true;
                }
            }
            "firmware-setup" => c.firmware_setup = true,
            "boot-loader-menu" => {
                c.boot_loader_menu = parse_sec(arg).map_err(|e| {
                    log_error_errno!(e, "Failed to parse --boot-loader-menu= argument '{arg}'")
                })?;
            }
            "boot-loader-entry" => {
                // Yes, an entry of the name "help" is nothing we can deal with.
                if arg == "help" {
                    return help_boot_loader_entry(c).map(|()| None);
                }
                c.boot_loader_entry = (!arg.is_empty()).then(|| arg.into());
            }
            "reboot-argument" => c.reboot_argument = Some(arg.into()),
            "kernel-cmdline" => {
                if arg.is_empty() {
                    c.kernel_cmdline = None;
                    continue;
                }
                if !string_is_safe(arg, CMDLINE_SAFE) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "--kernel-cmdline= argument contains invalid characters: {arg}"
                    ));
                }
                c.kernel_cmdline = Some(match c.kernel_cmdline.take() {
                    Some(s) => format!("{s} {arg}"),
                    None => arg.into(),
                });
            }
            "kernel-cmdline-reuse" => {
                let cmdline = proc_cmdline().map_err(|e| {
                    log_error_errno!(e, "Failed to read current kernel command line")
                })?;
                let stripped = strstrip(&cmdline);
                if stripped.is_empty() {
                    continue;
                }
                if !string_is_safe(stripped, CMDLINE_SAFE) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Current kernel command line contains invalid characters: {stripped}"
                    ));
                }
                c.reuse_kernel_cmdline = Some(stripped.into());
            }
            "plain" => c.plain = true,
            "timestamp" => {
                if arg == "help" {
                    TIMESTAMP_STYLES
                        .into_iter()
                        .filter_map(timestamp_style_to_string)
                        .for_each(|s| println!("{s}"));
                    return Ok(None);
                }
                c.timestamp_style = timestamp_style_from_string(arg)
                    .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Invalid value: {arg}."))?;
            }
            "read-only" => c.read_only = true,
            "mkdir" => c.mkdir = true,
            "marked" => c.marked = true,
            "drop-in" => c.drop_in = Some(arg.into()),
            "when" => match arg {
                "show" => {
                    c.action = Action::SystemctlShowShutdown;
                    return Ok(Some(vec![]));
                }
                "" | "cancel" => {
                    c.action = Action::CancelShutdown;
                    return Ok(Some(vec![]));
                }
                "auto" => c.when = USEC_INFINITY,
                _ => {
                    c.when = parse_timestamp(arg).map_err(|e| {
                        log_error_errno!(e, "Failed to parse --when= argument '{arg}'")
                    })?;
                    if !timestamp_is_set(c.when) {
                        return Err(log_error_synthetic!(
                            Errno::EINVAL,
                            "Invalid timestamp '{arg}' specified for --when=."
                        ));
                    }
                }
            },
            "stdin" => c.stdin = true,
            "fail" => c.job_mode = Some("fail".into()),
            "irreversible" => c.job_mode = Some("replace-irreversibly".into()),
            "ignore-dependencies" => c.job_mode = Some("ignore-dependencies".into()),
            "no-legend" => c.legend = Some(false),
            "." => {
                let name = std::env::args_os().next().unwrap_or_default();
                let name = name.to_string_lossy();
                log_error!("{name}: invalid option -- '.'");
                log_notice!(
                    "Hint: to specify units starting with a dash, use \"--\":\n      {name} [OPTIONS…] COMMAND -- -.{} …",
                    opts.optional_arg().unwrap_or("mount")
                );
                return Err(Errno::EINVAL);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser only returns options of the table, and each has an arm"
            )]
            _ => unreachable!("option {o} is in the table"),
        }
    }

    // There is no point in asking the user for a password in --user mode.
    if !c.is_system() {
        c.ask_password = false;
    }

    let invalid = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if c.transport == BusTransport::Remote && !c.is_system() {
        return invalid("Cannot access user instance remotely.");
    }
    if c.transport == BusTransport::Capsule && c.runtime_scope != RuntimeScope::User {
        return invalid("Cannot access system instance with --capsule=/-C.");
    }
    if c.wait && c.no_block {
        return invalid("--wait may not be combined with --no-block.");
    }

    let args = opts.args();
    let do_reload_or_restart = args.first().is_some_and(|a| a == "reload-or-restart");
    if c.marked {
        if !do_reload_or_restart {
            return invalid("--marked may only be used with 'reload-or-restart'.");
        }
        if args.len() > 1 {
            return invalid("No additional arguments allowed with 'reload-or-restart --marked'.");
        }
    } else if do_reload_or_restart && args.len() <= 1 {
        return invalid("List of units to restart/reload is required.");
    }

    if c.image.is_some() && c.root.is_some() {
        return invalid(
            "Please specify either --root= or --image=, the combination of both is not supported.",
        );
    }
    Ok(Some(args))
}

const TIMESTAMP_STYLES: [TimestampStyle; 5] = [
    TimestampStyle::Pretty,
    TimestampStyle::Us,
    TimestampStyle::Utc,
    TimestampStyle::UsUtc,
    TimestampStyle::Unix,
];

/// Which command this is depends on the name of the program.
pub fn systemctl_dispatch_parse_argv(
    c: &mut Context,
    argv: Vec<OsString>,
    log_level_shift: i32,
) -> Result<Option<Vec<String>>> {
    let argv0 = argv
        .first()
        .map(|a| a.to_string_lossy().into_owned())
        .unwrap_or_default();
    for (name, action) in [
        ("halt", Action::Halt),
        ("poweroff", Action::Poweroff),
        ("reboot", Action::Reboot),
    ] {
        if invoked_as(&argv0, name) {
            c.action = action;
            return Ok(halt_parse_argv(c, argv, log_level_shift)?.then(Vec::new));
        }
    }
    if invoked_as(&argv0, "shutdown") {
        c.action = Action::Poweroff;
        return Ok(shutdown_parse_argv(c, argv, log_level_shift)?.then(Vec::new));
    }
    c.action = Action::Systemctl;
    systemctl_parse_argv(c, argv, log_level_shift)
}

pub fn systemctl_main(c: &mut Context, args: &[String]) -> Result<i32> {
    let name = args.first().map(String::as_str);
    if let Some(verb) = CLI.find_verb(name)
        && verb.flags.contains(VerbFlags::ONLINE_ONLY)
        && c.root.is_some()
    {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Verb '{}' cannot be used with --root= or --image=.",
            name.unwrap_or(verb.verb)
        ));
    }
    CLI.dispatch_verb(args, c)
}
