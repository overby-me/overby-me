//! systemd-binfmt: `src/binfmt/binfmt.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::BufReader;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::binfmt_util::{binfmt_mounted_and_writable, disable_binfmt};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::fileio::{
    LONG_LINE_MAX, WriteStringFileFlags, read_stripped_line, search_and_fopen, write_string_file,
};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::path_util::filename_is_valid;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    CAT_CONFIG, HELP, INTROSPECT_CLI, NO_PAGER, Opt, TLDR, VERSION, option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::pretty_print::{CatFlags, cat_files};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

struct Args {
    cat_flags: CatFlags,
    pager_flags: PagerFlags,
    unregister: bool,
    config: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-binfmt"],
    abstract_: "Register binary formats with the kernel.",
    argspec: &["[CONFIGURATION FILE…]"],
    man_pages: &["systemd-binfmt.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    CAT_CONFIG,
    TLDR,
    NO_PAGER,
    option_long("unregister", "", "Unregister all existing entries"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The kernel wants each command in a single write.
fn write_binfmt_misc(file: &str, line: &str) -> Result {
    write_string_file(
        &format!("/proc/sys/fs/binfmt_misc/{file}"),
        line,
        WriteStringFileFlags::DISABLE_BUFFER,
    )
}

fn apply_rule(filename: &str, line: u32, rule: &str) -> Result {
    // The first character is the separator of the fields.
    let mut chars = rule.chars();
    let separator = chars.next().ok_or(Errno::EINVAL)?;
    let rulename = chars.as_str().split(separator).next().unwrap_or_default();
    if !filename_is_valid(rulename) || matches!(rulename, "register" | "status") {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{filename}:{line}: Rule name '{rulename}' is not valid, refusing."
        ));
    }

    match write_binfmt_misc(rulename, "-1") {
        Ok(()) => log_debug!("{filename}:{line}: Rule '{rulename}' deleted."),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            log_warning_errno!(
                e,
                "{filename}:{line}: Failed to delete rule '{rulename}', ignoring"
            );
        }
    }
    write_binfmt_misc("register", rule).map_err(|e| {
        log_error_errno!(
            e,
            "{filename}:{line}: Failed to add binary format '{rulename}'"
        )
    })?;
    log_debug!("{filename}:{line}: Binary format '{rulename}' registered.");
    Ok(())
}

fn apply_file(filename: &str, ignore_enoent: bool) -> Result {
    let (f, pp) = match search_and_fopen(filename, None, &conf_paths("binfmt.d")) {
        Ok(r) => r,
        Err(Errno::ENOENT) if ignore_enoent => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to open file '{filename}'")),
    };
    log_debug!("Applying {pp}{}", glyph(Glyph::Ellipsis));
    let mut f = BufReader::new(f);

    let mut r = Ok(());
    for line in 1.. {
        let text = read_stripped_line(&mut f, LONG_LINE_MAX)
            .map_err(|e| log_error_errno!(e, "Failed to read file '{pp}'"))?;
        let Some(text) = text else { break };
        if !text.is_empty() && !text.starts_with(['#', ';']) {
            r = r.and(apply_rule(filename, line, &text));
        }
    }
    r
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        cat_flags: CatFlags::CONFIG_OFF,
        pager_flags: PagerFlags::empty(),
        unregister: false,
        config: Vec::new(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "cat-config" => args.cat_flags = CatFlags::CONFIG_ON,
            "tldr" => args.cat_flags = CatFlags::TLDR,
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "unregister" => args.unregister = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.config = opts.args();
    if (args.unregister || args.cat_flags != CatFlags::CONFIG_OFF) && !args.config.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Positional arguments are not allowed with --cat-config/--tldr or --unregister."
        ));
    }
    Ok(Some(args))
}

fn binfmt_mounted_and_writable_warn() -> Result<bool> {
    let r = binfmt_mounted_and_writable().map_err(|e| {
        log_error_errno!(e, "Failed to check if /proc/sys/fs/binfmt_misc is mounted")
    })?;
    if !r {
        log_debug!("/proc/sys/fs/binfmt_misc is not mounted in read-write mode, skipping.");
    }
    Ok(r)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    if args.unregister {
        return disable_binfmt().map(|()| 0);
    }

    // With files on the command line, these are added to what is registered already.
    if !args.config.is_empty() {
        if !binfmt_mounted_and_writable_warn()? {
            return Ok(0);
        }
        let mut r = Ok(0);
        for f in &args.config {
            r = r.and(apply_file(f, false).map(|()| 0));
        }
        return r;
    }

    let files = conf_files_list_strv(
        Some(".conf"),
        None,
        ConfFilesFlags::WARN,
        &conf_paths("binfmt.d"),
    )
    .map_err(|e| log_error_errno!(e, "Failed to enumerate binfmt.d files"))?;
    if args.cat_flags != CatFlags::CONFIG_OFF {
        pager_open(args.pager_flags);
        return cat_files(None, &files, args.cat_flags).map(|()| 0);
    }
    if !binfmt_mounted_and_writable_warn()? {
        return Ok(0);
    }
    match write_binfmt_misc("status", "-1") {
        Ok(()) => log_debug!("Flushed all binfmt_misc rules."),
        Err(e) => {
            log_warning_errno!(e, "Failed to flush binfmt_misc rules, ignoring");
        }
    }
    let mut r = Ok(0);
    for f in &files {
        r = r.and(apply_file(f, true).map(|()| 0));
    }
    r
}

fn main() -> ExitCode {
    main_function(run)
}
