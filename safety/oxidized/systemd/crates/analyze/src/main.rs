//! systemd-analyze, a port of upstream's `src/analyze`: what the boot spent its time with, how units
//! depend on each other, and whether their files and various expressions are correct.

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libapparmor.so.1", "libcryptsetup.so.12", "libselinux.so.1";
    suggested: "libcrypto.so.4", "libdw.so.1", "libelf.so.1";
}

mod analyze;
mod analyze_architectures;
mod analyze_blame;
mod analyze_calendar;
mod analyze_capability;
mod analyze_cat_config;
mod analyze_chid;
mod analyze_compare_versions;
mod analyze_condition;
mod analyze_critical_chain;
mod analyze_dlopen_metadata;
mod analyze_dot;
mod analyze_dump;
mod analyze_exit_status;
mod analyze_fdstore;
mod analyze_filesystems;
mod analyze_image_policy;
mod analyze_inspect_elf;
mod analyze_log_control;
mod analyze_malloc;
mod analyze_plot;
mod analyze_security;
mod analyze_service_watchdogs;
mod analyze_smbios11;
mod analyze_syscall_filter;
mod analyze_time;
mod analyze_time_data;
mod analyze_timespan;
mod analyze_timestamp;
mod analyze_tpm2;
mod analyze_unit_files;
mod analyze_unit_gdb;
mod analyze_unit_paths;
mod analyze_unit_shell;
mod analyze_verify;
mod analyze_verify_util;

use std::ffi::{CString, OsString};
use std::process::ExitCode;

use sd_basic::extract_word::ExtractFlags;
use sd_basic::image_policy::parse_image_policy_argument;
use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::is_path;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::string_util::WHITESPACE;
use sd_basic::strv::strv_split_full;
use sd_basic::time::{parse_sec, parse_timestamp};
use sd_basic::unit_def::UnitType;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus_shared::bus_unit_util::bus_dump_transient_settings;
use sd_bus_shared::bus_util::BusTransport;
use sd_bus_shared::parse_argument::parse_machine_argument;
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    HELP, HOST, INTROSPECT_CLI, JSON, MACHINE, NO_PAGER, Opt, OptionParserMode, POSITIONAL,
    VERSION, option, option_long, option_positional,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::{parse_boolean_argument, parse_json_argument, parse_path_argument};
use sd_shared::pretty_print::CatFlags;
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, VerbFunc, command, verb,
    verb_default_noarg, verb_group, verb_noarg,
};

use crate::analyze::{Args, CapabilityMode, DotMode};
use crate::analyze_architectures::verb_architectures;
use crate::analyze_blame::verb_blame;
use crate::analyze_calendar::verb_calendar;
use crate::analyze_capability::verb_capabilities;
use crate::analyze_cat_config::verb_cat_config;
use crate::analyze_chid::verb_chid;
use crate::analyze_compare_versions::verb_compare_versions;
use crate::analyze_condition::verb_condition;
use crate::analyze_critical_chain::verb_critical_chain;
use crate::analyze_dlopen_metadata::verb_dlopen_metadata;
use crate::analyze_dot::verb_dot;
use crate::analyze_dump::verb_dump;
use crate::analyze_exit_status::verb_exit_status;
use crate::analyze_fdstore::verb_fdstore;
use crate::analyze_filesystems::verb_filesystems;
use crate::analyze_image_policy::verb_image_policy;
use crate::analyze_inspect_elf::verb_elf_inspection;
use crate::analyze_log_control::verb_log_control;
use crate::analyze_malloc::verb_malloc;
use crate::analyze_plot::verb_plot;
use crate::analyze_security::verb_security;
use crate::analyze_service_watchdogs::verb_service_watchdogs;
use crate::analyze_smbios11::verb_smbios11;
use crate::analyze_syscall_filter::verb_syscall_filters;
use crate::analyze_time::verb_time;
use crate::analyze_timespan::verb_timespan;
use crate::analyze_timestamp::verb_timestamp;
use crate::analyze_tpm2::{verb_has_tpm2, verb_identify_tpm2, verb_nvpcrs, verb_pcrs, verb_srk};
use crate::analyze_unit_files::verb_unit_files;
use crate::analyze_unit_gdb::verb_unit_gdb;
use crate::analyze_unit_paths::verb_unit_paths;
use crate::analyze_unit_shell::verb_unit_shell;
use crate::analyze_verify::verb_verify;
use crate::analyze_verify_util::RecursiveErrors;

