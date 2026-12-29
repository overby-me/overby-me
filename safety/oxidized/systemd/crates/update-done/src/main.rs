//! systemd-update-done: `src/update-done/update-done.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::chase::{ChaseFlags, chase, chase_and_open, chase_and_stat};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file_full};
use sd_basic::label_util::mac_init;
use sd_basic::log::LOG_DEBUG;
use sd_basic::time::timespec_load_nsec;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_full_errno_field};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

struct Args {
    root: Option<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-update-done"],
    abstract_: "Mark /etc/ and /var/ as fully updated.",
    man_pages: &["systemd-update-done(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("root", "PATH", "Operate on root directory PATH"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The time is kept both as that of the file and in it, for file systems without nanoseconds.
fn save_timestamp(root: Option<&str>, dir: &str, ts: &libc::timespec) -> Result {
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::WARN | ChaseFlags::MUST_BE_DIRECTORY;
    let failed = |e| log_error_errno!(e, "Failed to open {}{dir}", root.unwrap_or_default());
    let fd = chase_and_open(
        dir,
        root,
        flags,
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_CREAT,
    )
    .map_err(failed)?;
    let dirpath = chase(dir, root, flags).map_err(failed)?.path;

    let nsec = timespec_load_nsec(ts);
    let message = format!(
        "# This file was created by systemd-update-done. The timestamp below is the\n\
         # modification time of /usr/ for which the most recent updates of {dir} have\n\
         # been applied. See man:systemd-update-done.service(8) for details.\n\
         TIMESTAMP_NSEC={nsec}\n"
    );
    let flags =
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC | WriteStringFileFlags::LABEL;
    match write_string_file_full(fd.as_fd(), ".updated", &message, flags, Some(ts)) {
        Ok(()) => log_debug!("{dirpath}/.updated updated to TIMESTAMP_NSEC={nsec}"),
        Err(e @ Errno::EROFS) if root.is_none() => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Cannot create \"{dirpath}/.updated\", file system is read-only."
            );
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to write \"{dirpath}/.updated\""
            ));
        }
    }
    Ok(())
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args { root: None };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "root" => args.root = parse_path_argument(opts.arg(), true)?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    if opts.n_args() > 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    log_setup();

    let root = args.root.as_deref();
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::WARN | ChaseFlags::MUST_BE_DIRECTORY;
    let st = chase_and_stat("/usr", root, flags)
        .map_err(|e| log_error_errno!(e, "Failed to stat {}/usr/", root.unwrap_or_default()))?;
    mac_init()?;

    let ts = libc::timespec {
        tv_sec: st.st_mtime,
        tv_nsec: st.st_mtime_nsec,
    };
    let r = save_timestamp(root, "/etc/", &ts);
    r.and(save_timestamp(root, "/var/", &ts)).map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
