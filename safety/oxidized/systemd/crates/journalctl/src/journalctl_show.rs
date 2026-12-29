//! `src/journal/journalctl-show.c`
use sd_basic::stdio::Stdout;
use std::io::{BufWriter, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::rc::Rc;

use nix::sys::signal::{SigSet, SigmaskHow, Signal, sigprocmask};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use sd_basic::ansi_color::{ansi_highlight, ansi_normal, colors_enabled};
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use sd_basic::id128::Id128;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::pcre2_util::pattern_matches_and_log;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::terminal_util::columns_lines_cache_reset;
use sd_basic::time::{DualTimestamp, USEC_INFINITY};
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error_errno, log_error_errno_field, log_notice,
    log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_event::{EventLoop, Fired, HasEventLoop, PRIORITY_IDLE, SourceId};
use sd_journal::logs_show::show_journal_entry;
use sd_journal::sd_journal::*;
use sd_shared::output_mode::OutputFlags;
use sd_shared::pager::pager_open;
use sd_varlink::json::Builder;
use sd_varlink::{Reply, Step, Varlink};

use crate::journalctl::Args;
use crate::journalctl_filter::add_filters;
use crate::journalctl_util::{
    acquire_journal, format_timestamp_maybe_utc, is_tty, journal_boot_has_effect,
};
use crate::journalctl_varlink::varlink_connect_journal;

/// After how many messages to look for journal files that went away
const PROCESS_INOTIFY_INTERVAL: i32 = 1024;

struct Context {
    args: Args,
    journal: Journal,
    out: BufWriter<Output>,
    /// Show each entry right away instead of when the buffer is full
    interactive: bool,

    has_cursor: bool,
    need_seek: bool,
    since_seeked: bool,
    until_safe: bool,
    ellipsized: bool,
    previous_boot_id: Option<Id128>,
    previous_boot_id_output: Id128,
    previous_ts_output: DualTimestamp,

    event: Option<EventLoop<Context>>,
    exit: Option<Result>,
    signal_fd: Option<SignalFd>,
    synchronize_varlink: Option<Varlink>,
}

impl HasEventLoop for Context {
    #[expect(
        clippy::expect_used,
        reason = "handlers only run once setup_event() has made the loop"
    )]
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        self.event.as_mut().expect("only used in follow mode")
    }
}

fn seek_journal(c: &mut Context) -> Result {
    let args = &mut c.args;
    let j = &mut c.journal;

    let mut after_cursor = false;
    let mut cursor = None;
    if args.cursor.is_some() || args.after_cursor.is_some() {
        after_cursor = args.after_cursor.is_some();
        cursor = args.cursor.clone().or_else(|| args.after_cursor.clone());
    } else if let Some(file) = &args.cursor_file {
        match read_one_line_file(file) {
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to read cursor file {file}")),
            // An empty line is a cursor that is not valid, but no line at all is no cursor.
            Ok(l) if l.is_empty() && std::fs::metadata(file).is_ok_and(|m| m.len() == 0) => {}
            Ok(l) => {
                cursor = Some(l);
                after_cursor = true;
            }
        }
    }

    let iterate_failed = |e: Errno| log_error_errno!(e, "Failed to iterate through journal");
    let found = if let Some(cursor) = cursor {
        c.has_cursor = true;

        sd_journal_seek_cursor(j, &cursor)
            .map_err(|e| log_error_errno!(e, "Failed to seek to cursor"))?;
        let mut found = sd_journal_step_one(j, !args.reverse).map_err(iterate_failed)?;

        // Skip the entry only if it is the one of the cursor: with filters it might be a later one, which
        // would be missing then.
        if after_cursor
            && found
            && sd_journal_test_cursor(j, &cursor)
                .map_err(|e| log_error_errno!(e, "Failed to test cursor against current entry"))?
        {
            found = sd_journal_step_one(j, !args.reverse).map_err(iterate_failed)?;
        }

        if !found && !args.follow {
            args.lines = 0;
        }
        found
    } else if args.reverse || args.lines_needs_seek_end() {
        // First to the end, or where --until= is. With --reverse we search backwards from there, and let the
        // counter in show() take care of --lines. Else we jump back that many lines and go forwards again.
        match args.until {
            Some(until) => {
                sd_journal_seek_realtime_usec(j, until)
                    .map_err(|e| log_error_errno!(e, "Failed to seek to date"))?;
            }
            None => sd_journal_seek_tail(j)
                .map_err(|e| log_error_errno!(e, "Failed to seek to tail"))?,
        }

        if args.reverse {
            // Can't possibly go beyond --until=.
            c.until_safe = true;
            sd_journal_previous(j).map_err(iterate_failed)?
        } else {
            let n = sd_journal_previous_skip(j, args.lines as u64).map_err(iterate_failed)?;
            // With enough lines there is no need to look at the timestamps.
            c.until_safe = n >= args.lines as u64;
            n > 0
        }
    } else if let Some(since) = args.since {
        // This comes after --reverse and --lines, with which show() checks whether an entry is too old.
        sd_journal_seek_realtime_usec(j, since)
            .map_err(|e| log_error_errno!(e, "Failed to seek to date"))?;
        c.since_seeked = true;
        sd_journal_next(j).map_err(iterate_failed)?
    } else {
        sd_journal_seek_head(j).map_err(|e| log_error_errno!(e, "Failed to seek to head"))?;
        sd_journal_next(j).map_err(iterate_failed)?
    };

    if !found {
        c.need_seek = true;
    }
    Ok(())
}