fn verb_transient_settings(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    for (i, arg) in argv.iter().skip(1).enumerate() {
        let t = UnitType::from_string(arg)
            .ok_or_else(|| log_error_errno_field!(Errno::EINVAL, "Invalid unit type '{arg}'."))?;
        if i > 0 {
            println!();
        }
        bus_dump_transient_settings(t);
    }
    Ok(0)
}

fn verb_help(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

const fn any(
    dispatch: VerbFunc<Args>,
    name: &'static str,
    argspec: &'static [&'static str],
    min_args: u32,
    help: &'static str,
) -> Item<Args> {
    verb(
        dispatch,
        name,
        argspec,
        min_args,
        VERB_ANY,
        VerbFlags::empty(),
        help,
    )
}

const fn hidden(
    dispatch: VerbFunc<Args>,
    name: &'static str,
    min_args: u32,
    max_args: u32,
) -> Item<Args> {
    verb(
        dispatch,
        name,
        &[],
        min_args,
        max_args,
        VerbFlags::empty(),
        "",
    )
}

// Changes here belong into the shell completions of bash and zsh as well.
const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-analyze"],
        abstract_: "Profile systemd, show unit dependencies, check unit files.",
        man_pages: &["systemd-analyze(1)"],
        ..CommandDescription::EMPTY
    }),
    hidden(verb_help, "help", VERB_ANY, VERB_ANY),
    verb_group("Boot Analysis"),
    verb_default_noarg(verb_time, "time", "Print time required to boot the machine"),
    verb_noarg(
        verb_blame,
        "blame",
        "Print list of running units ordered by time to init",
    ),
    any(
        verb_critical_chain,
        "critical-chain",
        &["[UNIT...]"],
        VERB_ANY,
        "Print a tree of the time critical chain of units",
    ),
    verb_group("Dependency Analysis"),
    verb_noarg(
        verb_plot,
        "plot",
        "Output SVG graphic showing service initialization",
    ),
    any(
        verb_dot,
        "dot",
        &["[UNIT...]"],
        VERB_ANY,
        "Output dependency graph in dot(1) format",
    ),
    any(
        verb_dump,
        "dump",
        &["[PATTERN...]"],
        VERB_ANY,
        "Output state serialization of service manager",
    ),
    verb_group("Configuration Files and Search Paths"),
    any(
        verb_cat_config,
        "cat-config",
        &["NAME|PATH..."],
        2,
        "Show configuration file and drop-ins",
    ),
    any(
        verb_unit_files,
        "unit-files",
        &[],
        VERB_ANY,
        "List files and symlinks for units",
    ),
    verb(
        verb_unit_paths,
        "unit-paths",
        &[],
        1,
        1,
        VerbFlags::empty(),
        "List load directories for units",
    ),
    verb_group("Enumerate OS Concepts"),
    any(
        verb_exit_status,
        "exit-status",
        &["[STATUS...]"],
        VERB_ANY,
        "List exit status definitions",
    ),
    any(
        verb_capabilities,
        "capability",
        &["[CAP...]"],
        VERB_ANY,
        "List capability definitions",
    ),
    any(
        verb_syscall_filters,
        "syscall-filter",
        &["[NAME...]"],
        VERB_ANY,
        "List syscalls in seccomp filters",
    ),
    any(
        verb_filesystems,
        "filesystems",
        &["[NAME...]"],
        VERB_ANY,
        "List known filesystems",
    ),
    any(
        verb_architectures,
        "architectures",
        &["[NAME...]"],
        VERB_ANY,
        "List known architectures",
    ),
    verb_noarg(
        verb_smbios11,
        "smbios11",
        "List strings passed via SMBIOS Type #11",
    ),
    any(verb_chid, "chid", &[], VERB_ANY, "List local CHIDs"),
    any(
        verb_transient_settings,
        "transient-settings",
        &["TYPE..."],
        2,
        "List transient settings for unit TYPE",
    ),
    verb_group("Expression Evaluation"),
    any(
        verb_condition,
        "condition",
        &["CONDITION..."],
        VERB_ANY,
        "Evaluate conditions and asserts",
    ),
    verb(
        verb_compare_versions,
        "compare-versions",
        &["V1 [OP] V2"],
        3,
        4,
        VerbFlags::empty(),
        "Compare two version strings",
    ),
    verb(
        verb_image_policy,
        "image-policy",
        &["POLICY..."],
        2,
        2,
        VerbFlags::empty(),
        "Analyze image policy string",
    ),
    verb_group("Clock & Time"),
    any(
        verb_calendar,
        "calendar",
        &["SPEC..."],
        2,
        "Validate repetitive calendar time events",
    ),
    any(
        verb_timestamp,
        "timestamp",
        &["TIMESTAMP..."],
        2,
        "Validate a timestamp",
    ),
    any(
        verb_timespan,
        "timespan",
        &["SPAN..."],
        2,
        "Validate a time span",
    ),
    verb_group("Unit & Service Analysis"),
    any(
        verb_verify,
        "verify",
        &["FILE..."],
        2,
        "Check unit files for correctness",
    ),
    any(
        verb_security,
        "security",
        &["[UNIT...]"],
        VERB_ANY,
        "Analyze security of unit",
    ),
    any(
        verb_fdstore,
        "fdstore",
        &["SERVICE..."],
        2,
        "Show file descriptor store contents of service",
    ),
    any(
        verb_malloc,
        "malloc",
        &["[D-BUS SERVICE...]"],
        VERB_ANY,
        "Dump malloc stats of a D-Bus service",
    ),
    any(
        verb_unit_gdb,
        "unit-gdb",
        &["SERVICE"],
        2,
        "Attach a debugger to the given running service",
    ),
    any(
        verb_unit_shell,
        "unit-shell",
        &["SERVICE [COMMAND ...]"],
        2,
        "Run command on the namespace of the service",
    ),
    verb_group("Executable Analysis"),
    any(
        verb_elf_inspection,
        "inspect-elf",
        &["FILE..."],
        2,
        "Parse and print ELF package metadata",
    ),
    verb(
        verb_dlopen_metadata,
        "dlopen-metadata",
        &["FILE"],
        2,
        2,
        VerbFlags::empty(),
        "Parse and print ELF dlopen metadata",
    ),
    verb_group("TPM Operations"),
    verb_noarg(
        verb_has_tpm2,
        "has-tpm2",
        "Report whether TPM2 support is available",
    ),
    verb_noarg(
        verb_identify_tpm2,
        "identify-tpm2",
        "Show TPM2 vendor information",
    ),
    any(
        verb_pcrs,
        "pcrs",
        &["[PCR...]"],
        VERB_ANY,
        "Show TPM2 PCRs and their names",
    ),
    any(
        verb_nvpcrs,
        "nvpcrs",
        &["[NVPCR...]"],
        VERB_ANY,
        "Show additional TPM2 PCRs stored in NV indexes",
    ),
    verb(
        verb_srk,
        "srk",
        &["[>FILE]"],
        VERB_ANY,
        1,
        VerbFlags::empty(),
        "Write TPM2 SRK (to FILE)",
    ),
    // Superseded by verbs of systemctl.
    hidden(verb_log_control, "log-level", VERB_ANY, 2),
    hidden(verb_log_control, "log-target", VERB_ANY, 2),
    hidden(verb_log_control, "set-log-level", 2, 2),
    hidden(verb_log_control, "get-log-level", VERB_ANY, 1),
    hidden(verb_log_control, "set-log-target", 2, 2),
    hidden(verb_log_control, "get-log-target", VERB_ANY, 1),
    hidden(verb_service_watchdogs, "service-watchdogs", VERB_ANY, 2),
];

