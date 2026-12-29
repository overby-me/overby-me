//! journalctl: `src/journal/journalctl.c`

#[macro_use(eprint, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypto.so.4";
    suggested: "libcryptsetup.so.12";
}

mod journalctl;
mod journalctl_authenticate;
mod journalctl_catalog;
mod journalctl_filter;
mod journalctl_metrics;
mod journalctl_misc;
mod journalctl_show;
mod journalctl_util;
mod journalctl_varlink;
mod journalctl_varlink_server;

use std::ffi::OsString;
use std::process::ExitCode;

use nix::mount::MntFlags;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::glob_util::glob_extend;
use sd_basic::id128::Id128;
use sd_basic::id128_print::{Id128PrettyPrintMode, id128_print_new};
use sd_basic::image_policy::parse_image_policy_argument;
use sd_basic::mount_util::umount_recursive;
use sd_basic::mountpoint_util::path_get_mnt_id;
use sd_basic::parse_util::{parse_boolean, parse_size, safe_atoi, safe_atou64};
use sd_basic::pcre2_util::{PatternCompileCase, pattern_compile_and_log};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::strv::strv_extend_strv;
use sd_basic::syslog_util::{
    log_facility_unshifted_from_string, log_facility_unshifted_to_string_alloc,
    log_level_from_string,
};
use sd_basic::time::{parse_sec, parse_timestamp};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_journal::sd_journal::JournalFlags;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, MACHINE, NO_PAGER, Opt, OptionParser, SYSTEM, USER, VERSION, option,
    option_group, option_long, option_namespace, option_short,
};
use sd_shared::output_mode::OutputMode;
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::pretty_print::terminal_urlify;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::InvocationFlags;
use sd_varlink::json::FormatFlags;

use journalctl::{ARG_LINES_ALL, ARG_LINES_DEFAULT, Action, Args};
use journalctl_authenticate::action_setup_keys;
use journalctl_catalog::{action_list_catalog, action_update_catalog};
use journalctl_filter::field_list_has_scope_options;
use journalctl_misc::*;
use journalctl_show::action_show;
use journalctl_varlink::*;
use journalctl_varlink_server::vl_server;

/// The number of a facility goes up to this.
const LOG_NFACILITIES: i32 = 24;

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["journalctl"],
    abstract_: "Query the journal.",
    argspec: &["[MATCH…]"],
    man_pages: &["journalctl(1)"],
    option_namespace: Some("journalctl"),
    ..CommandDescription::EMPTY
})];

const PRIORITY: Opt = option(
    "p",
    "priority",
    "RANGE",
    "Show entries within the specified priority range",
);
const LINES: Opt = option(
    "n",
    "lines",
    "[+]INTEGER",
    "Number of journal entries to show",
)
.optional_arg();

