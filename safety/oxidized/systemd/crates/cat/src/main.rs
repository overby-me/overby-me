//! systemd-cat: `src/journal/cat.c`

sd_basic::link_shared_library!();

use std::ffi::{CString, OsString};
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use sd_basic::fd_util::rearrange_stdio;
use sd_basic::log::{LOG_EMERG, LOG_INFO, log_level_from_string};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::journal_send::sd_journal_stream_fd_with_namespace;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, OptionParserMode, VERSION, option, option_long,
};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

struct Args {
    identifier: Option<String>,
    namespace: Option<String>,
    priority: i32,
    stderr_priority: Option<i32>,
    level_prefix: bool,
    command: Vec<OsString>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-cat"],
    abstract_: "Execute process with stdout/stderr connected to the journal.",
    argspec: &["[COMMAND…]"],
    man_pages: &["systemd-cat(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option("t", "identifier", "STRING", "Set syslog identifier"),
    option("p", "priority", "PRIORITY", "Set priority value (0..7)"),
    option_long(
        "stderr-priority",
        "PRIORITY",
        "Set priority value (0..7) used for stderr",
    ),
    option_long(
        "level-prefix",
        "BOOL",
        "Control whether level prefix shall be parsed",
    ),
    option_long(
        "namespace",
        "NAMESPACE",
        "Connect to specified journal namespace",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn parse_priority(s: &str, what: &str) -> Result<i32> {
    log_level_from_string(s)
        .filter(|l| *l >= LOG_EMERG)
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Failed to parse {what}priority value."))
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        identifier: None,
        namespace: None,
        priority: LOG_INFO,
        stderr_priority: None,
        level_prefix: true,
        command: Vec::new(),
    };
    let mut opts = CLI
        .option_parser(argv)
        .mode(OptionParserMode::StopAtFirstNonoption);
    while let Some(c) = opts.option_parse()? {
        let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "identifier" => args.identifier = non_empty(opts.arg()),
            "priority" => args.priority = parse_priority(opts.arg(), "")?,
            "stderr-priority" => {
                args.stderr_priority = Some(parse_priority(opts.arg(), "stderr ")?)
            }
            "level-prefix" => {
                args.level_prefix = parse_boolean_argument("--level-prefix=", opts.optional_arg())?
            }
            "namespace" => args.namespace = non_empty(opts.arg()),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }
    args.command = opts.args_os().to_vec();
    Ok(Some(args))
}

/// Only returns if it fails.
fn execvp(command: &[OsString]) -> Errno {
    let args: Vec<CString> = command
        .iter()
        .filter_map(|a| CString::new(a.as_os_str().as_bytes()).ok())
        .collect();
    nix::unistd::execvp(&args[0], &args).unwrap_err()
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let stream = |priority| {
        sd_journal_stream_fd_with_namespace(
            args.namespace.as_deref(),
            args.identifier.as_deref(),
            priority,
            args.level_prefix,
        )
        .map_err(|e| log_error_errno!(e, "Failed to create stream fd"))
    };
    let out = stream(args.priority)?;
    let err = args
        .stderr_priority
        .filter(|p| *p != args.priority)
        .map(stream)
        .transpose()?;

    // SAFETY: only takes numbers.
    let saved_stderr = unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_DUPFD_CLOEXEC, 3) };
    // SAFETY: the new descriptor is owned by nobody else.
    let saved_stderr = (saved_stderr >= 0).then(|| unsafe { OwnedFd::from_raw_fd(saved_stderr) });

    // rearrange_stdio() takes the descriptors over.
    let out = out.into_raw_fd();
    let err = err.map_or(out, IntoRawFd::into_raw_fd);
    rearrange_stdio(libc::STDIN_FILENO, out, err)
        .map_err(|e| log_error_errno!(e, "Failed to rearrange stdout/stderr"))?;

    let e = if args.command.is_empty() {
        execvp(&["cat".into()])
    } else {
        let st = nix::sys::stat::fstat(std::io::stderr())
            .map_err(|e| log_error_errno!(e, "Failed to fstat(/proc/self/fd/2)"))?;
        // SAFETY: we have a single thread.
        unsafe { std::env::set_var("JOURNAL_STREAM", format!("{}:{}", st.st_dev, st.st_ino)) };
        execvp(&args.command)
    };

    // The message is for the user, not for the log we just set up.
    if let Some(fd) = saved_stderr {
        // SAFETY: replaces standard error by the copy of what it was.
        unsafe { libc::dup3(fd.into_raw_fd(), libc::STDERR_FILENO, 0) };
    }
    Err(log_error_errno!(e, "Failed to execute process"))
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priorities_are_names_or_numbers() {
        assert_eq!(parse_priority("err", ""), Ok(3));
        assert_eq!(parse_priority("7", ""), Ok(7));
        for bad in ["8", "-1", "null", "loud", ""] {
            assert_eq!(parse_priority(bad, ""), Err(Errno::EINVAL), "{bad}");
        }
    }
}
