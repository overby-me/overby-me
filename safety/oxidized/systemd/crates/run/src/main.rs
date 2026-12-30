//! systemd-run and run0: `src/run/run.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

mod run_polkit;

use std::ffi::{CString, OsString};
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::process::ExitCode;
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::argv_util::invoked_as;
use sd_basic::ask_password_agent::{ask_password_agent_close, ask_password_agent_open_if_enabled};
use sd_basic::calendarspec::{
    calendar_spec_from_string_full, calendar_spec_next_usec, calendar_spec_weekday_conflicts,
};
use sd_basic::capability_util::CAP_MASK_ALL;
use sd_basic::capsule_util::capsule_name_is_valid;
use sd_basic::cgroup_util::{cg_pid_get_slice, cg_pid_get_user_slice};
use sd_basic::chase::{ChaseFlags, chase_and_stat};
use sd_basic::env_util::{
    getenv, replace_env_argv, secure_getenv, strv_env_assign, strv_env_get, strv_env_merge,
    strv_env_replace_passthrough,
};
use sd_basic::errno::errno_is_privilege;
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::exec_util::{ExecCommandFlags, exec_command_flags_to_strv};
use sd_basic::exit_status::{ExitStatusClass, exit_status_to_string};
use sd_basic::fork_notify::journal_fork;
use sd_basic::fs_util::fchmod_and_chown;
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::hostname_util::split_user_at_host;
use sd_basic::id128::{Id128, sd_id128_randomize};
use sd_basic::log::{LOG_INFO, LOG_NOTICE, program_name};
use sd_basic::osc_context::{osc_context_close, osc_context_open_chpriv, osc_context_print};
use sd_basic::parse_util::parse_nice;
use sd_basic::path_util::{
    empty_or_root, filename_is_valid, find_executable, path_equal, safe_getcwd,
};

use sd_basic::pidref::{pidref_acquire_pidfd_id, pidref_set_self};
use sd_basic::polkit_agent::{polkit_agent_close, polkit_agent_open_if_enabled};
use sd_basic::process_util::sigchld_code_to_string;
use sd_basic::signal_util::signal_to_string;
use sd_basic::special::SPECIAL_USER_SLICE;
use sd_basic::terminal_util::{isatty_safe, openpt_allocate, pty_open_peer};
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, now};
use sd_basic::unit_def::{JobMode, UnitType, unit_dbus_path_from_name};
use sd_basic::unit_name::{
    UnitNameMangle, unit_name_change_suffix, unit_name_mangle_with_suffix, unit_name_to_type,
};
use sd_basic::user_util::{
    UserCredsFlags, get_group_creds, get_shell, get_user_creds, getusername_malloc,
    initgroups_wrapper, maybe_setgroups, strerror_group, strerror_user,
};
use sd_basic::virt::running_in_chroot;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_full_errno_field, log_info, log_warning, log_warning_errno,
    log_warning_errno_field,
};
use sd_bus::bus_util::{
    BusTransport, bus_error_is_connection, bus_error_is_unknown_service, bus_log_connect_error,
};
use sd_bus::names::{
    SD_BUS_ERROR_PROPERTY_READ_ONLY, SD_BUS_ERROR_UNKNOWN_OBJECT, SD_BUS_ERROR_UNKNOWN_PROPERTY,
};
use sd_bus::{
    Bus, BusResult, Encode, MatchRule, Message, ObjectPath, RuntimeScope, UnixFd, Variant,
};
use sd_bus_shared::bus_event::{BusEvent, bus_attach_event, bus_detach_event};
use sd_bus_shared::bus_locator::{
    BUS_MACHINE_MGR, BUS_SYSTEMD_MGR, bus_call_method, bus_message_new_method_call,
};
use sd_bus_shared::bus_map_properties::{BusPropertiesMap, bus_map_all_properties};
use sd_bus_shared::bus_property;
use sd_bus_shared::bus_unit_util::{
    bus_append_scope_pidref, bus_append_unit_property_assignment_many,
};
use sd_bus_shared::bus_util::{
    bus_connect_transport, bus_connect_transport_systemd, bus_log_create_error,
    bus_log_parse_error, is_disconnected,
};
use sd_bus_shared::bus_wait_for_jobs::{
    WaitJobsFlags, bus_wait_for_jobs_new, bus_wait_for_jobs_one,
};
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_event::{EventLoop, HasEventLoop, PRIORITY_IMPORTANT, PRIORITY_NORMAL, SourceId};
use sd_shared::ansi_color::{ansi_highlight_green, ansi_highlight_red, terminal_is_dumb};
use sd_shared::daemon_util::sd_notify;
use sd_shared::event_util::{HasExit, event_exit, event_loop, event_set_signal_exit};
use sd_shared::format_table::{Cell, CellData, Table, format_bytes};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, MACHINE, NO_ASK_PASSWORD, NO_PAGER, Opt, OptionParser,
    OptionParserMode, VERSION, VERSION_WITH_V, option, option_group, option_long, option_namespace,
    option_short,
};
use sd_shared::output_mode::OutputMode;
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_background_argument, parse_boolean_argument, parse_json_argument, parse_path_argument,
    parse_tristate_argument_with_auto,
};
use sd_shared::pretty_print::terminal_tint_color;
use sd_shared::ptyfwd::{
    HasPtyForward, PtyForward, PtyForwardFlags, pty_forward_drain, pty_forward_free,
    pty_forward_honor_vhangup, pty_forward_new, pty_forward_on_exit, pty_forward_set_priority,
};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::{self, FormatFlags};

use run_polkit::{
    polkit_check_authorization, polkit_revoke_temporary_authorization_by_id,
    polkit_revoke_temporary_authorizations,
};

const EXIT_EXCEPTION: i32 = 255;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Stdio: u32 {
        /// Allocate a pseudo terminal and connect it with ours.
        const PTY = 1 << 0;
        /// Pass our standard streams on, for use in pipelines.
        const DIRECT = 1 << 1;
        /// The former when invoked on a terminal, the latter otherwise.
        const AUTO = Self::PTY.bits() | Self::DIRECT.bits();
    }
}

struct Args {
    ask_password: bool,
    scope: bool,
    remain_after_exit: bool,
    no_block: bool,
    wait: bool,
    default_command: bool,
    remove_timestamp: bool,
    reset_timestamp: bool,
    validate: bool,
    unit: Option<String>,
    description: Option<String>,
    slice: Option<String>,
    slice_inherit: bool,
    expand_environment: bool,
    send_sighup: bool,
    transport: BusTransport,
    host: Option<String>,
    runtime_scope: RuntimeScope,
    service_type: Option<String>,
    exec_user: Option<String>,
    exec_group: Option<String>,
    nice: Option<i32>,
    environment: Vec<String>,
    property: Vec<String>,
    stdio: Stdio,
    pty_late: Option<bool>,
    path_property: Vec<String>,
    socket_property: Vec<String>,
    timer_property: Vec<String>,
    quiet: bool,
    verbose: bool,
    output: Option<OutputMode>,
    aggressive_gc: bool,
    working_directory: Option<String>,
    root_directory: Option<String>,
    shell: bool,
    job_mode: JobMode,
    cmdline: Vec<String>,
    exec_path: Option<String>,
    ignore_failure: bool,
    background: Option<String>,
    pager_flags: PagerFlags,
    json_format_flags: FormatFlags,
    shell_prompt_prefix: Option<String>,
    lightweight: Option<bool>,
    area: Option<String>,
    via_shell: bool,
    empower: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            ask_password: true,
            scope: false,
            remain_after_exit: false,
            no_block: false,
            wait: false,
            default_command: false,
            remove_timestamp: false,
            reset_timestamp: false,
            validate: false,
            unit: None,
            description: None,
            slice: None,
            slice_inherit: false,
            expand_environment: true,
            send_sighup: false,
            transport: BusTransport::Local,
            host: None,
            runtime_scope: RuntimeScope::System,
            service_type: None,
            exec_user: None,
            exec_group: None,
            nice: None,
            environment: Vec::new(),
            property: Vec::new(),
            stdio: Stdio::empty(),
            pty_late: None,
            path_property: Vec::new(),
            socket_property: Vec::new(),
            timer_property: Vec::new(),
            quiet: false,
            verbose: false,
            output: None,
            aggressive_gc: false,
            working_directory: None,
            root_directory: None,
            shell: false,
            job_mode: JobMode::Fail,
            cmdline: Vec::new(),
            exec_path: None,
            ignore_failure: false,
            background: None,
            pager_flags: PagerFlags::empty(),
            json_format_flags: FormatFlags::OFF,
            shell_prompt_prefix: None,
            lightweight: None,
            area: None,
            via_shell: false,
            empower: false,
        }
    }
}

const ITEMS: &[Item<()>] = &[
    command(CommandDescription {
        names: &["systemd-run"],
        abstract_: "Run the specified command in a transient scope or service.",
        argspec: &["COMMAND [ARGUMENTS…]"],
        man_pages: &["systemd-run(1)"],
        option_namespace: Some("systemd-run"),
        ..CommandDescription::EMPTY
    }),
    command(CommandDescription {
        names: &["run0"],
        abstract_: "Elevate privileges interactively.",
        argspec: &["COMMAND [ARGUMENTS…]"],
        man_pages: &["run0(1)"],
        option_namespace: Some("run0"),
        ..CommandDescription::EMPTY
    }),
];

