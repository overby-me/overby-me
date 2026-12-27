//! systemd-journald, `src/journal/journald.c`

sd_basic::link_shared_library!();

mod audit;
mod client;
mod config;
mod console;
mod context;
mod kmsg;
mod manager;
mod native;
mod rate_limit;
mod socket;
mod stream;
mod sync;
mod syslog;
mod varlink;
mod wall;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::log::*;
use sd_basic::process_util::getpid_cached;
use sd_basic::sd_messages::{SD_MESSAGE_JOURNAL_START, SD_MESSAGE_JOURNAL_STOP};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::time::{USEC_INFINITY, usec_add, usec_sub_unsigned};
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_info};
use sd_journal::journal_authenticate_internal::journal_file_auth_next_evolve_usec;
use sd_journal::sigbus::sigbus_install;

use config::manager_load_config;
use kmsg::manager_flush_dev_kmsg;
use manager::*;
use syslog::manager_maybe_warn_forward_syslog_missed;

#[expect(clippy::needless_pass_by_value, reason = "what main_function() calls")]
fn run(args: Vec<OsString>) -> Result<i32> {
    if args.len() > 2 {
        log_error!("This program takes one or no arguments.");
        return Err(Errno::EINVAL);
    }
    let namespace = args
        .get(1)
        .map(|a| a.to_string_lossy())
        .filter(|a| !a.is_empty());

    // Services inherit this from the service manager, but the runtime does not keep it. Writing to a socket that messages
    // are forwarded to must not kill us.
    // SAFETY: there is only one thread yet.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };

    log_set_facility(libc::LOG_SYSLOG);

    if namespace.is_some() {
        // An instance for a namespace can log to the main one.
        sd_shared::main_func::log_setup();
    } else {
        // We are not a regular service when it comes to logging, hence decide for ourselves: the console if we are started
        // from there, the buffer of the kernel otherwise.
        let console = isatty_safe(std::os::fd::AsFd::as_fd(&std::io::stderr()));
        log_set_prohibit_ipc(true);
        log_set_target(if console {
            LogTarget::Console
        } else {
            LogTarget::Kmsg
        });
        log_parse_environment();
        let _ = log_open();
    }

    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o022));

    sigbus_install();

    let mut manager =
        Manager::new().map_err(|e| log_error_errno!(e, "Failed to create event loop"))?;
    let m = &mut manager;
    manager_set_namespace(m, namespace.as_deref())?;
    manager_load_config(m);
    manager_init(m)?;

    manager_vacuum(m, false);
    let _ = manager_flush_to_var(m, true);
    let _ = manager_flush_dev_kmsg(m);

    let whom = match &m.namespace {
        Some(namespace) => format!("for namespace '{namespace}'"),
        None => "for the system".to_owned(),
    };
    log_debug!(
        "systemd-journald running as PID {} {whom}.",
        getpid_cached()
    );

    manager_driver_message(m, 0, Some(SD_MESSAGE_JOURNAL_START), "Journal started", &[]);

    // After the journal was flushed, so that the entries of the runtime journal come before this. See #4190.
    manager_space_usage_message(m, None);

    loop {
        let n = m.event.now(libc::CLOCK_REALTIME);
        let mut t = USEC_INFINITY;

        if m.config.max_retention_usec > 0 && m.oldest_file_usec > 0 {
            t = usec_sub_unsigned(usec_add(m.oldest_file_usec, m.config.max_retention_usec), n);
            if t == 0 {
                log_info!("Retention time reached, vacuuming.");
                manager_vacuum(m, false);
                continue;
            }
        }

        if let Some(f) = &m.system_journal
            && let Ok(u) = journal_file_auth_next_evolve_usec(f)
        {
            t = t.min(usec_sub_unsigned(u, n));
        }

        if !m
            .run(t)
            .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?
        {
            break;
        }

        manager_maybe_append_tags(m);
        manager_maybe_warn_forward_syslog_missed(m);
    }

    log_debug!(
        "systemd-journald stopped as PID {} {whom}.",
        getpid_cached()
    );

    manager_driver_message(m, 0, Some(SD_MESSAGE_JOURNAL_STOP), "Journal stopped", &[]);

    Ok(0)
}

fn main() -> ExitCode {
    sd_shared::main_func::main_function(run)
}
