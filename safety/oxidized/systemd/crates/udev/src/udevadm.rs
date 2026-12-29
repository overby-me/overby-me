//! udevadm: `src/udev/udevadm.c`. Invoked as systemd-udevd this is the daemon.

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libblkid.so.1", "libselinux.so.1";
}

mod udevadm_cat;
mod udevadm_control;
mod udevadm_hwdb;
mod udevadm_info;
mod udevadm_lock;
mod udevadm_monitor;
mod udevadm_settle;
mod udevadm_test;
mod udevadm_test_builtin;
mod udevadm_trigger;
mod udevadm_util;
mod udevadm_verify;
mod udevadm_wait;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::Result;
use sd_basic::argv_util::invoked_as;
use sd_basic::label_util::mac_init;
use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_shared::build::version_only;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, OptionParser, OptionParserMode, VERSION_WITH_V, option,
    option_namespace,
};
use sd_shared::pager::PagerFlags;
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, VerbFunc, command, verb, verb_noarg,
};
use sd_varlink::json::FormatFlags;
use systemd_udev::udev_config;
use systemd_udev::udev_util::udev_parse_config;
use systemd_udev::udevd::run_udevd;

/// A verb whose options are in the namespace `ns`.
const fn udevadm_verb(
    dispatch: VerbFunc<()>,
    name: &'static str,
    ns: &'static str,
    argspec: &'static [&'static str],
    flags: VerbFlags,
    help: &'static str,
) -> Item<()> {
    verb(dispatch, name, argspec, VERB_ANY, VERB_ANY, flags, help).option_namespace(ns)
}

const NONE: VerbFlags = VerbFlags::empty();

const ITEMS: &[Item<()>] = &[
    command(CommandDescription {
        names: &["udevadm"],
        abstract_: "Send control commands or test the device manager.",
        argspec: &["COMMAND [COMMAND OPTION…]"],
        man_pages: &["udevadm(8)"],
        option_namespace: Some("udevadm"),
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        NONE,
        "Show this help",
    ),
    udevadm_verb(
        udevadm_info::verb_info_main,
        "info",
        "udevadm-info",
        &["[DEVPATH|FILE]"],
        NONE,
        "Query sysfs or the udev database",
    ),
    udevadm_verb(
        udevadm_trigger::verb_trigger_main,
        "trigger",
        "udevadm-trigger",
        &["DEVPATH"],
        NONE,
        "Request events from the kernel",
    ),
    udevadm_verb(
        udevadm_settle::verb_settle_main,
        "settle",
        "udevadm-settle",
        &[],
        NONE,
        "Wait for pending udev events",
    ),
    udevadm_verb(
        udevadm_control::verb_control_main,
        "control",
        "udevadm-control",
        &[],
        VerbFlags::OPTION_REQUIRED,
        "Control the udev daemon",
    ),
    udevadm_verb(
        udevadm_monitor::verb_monitor_main,
        "monitor",
        "udevadm-monitor",
        &[],
        NONE,
        "Listen to kernel and udev events",
    ),
    udevadm_verb(
        udevadm_test::verb_test_main,
        "test",
        "udevadm-test",
        &["DEVPATH"],
        NONE,
        "Test an event run",
    ),
    udevadm_verb(
        udevadm_test_builtin::verb_builtin_main,
        "test-builtin",
        "udevadm-test-builtin",
        &["COMMAND DEVPATH"],
        NONE,
        "Test a built-in command",
    ),
    udevadm_verb(
        udevadm_verify::verb_verify_main,
        "verify",
        "udevadm-verify",
        &["[FILE…]"],
        NONE,
        "Verify udev rules files",
    ),
    udevadm_verb(
        udevadm_cat::verb_cat_main,
        "cat",
        "udevadm-cat",
        &["[FILE…]"],
        NONE,
        "Show udev rules files",
    ),
    udevadm_verb(
        udevadm_wait::verb_wait_main,
        "wait",
        "udevadm-wait",
        &["DEVICE [DEVICE…]"],
        NONE,
        "Wait for device or device symlink",
    ),
    udevadm_verb(
        udevadm_lock::verb_lock_main,
        "lock",
        "udevadm-lock",
        &["COMMAND", "--print"],
        NONE,
        "Lock a block device and run a command",
    ),
    udevadm_verb(
        udevadm_hwdb::verb_hwdb_main,
        "hwdb",
        "udevadm-hwdb",
        &[],
        VerbFlags::DEPRECATED,
        "Update or query the hardware database",
    )
    .footer("Verb 'hwdb' is deprecated. Use systemd-hwdb instead."),
    verb_noarg(verb_version_main, "version", ""),
    command(udev_config::COMMAND),
];

const UDEVADM_OPTIONS: &[Opt] = &[
    option_namespace("udevadm"),
    HELP,
    VERSION_WITH_V,
    option("d", "debug", "", "Enable debug logging"),
    INTROSPECT_CLI,
];

const OPTION_NAMESPACES: &[&[Opt]] = &[
    UDEVADM_OPTIONS,
    udevadm_cat::OPTIONS,
    udevadm_control::OPTIONS,
    udevadm_hwdb::OPTIONS,
    udevadm_info::OPTIONS,
    udevadm_lock::OPTIONS,
    udevadm_monitor::OPTIONS,
    udevadm_settle::OPTIONS,
    udevadm_test::OPTIONS,
    udevadm_test_builtin::OPTIONS,
    udevadm_trigger::OPTIONS,
    udevadm_verify::OPTIONS,
    udevadm_wait::OPTIONS,
    udev_config::OPTIONS,
];

const N_OPTIONS: usize = {
    let (mut n, mut i) = (0, 0);
    while i < OPTION_NAMESPACES.len() {
        n += OPTION_NAMESPACES[i].len();
        i += 1;
    }
    n
};

const OPTIONS: [Opt; N_OPTIONS] = {
    let mut all = [HELP; N_OPTIONS];
    let (mut n, mut i) = (0, 0);
    while i < OPTION_NAMESPACES.len() {
        let mut j = 0;
        while j < OPTION_NAMESPACES[i].len() {
            all[n] = OPTION_NAMESPACES[i][j];
            n += 1;
            j += 1;
        }
        i += 1;
    }
    all
};

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: &OPTIONS,
};

