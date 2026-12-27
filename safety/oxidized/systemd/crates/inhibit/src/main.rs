//! systemd-inhibit: `src/login/inhibit.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use sd_basic::log::log_open;
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pid_get_comm, pidref_safe_fork,
    pidref_wait_for_terminate_and_check,
};
use sd_basic::signal_util::ignore_signals;
use sd_basic::string_util::string_contains_word;
use sd_basic::strv::strv_split;
use sd_basic::terminal_util::columns;
use sd_basic::user_util::uid_to_name;
use sd_basic::{Result, log_error_errno};
use sd_bus::bus_util::{BusTransport, bus_log_connect_error};
use sd_bus::{Bus, BusResult, RuntimeScope, UnixFd};
use sd_bus_shared::bus_locator::{BUS_LOGIN_MGR, bus_call_method};
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, OptionParserMode,
    VERSION, option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_json_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

struct Args {
    what: Option<String>,
    who: Option<String>,
    why: Option<String>,
    mode: Option<String>,
    ask_password: bool,
    pager_flags: PagerFlags,
    legend: bool,
    json_format_flags: FormatFlags,
    list: bool,
    command: Vec<OsString>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-inhibit"],
    abstract_: "Execute a process while inhibiting shutdown/sleep/idle.",
    argspec: &["COMMAND…", "--list"],
    man_pages: &["systemd-inhibit(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_ASK_PASSWORD,
    NO_PAGER,
    NO_LEGEND,
    JSON,
    option_long(
        "what",
        "WHAT",
        "Operations to inhibit, colon separated list (shutdown, sleep, idle, handle-power-key, \
         handle-suspend-key, handle-hibernate-key, handle-lid-switch)",
    ),
    option_long("who", "STRING", "A descriptive string who is inhibiting"),
    option_long(
        "why",
        "STRING",
        "A descriptive string why is being inhibited",
    ),
    option_long("mode", "MODE", "One of block, block-weak, or delay"),
    option_long("list", "", "List active inhibitors"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The lock is held for as long as the descriptor is open.
fn inhibit(args: &Args, bus: &Bus, who: &str) -> BusResult<OwnedFd> {
    let _ = polkit_agent_open_if_enabled(true, args.ask_password);
    let or = |s: &Option<String>, default: &str| s.clone().unwrap_or_else(|| default.into());
    let what = or(&args.what, "idle:sleep:shutdown");
    let why = or(&args.why, "Unknown reason");
    let mode = or(&args.mode, "block");
    let reply = bus_call_method(
        bus,
        &BUS_LOGIN_MGR,
        "Inhibit",
        &(what.as_str(), who, why.as_str(), mode.as_str()),
    )?;
    let fd = reply.read::<UnixFd>()?;
    fd.0.try_clone()
        .map_err(|e| sd_bus::Error::from_errno(sd_basic::errno::errno_of(&e), ""))
}

fn fnmatch_casefold(pattern: &str, s: &str) -> bool {
    sd_basic::glob_util::fnmatch(pattern, s, libc::FNM_CASEFOLD)
}

fn print_inhibitors(args: &Args, bus: &Bus) -> Result {
    pager_open(args.pager_flags);

    let reply = bus_call_method(bus, &BUS_LOGIN_MGR, "ListInhibitors", &()).map_err(|e| {
        log_error_synthetic!(
            e.errno(),
            "Could not get active inhibitors: {}",
            e.bus_error_message()
        )
    })?;

    let mut table = Table::new(&["who", "uid", "user", "pid", "comm", "what", "why", "mode"]);
    // The reason is little more than a comment, so it is the first to be cut.
    let why = table.header_cell(6);
    *why = why.clone().weight(20);
    let who = table.header_cell(0);
    *who = who.clone().maximum_width(columns() as usize / 2);

    let what_filter = args
        .what
        .as_deref()
        .map(|w| strv_split(w, Some(":")))
        .unwrap_or_default();
    type Inhibitor<'a> = (&'a str, &'a str, &'a str, &'a str, u32, u32);
    for (what, who, why, mode, uid, pid) in reply
        .read::<Vec<Inhibitor>>()
        .map_err(bus_log_parse_error)?
    {
        if what_filter
            .iter()
            .any(|op| string_contains_word(what, Some(":"), op) != Ok(true))
            || args.who.as_deref().is_some_and(|w| w != who)
            || args
                .why
                .as_deref()
                .is_some_and(|w| !fnmatch_casefold(w, why))
            || args.mode.as_deref().is_some_and(|m| m != mode)
        {
            continue;
        }
        let pid = pid as libc::pid_t;
        table.add_many([
            Cell::string(who),
            Cell::new(CellData::Uid(uid)),
            Cell::string(uid_to_name(uid)),
            Cell::new(CellData::Pid(pid)),
            Cell::string(pid_get_comm(pid).unwrap_or_else(|_| "n/a".into())),
            Cell::string(what),
            Cell::string(why),
            Cell::string(mode),
        ]);
    }

    if !table.is_empty() {
        table.set_sort(&[1, 0, 5, 6]);
        table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    if args.legend && args.json_format_flags.contains(FormatFlags::OFF) {
        if table.is_empty() {
            println!("No inhibitors.");
        } else {
            println!("\n{} inhibitors listed.", table.rows() - 1);
        }
    }
    Ok(())
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        what: None,
        who: None,
        why: None,
        mode: None,
        ask_password: true,
        pager_flags: PagerFlags::empty(),
        legend: true,
        json_format_flags: FormatFlags::OFF,
        list: false,
        command: Vec::new(),
    };
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-ask-password" => args.ask_password = false,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "what" => args.what = Some(opts.arg().into()),
            "who" => args.who = Some(opts.arg().into()),
            "why" => args.why = Some(opts.arg().into()),
            "mode" => args.mode = Some(opts.arg().into()),
            "list" => args.list = true,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.command = opts.args_os().to_vec();
    args.list |= args.command.is_empty();
    Ok(Some(args))
}

fn run_command(args: &Args, bus: &Bus) -> Result<i32> {
    // Ctrl-c is for the command.
    let _ = ignore_signals(&[libc::SIGINT]);

    let name = args.command[0].to_string_lossy();
    let who = args.who.clone().unwrap_or_else(|| {
        args.command
            .iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    });
    let _fd = inhibit(args, bus, &who).map_err(|e| {
        log_error_synthetic!(e.errno(), "Failed to inhibit: {}", e.bus_error_message())
    })?;

    let argv: Vec<CString> = args
        .command
        .iter()
        .filter_map(|a| CString::new(a.as_bytes().to_vec()).ok())
        .collect();
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    match pidref_safe_fork("(inhibit)", flags)? {
        ForkResult::Child(_) => {
            let e = nix::unistd::execvp(&argv[0], &argv).unwrap_err();
            let _ = log_open();
            log_error_errno!(e, "Failed to execute '{name}'");
            // SAFETY: skips the exit handlers, which are the parent's.
            unsafe { libc::_exit(1) }
        }
        ForkResult::Parent(child) => {
            pidref_wait_for_terminate_and_check(Some(&name), &child, WaitFlags::LOG_ABNORMAL)
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let bus = Bus::open_system()
        .map_err(|e| bus_log_connect_error(e, BusTransport::Local, RuntimeScope::System))?;
    bus.set_allow_interactive_authorization(args.ask_password);

    let r = if args.list {
        print_inhibitors(&args, &bus).map(|()| 0)
    } else {
        run_command(&args, &bus)
    };
    bus.flush_close();
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