const OPTIONS: &[Opt] = &[
    option_namespace("systemd-run"),
    HELP,
    VERSION,
    NO_ASK_PASSWORD,
    option_long("user", "", "Run as user unit"),
    option_long(
        "system",
        "",
        "Talk to the service manager (implied default)",
    ),
    HOST,
    MACHINE,
    option("C", "capsule", "NAME", "Operate on specified capsule"),
    option_long("scope", "", "Run this as scope rather than service"),
    option("u", "unit", "UNIT", "Run under the specified unit name"),
    option(
        "p",
        "property",
        "NAME=VALUE",
        "Set service or scope unit property",
    ),
    option_long("description", "TEXT", "Description for unit"),
    option_long("slice", "SLICE", "Run in the specified slice"),
    option_long("slice-inherit", "", "Inherit the slice from the caller"),
    option_long(
        "expand-environment",
        "BOOL",
        "Control expansion of environment variables",
    ),
    option_long("no-block", "", "Do not wait until operation finished"),
    option(
        "r",
        "remain-after-exit",
        "",
        "Leave service around until explicitly stopped",
    ),
    option_long("wait", "", "Wait until service stopped again"),
    option_long("send-sighup", "", "Send SIGHUP when terminating"),
    option_long("service-type", "TYPE", "Service type"),
    option_long("uid", "USER", "Run as system user"),
    option_long("gid", "GROUP", "Run as system group"),
    option_long("nice", "NICE", "Nice level"),
    option_long("working-directory", "PATH", "Set working directory"),
    option("d", "same-dir", "", "Inherit working directory from caller"),
    option_long("root-directory", "PATH", "Set root directory"),
    option(
        "R",
        "same-root-dir",
        "",
        "Inherit root directory from caller",
    ),
    option("E", "setenv", "NAME[=VALUE]", "Set environment variable"),
    option_long("tty", "", ""), // deprecated alias of --pty
    option(
        "t",
        "pty",
        "",
        "Run service on pseudo TTY as STDIN/STDOUT/STDERR",
    ),
    option(
        "T",
        "pty-late",
        "",
        "Just like --pty, but leave TTY access to agents until unit is started up",
    ),
    option(
        "P",
        "pipe",
        "",
        "Pass STDIN/STDOUT/STDERR directly to service",
    ),
    option(
        "q",
        "quiet",
        "",
        "Suppress information messages during runtime",
    ),
    option(
        "v",
        "verbose",
        "",
        "Show unit logs while executing operation",
    ),
    option_long(
        "output",
        "MODE",
        "Controls formatting of verbose logs, see journalctl for valid values",
    ),
    JSON,
    option(
        "G",
        "collect",
        "",
        "Unload unit after it ran, even when failed",
    ),
    option("S", "shell", "", "Invoke a $SHELL interactively"),
    option_long(
        "job-mode",
        "MODE",
        "Specify how to deal with already queued jobs, when queueing a new job",
    ),
    option_long(
        "ignore-failure",
        "",
        "Ignore the exit status of the invoked process",
    ),
    option_long("background", "COLOR", "Set ANSI color for background"),
    NO_PAGER,
    option_group("Path options"),
    option_long("path-property", "NAME=VALUE", "Set path unit property"),
    option_group("Socket options"),
    option_long("socket-property", "NAME=VALUE", "Set socket unit property"),
    option_group("Timer options"),
    option_long("on-active", "SECONDS", "Run after SECONDS delay"),
    option_long(
        "on-boot",
        "SECONDS",
        "Run SECONDS after machine was booted up",
    ),
    option_long(
        "on-startup",
        "SECONDS",
        "Run SECONDS after systemd activation",
    ),
    option_long(
        "on-unit-active",
        "SECONDS",
        "Run SECONDS after the last activation",
    ),
    option_long(
        "on-unit-inactive",
        "SECONDS",
        "Run SECONDS after the last deactivation",
    ),
    option_long("on-calendar", "SPEC", "Realtime timer"),
    option_long("on-timezone-change", "", "Run when the timezone changes"),
    option_long("on-clock-change", "", "Run when the realtime clock jumps"),
    option_long("timer-property", "NAME=VALUE", "Set timer unit property"),
    INTROSPECT_CLI,
    option_namespace("run0"),
    HELP,
    VERSION_WITH_V,
    NO_ASK_PASSWORD,
    option("n", "non-interactive", "", "Do not prompt for password"),
    NO_PAGER,
    option_long("machine", "CONTAINER", "Operate on local container"),
    option_long("unit", "UNIT", "Run under the specified unit name"),
    option_long(
        "property",
        "NAME=VALUE",
        "Set service or scope unit property",
    ),
    option_long("description", "TEXT", "Description for unit"),
    option_long("slice", "SLICE", "Run in the specified slice"),
    option_long("slice-inherit", "", "Inherit the slice"),
    option(
        "k",
        "reset-timestamp",
        "",
        "Revoke temporary authorization in polkit",
    ),
    option(
        "K",
        "remove-timestamp",
        "",
        "Revoke all temporary authorizations for this user session in polkit",
    ),
    option(
        "v",
        "validate",
        "",
        "Request temporary authorization from polkit",
    ),
    option("u", "user", "USER", "Run as system user"),
    option("g", "group", "GROUP", "Run as system group"),
    option_long("nice", "NICE", "Nice level"),
    option("D", "chdir", "PATH", "Set working directory"),
    option_long(
        "via-shell",
        "",
        "Invoke command via target user's login shell",
    ),
    option_long("login", "", ""), // compat alias of -i
    option_short("i", "", "Shortcut for --via-shell --chdir='~'"),
    option_long("setenv", "NAME[=VALUE]", "Set environment variable"),
    option_long("background", "COLOR", "Set ANSI color for background"),
    option_long("pty", "", "Request allocation of a pseudo TTY for stdio"),
    option_long(
        "pty-late",
        "",
        "Just like --pty, but leave TTY access to agents until unit is started up",
    ),
    option_long("pipe", "", "Request direct pipe for stdio"),
    option_long("shell-prompt-prefix", "PREFIX", "Set $SHELL_PROMPT_PREFIX"),
    option_long(
        "lightweight",
        "BOOLEAN",
        "Control whether to register a session with service manager or without",
    ),
    option_long("area", "AREA", "Home area to log into"),
    option_long("empower", "", "Give privileges to selected or current user"),
    option_long("same-root-dir", "", ""),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// For `return log_error_errno(SYNTHETIC_ERRNO(EINVAL), ...)`.
macro_rules! invalid {
    ($($arg:tt)+) => { return Err(log_error_synthetic!(Errno::EINVAL, $($arg)+)) };
}

fn stdio_is_tty(all: bool) -> bool {
    // SAFETY: the standard streams are not closed while we use them, and a closed one is only an error.
    let tty = |fd: i32| isatty_safe(unsafe { BorrowedFd::borrow_raw(fd) });
    let mut fds = [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO].into_iter();
    if all { fds.all(tty) } else { fds.any(tty) }
}

fn getcwd() -> Result<String> {
    safe_getcwd().map_err(|e| log_error_errno!(e, "Failed to get current working directory"))
}

/// The positional arguments. They become strings on the bus, or are searched for variables.
fn command_line(opts: &OptionParser) -> Result<Vec<String>> {
    opts.args_os()
        .iter()
        .map(|a| {
            a.to_str().map(Into::into).ok_or_else(|| {
                log_error_synthetic!(
                    Errno::EINVAL,
                    "Command line argument is not valid UTF-8: {}",
                    a.to_string_lossy()
                )
            })
        })
        .collect()
}

fn list<T: Copy>(all: &[T], name: fn(T) -> &'static str) {
    for v in all {
        println!("{}", name(*v));
    }
}

const TIMER_TRIGGERS: [&str; 8] = [
    "OnActiveSec=",
    "OnBootSec=",
    "OnStartupSec=",
    "OnUnitActiveSec=",
    "OnUnitInactiveSec=",
    "OnCalendar=",
    "OnClockChange=",
    "OnTimezoneChange=",
];

fn check_calendar(spec: &str) -> Result {
    let cs = calendar_spec_from_string_full(spec, true)
        .map_err(|e| log_error_errno!(e, "Failed to parse calendar event specification"))?;
    match calendar_spec_next_usec(&cs, now(libc::CLOCK_REALTIME)) {
        // The service manager may have another clock and time zone, so it decides what to do about that.
        // A wrong weekday gives the same error, but was complained about by the parser.
        Err(Errno::ENOENT) => {
            if calendar_spec_weekday_conflicts(&cs).is_none() {
                log_warning!("Specified calendar expression is in the past, proceeding anyway.");
            }
            Ok(())
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to calculate next time calendar expression elapses"
        )),
        Ok(_) => Ok(()),
    }
}