/// Returns how many entries were shown.
fn show(c: &mut Context) -> Result<i32> {
    let args = &c.args;
    let j = &mut c.journal;

    let mut flags = OutputFlags::empty();
    flags.set(OutputFlags::SHOW_ALL, args.all);
    flags.set(OutputFlags::FULL_WIDTH, args.full);
    flags.set(OutputFlags::COLOR, colors_enabled());
    flags.set(OutputFlags::CATALOG, args.catalog);
    flags.set(OutputFlags::UTC, args.utc);
    flags.set(OutputFlags::TRUNCATE_NEWLINE, args.truncate_newline);
    flags.set(OutputFlags::NO_HOSTNAME, args.no_hostname);

    let mut n_shown = 0;
    while args.lines < 0 || n_shown < args.lines || args.follow {
        if c.need_seek
            && !sd_journal_step_one(j, !args.reverse)
                .map_err(|e| log_error_errno!(e, "Failed to iterate through journal"))?
        {
            break;
        }

        if let Some(until) = args.until
            && !c.until_safe
        {
            // Usually n_shown tells us when to stop with --lines=, but there may be fewer than that.
            let usec = sd_journal_get_realtime_usec(j)
                .map_err(|e| log_error_errno!(e, "Failed to determine timestamp"))?;
            if usec > until {
                break;
            }
        }

        if let Some(since) = args.since
            && (args.reverse || !c.since_seeked)
        {
            let usec = sd_journal_get_realtime_usec(j)
                .map_err(|e| log_error_errno!(e, "Failed to determine timestamp"))?;
            if usec < since {
                if args.reverse {
                    break;
                }

                // Jumping back by --lines was too much. After going forwards again there may be fewer than
                // that until --until=, hence keep an eye on that from now on.
                sd_journal_seek_realtime_usec(j, since)
                    .map_err(|e| log_error_errno!(e, "Failed to seek to date"))?;
                c.since_seeked = true;
                c.until_safe = false;
                c.need_seek = true;
                continue;
            }
            c.since_seeked = true;
        }

        if !args.merge
            && !args.quiet
            && let Ok((_, boot_id)) = sd_journal_get_monotonic_usec(j)
            && c.previous_boot_id
                .replace(boot_id)
                .is_some_and(|p| p != boot_id)
        {
            let _ = writeln!(
                c.out,
                "{}-- Boot {boot_id} --{}",
                ansi_highlight(),
                ansi_normal()
            );
        }

        let mut highlight = [0, 0];
        if let Some(pattern) = &args.compiled_pattern {
            let found = match sd_journal_get_data(j, "MESSAGE") {
                Err(Errno::ENOENT) => None,
                Err(e) => return Err(log_error_errno!(e, "Failed to get MESSAGE field")),
                Ok(data) => match data.strip_prefix(b"MESSAGE=") {
                    // The journal file is damaged.
                    None => {
                        log_notice!("MESSAGE field does not start with \"MESSAGE=\", skipping.");
                        None
                    }
                    Some(message) => pattern_matches_and_log(pattern, message)?,
                },
            };
            let Some(range) = found else {
                // The entries that are skipped may leave fewer than --lines= until --until= is reached.
                if !args.reverse {
                    c.until_safe = false;
                }
                c.need_seek = true;
                continue;
            };
            highlight = [range.start, range.end];
        }

        let r = show_journal_entry(
            &mut c.out,
            j,
            args.output,
            0,
            flags,
            args.output_fields.as_ref(),
            Some(highlight),
            &mut c.ellipsized,
            &mut c.previous_ts_output,
            &mut c.previous_boot_id_output,
        );
        c.need_seek = true;
        match r {
            Err(Errno::EADDRNOTAVAIL) => break,
            r => r?,
        };
        if c.interactive {
            let _ = c.out.flush();
        }
        if c.out.get_ref().hung_up {
            break;
        }

        n_shown += 1;

        // Files that were rotated and deleted stay open until sd_journal_process() is called, which would
        // otherwise only happen after having shown everything.
        if n_shown % PROCESS_INOTIFY_INTERVAL == 0 {
            sd_journal_process(j)
                .map_err(|e| log_error_errno!(e, "Failed to process inotify events"))?;
        }
    }
    Ok(n_shown)
}