const OPTIONS: &[Opt] = &[
    option_positional(),
    HELP,
    VERSION,
    option("q", "quiet", "", "Do not emit hints"),
    option_long(
        "recursive-errors",
        "MODE",
        "Control which units are verified",
    ),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long("system", "", "Operate on system systemd instance"),
    option_long("user", "", "Operate on user systemd instance"),
    option_long("global", "", "Operate on global user configuration"),
    option_long("order", "", "Show only order in the graph"),
    option_long("require", "", "Show only requirement in the graph"),
    option_long("from-pattern", "GLOB", "Show only origins in the graph"),
    option_long("to-pattern", "GLOB", "Show only destinations in the graph"),
    option_long(
        "fuzz",
        "SECONDS",
        "Also print services which finished SECONDS earlier than the latest in the branch",
    ),
    NO_PAGER,
    HOST,
    MACHINE,
    option_long("man", "BOOL", "Whether to check for existence of man pages").optional_arg(),
    option_long(
        "generators",
        "BOOL",
        "Whether to run unit generators (which requires privileges)",
    )
    .optional_arg(),
    option_long(
        "instance",
        "NAME",
        "Specify fallback instance name for template units",
    ),
    option_long("offline", "BOOL", "Perform a security review on unit files"),
    option_long(
        "threshold",
        "N",
        "Exit with a non-zero status when overall exposure level is over threshold value",
    ),
    option_long(
        "security-policy",
        "PATH",
        "Use custom JSON security policy instead of built-in one",
    ),
    JSON,
    option_long("iterations", "N", "Show the specified number of iterations"),
    option_long(
        "base-time",
        "TIMESTAMP",
        "Calculate calendar times relative to specified time",
    ),
    option_long(
        "profile",
        "name|PATH",
        "Include the specified profile in the security review of the units",
    ),
    option(
        "U",
        "unit",
        "UNIT",
        "Evaluate conditions and asserts of unit",
    ),
    option_long("table", "", "Output plot's raw time data as a table").optional_arg(),
    option_long(
        "no-legend",
        "",
        "Disable column headers and hints in plot with either --table or --json=",
    )
    .optional_arg(),
    option_long("tldr", "", "Skip comments and empty lines"),
    option(
        "m",
        "mask",
        "",
        "Parse parameter as numeric capability mask",
    ),
    option_long(
        "scale-svg",
        "FACTOR",
        "Stretch x-axis of plot by FACTOR (default: 1.0)",
    ),
    option_long(
        "detailed",
        "",
        "Add more details to SVG plot, e.g. show activation timestamps",
    ),
    option_long(
        "drm-device",
        "PATH",
        "Use this DRM device sysfs path to get EDID",
    ),
    option_long("debugger", "DEBUGGER", "Use the given debugger"),
    option(
        "A",
        "debugger-arguments",
        "ARGS",
        "Pass the given arguments to the debugger",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// strtod(), which takes what it can and is 0 otherwise.
fn parse_factor(s: &str) -> f64 {
    let Ok(s) = CString::new(s) else { return 0.0 };
    // SAFETY: the string ends in NUL, and where the number ends is not asked for.
    unsafe { libc::strtod(s.as_ptr(), std::ptr::null_mut()) }
}

fn parse_profile(arg: &str) -> Result<Option<String>> {
    if arg.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Profile file name is empty"
        ));
    }
    if !is_path(arg) {
        return Ok(Some(arg.into()));
    }
    let profile = parse_path_argument(arg, false)?;
    if let Some(p) = profile.as_deref().filter(|p| !p.ends_with(".conf")) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Profile file name must end with .conf: {p}"
        ));
    }
    Ok(profile)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<String>)>> {
    let mut args = Args::default();
    // What follows the service name of "unit-shell" is a command line that we must not touch, but options
    // of all other verbs can be anywhere. So wait for the verb to know which it is.
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::ReturnPositionalArgs);
    let mut verb = None;

    while let Some(c) = opts.option_parse()? {
        match c {
            POSITIONAL => {
                let name = opts.arg().to_string();
                opts.set_mode(if name == "unit-shell" {
                    OptionParserMode::StopAtFirstNonoption
                } else {
                    OptionParserMode::Normal
                });
                verb = Some(name);
            }
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "quiet" => args.quiet = true,
            "recursive-errors" => {
                if opts.arg() == "help" {
                    for mode in RecursiveErrors::ALL {
                        println!("{mode}");
                    }
                    return Ok(None);
                }
                let mode = RecursiveErrors::from_string(opts.arg()).ok_or_else(|| {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Unknown mode passed to --recursive-errors='{}'.",
                        opts.arg()
                    )
                })?;
                args.recursive_errors = Some(mode);
            }
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "image" => args.image = parse_path_argument(opts.arg(), false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "system" => args.runtime_scope = RuntimeScope::System,
            "user" => args.runtime_scope = RuntimeScope::User,
            "global" => args.runtime_scope = RuntimeScope::Global,
            "order" => args.dot = DotMode::Order,
            "require" => args.dot = DotMode::Require,
            "from-pattern" => args.dot_from_patterns.push(opts.arg().into()),
            "to-pattern" => args.dot_to_patterns.push(opts.arg().into()),
            "fuzz" => args.fuzz = parse_sec(opts.arg())?,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "host" => {
                args.transport = BusTransport::Remote;
                args.host = Some(opts.arg().into());
            }
            "machine" => {
                args.host = Some(parse_machine_argument(opts.arg())?);
                args.transport = BusTransport::Machine;
            }
            "man" => args.man = parse_boolean_argument("--man", opts.optional_arg())?,
            "generators" => {
                args.generators = parse_boolean_argument("--generators", opts.optional_arg())?;
            }
            "instance" => args.instance = opts.arg().into(),
            "offline" => args.offline = parse_boolean_argument("--offline", Some(opts.arg()))?,
            "threshold" => {
                args.threshold = safe_atou(opts.arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse threshold: {}", opts.arg())
                })?;
                if args.threshold > 100 {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Failed to parse threshold: {}",
                        opts.arg()
                    ));
                }
            }
            "security-policy" => args.security_policy = parse_path_argument(opts.arg(), false)?,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "iterations" => {
                args.iterations = safe_atou(opts.arg()).map_err(|e| {
                    log_error_errno_field!(e, "Failed to parse iterations: {}", opts.arg())
                })?;
            }
            "base-time" => {
                args.base_time = parse_timestamp(opts.arg()).map_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse --base-time= parameter: {}",
                        opts.arg()
                    )
                })?;
            }
            "profile" => args.profile = parse_profile(opts.arg())?,
            "unit" => {
                let unit = unit_name_mangle(opts.arg(), UnitNameMangle::WARN).map_err(|e| {
                    log_error_errno!(e, "Failed to mangle unit name {}", opts.arg())
                })?;
                args.unit = Some(unit);
            }
            "table" => args.table = true,
            "no-legend" => args.legend = false,
            "tldr" => args.cat_flags = CatFlags::TLDR,
            "mask" => args.capability = CapabilityMode::Mask,
            "scale-svg" => args.svg_timescale = parse_factor(opts.arg()),
            "detailed" => args.detailed_svg = true,
            "drm-device" => args.drm_device_path = parse_path_argument(opts.arg(), false)?,
            "debugger" => args.debugger = Some(opts.arg().into()),
            "debugger-arguments" => {
                args.debugger_args = strv_split_full(
                    opts.arg(),
                    Some(WHITESPACE),
                    ExtractFlags::UNQUOTE,
                )
                .map_err(|e| {
                    log_error_errno!(e, "Failed to parse debugger arguments '{}'", opts.arg())
                })?;
            }
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    check_options(&args, verb.as_deref(), opts.n_args())?;

    let verb_args = verb.into_iter().chain(opts.args()).collect();
    Ok(Some((args, verb_args)))
}