/// None if there is nothing left to do.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each option, like in C's parse_argv()"
)]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();
    let mut same_dir = false;

    let mut opts = CLI
        .option_parser(argv)
        .namespace("systemd-run")
        .mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or("").to_string();
        match c {
            "help" => {
                return CLI
                    .command_print_help_name("systemd-run", Some(args.pager_flags))
                    .map(|_| None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-ask-password" => args.ask_password = false,
            "user" => args.runtime_scope = RuntimeScope::User,
            "system" => args.runtime_scope = RuntimeScope::System,
            "host" => (args.transport, args.host) = (BusTransport::Remote, Some(arg)),
            "machine" => {
                (args.transport, args.host) =
                    (BusTransport::Machine, Some(parse_machine_argument(&arg)?));
            }
            "capsule" => {
                if !capsule_name_is_valid(&arg) {
                    invalid!("Invalid capsule name: {arg}");
                }
                (args.transport, args.host) = (BusTransport::Capsule, Some(arg));
                args.runtime_scope = RuntimeScope::User;
            }
            "scope" => args.scope = true,
            "unit" => args.unit = Some(arg),
            "property" => args.property.push(arg),
            "description" => args.description = Some(arg),
            "slice" => args.slice = Some(arg),
            "slice-inherit" => args.slice_inherit = true,
            "expand-environment" => {
                args.expand_environment =
                    parse_boolean_argument("--expand-environment=", Some(&arg))?;
            }
            "no-block" => args.no_block = true,
            "remain-after-exit" => args.remain_after_exit = true,
            "wait" => args.wait = true,
            "send-sighup" => args.send_sighup = true,
            "service-type" => args.service_type = Some(arg),
            "uid" => args.exec_user = Some(arg),
            "gid" => args.exec_group = Some(arg),
            "nice" => args.nice = Some(parse_nice_argument(&arg)?),
            "working-directory" => {
                args.working_directory = parse_path_argument(&arg, true)?;
                same_dir = false;
            }
            "same-dir" => {
                args.working_directory = Some(getcwd()?).filter(|p| !empty_or_root(Some(p)));
                same_dir = true;
            }
            "root-directory" => args.root_directory = parse_path_argument(&arg, false)?,
            "same-root-dir" => args.root_directory = Some("/".into()),
            "setenv" => set_environment(&mut args, &arg)?,
            "tty" | "pty" | "pty-late" => {
                args.stdio |= Stdio::PTY;
                args.pty_late = Some(c == "pty-late");
            }
            "pipe" => args.stdio |= Stdio::DIRECT,
            "quiet" => args.quiet = true,
            "verbose" => args.verbose = true,
            "output" => {
                if arg == "help" {
                    list(OutputMode::ALL, OutputMode::as_str);
                    return Ok(None);
                }
                args.output = Some(OutputMode::from_string(&arg).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Unknown output format '{arg}'.")
                })?);
            }
            "json" => match parse_json_argument(&arg)? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "collect" => args.aggressive_gc = true,
            "shell" => args.shell = true,
            "job-mode" => {
                if arg == "help" {
                    list(JobMode::ALL, JobMode::as_str);
                    return Ok(None);
                }
                args.job_mode = JobMode::from_string(&arg).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Invalid job mode: {arg}")
                })?;
            }
            "ignore-failure" => args.ignore_failure = true,
            "background" => args.background = Some(parse_background_argument(&arg)?),
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "path-property" => args.path_property.push(arg),
            "socket-property" => args.socket_property.push(arg),
            "on-active" => args.timer_property.push(format!("OnActiveSec={arg}")),
            "on-boot" => args.timer_property.push(format!("OnBootSec={arg}")),
            "on-startup" => args.timer_property.push(format!("OnStartupSec={arg}")),
            "on-unit-active" => args.timer_property.push(format!("OnUnitActiveSec={arg}")),
            "on-unit-inactive" => args.timer_property.push(format!("OnUnitInactiveSec={arg}")),
            "on-calendar" => {
                check_calendar(&arg)?;
                args.timer_property.push(format!("OnCalendar={arg}"));
            }
            "on-timezone-change" => args.timer_property.push("OnTimezoneChange=yes".into()),
            "on-clock-change" => args.timer_property.push("OnClockChange=yes".into()),
            "timer-property" => args.timer_property.push(arg),
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    // polkit does not help with the service manager of the user.
    if args.runtime_scope == RuntimeScope::User {
        args.ask_password = false;
    }

    if !args.timer_property.is_empty()
        && !args
            .timer_property
            .iter()
            .any(|p| TIMER_TRIGGERS.iter().any(|t| p.starts_with(t)))
    {
        invalid!(
            "--timer-property= set without any timer trigger expression (i.e. On*= setting), refusing."
        );
    }

    let triggers = [
        &args.path_property,
        &args.socket_property,
        &args.timer_property,
    ];
    let n_triggers = triggers.into_iter().filter(|l| !l.is_empty()).count();
    let with_trigger = n_triggers > 0;
    if n_triggers > 1 {
        invalid!("Only single trigger (path, socket, timer) unit can be created.");
    }

    if args.shell {
        if !args.scope {
            if args.stdio.is_empty() {
                args.stdio = Stdio::AUTO;
            }
            if args.working_directory.is_none() {
                args.working_directory = Some(getcwd()?);
            }
            args.service_type.get_or_insert_with(|| "exec".into());
            args.wait = true;
        }
        args.aggressive_gc = true;
    }

    if args.stdio == Stdio::AUTO {
        args.stdio = if stdio_is_tty(true) {
            Stdio::PTY
        } else {
            Stdio::DIRECT
        };
    }
    // Off by default for compatibility.
    let pty_late = *args.pty_late.get_or_insert(false);

    args.cmdline = command_line(&opts)?;
    if !args.cmdline.is_empty() {
        if args.shell {
            invalid!("If --shell is used, no command line is expected.");
        }
    } else if args.shell {
        args.cmdline =
            vec![get_shell().map_err(|e| log_error_errno!(e, "Failed to determine shell"))?];
    } else if args.unit.is_none() || !with_trigger {
        invalid!("Command line to execute required.");
    }

    let remote = args.transport == BusTransport::Remote;
    if args.runtime_scope == RuntimeScope::User && remote {
        invalid!("Execution in user context is not supported on remote systems.");
    }
    if args.scope && remote {
        invalid!("Scope execution is not supported on remote systems.");
    }
    if args.scope && (args.remain_after_exit || args.service_type.is_some() || args.ignore_failure)
    {
        invalid!(
            "--remain-after-exit, --service-type= and --ignore-failure are not supported in --scope mode."
        );
    }
    if args.scope && args.no_block {
        invalid!("--no-block is not supported in --scope mode.");
    }

    if !args.stdio.is_empty() {
        if with_trigger || args.scope {
            invalid!(
                "--pty/--pty-late/--pipe is not compatible in trigger (path/socket/timer units) or --scope mode."
            );
        }
        if remote {
            invalid!(
                "--pty/--pty-late/--pipe is only supported when connecting to the local system or containers."
            );
        }
        if args.no_block {
            invalid!("--pty/--pty-late/--pipe is not compatible with --no-block.");
        }
        if args.remain_after_exit {
            invalid!("--pty/--pty-late/--pipe is not compatible with --remain-after-exit.");
        }
    }
    if args.stdio == Stdio::PTY && pty_late && args.service_type.as_deref() == Some("oneshot") {
        invalid!("--pty-late is not compatible with --service-type=oneshot.");
    }
    if args.scope && with_trigger {
        invalid!("Path, socket or timer options are not supported in --scope mode.");
    }

    if !args.json_format_flags.contains(FormatFlags::OFF) {
        if args.scope {
            invalid!("--json= is not supported in --scope mode.");
        }
        if !args.stdio.is_empty() {
            invalid!("--json= is not compatible with --pty/--pty-late/--pipe.");
        }
        if args.verbose {
            invalid!("--json= is not compatible with --verbose.");
        }
        if with_trigger {
            invalid!("--json= is not compatible with path, socket or timer operations.");
        }
    }

    if args.wait {
        if args.no_block {
            invalid!("--wait may not be combined with --no-block.");
        }
        if with_trigger {
            invalid!("--wait may not be combined with path, socket or timer operations.");
        }
        if args.scope {
            invalid!("--wait may not be combined with --scope.");
        }
        if args.remain_after_exit {
            invalid!("--wait may not be combined with --remain-after-exit.");
        }
    }

    if args.scope && args.root_directory.is_some() {
        invalid!("--root-directory= is not supported in --scope mode.");
    }
    if same_dir
        && args
            .root_directory
            .as_ref()
            .is_some_and(|d| !path_equal(d, "/"))
    {
        invalid!("--same-dir cannot be used with a root directory other than '/'");
    }
    Ok(Some(args))
}

fn parse_nice_argument(s: &str) -> Result<i32> {
    parse_nice(s).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse nice value: {s}");
    })
}

fn set_environment(args: &mut Args, s: &str) -> Result {
    strv_env_replace_passthrough(&mut args.environment, s)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Cannot assign environment variable {s}"))
}

impl Args {
    fn is_local(&self) -> bool {
        self.transport == BusTransport::Local
    }

    fn become_root(&self) -> bool {
        self.runtime_scope == RuntimeScope::System
            && self
                .exec_user
                .as_deref()
                .is_none_or(|u| matches!(u, "root" | "0"))
    }

    fn shell_prompt_hue(&self) -> f64 {
        match (self.become_root(), self.empower) {
            (true, _) => 0.0,       // red
            (false, true) => 30.0,  // orange
            (false, false) => 60.0, // yellow
        }
    }

    fn shell_prompt_glyph(&self) -> Glyph {
        match (self.become_root(), self.empower) {
            (true, _) => Glyph::Superhero,
            (false, true) => Glyph::Pumpkin,
            (false, false) => Glyph::Idcard,
        }
    }

    fn pty_window_glyph(&self) -> Glyph {
        match (self.become_root(), self.empower) {
            (true, _) => Glyph::RedCircle,
            (false, true) => Glyph::OrangeCircle,
            (false, false) => Glyph::YellowCircle,
        }
    }

    fn setenv(&mut self, name: &str, value: &str) -> Result {
        strv_env_assign(&mut self.environment, name, Some(value))
            .map(drop)
            .map_err(|e| log_error_errno!(e, "Failed to set ${name} environment variable"))
    }
}