/// Standard output. When nobody reads it any more, the rest is thrown away.
struct Output {
    stdout: Stdout,
    hung_up: bool,
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.hung_up {
            return Ok(data.len());
        }
        match self.stdout.write(data) {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                self.hung_up = true;
                Ok(data.len())
            }
            r => r,
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.hung_up {
            return Ok(());
        }
        match self.stdout.flush() {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => {
                self.hung_up = true;
                Ok(())
            }
            r => r,
        }
    }
}

fn show_and_fflush(c: &mut Context) {
    match show(c) {
        Err(e) => c.exit = Some(Err(e)),
        Ok(_) => {
            let _ = c.out.flush();
            if c.out.get_ref().hung_up {
                c.exit = Some(Ok(()));
            }
        }
    }
}

fn on_journal_event(c: &mut Context, _: SourceId, _: Fired) -> Result {
    if let Err(e) = sd_journal_process(&mut c.journal) {
        log_error_errno!(e, "Failed to process journal events");
        c.exit = Some(Err(e));
        return Ok(());
    }
    show_and_fflush(c);
    Ok(())
}

fn on_first_event(c: &mut Context, _: SourceId, _: Fired) -> Result {
    show_and_fflush(c);

    if c.args.follow && !c.has_cursor && c.args.since.is_none() {
        match sd_journal_get_cursor(&mut c.journal) {
            Err(Errno::EADDRNOTAVAIL) => {
                // There was nothing to show at all, thus we have no position. Whatever comes from now on is
                // new, hence start at the beginning, instead of at the end as --lines= would have it.
                sd_journal_seek_head(&mut c.journal)
                    .map_err(|e| log_error_errno!(e, "Failed to seek to head"))?;
                c.need_seek = true;
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to get cursor")),
            Ok(_) => {}
        }
    }

    // Setup and initial processing are done, we're ready to wait for more data.
    let _ = sd_notify(false, "READY=1");
    Ok(())
}

fn on_synchronize_reply(c: &mut Context, reply: &Reply) {
    if let Some(error_id) = &reply.error_id {
        log_warning!("Failed to synchronize on Journal, ignoring: {error_id}");
        let _ = sd_notify(false, &format!("VARLINKERROR={error_id}"));
    }
    show_and_fflush(c);
    c.exit.get_or_insert(Ok(()));
}

fn on_varlink_event(c: &mut Context, id: SourceId, fired: Fired) -> Result {
    let Some(vl) = &mut c.synchronize_varlink else {
        return Ok(());
    };
    if let Fired::Io { revents, .. } = fired {
        vl.handle_revents(revents as i16);
    }
    loop {
        match vl.process() {
            Ok(Step::Progress) => {}
            Ok(Step::Idle) => {
                let events = vl.events()? as u32;
                return c.event_loop().set_io_events(id, events);
            }
            Ok(Step::Reply(reply)) => {
                on_synchronize_reply(c, &reply);
                return Ok(());
            }
            // A connection that is lost shows up as a reply next.
            Err(_) if vl.is_connected() || !vl.is_idle() => {}
            Err(e) => {
                c.exit = Some(Err(e));
                return Ok(());
            }
        }
    }
}

/// Asks journald to write what it has, whose reply ends the loop.
fn synchronize(c: &mut Context) -> Result {
    let mut vl = varlink_connect_journal(&c.args).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to connect to Journal Varlink IPC interface, skipping synchronization"
        )
    })?;
    vl.invoke(
        "io.systemd.Journal.Synchronize",
        Builder::new().boolean("offline", false),
    )
    .map_err(|e| log_warning_errno!(e, "Failed to issue synchronization request"))?;

    let mut attach = || {
        let events = vl.events()? as u32;
        let event = c.event_loop();
        let io = event.add_io(
            vl.fd()?,
            events | libc::EPOLLOUT as u32,
            Rc::new(on_varlink_event),
        )?;
        // After all others, so that we show any log messages first.
        event.set_priority(io, PRIORITY_IDLE)
    };
    attach()
        .map_err(|e| log_warning_errno!(e, "Failed to attach Varlink connection to event loop"))?;
    c.synchronize_varlink = Some(vl);
    Ok(())
}

