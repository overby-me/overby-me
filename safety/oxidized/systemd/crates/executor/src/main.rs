//! systemd-executor, `src/core/executor.c`: the manager spawns it for each process of a unit. It
//! reads what the process shall be like from a descriptor, makes it so, and executes the program.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod bpf_restrict_fs;
#[cfg(libc_in_rust)]
mod c_library;
mod exec_invoke;
mod pam;

use std::ffi::OsString;
use std::io::Read;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::process::ExitCode;

use sd_basic::capability_util::capability_ambient_set_apply;
use sd_basic::errno::errno_of;
use sd_basic::exit_status::{EXIT_FAILURE, EXIT_SUCCESS, ExitStatusClass, exit_status_to_string};
use sd_basic::fd_util::fd_cloexec;
use sd_basic::fdset::FdSet;
use sd_basic::label_util::mac_init_lazy;
use sd_basic::log::{
    LOG_ERR, LogContext, LogPrefix, log_open, log_set_always_reopen_console, log_set_max_level,
    log_set_max_level_from_string, log_set_prohibit_ipc, log_set_target_from_string, log_setup,
    log_show_color, log_show_location, log_show_time,
};
use sd_basic::parse_util::{parse_boolean, parse_fd};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_messages::SD_MESSAGE_SPAWN_FAILED;
use sd_basic::selinux_util::mac_selinux_finish;
use sd_basic::{
    Errno, Result, log_error, log_error_errno, log_error_errno_field, log_struct_errno,
    log_warning_errno,
};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, LOG_COLOR, LOG_LEVEL, LOG_LOCATION, LOG_TARGET, LOG_TIME, Opt, VERSION,
    option_long,
};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;
use systemd_core::execute::{ExecContext, ExecParameters, exec_log_level_max_with_exec_params};
use systemd_core::execute_serialize::exec_deserialize_invocation;

use exec_invoke::{Failure, Outcome, exec_invoke};

const NAME: &str = "systemd-executor";

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &[NAME],
    abstract_: "Sandbox and execute processes.",
    man_pages: &["systemd(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    LOG_LEVEL,
    LOG_TARGET,
    LOG_COLOR,
    LOG_LOCATION,
    LOG_TIME,
    option_long("deserialize", "FD", "Deserialize process config from FD"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn open_serialization(arg: &str) -> Result<OwnedFd> {
    let raw: RawFd = parse_fd(arg)
        .map_err(|e| log_error_errno!(e, "Failed to parse serialization fd \"{arg}\""))?;
    // This also verifies that there is such a descriptor.
    // SAFETY: only used for the check.
    match fd_cloexec(unsafe { BorrowedFd::borrow_raw(raw) }, true) {
        Err(e @ Errno::EBADF) => Err(log_error_errno_field!(
            e,
            "Serialization fd {raw} is not valid."
        )),
        r => {
            r.map_err(|e| {
                log_error_errno!(e, "Failed to set serialization fd {raw} to close-on-exec")
            })?;
            // SAFETY: the manager passes it for us to use.
            Ok(unsafe { OwnedFd::from_raw_fd(raw) })
        }
    }
}

fn log_boolean(what: &str, arg: &str) -> Result<bool> {
    parse_boolean(arg)
        .map_err(|e| log_error_errno!(e, "Failed to parse log {what} setting \"{arg}\""))
}

/// `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<OwnedFd>> {
    let mut serialization = None;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help_name(NAME, None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "deserialize" => serialization = Some(open_serialization(opts.arg())?),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            "log-level" => log_set_max_level_from_string(opts.arg())
                .map_err(|e| log_error_errno!(e, "Failed to parse log level \"{}\"", opts.arg()))?,
            "log-target" => log_set_target_from_string(opts.arg()).map_err(|e| {
                log_error_errno!(e, "Failed to parse log target \"{}\"", opts.arg())
            })?,
            "log-color" => log_show_color(log_boolean("color", opts.arg())?),
            "log-location" => log_show_location(log_boolean("location", opts.arg())?),
            "log-time" => log_show_time(log_boolean("time", opts.arg())?),
            c => {
                log_error!("Unhandled option --{c}.");
                return Err(Errno::EINVAL);
            }
        }
    }
    if serialization.is_none() {
        log_error!("No serialization fd specified.");
        return Err(Errno::EINVAL);
    }
    Ok(serialization)
}