/// For the name "run0": similar to sudo, down to the short options. New options without a counterpart
/// there only have a long form.
#[expect(
    clippy::too_many_lines,
    reason = "one arm for each option, like in C's parse_argv_sudo_mode()"
)]
fn parse_argv_sudo_mode(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args::default();

    let mut opts = CLI
        .option_parser(argv)
        .namespace("run0")
        .mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or("").to_string();
        match c {
            "help" => {
                return CLI
                    .command_print_help_name("run0", Some(args.pager_flags))
                    .map(|_| None);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-ask-password" | "non-interactive" => args.ask_password = false,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "machine" => {
                (args.transport, args.host) =
                    (BusTransport::Machine, Some(parse_machine_argument(&arg)?));
            }
            "unit" => args.unit = Some(arg),
            "property" => args.property.push(arg),
            "description" => args.description = Some(arg),
            "slice" => args.slice = Some(arg),
            "slice-inherit" => args.slice_inherit = true,
            "reset-timestamp" => args.reset_timestamp = true,
            "remove-timestamp" => args.remove_timestamp = true,
            "validate" => args.validate = true,
            "user" => args.exec_user = Some(arg),
            "group" => args.exec_group = Some(arg),
            "nice" => args.nice = Some(parse_nice_argument(&arg)?),
            // The root directory stands for a directory that was specified until further below.
            "chdir" => {
                args.working_directory = if arg == "~" {
                    Some(arg)
                } else {
                    parse_path_argument(&arg, false)?
                };
            }
            "via-shell" => args.via_shell = true,
            "login" | "i" => {
                args.working_directory = Some("~".into());
                args.via_shell = true;
            }
            "setenv" => set_environment(&mut args, &arg)?,
            "background" => args.background = Some(parse_background_argument(&arg)?),
            "pty" | "pty-late" => {
                args.stdio |= Stdio::PTY;
                args.pty_late = Some(c == "pty-late");
            }
            "pipe" => args.stdio |= Stdio::DIRECT,
            "shell-prompt-prefix" => args.shell_prompt_prefix = Some(arg),
            "lightweight" => {
                args.lightweight = parse_tristate_argument_with_auto("--lightweight=", &arg)?
            }
            "area" => {
                // An empty one stands for the primary home directory.
                if !arg.is_empty() && !filename_is_valid(&arg) {
                    invalid!("Invalid area name, refusing: {arg}");
                }
                args.area = Some(arg);
            }
            "empower" => args.empower = true,
            "same-root-dir" => args.root_directory = Some("/".into()),
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    args.working_directory = match args.working_directory.take() {
        None if args.exec_user.is_some() || args.area.is_some() => Some("~".into()),
        None => Some(getcwd()?),
        Some(d) => Some(d).filter(|d| !empty_or_root(Some(d))),
    };

    if args.exec_user.is_none() {
        let own_account = args.area.is_some() || args.empower;
        args.exec_user = Some(if own_account {
            getusername_malloc()
        } else {
            "root".into()
        });
    }

    args.service_type = Some("exec".into());
    args.quiet = true;
    args.wait = true;
    args.aggressive_gc = true;

    if args.stdio.is_empty() || args.stdio == Stdio::AUTO {
        args.stdio = if stdio_is_tty(true) {
            Stdio::PTY
        } else {
            Stdio::DIRECT
        };
    }
    let pty = args.stdio == Stdio::PTY;
    log_debug!("Using {} stdio mode.", if pty { "pty" } else { "direct" });
    let ask_password = args.ask_password;
    args.pty_late.get_or_insert(ask_password);

    args.expand_environment = false;
    args.send_sighup = true;

    let custom_slice = args.slice_inherit || args.slice.is_some();
    let area = args.area.as_deref().is_some_and(|a| !a.is_empty());
    if custom_slice && args.lightweight.is_some() {
        invalid!("--lightweight= may not be combined with a custom slice");
    }
    if custom_slice && area {
        invalid!("--area= may not be combined with a custom slice");
    }

    args.cmdline = command_line(&opts)?;
    if !args.cmdline.is_empty() {
        if args.validate {
            invalid!("Option '--validate' cannot be used with a command");
        }
    } else if !args.via_shell {
        args.default_command = true;
        let shell = match strv_env_get(&args.environment, "SHELL").map(str::to_string) {
            Some(shell) => shell,
            None => {
                let shell = if args.is_local() {
                    get_shell().map_err(|e| log_error_errno!(e, "Failed to determine shell"))?
                } else {
                    "/bin/sh".into()
                };
                args.setenv("SHELL", &shell)?;
                shell
            }
        };
        // The dash is how a shell knows that it is a login shell.
        args.cmdline = vec![format!("-{shell}")];
        args.exec_path = Some(shell);
    }
    if args.via_shell {
        args.exec_path = Some("/bin/sh".into());
        args.cmdline.insert(0, "-sh".into());
    }

    if !custom_slice {
        args.slice = Some(SPECIAL_USER_SLICE.into());
    }

    let user = getusername_malloc();
    let (uid, gid) = (nix::unistd::getuid(), nix::unistd::getgid());
    args.setenv("SUDO_USER", &user)?;
    args.setenv("SUDO_UID", &uid.to_string())?;
    args.setenv("SUDO_GID", &gid.to_string())?;

    args.property.extend([
        format!("LogExtraFields=ELEVATED_UID={uid}"),
        format!("LogExtraFields=ELEVATED_GID={gid}"),
        format!("LogExtraFields=ELEVATED_USER={user}"),
        "PAMName=systemd-run0".into(),
        // Services ignore it by default, which is wrong for something interactive.
        "IgnoreSIGPIPE=no".into(),
    ]);

    if args.background.is_none() && pty {
        match terminal_tint_color(args.shell_prompt_hue()) {
            Ok(color) => args.background = Some(color),
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Unable to get terminal background color, not tinting background"
                );
            }
        }
    }

    if args.shell_prompt_prefix.is_none() {
        args.shell_prompt_prefix = secure_getenv("SYSTEMD_RUN_SHELL_PROMPT_PREFIX")
            .or_else(|| emoji_enabled().then(|| format!("{} ", glyph(args.shell_prompt_glyph()))));
    }
    if let Some(prefix) = args.shell_prompt_prefix.clone().filter(|p| !p.is_empty()) {
        args.setenv("SHELL_PROMPT_PREFIX", &prefix)?;
    }

    if strv_env_get(&args.environment, "XDG_SESSION_CLASS").is_none() {
        let root = args.become_root();
        if !custom_slice && args.lightweight.is_none() && (area || root || args.empower) {
            // Those who only want privileges for a moment, do not need a service manager for that. But
            // if one user becomes another one, the full environment is the better default.
            args.lightweight = Some(true);
        }
        let class = match args.lightweight {
            None if custom_slice => Some("none"),
            None => None,
            Some(true) if !pty => Some("background-light"),
            Some(true) => Some(if root {
                "user-early-light"
            } else {
                "user-light"
            }),
            Some(false) if !pty => Some("background"),
            Some(false) => Some(if root { "user-early" } else { "user" }),
        };
        if let Some(class) = class {
            log_debug!("Setting XDG_SESSION_CLASS to '{class}'.");
            args.setenv("XDG_SESSION_CLASS", class)?;
        }
    }

    if let Some(area) = args.area.clone() {
        args.setenv("XDG_AREA", &area)?;
    }
    Ok(Some(args))
}

/// Appends an element of an array of properties.
fn append<T: Encode>(m: &mut Message, name: &str, value: T) -> Result {
    m.append(&(name, Variant(value)))
        .map_err(bus_log_create_error)
}

fn transient_unit_set_properties(
    args: &Args,
    m: &mut Message,
    t: UnitType,
    properties: &[String],
) -> Result {
    append(m, "Description", args.description.as_deref().unwrap_or(""))?;
    if args.aggressive_gc {
        append(m, "CollectMode", "inactive-or-failed")?;
    }
    // Pins the unit as long as we are around, which only works via the bus.
    if m.bus().is_some_and(|b| b.is_bus_client()) {
        append(m, "AddRef", true)?;
    }
    bus_append_unit_property_assignment_many(m, t, properties)
}

fn transient_cgroup_set_properties(args: &Args, m: &mut Message) -> Result {
    let mut name = None;
    if args.slice_inherit {
        let slice = match args.runtime_scope {
            RuntimeScope::User => cg_pid_get_user_slice(0),
            _ => cg_pid_get_slice(0),
        }
        .map_err(|e| log_error_errno!(e, "Failed to get PID slice"))?;
        name = Some(
            slice
                .strip_suffix(".slice")
                .ok_or(Errno::ENXIO)?
                .to_string(),
        );
    }
    if let Some(slice) = args.slice.as_deref().filter(|s| !s.is_empty()) {
        name = Some(name.map_or_else(|| slice.to_string(), |n| format!("{n}-{slice}")));
    }
    let Some(name) = name else { return Ok(()) };

    let slice = unit_name_mangle_with_suffix(&name, Some("as slice"), mangle_flags(args), ".slice")
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to mangle name '{}'",
                args.slice.as_deref().unwrap_or("")
            )
        })?;
    append(m, "Slice", slice)
}

fn mangle_flags(args: &Args) -> UnitNameMangle {
    if args.quiet {
        UnitNameMangle::empty()
    } else {
        UnitNameMangle::WARN
    }
}

fn transient_kill_set_properties(args: &Args, m: &mut Message) -> Result {
    if args.send_sighup {
        append(m, "SendSIGHUP", true)
    } else {
        Ok(())
    }
}

/// `$TERM` and its relatives, if the service gets a terminal, or what we have if it gets our streams.
fn terminal_environment(args: &Args, have_pty: bool) -> Vec<String> {
    if !have_pty && args.stdio != Stdio::DIRECT {
        return Vec::new();
    }
    if !stdio_is_tty(false) {
        return if have_pty {
            vec!["TERM=dumb".into()]
        } else {
            Vec::new()
        };
    }
    let var = |name: &str| getenv(name).map(|v| format!("{name}={v}"));
    match var("TERM") {
        Some(term) => [Some(term), var("COLORTERM"), var("NO_COLOR")]
            .into_iter()
            .flatten()
            .collect(),
        None => Vec::new(),
    }
}

fn transient_service_set_properties(
    args: &Args,
    m: &mut Message,
    pty: Option<(&str, BorrowedFd)>,
) -> Result {
    transient_unit_set_properties(args, m, UnitType::Service, &args.property)?;
    transient_kill_set_properties(args, m)?;
    transient_cgroup_set_properties(args, m)?;

    if args.remain_after_exit {
        append(m, "RemainAfterExit", true)?;
    }
    if let Some(t) = &args.service_type {
        append(m, "Type", t.as_str())?;
    }
    if let Some(user) = &args.exec_user {
        append(m, "User", user.as_str())?;
    }
    if let Some(group) = &args.exec_group {
        append(m, "Group", group.as_str())?;
    }
    if args.empower {
        append(m, "AmbientCapabilities", CAP_MASK_ALL)?;
        let group = nix::unistd::Group::from_name("empower")
            .map_err(|e| log_error_errno!(e, "Failed to look up group 'empower' via NSS"))?;
        if group.is_some() {
            append(m, "SupplementaryGroups", ["empower"])?;
        }
    }
    if let Some(nice) = args.nice {
        append(m, "Nice", nice)?;
    }
    if let Some(d) = &args.working_directory {
        append(m, "WorkingDirectory", d.as_str())?;
    }
    if let Some(d) = &args.root_directory {
        let flags = libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC | libc::AT_RECURSIVE as u32;
        let fd = sd_basic::missing_syscall::open_tree(nix::fcntl::AT_FDCWD, d, flags)
            .map_err(|e| log_error_errno!(e, "Failed to clone mount tree at '{d}'"))?;
        append(m, "RootDirectoryFileDescriptor", fd.as_fd())?;
    }

    const STREAMS: [&str; 3] = [
        "StandardInputFileDescriptor",
        "StandardOutputFileDescriptor",
        "StandardErrorFileDescriptor",
    ];
    if let Some((path, fd)) = pty {
        append(m, "TTYPath", path)?;
        for name in STREAMS {
            append(m, name, fd)?;
        }
    } else if args.stdio == Stdio::DIRECT {
        for (name, fd) in STREAMS.into_iter().zip(0..) {
            // SAFETY: only copied, and an error if the stream is closed.
            append(m, name, unsafe { BorrowedFd::borrow_raw(fd) })?;
        }
    }

    for e in terminal_environment(args, pty.is_some()) {
        append(m, "Environment", [e])?;
    }
    if !args.environment.is_empty() {
        append(m, "Environment", args.environment.as_slice())?;
    }

    if let Some(argv0) = args.cmdline.first() {
        let path = args.exec_path.as_ref().unwrap_or(argv0).as_str();
        if !args.expand_environment || args.via_shell {
            let mut flags = ExecCommandFlags::empty();
            flags.set(ExecCommandFlags::NO_ENV_EXPAND, !args.expand_environment);
            flags.set(ExecCommandFlags::IGNORE_FAILURE, args.ignore_failure);
            flags.set(ExecCommandFlags::VIA_SHELL, args.via_shell);
            let opts = exec_command_flags_to_strv(flags)
                .map_err(|e| log_error_errno!(e, "Failed to format execute flags"))?;
            append(m, "ExecStartEx", [(path, args.cmdline.as_slice(), opts)])?;
        } else {
            append(
                m,
                "ExecStart",
                [(path, args.cmdline.as_slice(), args.ignore_failure)],
            )?;
        }
    }
    Ok(())
}