fn on_signal(c: &mut Context, _: SourceId, _: Fired) -> Result {
    if let Some(fd) = &c.signal_fd
        && fd.read_signal()?.is_none()
    {
        return Ok(());
    }

    // The second signal cancels a synchronization that is going on.
    if !c.args.synchronize_on_exit || c.synchronize_varlink.is_some() {
        c.exit = Some(Ok(()));
    } else if let Err(e) = synchronize(c) {
        c.exit = Some(Err(e));
    }
    Ok(())
}

fn setup_event(c: &mut Context, fd: i32) -> Result {
    let mut e =
        EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to allocate sd_event object"))?;

    let mut signals = SigSet::empty();
    signals.add(Signal::SIGTERM);
    signals.add(Signal::SIGINT);
    if sigprocmask(SigmaskHow::SIG_BLOCK, Some(&signals), None).is_ok()
        && let Ok(fd) =
            SignalFd::with_flags(&signals, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)
    {
        let _ = e.add_io(fd.as_raw_fd(), libc::EPOLLIN as u32, Rc::new(on_signal));
        c.signal_fd = Some(fd);
    }

    e.add_io(fd, libc::EPOLLIN as u32, Rc::new(on_journal_event))
        .map_err(|e| log_error_errno!(e, "Failed to add io event source for journal"))?;

    // Also exit as soon as standard output is closed on the other side.
    let hangup = Rc::new(|c: &mut Context, _: SourceId, _: Fired| {
        c.exit = Some(Ok(()));
        Ok(())
    });
    match e.add_io(
        libc::STDOUT_FILENO,
        (libc::EPOLLHUP | libc::EPOLLERR) as u32,
        hangup,
    ) {
        // Regular files cannot be watched, and don't hang up either.
        Err(Errno::EPERM) => {
            log_debug_errno_field!(
                Errno::EPERM,
                "Unable to install EPOLLHUP watch on stderr, not watching for hangups."
            );
        }
        r => {
            r.map_err(|e| log_error_errno!(e, "Failed to add io event source for stdout"))?;
        }
    }

    e.add_defer(Rc::new(on_first_event))
        .map_err(|e| log_error_errno!(e, "Failed to add defer event source"))?;

    c.event = Some(e);
    Ok(())
}