/// `LOG_CONTEXT_PUSH_EXEC()`: the messages are about the unit, and as detailed as the unit wants.
fn log_context_push_exec(
    context: &ExecContext,
    params: &ExecParameters,
) -> (LogContext, LogPrefix) {
    let prefix = if params.runtime_scope == Some(RuntimeScope::User) {
        "USER_"
    } else {
        ""
    };
    let unit_id = params.unit_id.as_deref().unwrap_or_default();
    let mut fields = vec![
        format!("{prefix}UNIT={unit_id}").into_bytes(),
        format!("{prefix}INVOCATION_ID={}", params.invocation_id).into_bytes(),
    ];
    fields.extend(context.log_extra_fields.iter().cloned());
    log_set_max_level(exec_log_level_max_with_exec_params(context, params));
    (LogContext::push(fields), LogPrefix::set(unit_id))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // It may be the journal that we are starting. The manager tells which target to use.
    log_set_prohibit_ipc(true);
    log_setup();

    #[cfg(libc_in_rust)]
    let given = argv.clone();
    let Some(serialization) = parse_argv(argv)? else {
        return Ok(EXIT_SUCCESS);
    };
    #[cfg(libc_in_rust)]
    let serialization = c_library::execute_if_needed(&given, serialization)?;

    log_set_always_reopen_console(true);
    log_set_prohibit_ipc(false);
    let _ = log_open();

    // Services shall not inherit them by accident. We keep what we need, which is in other sets.
    if let Err(e) = capability_ambient_set_apply(0, false) {
        log_warning_errno!(e, "Failed to clear ambient capabilities, ignoring");
    }

    // Everything that was passed gets FD_CLOEXEC, which exec_invoke() takes from what the program
    // shall have.
    let mut fdset =
        FdSet::new_fill(Some(false)).map_err(|e| log_error_errno!(e, "Failed to create fd set"))?;

    mac_init_lazy().map_err(|e| log_error_errno!(e, "Failed to initialize MAC layer"))?;

    let mut text = Vec::new();
    let read = std::fs::File::from(serialization)
        .read_to_end(&mut text)
        .map_err(|e| errno_of(&e));
    let invocation = read
        .and_then(|_| exec_deserialize_invocation(&text, &mut fdset))
        .map_err(|e| log_error_errno!(e, "Failed to deserialize"))?;
    drop((fdset, text));

    let _log = log_context_push_exec(&invocation.context, &invocation.params);
    let path = invocation.command.path.clone();

    match exec_invoke(invocation) {
        Ok(Outcome::Skipped) => Ok(EXIT_SUCCESS),
        Ok(Outcome::IgnoredFailure(exit_status)) => Ok(exit_status),
        Err(Failure { exit_status, error }) => {
            let status = exit_status_to_string(
                exit_status,
                ExitStatusClass::LIBC | ExitStatusClass::SYSTEMD,
            );
            log_struct_errno!(
                LOG_ERR,
                error,
                ["MESSAGE_ID" => SD_MESSAGE_SPAWN_FAILED, "EXECUTABLE" => path],
                "Failed at step {} spawning {path}",
                status.unwrap_or_default()
            );
            Ok(exit_status)
        }
    }
}

fn main() -> ExitCode {
    sd_basic::signal_util::restore_inherited_sigpipe();
    // Copied, since renaming the process overwrites them.
    let argv = std::env::args_os().collect();
    sd_tpm2::creds_hook::install();
    let r = run(argv);
    mac_selinux_finish();
    ExitCode::from(r.unwrap_or(EXIT_FAILURE) as u8)
}