const OPTIONS: &[Opt] = &[
    option_namespace("journalctl-varlink"),
    SYSTEM,
    USER,
    PRIORITY,
    LINES,
    option_namespace("journalctl"),
    option_group("Source Options"),
    option_long("system", "", "Show the system journal"),
    option_long("user", "", "Show the user journal for the current user"),
    MACHINE,
    option("m", "merge", "", "Show entries from all available journals"),
    option(
        "D",
        "directory",
        "PATH",
        "Show journal files from directory",
    ),
    option("i", "file", "PATH", "Show journal file"),
    option_long("root", "PATH", "Operate on an alternate filesystem root"),
    option_long("image", "PATH", "Operate on disk image as filesystem root"),
    option_long(
        "image-policy",
        "POLICY",
        "Specify disk image dissection policy",
    ),
    option_long(
        "namespace",
        "NAMESPACE",
        "Show journal data from specified journal namespace",
    ),
    option_group("Filtering Options"),
    option(
        "S",
        "since",
        "DATE",
        "Show entries not older than the specified date",
    ),
    option(
        "U",
        "until",
        "DATE",
        "Show entries not newer than the specified date",
    ),
    option(
        "c",
        "cursor",
        "CURSOR",
        "Show entries starting at the specified cursor",
    ),
    option_long(
        "after-cursor",
        "CURSOR",
        "Show entries after the specified cursor",
    ),
    option_long(
        "cursor-file",
        "FILE",
        "Show entries after cursor in FILE and update FILE",
    ),
    option_long("this-boot", "", ""),
    option("b", "boot", "ID", "Show current boot or the specified boot").optional_arg(),
    option("u", "unit", "UNIT", "Show logs from the specified unit"),
    option_long(
        "user-unit",
        "UNIT",
        "Show logs from the specified user unit",
    ),
    option_long(
        "invocation",
        "ID",
        "Show logs from the matching invocation ID",
    ),
    option_short("I", "", "Show logs from the latest invocation of unit"),
    option(
        "t",
        "identifier",
        "ID",
        "Show entries with the specified syslog identifier",
    ),
    option(
        "T",
        "exclude-identifier",
        "ID",
        "Hide entries with the specified syslog identifier",
    ),
    PRIORITY,
    option_long(
        "facility",
        "FACILITY…",
        "Show entries with the specified facilities",
    ),
    option(
        "g",
        "grep",
        "PATTERN",
        "Show entries with MESSAGE matching PATTERN",
    ),
    option_long(
        "case-sensitive",
        "BOOL",
        "Force case sensitive or insensitive matching",
    )
    .optional_arg(),
    option(
        "k",
        "dmesg",
        "",
        "Show kernel message log from the current boot",
    ),
    option_group("Output Control Options"),
    option(
        "o",
        "output",
        "STRING",
        "Change journal output mode (short, short-precise, short-iso, short-iso-precise, short-full, \
         short-monotonic, short-unix, verbose, export, json, json-pretty, json-sse, json-seq, cat, with-unit)",
    ),
    option_long(
        "output-fields",
        "LIST",
        "Select fields to print in verbose/export/json modes",
    ),
    LINES,
    option("r", "reverse", "", "Show the newest entries first"),
    option_long("show-cursor", "", "Print the cursor after all the entries"),
    option_long(
        "utc",
        "",
        "Express time in Coordinated Universal Time (UTC)",
    ),
    option(
        "x",
        "catalog",
        "",
        "Add message explanations where available",
    ),
    option("W", "no-hostname", "", "Suppress output of hostname field"),
    option("l", "full", "", ""),
    option_long("no-full", "", "Ellipsize fields"),
    option(
        "a",
        "all",
        "",
        "Show all fields, including long and unprintable",
    ),
    option("f", "follow", "", "Follow the journal"),
    option_long("no-tail", "", "Show all lines, even in follow mode"),
    option_long(
        "truncate-newline",
        "",
        "Truncate entries by first newline character",
    ),
    option(
        "q",
        "quiet",
        "",
        "Do not show info messages and privilege warning",
    ),
    option_long(
        "synchronize-on-exit",
        "BOOL",
        "Wait for Journal synchronization before exiting",
    ),
    option_group("Pager Control Options"),
    NO_PAGER,
    option(
        "e",
        "pager-end",
        "",
        "Immediately jump to the end in the pager",
    ),
    option_group("Forward Secure Sealing (FSS) Options"),
    option_long(
        "interval",
        "TIME",
        "Time interval for changing the FSS sealing key",
    ),
    option_long("verify-key", "KEY", "Specify FSS verification key"),
    option_long(
        "force",
        "",
        "Override of the FSS key pair with --setup-keys",
    ),
    option_group("Commands"),
    HELP,
    VERSION,
    option("N", "fields", "", "List all field names currently used"),
    option(
        "F",
        "field",
        "FIELD",
        "List all values that a specified field takes",
    ),
    option_long(
        "list-boots",
        "",
        "Show terse information about recorded boots",
    ),
    option_long(
        "list-invocations",
        "",
        "Show invocation IDs of specified unit",
    ),
    option_long("list-namespaces", "", "Show list of journal namespaces"),
    option_long(
        "disk-usage",
        "",
        "Show total disk usage of all journal files",
    ),
    option_long(
        "vacuum-size",
        "BYTES",
        "Reduce disk usage below specified size",
    ),
    option_long(
        "vacuum-files",
        "INT",
        "Leave only the specified number of journal files",
    ),
    option_long(
        "vacuum-time",
        "TIME",
        "Remove journal files older than specified time",
    ),
    option_long("verify", "", "Verify journal file consistency"),
    option_long("sync", "", "Synchronize unwritten journal messages to disk"),
    option_long(
        "relinquish-var",
        "",
        "Stop logging to disk, log to temporary file system",
    ),
    option_long(
        "smart-relinquish-var",
        "",
        "Similar, but NOP if log directory is on root mount",
    ),
    option_long("flush", "", "Flush all journal data from /run into /var"),
    option_long(
        "rotate",
        "",
        "Request immediate rotation of the journal files",
    ),
    option_long("header", "", "Show journal header information"),
    option_long("list-catalog", "", "Show all message IDs in the catalog"),
    option_long("dump-catalog", "", "Show entries in the message catalog"),
    option_long("update-catalog", "", "Update the message catalog database"),
    option_long("setup-keys", "", "Generate a new FSS key pair"),
    option_long("new-id128", "", ""),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// An ID and an offset, `None` for "all".
fn parse_id_descriptor(x: &str) -> Result<Option<(Id128, i32)>> {
    if x == "all" {
        return Ok(None);
    }

    let mut id = Id128::NULL;
    let mut rest = x;
    if x.len() >= Id128::STRING_LEN {
        if let Some((start, end)) = x.split_at_checked(Id128::STRING_LEN)
            && let Ok(i) = sd_basic::id128::sd_id128_from_string(start)
        {
            id = i;
            rest = end;
        }
        if !matches!(rest.as_bytes().first(), None | Some(b'-' | b'+')) {
            return Err(Errno::EINVAL);
        }
        if rest.is_empty() {
            return Ok(Some((id, 0)));
        }
    }
    Ok(Some((id, safe_atoi(rest)?)))
}

/// Whether `arg` was used. If it is not the argument of the option for sure, then it does not have to make sense.
fn parse_lines(args: &mut Args, arg: Option<&str>, graceful: bool) -> Result<bool> {
    if arg == Some("all") {
        args.lines = ARG_LINES_ALL;
        return Ok(true);
    }
    if let Some(arg) = arg {
        let (l, oldest) = arg.strip_prefix('+').map_or((arg, false), |l| (l, true));
        match safe_atoi(l) {
            Ok(n) if n >= 0 => {
                args.lines = n;
                args.lines_oldest = oldest;
                return Ok(true);
            }
            _ if !graceful => {
                log_error!("Failed to parse --lines='{arg}'.");
                return Err(Errno::EINVAL);
            }
            _ => {}
        }
    }
    args.lines = 10;
    args.lines_oldest = false;
    Ok(false)
}

/// The argument of -n, which is optional and may nevertheless be the next word.
fn parse_lines_option(args: &mut Args, opts: &mut OptionParser) -> Result {
    match opts.optional_arg() {
        Some(arg) => {
            parse_lines(args, Some(arg), false)?;
        }
        None => {
            if parse_lines(args, opts.peek_next_arg().as_deref(), true)? {
                opts.consume_next_arg();
            }
        }
    }
    Ok(())
}

fn parse_priorities(args: &mut Args, arg: &str) -> Result {
    let bits = |from: i32, to: i32| (from..=to).fold(0, |bits, i| bits | 1 << i);
    args.priorities = match arg.split_once("..") {
        Some((from, to)) => {
            let (Some(from), Some(to)) = (log_level_from_string(from), log_level_from_string(to))
            else {
                log_error_errno_field!(Errno::EINVAL, "Failed to parse log level range {arg}");
                return Err(Errno::EINVAL);
            };
            bits(from.min(to), from.max(to))
        }
        None => {
            let Some(p) = log_level_from_string(arg) else {
                log_error_errno_field!(Errno::EINVAL, "Unknown log level {arg}");
                return Err(Errno::EINVAL);
            };
            bits(0, p)
        }
    };
    Ok(())
}

fn help_facilities(args: &Args) -> Result {
    if !args.quiet {
        println!("Available facilities:");
    }
    for i in 0..LOG_NFACILITIES {
        println!("{}", log_facility_unshifted_to_string_alloc(i)?);
    }
    Ok(())
}

fn parse_argv_varlink(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    let mut opts = CLI.option_parser(argv).namespace("journalctl-varlink");
    while let Some(c) = opts.option_parse()? {
        match c {
            "system" => args.varlink_runtime_scope = Some(RuntimeScope::System),
            "user" => args.varlink_runtime_scope = Some(RuntimeScope::User),
            "priority" => parse_priorities(args, opts.arg())?,
            "lines" => parse_lines_option(args, &mut opts)?,
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }

    if args.varlink_runtime_scope.is_none() {
        log_error_errno_field!(
            Errno::EINVAL,
            "Cannot run in Varlink mode with no runtime scope specified."
        );
        return Err(Errno::EINVAL);
    }
    if opts.n_args() > 0 {
        log_error!("No positional arguments expected in Varlink mode.");
        return Err(Errno::EINVAL);
    }

    args.varlink = true;
    args.boot = Some(false);
    Ok(true)
}

/// Hides the argument of an option from ps and the like.
fn erase_argument(arg: &str) {
    let Some((start, end)) = sd_basic::argv_util::argv_area() else {
        return;
    };
    // SAFETY: the kernel says that our arguments are there. Nobody else accesses them at the moment.
    let area = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, end - start) };
    for word in area.split_mut(|b| *b == 0) {
        let alone_or_after_option = |before: &[u8]| {
            before.is_empty() || (before.starts_with(b"--") && before.ends_with(b"="))
        };
        if word
            .strip_suffix(arg.as_bytes())
            .is_some_and(alone_or_after_option)
        {
            let at = word.len() - arg.len();
            word[at..].fill(b'x');
        }
    }
}