fn update_cursor(c: &mut Context) -> Result {
    if !c.args.show_cursor && c.args.cursor_file.is_none() {
        return Ok(());
    }

    let cursor = match sd_journal_get_cursor(&mut c.journal) {
        Err(Errno::EADDRNOTAVAIL) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to get cursor"))?,
    };

    if c.args.show_cursor {
        let _ = writeln!(c.out, "-- cursor: {cursor}");
    }
    if let Some(file) = &c.args.cursor_file {
        write_string_file(
            file,
            &cursor,
            WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC,
        )
        .map_err(|e| log_error_errno!(e, "Failed to write new cursor to {file}"))?;
    }
    Ok(())
}

pub fn action_show(mut args: Args, matches: &[String]) -> Result {
    // SAFETY: the handler only stores to atomics.
    unsafe {
        libc::signal(
            libc::SIGWINCH,
            columns_lines_cache_reset as *const () as libc::sighandler_t,
        )
    };

    let mut journal = acquire_journal(&args)?;

    if !journal_boot_has_effect(&args, &journal) {
        return if args.compiled_pattern.is_some() {
            Err(Errno::ENOENT)
        } else {
            Ok(())
        };
    }

    add_filters(&mut args, &mut journal, matches)?;

    let mut c = Context {
        args,
        journal,
        out: BufWriter::with_capacity(
            64 * 1024,
            Output {
                stdout: sd_basic::stdio::stdout(),
                hung_up: false,
            },
        ),
        interactive: false,
        has_cursor: false,
        need_seek: false,
        since_seeked: false,
        until_safe: false,
        ellipsized: false,
        previous_boot_id: None,
        previous_boot_id_output: Id128::NULL,
        previous_ts_output: DualTimestamp::default(),
        event: None,
        exit: None,
        signal_fd: None,
        synchronize_varlink: None,
    };
    seek_journal(&mut c)?;

    // Opening the descriptor now means that we do not miss anything until we wait for the first time.
    let mut poll_fd = -1;
    if c.args.follow {
        match sd_journal_get_fd(&mut c.journal).map(|fd| fd.as_raw_fd()) {
            Err(Errno::EMFILE) => {
                log_warning_errno_field!(
                    Errno::EMFILE,
                    "Insufficient watch descriptors available. Reverting to -n."
                );
                c.args.follow = false;
            }
            Err(Errno::EMEDIUMTYPE) => {
                log_error_errno_field!(
                    Errno::EMEDIUMTYPE,
                    "The --follow switch is not supported in conjunction with reading from STDIN."
                );
                return Err(Errno::EMEDIUMTYPE);
            }
            r => poll_fd = r.map_err(|e| log_error_errno!(e, "Failed to get journal fd"))?,
        }
    }

    if !c.args.follow {
        pager_open(c.args.pager_flags);
    }
    c.interactive = is_tty(sd_basic::stdio::stdout());

    if !c.args.quiet && (c.args.lines != 0 || c.args.follow) && log_enabled(LOG_DEBUG) {
        let cutoff = sd_journal_get_cutoff_realtime_usec(&mut c.journal)
            .map_err(|e| log_error_errno!(e, "Failed to get cutoff"))?;
        if let Some((start, end)) = cutoff {
            let start = format_timestamp_maybe_utc(&c.args, start);
            let _ = if c.args.follow {
                writeln!(c.out, "-- Journal begins at {start}. --")
            } else {
                let end = format_timestamp_maybe_utc(&c.args, end);
                writeln!(c.out, "-- Journal begins at {start}, ends at {end}. --")
            };
        }
    }

    if c.args.follow {
        setup_event(&mut c, poll_fd)?;
        while c.exit.is_none() {
            sd_event::run(&mut c, USEC_INFINITY)?;
        }
        c.exit.take().unwrap_or(Ok(()))?;
        update_cursor(&mut c)?;
        let _ = c.out.flush();
        return Ok(());
    }

    // Setup is done, we'll start processing data.
    let _ = sd_notify(false, "READY=1");

    let n_shown = show(&mut c)?;
    if n_shown == 0 && !c.args.quiet {
        let _ = c.out.write_all(b"-- No entries --\n");
    }

    update_cursor(&mut c)?;
    let _ = c.out.flush();

    if c.args.compiled_pattern.is_some() && n_shown == 0 {
        // Like grep: a pattern that does not match anything is a failure, for scripts to notice.
        return Err(Errno::ENOENT);
    }
    Ok(())
}
