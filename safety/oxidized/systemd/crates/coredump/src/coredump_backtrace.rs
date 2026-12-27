//! `src/coredump/coredump-backtrace.c`: `--backtrace`, for language runtimes that report a crash themselves.

use std::io::stdin;
use std::os::fd::AsFd;

use sd_basic::errno::errno_of;
use sd_basic::log::log_setup;
use sd_basic::sd_messages::SD_MESSAGE_BACKTRACE;
use sd_basic::{Result, log_debug, log_error_errno, log_warning};
use sd_journal::code_location;
use sd_journal::journal_importer::{ImporterFd, JournalImporter};
use sd_journal::journal_send::sd_journal_sendv_with_location;

use crate::coredump_context::{
    coredump_context_build_iovw, coredump_context_new, coredump_context_parse_from_argv,
    iovw_put_string_field, iovw_replace_string_field,
};

pub fn coredump_backtrace(argv: &[String]) -> Result {
    log_setup();
    log_debug!("Processing backtrace on stdin...");

    let mut context = coredump_context_new();
    coredump_context_parse_from_argv(&mut context, argv.get(2..).unwrap_or_default())?;
    coredump_context_build_iovw(&mut context)?;
    iovw_replace_string_field(&mut context.iovw, "MESSAGE_ID=", SD_MESSAGE_BACKTRACE);

    let fd = stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| errno_of(&e))?;
    let mut importer = JournalImporter::new(ImporterFd::Owned(fd), None);
    loop {
        let complete = importer
            .process_data()
            .map_err(|e| log_error_errno!(e, "Failed to parse journal entry on stdin"))?;
        if complete || importer.eof() {
            break;
        }
    }

    if importer.eof() {
        log_warning!(
            "Did not receive a full journal entry on stdin, ignoring message sent by reporter."
        );
        let message = format!(
            "Process {} ({}) of user {} failed with {}.",
            context.pidref.pid, context.comm, context.uid, context.signo
        );
        iovw_put_string_field(&mut context.iovw, "MESSAGE=", message);
    } else {
        context
            .iovw
            .extend(importer.iovw().into_iter().map(<[u8]>::to_vec));
    }

    let iov: Vec<_> = context.iovw.iter().map(Vec::as_slice).collect();
    sd_journal_sendv_with_location(&code_location!(), &iov)
        .map_err(|e| log_error_errno!(e, "Failed to log backtrace"))
}