/// Whether to go on. `matches` receives the positional arguments.
#[expect(clippy::too_many_lines, reason = "one arm per option, as upstream")]
fn parse_argv(argv: Vec<OsString>, args: &mut Args, matches: &mut Vec<String>) -> Result<bool> {
    let varlink = sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if varlink {
        return parse_argv_varlink(argv, args);
    }

    let vacuum = |a: Action| {
        if a == Action::Rotate {
            Action::RotateAndVacuum
        } else {
            Action::Vacuum
        }
    };
    let mut opts = CLI.option_parser(argv).namespace("journalctl");
    while let Some(c) = opts.option_parse()? {
        let arg = |o: &OptionParser| Some(o.arg().to_owned());
        match c {
            "system" => args.journal_type |= JournalFlags::SYSTEM,
            "user" => args.journal_type |= JournalFlags::CURRENT_USER,
            "machine" => args.machine = arg(&opts),
            "merge" => args.merge = true,
            "directory" => args.directory = arg(&opts),
            "file" => {
                if opts.arg() == "-" {
                    // Not documented, as this needs a file that can be mapped, and does not work with a pipe,
                    // which is what people would want to use this for.
                    args.file_stdin = true;
                } else {
                    glob_extend(&mut args.file, opts.arg(), libc::GLOB_NOCHECK)
                        .map_err(|e| log_error_errno!(e, "Failed to add paths"))?;
                }
            }
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "image" => args.image = parse_path_argument(opts.arg(), false)?,
            "image-policy" => args.image_policy = Some(parse_image_policy_argument(opts.arg())?),
            "namespace" => {
                (args.namespace_flags, args.namespace) = match opts.arg() {
                    "*" => (JournalFlags::ALL_NAMESPACES, None),
                    "" => (JournalFlags::empty(), None),
                    n => match n.strip_prefix('+') {
                        Some(n) => (JournalFlags::INCLUDE_DEFAULT_NAMESPACE, Some(n.to_owned())),
                        None => (JournalFlags::empty(), Some(n.to_owned())),
                    },
                }
            }
            "since" | "until" => {
                let Ok(t) = parse_timestamp(opts.arg()) else {
                    log_error!("Failed to parse timestamp: {}", opts.arg());
                    return Err(Errno::EINVAL);
                };
                *if c == "since" {
                    &mut args.since
                } else {
                    &mut args.until
                } = Some(t);
            }
            "cursor" => args.cursor = arg(&opts),
            "after-cursor" => args.after_cursor = arg(&opts),
            "cursor-file" => args.cursor_file = arg(&opts),
            "this-boot" | "boot" => {
                let descriptor = if let Some(arg) = opts.optional_arg() {
                    parse_id_descriptor(arg).inspect_err(|e| {
                        log_error_errno_field!(e, "Failed to parse boot descriptor '{arg}'");
                    })?
                } else {
                    // Maybe the next word is the argument, if it can be parsed as one.
                    let next = opts.peek_next_arg().filter(|_| c == "boot");
                    match next.map(|a| parse_id_descriptor(&a)) {
                        Some(Ok(descriptor)) => {
                            opts.consume_next_arg();
                            descriptor
                        }
                        _ => Some((Id128::NULL, 0)),
                    }
                };
                args.boot = Some(descriptor.is_some());
                args.boot_filter = descriptor.is_some();
                (args.boot_id, args.boot_offset) = descriptor.unwrap_or_default();
            }
            "unit" => args.system_units.push(opts.arg().to_owned()),
            "user-unit" => args.user_units.push(opts.arg().to_owned()),
            "invocation" => {
                let descriptor = parse_id_descriptor(opts.arg()).inspect_err(|e| {
                    log_error_errno_field!(
                        e,
                        "Failed to parse invocation descriptor: {}",
                        opts.arg()
                    );
                })?;
                args.invocation = descriptor.is_some();
                (args.invocation_id, args.invocation_offset) = descriptor.unwrap_or_default();
            }
            "I" => {
                args.invocation = true;
                args.invocation_id = Id128::NULL;
                args.invocation_offset = 0;
            }
            "identifier" => args.syslog_identifier.push(opts.arg().to_owned()),
            "exclude-identifier" => args.exclude_identifier.push(opts.arg().to_owned()),
            "priority" => parse_priorities(args, opts.arg())?,
            "facility" => {
                let mut p = Some(opts.arg());
                while let Some(fac) = extract_first_word(&mut p, Some(","), ExtractFlags::empty())
                    .inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse facilities: {}", opts.arg());
                })? {
                    if fac == "help" {
                        help_facilities(args)?;
                        return Ok(false);
                    }
                    let Some(num) = log_facility_unshifted_from_string(&fac) else {
                        log_error_errno_field!(
                            Errno::EINVAL,
                            "Bad --facility= argument \"{fac}\"."
                        );
                        return Err(Errno::EINVAL);
                    };
                    args.facilities.insert(num);
                }
            }
            "grep" => args.pattern = arg(&opts),
            "case-sensitive" => {
                let sensitive = opts.optional_arg().map_or(Ok(true), |a| {
                    parse_boolean(a)
                        .map_err(|e| log_error_errno!(e, "Bad --case-sensitive= argument \"{a}\""))
                })?;
                args.case = if sensitive {
                    PatternCompileCase::Sensitive
                } else {
                    PatternCompileCase::Insensitive
                };
            }
            "dmesg" => args.dmesg = true,
            "output" => {
                if opts.arg() == "help" {
                    for mode in OutputMode::ALL {
                        println!("{mode}");
                    }
                    return Ok(false);
                }
                let Some(output) = OutputMode::from_string(opts.arg()) else {
                    log_error_errno_field!(
                        Errno::EINVAL,
                        "Unknown output format '{}'.",
                        opts.arg()
                    );
                    return Err(Errno::EINVAL);
                };
                args.output = output;
                args.quiet |=
                    output.is_json() || matches!(output, OutputMode::Export | OutputMode::Cat);
                args.json_format_flags = if output.is_json() {
                    output.to_json_format_flags() | FormatFlags::COLOR_AUTO
                } else {
                    FormatFlags::OFF
                };
            }
            "output-fields" => {
                // No name at all does not mean no field, but all of them.
                for field in opts.arg().split(',').filter(|f| !f.is_empty()) {
                    args.output_fields
                        .get_or_insert_default()
                        .insert(field.to_owned());
                }
            }
            "lines" => parse_lines_option(args, &mut opts)?,
            "reverse" => args.reverse = true,
            "show-cursor" => args.show_cursor = true,
            "utc" => args.utc = true,
            "catalog" => args.catalog = true,
            "no-hostname" => args.no_hostname = true,
            "full" => args.full = true,
            "no-full" => args.full = false,
            "all" => args.all = true,
            "follow" => args.follow = true,
            "no-tail" => args.no_tail = true,
            "truncate-newline" => args.truncate_newline = true,
            "quiet" => args.quiet = true,
            "synchronize-on-exit" => {
                args.synchronize_on_exit =
                    parse_boolean_argument("--synchronize-on-exit", opts.optional_arg())?;
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "pager-end" => args.pager_flags |= PagerFlags::JUMP_TO_END,
            "interval" => match parse_sec(opts.arg()) {
                Ok(interval) if interval > 0 => args.interval = interval,
                _ => {
                    log_error!(
                        "Failed to parse sealing key change interval: {}",
                        opts.arg()
                    );
                    return Err(Errno::EINVAL);
                }
            },
            "verify-key" => {
                args.verify_key = arg(&opts);
                erase_argument(opts.arg());
                args.action = Action::Verify;
                args.merge = false;
            }
            "force" => args.force = true,
            "help" => {
                return CLI
                    .command_print_help(Some(args.pager_flags))
                    .map(|_| false);
            }
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            "fields" => args.action = Action::ListFieldNames,
            "field" => {
                args.action = Action::ListFields;
                args.field = arg(&opts);
            }
            "list-boots" => args.action = Action::ListBoots,
            "list-invocations" => args.action = Action::ListInvocations,
            "list-namespaces" => args.action = Action::ListNamespaces,
            "disk-usage" => args.action = Action::DiskUsage,
            "vacuum-size" => {
                args.vacuum_size = parse_size(opts.arg(), 1024).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse vacuum size: {}", opts.arg());
                })?;
                args.action = vacuum(args.action);
            }
            "vacuum-files" => {
                args.vacuum_n_files = safe_atou64(opts.arg()).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse vacuum files: {}", opts.arg());
                })?;
                args.action = vacuum(args.action);
            }
            "vacuum-time" => {
                args.vacuum_time = parse_sec(opts.arg()).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse vacuum time: {}", opts.arg());
                })?;
                args.action = vacuum(args.action);
            }
            "verify" => args.action = Action::Verify,
            "sync" => args.action = Action::Sync,
            "relinquish-var" => args.action = Action::RelinquishVar,
            "smart-relinquish-var" => args.action = Action::SmartRelinquishVar,
            "flush" => args.action = Action::Flush,
            "rotate" => {
                args.action = if args.action == Action::Vacuum {
                    Action::RotateAndVacuum
                } else {
                    Action::Rotate
                };
            }
            "header" => args.action = Action::PrintHeader,
            "list-catalog" => args.action = Action::ListCatalog,
            "dump-catalog" => args.action = Action::DumpCatalog,
            "update-catalog" => args.action = Action::UpdateCatalog,
            "setup-keys" => args.action = Action::SetupKeys,
            "new-id128" => args.action = Action::NewId128,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| false),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }
    *matches = opts.args();
    check_args(args, matches)?;
    Ok(true)
}