fn verb_option_parser(argv: &[String], namespace: &'static str) -> OptionParser {
    CLI.option_parser(argv.iter().map(Into::into).collect())
        .namespace(namespace)
}

/// Answers the options that all verbs have. Nothing is left to do then.
#[expect(
    clippy::unreachable,
    reason = "the parser knows no options but those that are declared"
)]
fn common_option<T>(c: &str, verb: &str) -> Result<Option<T>> {
    match c {
        "help" => drop(CLI.command_print_verb_help(verb, Some(PagerFlags::empty()))?),
        "version" => version_only(),
        "introspect-cli" => drop(CLI.introspect_cli(FormatFlags::OFF)?),
        _ => unreachable!("option {c} is declared, but not handled"),
    }
    Ok(None)
}

fn print_help() -> Result<i32> {
    CLI.command_print_help_name("udevadm", Some(PagerFlags::empty()))
}

fn verb_help(_: &[String], _: usize, _: &mut ()) -> Result<i32> {
    print_help()
}

fn verb_version_main(_: &[String], _: usize, _: &mut ()) -> Result<i32> {
    version_only();
    Ok(0)
}

/// The verb and its arguments. None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Vec<String>>> {
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::StopAtFirstNonoption)
        .namespace("udevadm");
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return print_help().map(|_| None),
            "debug" => drop(log_set_max_level(LOG_DEBUG)),
            _ => return common_option(c, "udevadm"),
        }
    }
    Ok(Some(opts.args()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    if argv
        .first()
        .is_some_and(|a| invoked_as(&a.to_string_lossy(), "udevd"))
    {
        return run_udevd(&CLI, argv).map(|()| 0);
    }

    let _ = udev_parse_config();
    log_setup();

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    mac_init()?;
    CLI.dispatch_verb(&args, &mut ())
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}

#[cfg(test)]
mod tests {
    use sd_shared::options::options_find_namespace;

    use super::*;

    #[test]
    fn all_verbs_have_options() {
        for verb in CLI.verbs() {
            if let Some(ns) = verb.option_namespace {
                let options = options_find_namespace(CLI.options, Some(ns)).expect(ns);
                assert_eq!(
                    (options[0].name(), options[1].name()),
                    ("help", "version"),
                    "{ns}"
                );
            }
        }
        assert!(options_find_namespace(CLI.options, Some("udevd")).is_some_and(|o| o.len() == 10));
    }
}
