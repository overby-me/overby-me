//! `src/udev/udevadm-test.c`

use std::io::Write;

use sd_basic::log::{
    LOG_DEBUG, LOG_INFO, LogTarget, log_get_max_level, log_get_target, log_set_max_level,
    stderr_is_journal,
};
use sd_basic::signal_util::{sigprocmask, sigset_all};
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_device::DeviceAction;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::log_setup;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, Opt, RESOLVE_NAMES, VERSION_WITH_V, option, option_namespace,
};
use sd_shared::parse_argument::{parse_json_argument, parse_path_argument};
use sd_varlink::json::FormatFlags;
use systemd_udev::udev_builtin::{UdevBuiltinDestructor, udev_builtin_init};
use systemd_udev::udev_def::{EventMode, ResolveNameTiming};
use systemd_udev::udev_dump::dump_event;
use systemd_udev::udev_event::{UdevEvent, udev_event_execute_rules};
use systemd_udev::udev_rules::udev_rules_load;

use crate::udevadm_util::{
    find_device_with_action, parse_device_action, parse_resolve_name_timing,
};
use crate::{CLI, common_option, verb_option_parser};

pub const OPTIONS: &[Opt] = &[
    option_namespace("udevadm-test"),
    HELP,
    VERSION_WITH_V,
    option("a", "action", "ACTION|help", "Set action string"),
    RESOLVE_NAMES,
    option(
        "D",
        "extra-rules-dir",
        "DIR",
        "Also load rules from the directory",
    ),
    option("v", "verbose", "", "Show verbose logs"),
    JSON,
    INTROSPECT_CLI,
];

struct Args {
    action: DeviceAction,
    resolve_name_timing: ResolveNameTiming,
    syspath: String,
    extra_rules_dir: Vec<String>,
    verbose: bool,
    json_format_flags: FormatFlags,
}

/// None if there is nothing left to do.
fn parse_argv(argv: &[String]) -> Result<Option<Args>> {
    let mut args = Args {
        action: DeviceAction::Add,
        resolve_name_timing: ResolveNameTiming::Early,
        syspath: String::new(),
        extra_rules_dir: Vec::new(),
        verbose: false,
        json_format_flags: FormatFlags::OFF,
    };
    let mut opts = verb_option_parser(argv, "udevadm-test");
    while let Some(c) = opts.option_parse()? {
        match c {
            "action" => match parse_device_action(opts.arg())? {
                Some(action) => args.action = action,
                None => return Ok(None),
            },
            "resolve-names" => match parse_resolve_name_timing(opts.arg())? {
                Some(timing) => args.resolve_name_timing = timing,
                None => return Ok(None),
            },
            "extra-rules-dir" => args
                .extra_rules_dir
                .extend(parse_path_argument(opts.arg(), false)?),
            "verbose" => args.verbose = true,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            _ => return common_option(c, "test"),
        }
    }
    args.syspath = opts
        .args()
        .into_iter()
        .next()
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "syspath parameter missing."))?;
    Ok(Some(args))
}

/// Between the parts of the log, if somebody reads it on a terminal.
fn maybe_insert_empty_line() {
    let on_stderr = match log_get_target() {
        LogTarget::Console | LogTarget::ConsolePrefixed => true,
        LogTarget::Auto => !stderr_is_journal(),
        _ => false,
    };
    if log_get_max_level() >= LOG_INFO && on_stderr {
        let _ = std::io::stderr().write_all(b"\n");
    }
}

pub fn verb_test_main(argv: &[String], _: usize, _: &mut ()) -> Result<i32> {
    log_set_max_level(LOG_DEBUG);
    log_setup();

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    log_info!(
        "This program is for debugging only, it does not run any program\n\
         specified by a RUN key. It may show incorrect results, because\n\
         some values may be different, or not available at a simulation run."
    );

    maybe_insert_empty_line();
    log_info!("Loading builtins...");
    udev_builtin_init();
    let _builtins = UdevBuiltinDestructor::default();
    log_info!("Loading builtins done.");

    maybe_insert_empty_line();
    log_info!("Loading udev rules files...");
    let rules = udev_rules_load(args.resolve_name_timing, &args.extra_rules_dir)
        .map_err(|e| log_error_errno!(e, "Failed to read udev rules"))?;
    log_info!("Loading udev rules files done.");

    let dev = find_device_with_action(&args.syspath, args.action)
        .map_err(|e| log_error_errno!(e, "Failed to open device '{}'", args.syspath))?;
    // Not what an earlier event left in the database.
    dev.seal();

    let mut event = UdevEvent::new(&dev, None, EventMode::UdevadmTest);
    event.trace = args.verbose;

    sigprocmask(libc::SIG_SETMASK, Some(&sigset_all()))?;

    maybe_insert_empty_line();
    let hint = if args.verbose {
        ""
    } else {
        " (verbose logs can be shown by -v/--verbose)"
    };
    log_info!("Processing udev rules{hint}...");
    let _ = udev_event_execute_rules(&mut event, &rules);
    log_info!("Processing udev rules done.");

    maybe_insert_empty_line();
    dump_event(
        &event,
        args.json_format_flags,
        &mut sd_basic::stdio::stdout(),
    );
    maybe_insert_empty_line();
    Ok(0)
}