/// What is left to decide, and to refuse, once all options are known
fn check_args(args: &mut Args, matches: &[String]) -> Result {
    fn invalid(message: &str) -> Result {
        log_error!("{message}");
        Err(Errno::EINVAL)
    }

    let jump_to_end = args.pager_flags.contains(PagerFlags::JUMP_TO_END);

    if args.no_tail {
        args.lines = ARG_LINES_ALL;
    }
    if args.lines == ARG_LINES_DEFAULT {
        if args.follow && args.since.is_none() {
            args.lines = 10;
        } else if jump_to_end {
            args.lines = 1000;
        }
    }

    let boot = args
        .boot
        .unwrap_or(!args.merge && (args.follow || args.dmesg || jump_to_end));
    args.boot = Some(boot);
    if !boot {
        args.boot_id = Id128::NULL;
        args.boot_offset = 0;
    }

    let count = |conditions: &[bool]| conditions.iter().filter(|c| **c).count();
    if count(&[
        args.directory.is_some(),
        !args.file.is_empty(),
        args.file_stdin,
        args.machine.is_some(),
        args.root.is_some(),
        args.image.is_some(),
    ]) > 1
    {
        return invalid(
            "Please specify at most one of -D/--directory=, --file=, -M/--machine=, --root=, --image=.",
        );
    }

    if let (Some(since), Some(until)) = (args.since, args.until)
        && since > until
    {
        return invalid("--since= must be before --until=.");
    }

    if count(&[
        args.cursor.is_some(),
        args.after_cursor.is_some(),
        args.cursor_file.is_some(),
        args.since.is_some(),
    ]) > 1
    {
        return invalid(
            "Please specify only one of --since=, --cursor=, --cursor-file=, and --after-cursor=.",
        );
    }

    if args.follow && args.reverse {
        return invalid("Please specify either --reverse or --follow, not both.");
    }

    if args.action == Action::Show
        && args.lines >= 0
        && args.lines_oldest
        && (args.reverse || args.follow)
    {
        return invalid("--lines=+N is unsupported when --reverse or --follow is specified.");
    }

    if !matches!(
        args.action,
        Action::Show | Action::DumpCatalog | Action::ListCatalog
    ) && let Some(first) = matches.first()
    {
        return invalid(&format!("Extraneous arguments starting with '{first}'"));
    }

    if matches!(args.action, Action::ListFields | Action::ListFieldNames)
        && field_list_has_scope_options(args)
    {
        return invalid(
            "-F/--field= and -N/--fields cannot be combined with options that limit the journal.",
        );
    }

    if (boot || args.action == Action::ListBoots) && args.merge {
        return invalid("Using --boot or --list-boots with --merge is not supported.");
    }

    if !args.system_units.is_empty() && args.journal_type == JournalFlags::CURRENT_USER {
        // --user leaves out the system journal, and --unit= the one of the user, so that nothing would be left.
        // Assume that --user-unit= was meant.
        let system_units = std::mem::take(&mut args.system_units);
        strv_extend_strv(&mut args.user_units, &system_units, true);
    }

    if let Some(pattern) = &args.pattern {
        args.compiled_pattern = Some(pattern_compile_and_log(pattern, args.case)?);

        // How many entries to go back for --lines= is only known after looking at them, hence search backwards.
        // But --follow may have set the number of lines.
        if args.lines_needs_seek_end() && !args.follow {
            args.reverse = true;
        }
    }

    if !args.follow {
        args.journal_additional_open_flags = JournalFlags::ASSUME_IMMUTABLE;
    }
    Ok(())
}