fn transient_scope_set_properties(args: &Args, m: &mut Message, allow_pidfd: bool) -> Result {
    transient_unit_set_properties(args, m, UnitType::Scope, &args.property)?;
    transient_kill_set_properties(args, m)?;
    transient_cgroup_set_properties(args, m)?;
    let own = pidref_set_self()?;
    bus_append_scope_pidref(m, &own, allow_pidfd).map_err(bus_log_create_error)
}

/// Our PID and pidfd ID are unique since the machine was booted. Old kernels do not have the latter.
fn make_unit_name(t: UnitType) -> Result<String> {
    let own = pidref_set_self()
        .map_err(|e| log_error_errno!(e, "Failed to get reference to my own process"))?;
    Ok(match pidref_acquire_pidfd_id(&own) {
        Ok(()) => format!("run-p{}-i{}.{}", own.pid, own.fd_id.get(), t.as_str()),
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to acquire pidfd ID of myself, defaulting to randomized unit name"
            );
            format!("run-r{}.{}", sd_id128_randomize(), t.as_str())
        }
    })
}

fn connect_bus(args: &Args) -> Result<Bus> {
    // References to units only work via the bus, not on the private connection.
    let via_bus = args.wait
        || !args.stdio.is_empty()
        || (args.runtime_scope == RuntimeScope::User
            && !matches!(args.transport, BusTransport::Local | BusTransport::Capsule));
    let connect = if via_bus {
        bus_connect_transport
    } else {
        bus_connect_transport_systemd
    };
    let bus = connect(args.transport, args.host.as_deref(), args.runtime_scope)
        .map_err(|e| bus_log_connect_error(e, args.transport, args.runtime_scope))?;
    bus.set_allow_interactive_authorization(args.ask_password);
    Ok(bus)
}

/// What we want to know about the unit.
struct Properties {
    active_state: Option<String>,
    job: Option<String>,
    inactive_exit_usec: u64,
    inactive_enter_usec: u64,
    result: Option<String>,
    exit_code: i32,
    exit_status: i32,
    cpu_usage_nsec: u64,
    memory_peak: u64,
    memory_swap_peak: u64,
    ip_ingress_bytes: u64,
    ip_egress_bytes: u64,
    io_read_bytes: u64,
    io_write_bytes: u64,
}

static PROPERTIES: &[BusPropertiesMap<Properties>] = &[
    bus_property!("ActiveState", "s", active_state),
    bus_property!("InactiveExitTimestampMonotonic", "t", inactive_exit_usec),
    bus_property!("InactiveEnterTimestampMonotonic", "t", inactive_enter_usec),
    bus_property!("Result", "s", result),
    bus_property!("ExecMainCode", "i", exit_code),
    bus_property!("ExecMainStatus", "i", exit_status),
    bus_property!("CPUUsageNSec", "t", cpu_usage_nsec),
    bus_property!("MemoryPeak", "t", memory_peak),
    bus_property!("MemorySwapPeak", "t", memory_swap_peak),
    bus_property!("IPIngressBytes", "t", ip_ingress_bytes),
    bus_property!("IPEgressBytes", "t", ip_egress_bytes),
    bus_property!("IOReadBytes", "t", io_read_bytes),
    bus_property!("IOWriteBytes", "t", io_write_bytes),
    bus_property!("Job", "(uo)", => |p, _, m| {
        let (id, job) = m.read::<(u32, ObjectPath)>()?;
        p.job = (id != 0).then(|| job.into());
        Ok(())
    }),
];

impl Properties {
    fn is_over(&self) -> bool {
        matches!(self.active_state.as_deref(), Some("inactive" | "failed"))
    }
}

struct RunContext {
    event: EventLoop<Self>,
    exit_code: Option<i32>,
    args: Args,
    // Before the master, which it uses.
    forward: Option<PtyForward>,
    pty_fd: Option<OwnedFd>,
    unit: String,
    bus_path: String,
    start_job: Option<String>,
    bus: Option<BusEvent<Self>>,
    retry_timer: Option<SourceId>,
    properties: Properties,
}

impl HasEventLoop for RunContext {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasExit for RunContext {
    fn exit_code(&mut self) -> &mut Option<i32> {
        &mut self.exit_code
    }

    fn on_exit(&mut self) {
        pty_forward_on_exit(self);
    }
}

impl HasPtyForward for RunContext {
    fn pty_forward(&mut self) -> &mut Option<PtyForward> {
        &mut self.forward
    }

    fn pty_forward_hangup(&mut self, r: Result) -> Result {
        match r {
            Err(Errno::ECANCELED) => {
                log_debug_errno_field!(Errno::ECANCELED, "PTY forwarder disconnected.");
                if !self.args.wait {
                    event_exit(self, 0);
                    return Ok(());
                }
                // With --wait only the forwarding is over, but not the wait for the end of the service.
            }
            Err(e) => {
                event_exit(self, 1);
                return Err(log_error_errno!(e, "Error on PTY forwarding logic"));
            }
            Ok(()) => {}
        }
        self.check_done();
        Ok(())
    }
}

impl RunContext {
    /// An error that ends the program.
    fn fail(&mut self, e: Errno) -> Errno {
        event_exit(self, 1);
        e
    }

    fn retry_later(&mut self, e: Errno) -> Result {
        log_warning_errno!(e, "Failed to reconnect, retrying in 2s");
        let r = self.event.add_time_relative(
            libc::CLOCK_MONOTONIC,
            2 * USEC_PER_SEC,
            0,
            Rc::new(|c: &mut Self, _, _| {
                c.event.drop_source(&mut c.retry_timer);
                c.reconnect()
            }),
        );
        match r {
            Ok(source) => self.retry_timer = Some(source),
            Err(e) => return Err(self.fail(log_error_errno!(e, "Failed to install retry timer"))),
        }
        Ok(())
    }

    fn reconnect(&mut self) -> Result {
        self.detach_bus();

        let bus = match connect_bus(&self.args) {
            Ok(bus) => bus,
            Err(e) => return self.retry_later(e),
        };
        let r = bus.call_method(
            Some("org.freedesktop.systemd1"),
            &self.bus_path,
            Some("org.freedesktop.systemd1.Unit"),
            "Ref",
            &(),
        );
        if let Err(e) = r {
            // The service manager probably has not finished reexecution yet.
            if bus_error_is_connection(&e) || bus_error_is_unknown_service(&e) {
                return self.retry_later(e.errno());
            }
            if e.has_name(SD_BUS_ERROR_UNKNOWN_OBJECT) {
                log_warning_errno_field!(
                    e,
                    "Unit deactivated during reconnection to the bus, exiting."
                );
            } else {
                log_error_errno_field!(
                    e.errno(),
                    "Failed to re-add reference to unit: {}",
                    e.bus_error_message()
                );
            }
            return Err(self.fail(e.errno()));
        }

        self.attach_bus(&bus).map_err(|e| self.fail(e))?;
        log_info!("Reconnected to bus.");
        self.update()
    }

    fn check_started(&mut self) -> Result {
        if self.start_job.is_none() || self.start_job == self.properties.job {
            return Ok(());
        }
        self.start_job = None;

        // With --pty-late now is the time.
        self.setup_ptyfwd().map_err(|e| self.fail(e))?;

        if !self.properties.is_over() {
            sd_notify(&format!("READY=1\nRUN_UNIT={}", self.unit));
        }
        Ok(())
    }

    fn check_done(&mut self) {
        if !self.properties.is_over() || self.start_job.is_some() || self.properties.job.is_some() {
            return;
        }
        if self.forward.is_none() {
            event_exit(self, 0);
            return;
        }

        // Write what is still queued, and end with the hangup that comes after it.
        if let Err(e) = pty_forward_drain(self) {
            log_error_errno!(e, "Failed to drain PTY forwarder");
            event_exit(self, 1);
            return;
        }
        if let Err(e) = pty_forward_honor_vhangup(self) {
            log_error_errno!(e, "Failed to make PTY forwarder honor vhangup()");
            event_exit(self, 1);
        }
    }

    fn update(&mut self) -> Result {
        let Some(bus) = self.bus.as_ref().map(|b| b.bus().clone()) else {
            return Ok(());
        };
        let r = bus_map_all_properties(
            &bus,
            "org.freedesktop.systemd1",
            &self.bus_path,
            PROPERTIES,
            &mut self.properties,
        );
        if let Err(e) = r {
            // The service manager might be restarting.
            if bus_error_is_connection(&e) || bus_error_is_unknown_service(&e) {
                log_full_errno_field!(
                    LOG_INFO,
                    e.errno(),
                    "Bus call failed due to connection problems. Trying to reconnect..."
                );
                return self.reconnect();
            }
            log_error_errno_field!(
                e.errno(),
                "Failed to query unit state: {}",
                e.bus_error_message()
            );
            return Err(self.fail(e.errno()));
        }

        self.check_started()?;
        self.check_done();
        Ok(())
    }

    fn attach_bus(&mut self, bus: &Bus) -> Result {
        let rule = MatchRule::signal(
            Some("org.freedesktop.systemd1"),
            Some(&self.bus_path),
            Some("org.freedesktop.DBus.Properties"),
            Some("PropertiesChanged"),
        );
        let rule = rule
            .and_then(|rule| bus.add_match_async(&rule.to_string()).map(|_| rule))
            .map_err(|e| log_error_errno!(e, "Failed to request PropertiesChanged signal match"))?;

        let handler = move |c: &mut Self, _: &Bus, m: &Message| {
            if rule.matches(m) {
                let _ = c.update();
            } else if is_disconnected(m) {
                log_info!("Got disconnected from bus connection. Trying to reconnect...");
                let _ = c.reconnect();
                // A connection made by bus_connect_transport() ends the program, whoever else hears of it.
                log_debug!("Bus connection disconnected, exiting.");
                event_exit(c, 1);
            }
        };
        let attached = bus_attach_event(self, bus, PRIORITY_NORMAL, Rc::new(handler))
            .map_err(|e| log_error_errno!(e, "Failed to attach bus to event loop"))?;
        self.bus = Some(attached);
        Ok(())
    }

