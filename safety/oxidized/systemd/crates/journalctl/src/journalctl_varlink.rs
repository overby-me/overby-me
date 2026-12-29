//! `src/journal/journalctl-varlink.c`: what journald is asked to do.

use sd_basic::errno::errno_is_disconnect;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_error, log_error_errno};
use sd_journal::journal_vacuum::journal_directory_vacuum;
use sd_varlink::Varlink;
use sd_varlink::json::Value;
use sd_varlink::varlink_util::varlink_call_and_log;

use crate::journalctl::Args;
use crate::journalctl_util::acquire_journal;

pub fn varlink_connect_journal(args: &Args) -> Result<Varlink> {
    let address = match &args.namespace {
        Some(namespace) => format!("/run/systemd/journal.{namespace}/io.systemd.journal"),
        None => "/run/systemd/journal/io.systemd.journal".to_owned(),
    };
    let mut vl = Varlink::connect_address(&address)?;
    vl.set_description("journal");
    vl.set_relative_timeout(USEC_INFINITY);
    Ok(vl)
}

fn refuse(args: &Args, option: &str, namespaces_too: bool) -> Result {
    let with = if args.machine.is_some() {
        "--machine="
    } else if namespaces_too && args.namespace.is_some() {
        "--namespace="
    } else {
        return Ok(());
    };
    log_error!("{option} is not supported in conjunction with {with}.");
    Err(Errno::EOPNOTSUPP)
}

fn connect_failed(e: Errno) -> Errno {
    log_error_errno!(e, "Failed to connect to Varlink socket")
}

pub fn action_flush_to_var(args: &Args) -> Result {
    refuse(args, "--flush", true)?;

    match nix::unistd::access(
        "/run/systemd/journal/flushed",
        nix::unistd::AccessFlags::F_OK,
    ) {
        // Flushed already, no need to contact journald.
        Ok(()) => return Ok(()),
        Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Unable to check for existence of /run/systemd/journal/flushed"
            ));
        }
    }

    let mut link = varlink_connect_journal(args).map_err(connect_failed)?;
    varlink_call_and_log(&mut link, "io.systemd.Journal.FlushToVar", Value::NULL).map(drop)
}

pub fn action_relinquish_var(args: &Args) -> Result {
    refuse(args, "--(smart-)relinquish-var", true)?;

    let mut link = varlink_connect_journal(args).map_err(connect_failed)?;
    varlink_call_and_log(&mut link, "io.systemd.Journal.RelinquishVar", Value::NULL).map(drop)
}

pub fn action_rotate(args: &Args) -> Result {
    refuse(args, "--rotate", false)?;

    let mut link = varlink_connect_journal(args).map_err(connect_failed)?;
    varlink_call_and_log(&mut link, "io.systemd.Journal.Rotate", Value::NULL).map(drop)
}

pub fn action_vacuum(args: &Args) -> Result {
    let j = acquire_journal(args)?;
    let mut ret = Ok(());
    for d in j.directories_by_path.values() {
        let r = journal_directory_vacuum(
            &d.path,
            args.vacuum_size,
            args.vacuum_n_files,
            args.vacuum_time,
            !args.quiet,
        );
        if let Err(e) = r {
            ret = ret.and(Err(log_error_errno!(e, "Failed to vacuum {}", d.path)));
        }
    }
    ret
}

pub fn action_rotate_and_vacuum(args: &Args) -> Result {
    action_rotate(args)?;
    action_vacuum(args)
}

pub fn action_sync(args: &Args) -> Result {
    refuse(args, "--sync", false)?;

    let mut link = match varlink_connect_journal(args) {
        // An instance for a namespace that went away because it was idle is synchronized.
        Err(e) if errno_is_disconnect(e) && args.namespace.is_some() => return Ok(()),
        r => r.map_err(connect_failed)?,
    };
    varlink_call_and_log(&mut link, "io.systemd.Journal.Synchronize", Value::NULL).map(drop)
}