/// The root file system stays around until the very end, so that there is no need to stop writing to it
/// during shutdown.
fn log_directory_is_on_root() -> bool {
    let root = match path_get_mnt_id("/") {
        Err(e) => {
            log_debug_errno!(e, "Failed to get root mount ID, ignoring");
            return false;
        }
        Ok(id) => id,
    };
    match path_get_mnt_id("/var/log/journal/") {
        Err(e) => {
            log_debug_errno!(e, "Failed to get journal directory mount ID, ignoring");
            false
        }
        Ok(log) if log == root => {
            log_debug!(
                "/var/log/journal/ is on root file system, not relinquishing access to /var."
            );
            true
        }
        Ok(_) => {
            log_debug!(
                "/var/log/journal/ is not on the root file system, relinquishing access to it."
            );
            false
        }
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: nothing else runs yet.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();

    let mut args = Args::default();
    let mut matches = Vec::new();
    if !parse_argv(argv, &mut args, &mut matches)? {
        return Ok(0);
    }

    if args.varlink {
        return vl_server(args).map(|()| 0);
    }

    if args.image.is_some() {
        return run_on_image(args, &matches);
    }
    run_action(args, &matches).map(|()| 0)
}

/// With what is in a disk image as the root directory
fn run_on_image(mut args: Args, matches: &[String]) -> Result<i32> {
    use DissectImageFlags as F;

    let access = if args.action == Action::UpdateCatalog {
        F::FSCK | F::GROWFS
    } else {
        F::READ_ONLY
    };
    let flags = F::GENERIC_ROOT
        | F::REQUIRE_ROOT
        | F::VALIDATE_OS
        | F::RELAX_VAR_CHECK
        | access
        | F::ALLOW_USERSPACE_VERITY;
    let image = args.image.as_deref().unwrap_or_default();
    let (mounted_dir, _, loop_device) =
        mount_image_privately_interactively(image, args.image_policy.as_ref(), flags)?;
    args.root = Some(mounted_dir.clone());

    let r = run_action(args, matches);
    let _ = umount_recursive(&mounted_dir, MntFlags::empty());
    drop(loop_device);
    r.map(|()| 0)
}

fn run_action(mut args: Args, matches: &[String]) -> Result {
    match args.action {
        Action::Show => action_show(args, matches),
        Action::NewId128 => id128_print_new(Id128PrettyPrintMode::Pretty, &terminal_urlify),
        Action::SetupKeys => action_setup_keys(&args),
        Action::ListCatalog | Action::DumpCatalog => action_list_catalog(&args, matches),
        Action::UpdateCatalog => action_update_catalog(&args),
        Action::PrintHeader => action_print_header(&args),
        Action::Verify => action_verify(&args),
        Action::DiskUsage => action_disk_usage(&args),
        Action::ListBoots => action_list_boots(&args),
        Action::ListFields => action_list_fields(&args),
        Action::ListFieldNames => action_list_field_names(&args),
        Action::ListInvocations => action_list_invocations(&mut args),
        Action::ListNamespaces => action_list_namespaces(&args),
        Action::Flush => action_flush_to_var(&args),
        Action::SmartRelinquishVar if log_directory_is_on_root() => Ok(()),
        Action::SmartRelinquishVar | Action::RelinquishVar => action_relinquish_var(&args),
        Action::Sync => action_sync(&args),
        Action::Rotate => action_rotate(&args),
        Action::Vacuum => action_vacuum(&args),
        Action::RotateAndVacuum => action_rotate_and_vacuum(&args),
    }
}

fn main() -> ExitCode {
    main_function(run)
}