    fn detach_bus(&mut self) {
        if let Some(bus) = self.bus.take() {
            bus_detach_event(self, bus);
        }
    }

    fn setup_ptyfwd(&mut self) -> Result {
        let Some(master) = self.pty_fd.as_ref().map(|fd| fd.as_raw_fd()) else {
            return Ok(());
        };
        if self.forward.is_some() {
            return Ok(());
        }

        // From now on the terminal is not theirs.
        polkit_agent_close();
        ask_password_agent_close();

        if !self.args.quiet {
            log_info!("Press ^] three times within 1s to disconnect TTY.");
        }
        // SAFETY: nobody touches `pty_fd` as long as there is a forwarder.
        unsafe { pty_forward_new(self, master, PtyForwardFlags::IGNORE_INITIAL_VHANGUP) }
            .map_err(|e| log_error_errno!(e, "Failed to create PTY forwarder"))?;

        // Terminal events come before those of the bus.
        let _ = pty_forward_set_priority(self, PRIORITY_IMPORTANT);
        if let Some(f) = &mut self.forward {
            if let Some(color) = self.args.background.as_deref().filter(|b| !b.is_empty()) {
                f.set_background_color(Some(color));
            }
            let circle = self.args.pty_window_glyph();
            let _ = f.set_window_title(Some(circle), self.args.host.as_deref(), &self.args.cmdline);
        }
        Ok(())
    }

    fn show_result(&self) -> Result {
        let p = &self.properties;
        let mut t = Table::new_vertical();

        if let Some(result) = &p.result {
            let color = if result == "success" {
                ansi_highlight_green()
            } else {
                ansi_highlight_red()
            };
            t.add_many([
                Cell::field("Finished with result"),
                Cell::string(result).color(color),
            ]);
        }
        if p.exit_code > 0 {
            let status = if p.exit_code == libc::CLD_EXITED {
                exit_status_to_string(p.exit_status, ExitStatusClass::FULL)
                    .unwrap_or("n/a")
                    .to_string()
            } else {
                signal_to_string(p.exit_status)
            };
            let code = sigchld_code_to_string(p.exit_code).unwrap_or("(null)");
            t.add_many([
                Cell::field("Main processes terminated with"),
                Cell::string(format!("code={code}, status={}/{status}", p.exit_status)),
            ]);
        }

        let is_set = |t: u64| t > 0 && t != USEC_INFINITY;
        if is_set(p.inactive_enter_usec)
            && is_set(p.inactive_exit_usec)
            && p.inactive_enter_usec > p.inactive_exit_usec
        {
            let runtime = CellData::TimespanMsec(p.inactive_enter_usec - p.inactive_exit_usec);
            t.add_many([Cell::field("Service runtime"), Cell::new(runtime)]);
        }
        if p.cpu_usage_nsec != u64::MAX {
            let cpu = CellData::TimespanMsec(p.cpu_usage_nsec.div_ceil(1000));
            t.add_many([Cell::field("CPU time consumed"), Cell::new(cpu)]);
        }

        let bytes = |b: u64| format_bytes(b).unwrap_or_default();
        if p.memory_peak != u64::MAX {
            let swap = match p.memory_swap_peak {
                u64::MAX => String::new(),
                swap => format!(" (swap: {})", bytes(swap)),
            };
            t.add_many([
                Cell::field("Memory peak"),
                Cell::string(format!("{}{swap}", bytes(p.memory_peak))),
            ]);
        }
        for (field, incoming, i, outgoing, o) in [
            (
                "IP Traffic",
                "received",
                p.ip_ingress_bytes,
                "sent",
                p.ip_egress_bytes,
            ),
            (
                "IO Bytes",
                "read",
                p.io_read_bytes,
                "written",
                p.io_write_bytes,
            ),
        ] {
            let parts: Vec<String> = [(incoming, i), (outgoing, o)]
                .into_iter()
                .filter(|(_, b)| !matches!(*b, 0 | u64::MAX))
                .map(|(what, b)| format!("{what} {}", bytes(b)))
                .collect();
            if !parts.is_empty() {
                t.add_many([Cell::field(field), Cell::string(parts.join(", "))]);
            }
        }

        let s = t
            .format_to_string()
            .map_err(|e| log_error_errno!(e, "Failed to print table"))?;
        std::io::stderr()
            .write_all(s.as_bytes())
            .map_err(|e| log_error_errno!(sd_basic::errno::errno_of(&e), "Failed to print table"))
    }
}

fn new_start_transient_unit(args: &Args, bus: &Bus, name: &str) -> Result<Message> {
    let mut m = bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, "StartTransientUnit")?;
    m.append(name)?;
    m.append(args.job_mode.as_str())?;
    Ok(m)
}

/// A complete call: `properties` fills the array of properties, `auxiliary` that of auxiliary units.
fn make_transient_unit(
    args: &Args,
    bus: &Bus,
    name: &str,
    properties: impl FnOnce(&mut Message) -> Result,
    auxiliary: impl FnOnce(&mut Message) -> Result,
) -> Result<Message> {
    let mut m = new_start_transient_unit(args, bus, name).map_err(bus_log_create_error)?;
    m.open_container(b'a', "(sv)")
        .map_err(bus_log_create_error)?;
    properties(&mut m)?;
    m.close_container().map_err(bus_log_create_error)?;
    m.open_container(b'a', "(sa(sv))")
        .map_err(bus_log_create_error)?;
    auxiliary(&mut m)?;
    m.close_container().map_err(bus_log_create_error)?;
    Ok(m)
}

fn bus_call_with_hint(args: &Args, bus: &Bus, m: Message, name: &str) -> Result<String> {
    let reply = bus.call(m, 0).map_err(|e| {
        log_error_errno_field!(
            e.errno(),
            "Failed to start transient {name} unit: {}",
            e.bus_error_message()
        );
        if !args.expand_environment
            && e.has_names(&[
                SD_BUS_ERROR_UNKNOWN_PROPERTY,
                SD_BUS_ERROR_PROPERTY_READ_ONLY,
            ])
        {
            log_full_errno_field!(
                LOG_NOTICE,
                e.errno(),
                "Hint: --expand-environment=no is not supported by old systemd"
            );
        }
        e.errno()
    })?;
    reply
        .read::<ObjectPath>()
        .map(Into::into)
        .map_err(bus_log_parse_error)
}

/// A null ID if there is none, or if the service manager cannot be asked right now. Without a unit it
/// is about the one we are part of.
fn acquire_invocation_id(bus: &Bus, unit: Option<&str>) -> Result<Id128> {
    let path = unit.map_or_else(
        || "/org/freedesktop/systemd1/unit/self".into(),
        unit_dbus_path_from_name,
    );
    let reply: BusResult<Message> = bus.get_property(
        Some("org.freedesktop.systemd1"),
        &path,
        Some("org.freedesktop.systemd1.Unit"),
        "InvocationID",
    );
    let reply = match reply {
        Ok(reply) => reply,
        Err(e) if bus_error_is_connection(&e) || bus_error_is_unknown_service(&e) => {
            log_debug_errno_field!(
                e,
                "Invocation ID request failed due to bus connection problems, ignoring: {}",
                e.bus_error_message()
            );
            return Ok(Id128::NULL);
        }
        Err(e) => {
            return Err(log_error_errno_field!(
                e.errno(),
                "Failed to request invocation ID for unit: {}",
                e.bus_error_message()
            ));
        }
    };
    let id = reply
        .read::<Variant<Vec<u8>>>()
        .map_err(bus_log_parse_error)?
        .0;
    match <[u8; 16]>::try_from(id.as_slice()) {
        Ok(bytes) => Ok(Id128 { bytes }),
        Err(_) if id.is_empty() => Ok(Id128::NULL),
        Err(_) => Err(bus_log_parse_error(Errno::EINVAL)),
    }
}

fn fchown_to_capsule(fd: BorrowedFd, capsule: &str) -> Result {
    let flags = ChaseFlags::SAFE | ChaseFlags::PROHIBIT_SYMLINKS;
    let st = chase_and_stat(&format!("/run/capsules/{capsule}"), None, flags)?;
    fchmod_and_chown(fd, 0o600, st.st_uid, st.st_gid).map(drop)
}

fn print_unit_invocation(args: &Args, unit: &str, invocation_id: Id128) -> Result {
    if args.json_format_flags.contains(FormatFlags::OFF) {
        if invocation_id.is_null() {
            log_info!("Running as unit: {unit}");
        } else {
            log_info!("Running as unit: {unit}; invocation ID: {invocation_id}");
        }
        return Ok(());
    }
    let mut o = json::Map::new();
    o.insert("unit".into(), unit.into());
    if !invocation_id.is_null() {
        o.insert("invocation_id".into(), invocation_id.to_string().into());
    }
    json::dump_stdout(Some(&o.into()), args.json_format_flags)
}

/// The master and the path of the other side, on the system or in the container where the command runs.
fn acquire_pty(args: &Args) -> Result<(OwnedFd, String, OwnedFd)> {
    let mode = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let machine = args.transport == BusTransport::Machine;
    let host = args.host.as_deref().unwrap_or("");

    let (master, path) = if machine {
        let system_bus = Bus::open_system()
            .map_err(|e| log_error_errno!(e, "Failed to connect to system bus"))?;
        system_bus.set_allow_interactive_authorization(args.ask_password);
        // There can be a user in front of the name.
        let (_, h) = split_user_at_host(host)
            .map_err(|e| log_error_errno!(e, "Failed to split host specification '{host}'"))?;
        let reply = bus_call_method(
            &system_bus,
            &BUS_MACHINE_MGR,
            "OpenMachinePTY",
            &(h.unwrap_or(".host"),),
        )
        .map_err(|e| {
            log_error_errno_field!(
                e.errno(),
                "Failed to get machine PTY: {}",
                e.bus_error_message()
            )
        })?;
        let (fd, path) = reply
            .read_args::<(UnixFd, String)>()
            .map_err(bus_log_parse_error)?;
        let master =
            fd.0.as_fd()
                .try_clone_to_owned()
                .map_err(|e| log_error_errno!(e, "Failed to duplicate master fd"))?;
        (master, path)
    } else {
        openpt_allocate(mode | OFlag::O_NONBLOCK)
            .map_err(|e| log_error_errno!(e, "Failed to acquire pseudo tty"))?
    };
    let peer = pty_open_peer(master.as_fd(), mode).map_err(|e| {
        if machine {
            log_error_errno!(e, "Failed to open PTY peer")
        } else {
            log_error_errno!(e, "Failed to open pty peer")
        }
    })?;
    if args.transport == BusTransport::Capsule {
        fchown_to_capsule(peer.as_fd(), host)
            .map_err(|e| log_error_errno!(e, "Failed to chown tty to capsule UID/GID"))?;
    }
    Ok((master, path, peer))
}