const JSON_VERBS: &[&str] = &[
    "security",
    "inspect-elf",
    "dlopen-metadata",
    "plot",
    "fdstore",
    "pcrs",
    "nvpcrs",
    "architectures",
    "capability",
    "exit-status",
    "chid",
    "blame",
    "identify-tpm2",
];
const ROOT_VERBS: &[&str] = &[
    "cat-config",
    "verify",
    "condition",
    "inspect-elf",
    "unit-gdb",
];

/// Which options go with the verb and with each other. `n_args` does not count the verb.
fn check_options(args: &Args, verb: Option<&str>, n_args: usize) -> Result {
    let is = |name: &str| verb == Some(name);
    let is_in = |names: &[&str]| verb.is_some_and(|v| names.contains(&v));
    let refuse = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));

    if args.offline && !is("security") {
        return refuse("Option --offline= is only supported for security right now.");
    }
    if args.offline && n_args < 1 {
        return refuse(
            "Option --offline= requires one or more units to perform a security review.",
        );
    }
    if args.json_format_flags.enabled() && !is_in(JSON_VERBS) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Option --json= is only supported for {} right now.",
            JSON_VERBS.join(", ")
        ));
    }
    if args.threshold != 100 && !is("security") {
        return refuse("Option --threshold= is only supported for security right now.");
    }
    if args.runtime_scope == RuntimeScope::Global && !is("unit-paths") {
        return refuse("Option --global only makes sense with verb unit-paths.");
    }
    if is("cat-config") && args.runtime_scope == RuntimeScope::User {
        return refuse("Option --user is not supported for cat-config right now.");
    }
    if args.security_policy.is_some() && !is("security") {
        return refuse("Option --security-policy= is only supported for security.");
    }
    if (args.root.is_some() || args.image.is_some())
        && !is_in(ROOT_VERBS)
        && !(is("security") && args.offline)
    {
        return refuse(
            "Options --root= and --image= are only supported for cat-config, verify, condition, unit-gdb, and security when used with --offline= right now.",
        );
    }
    if args.root.is_some() && args.image.is_some() {
        return refuse(
            "Please specify either --root= or --image=, the combination of both is not supported.",
        );
    }
    if args.unit.is_some() && !is("condition") {
        return refuse("Option --unit= is only supported for condition");
    }
    if is("condition") && args.unit.is_none() && n_args < 1 {
        return refuse("Too few arguments for condition");
    }
    if is("condition") && args.unit.is_some() && n_args > 0 {
        return refuse("No conditions can be passed if --unit= is used.");
    }
    if args.table && !is("plot") {
        return refuse("Option --table is only supported for plot right now.");
    }
    if args.table && args.json_format_flags.enabled() {
        return refuse("--table and --json= are mutually exclusive.");
    }
    if args.capability != CapabilityMode::Literal && !is("capability") {
        return refuse("Option --mask is only supported for capability.");
    }
    if args.drm_device_path.is_some() && !is("chid") {
        return refuse("Option --drm-device is only supported for chid right now.");
    }
    Ok(())
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: there is only this thread.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    // Numbers are parsed as in C, whatever the locale.
    // SAFETY: there is only this thread.
    unsafe { libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr()) };
    log_setup();

    let Some((mut args, verb_args)) = parse_argv(argv)? else {
        return Ok(0);
    };

    // The image is there as long as the device is.
    let mut _loop_device = None;
    if let Some(image) = &args.image {
        let flags = DissectImageFlags::GENERIC_ROOT
            | DissectImageFlags::RELAX_VAR_CHECK
            | DissectImageFlags::READ_ONLY
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        let (directory, _, device) =
            mount_image_privately_interactively(image, args.image_policy.as_ref(), flags)?;
        args.root = Some(directory);
        _loop_device = Some(device);
    }

    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