fn open_agents(args: &Args) {
    let _ = polkit_agent_open_if_enabled(args.is_local(), args.ask_password);
    let _ = ask_password_agent_open_if_enabled(args.is_local(), args.ask_password);
}

/// How to wait for jobs, and what to add to the commands in hints.
fn wait_flags(args: &Args) -> (WaitJobsFlags, &'static [&'static str]) {
    let flags = if args.quiet {
        WaitJobsFlags::empty()
    } else {
        WaitJobsFlags::LOG_ERROR
    };
    (
        flags,
        if args.runtime_scope == RuntimeScope::User {
            &["--user"]
        } else {
            &[]
        },
    )
}

fn mangle_unit(args: &Args, unit: &str, operation: &str, suffix: &str) -> Result<String> {
    unit_name_mangle_with_suffix(
        unit,
        Some(operation),
        mangle_flags(args) | UnitNameMangle::STRICT,
        suffix,
    )
}

/// Closes the context of the terminal emulator at the end, whatever that is.
struct OscContext(Id128);

impl Drop for OscContext {
    fn drop(&mut self) {
        if let Some(seq) = osc_context_close(self.0) {
            osc_context_print(&seq);
        }
    }
}

fn start_transient_service(args: Args, bus: Bus) -> Result<i32> {
    open_agents(&args);

    let pty = if args.stdio == Stdio::PTY {
        Some(acquire_pty(&args)?)
    } else {
        None
    };
    let unit = match &args.unit {
        Some(unit) => mangle_unit(&args, unit, "as unit", ".service")
            .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?,
        None => make_unit_name(UnitType::Service)?,
    };

    // If we wait for the service to end, or read its output, the end of the job is not that interesting.
    let watch = args.wait || !args.stdio.is_empty();
    let mut w = if !args.no_block && !watch {
        Some(bus_wait_for_jobs_new(&bus).map_err(|e| log_error_errno!(e, "Could not watch jobs"))?)
    } else {
        None
    };

    let m = make_transient_unit(
        &args,
        &bus,
        &unit,
        |m| {
            transient_service_set_properties(
                &args,
                m,
                pty.as_ref()
                    .map(|(_, path, peer)| (path.as_str(), peer.as_fd())),
            )
        },
        |_| Ok(()),
    )?;
    // If the service closes the other side, nobody else shall have it open.
    let pty_fd = pty.map(|(master, _, _)| master);

    let journal = if args.verbose {
        let output = args.output.map(OutputMode::as_str);
        journal_fork(args.runtime_scope, std::slice::from_ref(&unit), output)
            .ok()
            .flatten()
    } else {
        None
    };

    let object = bus_call_with_hint(&args, &bus, m, "service")?;
    let mut start_job = None;
    if let Some(w) = &mut w {
        let (flags, extra_args) = wait_flags(&args);
        bus_wait_for_jobs_one(w, &object, flags, extra_args)?;
    } else if !args.no_block {
        start_job = Some(object);
    }

    if !args.quiet {
        let invocation_id = acquire_invocation_id(&bus, Some(&unit))?;
        print_unit_invocation(&args, &unit, invocation_id)?;
    }
    if !watch {
        bus.flush_close();
        return Ok(0);
    }

    let mut c = RunContext {
        event: EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to get event loop"))?,
        exit_code: None,
        args,
        forward: None,
        pty_fd,
        bus_path: unit_dbus_path_from_name(&unit),
        unit,
        start_job,
        bus: None,
        retry_timer: None,
        properties: Properties {
            active_state: None,
            job: None,
            inactive_exit_usec: USEC_INFINITY,
            inactive_enter_usec: USEC_INFINITY,
            result: None,
            exit_code: 0,
            exit_status: 0,
            cpu_usage_nsec: u64::MAX,
            memory_peak: u64::MAX,
            memory_swap_peak: u64::MAX,
            ip_ingress_bytes: u64::MAX,
            ip_egress_bytes: u64::MAX,
            io_read_bytes: u64::MAX,
            io_write_bytes: u64::MAX,
        },
    };

    let mut _osc_context = None;
    if c.pty_fd.is_some() {
        if let Some(user) = c.args.exec_user.as_deref().filter(|_| !terminal_is_dumb()) {
            let (seq, id) = osc_context_open_chpriv(user);
            osc_context_print(&seq);
            _osc_context = Some(OscContext(id));
        }
        let _ = event_set_signal_exit(&mut c);
        if c.args.pty_late == Some(false) {
            c.setup_ptyfwd()?;
        }
    }

    c.attach_bus(&bus)?;
    drop(bus);
    c.update()?;
    event_loop(&mut c).map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;

    // The last messages come before the summary.
    drop(journal);

    if c.args.wait && !c.args.quiet {
        let _ = c.show_result();
    }

    let bus = c.bus.as_ref().map(|b| b.bus().clone());
    c.detach_bus();
    pty_forward_free(&mut c);
    if let Some(bus) = bus {
        bus.flush_close();
    }

    // If the unit defines e.g. SuccessExitStatus=, then success is what it says it is.
    Ok(match c.properties.result.as_deref() {
        Some("success") => 0,
        Some("exit-code") if c.properties.exit_status > 0 => c.properties.exit_status,
        Some("signal") => EXIT_EXCEPTION,
        _ => 1,
    })
}

/// Without privileges it is fine to stay in our group.
fn check_group_setup(r: Result, gid: libc::gid_t, message: &str) -> Result {
    r.or_else(|e| {
        if !errno_is_privilege(e) || gid != nix::unistd::getgid().as_raw() {
            return Err(log_error_errno!(e, "{message}"));
        }
        log_debug_errno!(e, "{message}, ignoring");
        Ok(())
    })
}

/// Our environment, apart from what is no valid UTF-8 and nobody wants to change.
fn environ() -> (Vec<String>, Vec<OsString>) {
    let (mut valid, mut other) = (Vec::new(), Vec::new());
    for (name, value) in std::env::vars_os() {
        let mut e = name;
        e.push("=");
        e.push(value);
        match e.into_string() {
            Ok(e) => valid.push(e),
            Err(e) => other.push(e),
        }
    }
    (valid, other)
}

/// Only returns if it fails.
fn start_transient_scope(mut args: Args, bus: &Bus) -> Result<i32> {
    let mut w =
        bus_wait_for_jobs_new(bus).map_err(|e| log_error_errno!(e, "Could not watch jobs"))?;
    let scope = match &args.unit {
        Some(unit) => mangle_unit(&args, unit, "as unit", ".scope")
            .map_err(|e| log_error_errno!(e, "Failed to mangle scope name"))?,
        None => make_unit_name(UnitType::Scope)?,
    };

    open_agents(&args);

    let mut allow_pidfd = true;
    let reply = loop {
        let properties = |m: &mut Message| transient_scope_set_properties(&args, m, allow_pidfd);
        let m = make_transient_unit(&args, bus, &scope, properties, |_| Ok(()))?;
        match bus.call(m, 0) {
            Ok(reply) => break reply,
            Err(e)
                if allow_pidfd
                    && e.has_names(&[
                        SD_BUS_ERROR_UNKNOWN_PROPERTY,
                        SD_BUS_ERROR_PROPERTY_READ_ONLY,
                    ]) =>
            {
                log_debug!("Retrying with classic PIDs.");
                allow_pidfd = false;
            }
            Err(e) => {
                return Err(log_error_errno_field!(
                    e.errno(),
                    "Failed to start transient scope unit: {}",
                    e.bus_error_message()
                ));
            }
        }
    };
    let object: String = reply
        .read::<ObjectPath>()
        .map(Into::into)
        .map_err(bus_log_parse_error)?;
    let (flags, extra_args) = wait_flags(&args);
    bus_wait_for_jobs_one(&mut w, &object, flags, extra_args)?;

    let mut user_env = Vec::new();
    let invocation_id = acquire_invocation_id(bus, None)?;
    if invocation_id.is_null() {
        log_debug!("No invocation ID set.");
    } else {
        user_env.push(format!("INVOCATION_ID={invocation_id}"));
    }

    // They use the terminal, and once we have dropped privileges we could not stop them any more.
    polkit_agent_close();
    ask_password_agent_close();

    if let Some(nice) = args.nice {
        // SAFETY: a plain system call.
        Errno::result(unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) })
            .map_err(|e| log_error_errno!(e, "Failed to set nice level"))?;
    }

    let mut gid = None;
    if let Some(group) = &args.exec_group {
        let creds = get_group_creds(group, UserCredsFlags::empty()).map_err(|e| {
            log_error_errno_field!(
                e,
                "Failed to resolve group '{group}': {}",
                strerror_group(e)
            )
        })?;
        gid = Some(creds.1);
    }

    let mut uid = None;
    if let Some(name) = &args.exec_user {
        let flags = UserCredsFlags::CLEAN
            | UserCredsFlags::SUPPRESS_PLACEHOLDER
            | UserCredsFlags::PREFER_NSS;
        let creds = get_user_creds(name, flags).map_err(|e| {
            log_error_errno_field!(e, "Failed to resolve user '{name}': {}", strerror_user(e))
        })?;
        let user = creds.username.unwrap_or_else(|| name.clone());
        user_env.extend(creds.home.map(|h| format!("HOME={h}")));
        user_env.extend(creds.shell.map(|s| format!("SHELL={s}")));
        user_env.push(format!("USER={user}"));
        user_env.push(format!("LOGNAME={user}"));

        let gid = *gid.get_or_insert(creds.gid);
        let what = format!("Failed to initialize supplementary groups for user '{user}'");
        check_group_setup(initgroups_wrapper(&user, gid), gid, &what)?;
        uid = Some(creds.uid);
    } else if let Some(gid) = gid {
        check_group_setup(
            maybe_setgroups(&[]),
            gid,
            "Failed to drop supplementary groups",
        )?;
    }

    if let Some(gid) = gid {
        // SAFETY: the call takes numbers only.
        Errno::result(unsafe { libc::setresgid(gid, gid, gid) })
            .map_err(|e| log_error_errno!(e, "Failed to change GID to {gid}"))?;
    }
    if let Some(uid) = uid {
        // SAFETY: as above.
        Errno::result(unsafe { libc::setresuid(uid, uid, uid) })
            .map_err(|e| log_error_errno!(e, "Failed to change UID to {uid}"))?;
    }
    if let Some(d) = &args.working_directory {
        nix::unistd::chdir(d.as_str())
            .map_err(|e| log_error_errno!(e, "Failed to change directory to '{d}'"))?;
    }

    let (own_env, other_env) = environ();
    let env = strv_env_merge(&[&own_env, &user_env, &args.environment]);

    if !args.quiet {
        print_unit_invocation(&args, &scope, invocation_id)?;
    }

    if args.expand_environment {
        let expanded = replace_env_argv(&args.cmdline, &env)
            .map_err(|e| log_error_errno!(e, "Failed to expand environment variables"))?;
        args.cmdline = expanded.value;
        if !expanded.unset.is_empty() {
            log_warning!(
                "Referenced but unset environment variable evaluates to an empty string: {}",
                expanded.unset.join(", ")
            );
        }
        if !expanded.bad.is_empty() {
            log_warning!(
                "Invalid environment variable name evaluates to an empty string: {}",
                expanded.bad.join(", ")
            );
        }
    }

    let _ = sd_basic::stdio::stdout().flush();
    let cstring = |s: Vec<u8>| CString::new(s).map_err(|_e| Errno::EINVAL);
    let argv = args
        .cmdline
        .iter()
        .map(|a| cstring(a.as_bytes().to_vec()))
        .collect::<Result<Vec<_>>>()?;
    let env = env
        .into_iter()
        .map(OsString::from)
        .chain(other_env)
        .map(|e| cstring(e.into_vec()));
    let env = env.collect::<Result<Vec<_>>>()?;
    let empty = CString::default();
    let e = nix::unistd::execvpe(argv.first().unwrap_or(&empty), &argv, &env).unwrap_err();
    Err(log_error_errno!(e, "Failed to execute"))
}

fn start_transient_trigger(args: &Args, bus: &Bus, suffix: &str) -> Result<i32> {
    let mut w = if args.no_block {
        None
    } else {
        Some(bus_wait_for_jobs_new(bus).map_err(|e| log_error_errno!(e, "Could not watch jobs"))?)
    };

    let change_suffix = |name: &str, suffix: &str| {
        unit_name_change_suffix(name, suffix)
            .map_err(|e| log_error_errno!(e, "Failed to change unit suffix"))
    };
    let mangle = |unit: &str, operation: &str, suffix: &str| {
        mangle_unit(args, unit, operation, suffix)
            .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))
    };
    let (trigger, service) = match args.unit.as_deref().map(|u| (u, unit_name_to_type(u))) {
        Some((unit, Some(UnitType::Service))) => (change_suffix(unit, suffix)?, unit.to_string()),
        Some((unit, Some(t @ (UnitType::Path | UnitType::Socket | UnitType::Timer)))) => {
            if &suffix[1..] != t.as_str() {
                invalid!(
                    "Specified unit '{unit}' does not match requested {} trigger.",
                    &suffix[1..]
                );
            }
            (unit.to_string(), change_suffix(unit, ".service")?)
        }
        Some((unit, _)) => {
            let service = mangle(unit, "as unit", ".service")?;
            (mangle(unit, "as trigger", suffix)?, service)
        }
        None => {
            let service = make_unit_name(UnitType::Service)?;
            (change_suffix(&service, suffix)?, service)
        }
    };

    let m = make_transient_unit(
        args,
        bus,
        &trigger,
        |m| match suffix {
            ".path" => transient_unit_set_properties(args, m, UnitType::Path, &args.path_property),
            ".socket" => {
                transient_unit_set_properties(args, m, UnitType::Socket, &args.socket_property)
            }
            _ => {
                transient_unit_set_properties(args, m, UnitType::Timer, &args.timer_property)?;
                // Our timers go away once they have elapsed.
                append(m, "RemainAfterElapse", false)
            }
        },
        |m| {
            if args.cmdline.is_empty() {
                return Ok(());
            }
            m.open_container(b'r', "sa(sv)")
                .map_err(bus_log_create_error)?;
            m.append(service.as_str()).map_err(bus_log_create_error)?;
            m.open_container(b'a', "(sv)")
                .map_err(bus_log_create_error)?;
            transient_service_set_properties(args, m, None)?;
            m.close_container().map_err(bus_log_create_error)?;
            m.close_container().map_err(bus_log_create_error)
        },
    )?;

    open_agents(args);

    let object = bus_call_with_hint(args, bus, m, &suffix[1..])?;
    if let Some(w) = &mut w {
        let (flags, extra_args) = wait_flags(args);
        bus_wait_for_jobs_one(w, &object, flags, extra_args)?;
    }

    if !args.quiet {
        log_info!("Running {} as unit: {trigger}", &suffix[1..]);
        if !args.cmdline.is_empty() {
            log_info!("Will run service as unit: {service}");
        }
    }
    Ok(0)
}

fn shall_make_executable_absolute(args: &Args) -> bool {
    const OTHER_ROOTS: [&str; 6] = [
        "RootDirectory=",
        "RootImage=",
        "RootMStack=",
        "ExecSearchPath=",
        "MountImages=",
        "ExtensionImages=",
    ];

    args.exec_path.is_none()
        && !args.cmdline.is_empty()
        && args.is_local()
        && empty_or_root(args.root_directory.as_deref())
        // The service manager may see other files than we do.
        && !(args.root_directory.is_none() && running_in_chroot() == Ok(true))
        && !args.property.iter().any(|p| OTHER_ROOTS.iter().any(|r| p.starts_with(r)))
}

fn polkit_validate(args: &Args, bus: &Bus) -> Result<i32> {
    let mut flags = run_polkit::ALWAYS_QUERY;
    if args.ask_password {
        flags |= run_polkit::ALLOW_INTERACTIVE;
    }
    let _ = polkit_agent_open_if_enabled(args.is_local(), args.ask_password);
    polkit_check_authorization(bus, flags).map(|(authorized, _)| !authorized as i32)
}

/// What the unit is described as if the user did not say it.
fn default_description(args: &Args) -> String {
    let quote = |l: &[String]| quote_command_line(l, ShellEscapeFlags::EMPTY);
    let t = match args.cmdline.as_slice() {
        [] => args.unit.clone().unwrap_or_default(),
        [_] if args.via_shell => match &args.exec_user {
            Some(user) => format!("LOGIN: {user}"),
            None => "LOGIN".into(),
        },
        [_, rest @ ..] if args.via_shell => quote(rest),
        [argv0, rest @ ..] => {
            // The dash of a login shell would only confuse.
            let argv0 = argv0.strip_prefix('-').unwrap_or(argv0).to_string();
            quote(&[&[argv0], rest].concat())
        }
    };
    format!("[{}] {t}", program_name())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let name = secure_getenv("SYSTEMD_INVOKED_AS").filter(|e| !e.is_empty());
    let name = name
        .or_else(|| argv.first().map(|a| a.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let args = if invoked_as(&name, "run0") {
        parse_argv_sudo_mode(argv)?
    } else {
        parse_argv(argv)?
    };
    let Some(mut args) = args else { return Ok(0) };

    if shall_make_executable_absolute(&args) {
        // Fails early, and searches in the $PATH of the user, while the service manager has a fixed one.
        match find_executable(&args.cmdline[0]) {
            Ok(command) => args.cmdline[0] = command,
            Err(e) if errno_is_privilege(e) => {
                log_debug_errno!(
                    e,
                    "Failed to find executable '{}' due to permission problems, leaving path as is",
                    args.cmdline[0]
                );
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to find executable {}",
                    args.cmdline[0]
                ));
            }
        }
    }
    if args.description.is_none() {
        args.description = Some(default_description(&args));
    }

    let bus = connect_bus(&args)?;

    if args.remove_timestamp || args.reset_timestamp {
        if args.remove_timestamp {
            polkit_revoke_temporary_authorizations(&bus)?;
        } else if let (true, Some(id)) = polkit_check_authorization(&bus, run_polkit::ALWAYS_QUERY)?
        {
            polkit_revoke_temporary_authorization_by_id(&bus, &id)?;
        }
        if !args.validate && args.default_command {
            return Ok(0);
        }
    }
    if args.validate {
        return polkit_validate(&args, &bus);
    }

    let r = if args.scope {
        start_transient_scope(args, &bus)
    } else if !args.path_property.is_empty() {
        start_transient_trigger(&args, &bus, ".path")
    } else if !args.socket_property.is_empty() {
        start_transient_trigger(&args, &bus, ".socket")
    } else if !args.timer_property.is_empty() {
        start_transient_trigger(&args, &bus, ".timer")
    } else {
        return start_transient_service(args, bus);
    };
    bus.flush_close();
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions() {
        let args = |cmdline: &[&str], via_shell| Args {
            cmdline: cmdline.iter().map(ToString::to_string).collect(),
            via_shell,
            exec_user: Some("me".into()),
            unit: Some("a.service".into()),
            ..Default::default()
        };
        for (cmdline, via_shell, expected) in [
            (
                &["/bin/echo", "a b", "c"][..],
                false,
                r#"/bin/echo "a b" c"#,
            ),
            (&["-bash"], false, "bash"),
            (&["bash"], true, "LOGIN: me"),
            (&["bash", "-c", "true"], true, "-c true"),
            (&[], false, "a.service"),
        ] {
            let s = default_description(&args(cmdline, via_shell));
            assert_eq!(s.split_once("] ").unwrap().1, expected);
        }
    }

    #[test]
    fn names_of_units_are_valid() {
        for t in [UnitType::Service, UnitType::Scope] {
            let name = make_unit_name(t).unwrap();
            let flags = sd_basic::unit_name::UnitNameFlags::PLAIN;
            assert!(
                sd_basic::unit_name::unit_name_is_valid(&name, flags),
                "{name}"
            );
            assert!(name.ends_with(&format!(".{}", t.as_str())), "{name}");
        }
    }
}
