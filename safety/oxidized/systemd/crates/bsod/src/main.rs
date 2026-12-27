//! systemd-bsod: `src/journal/bsod.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::fs::File;
use std::io::BufReader;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use sd_basic::fd_util::fd_reopen;
use sd_basic::io_util::loop_write;
use sd_basic::log::program_name;
use sd_basic::qrcode_util::{QrcodePosition, print_qrcode_full};
use sd_basic::terminal_util::{
    ANSI_HOME_CLEAR, open_terminal, read_one_char, terminal_set_cursor_position,
};
use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning_errno};
use sd_journal::logs_show::{add_match_this_boot, journal_browse_prepare};
use sd_journal::sd_journal::*;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const ANSI_BACKGROUND_BLUE: &str = "\x1b[44m";

struct Args {
    continuous: bool,
    tty: Option<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-bsod"],
    abstract_: "Filter the journal to fetch the first message from the current boot with an emergency \
                log level and display it as a string and a QR code.",
    man_pages: &["systemd-bsod(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "c",
        "continuous",
        "",
        "Continuously wait for changes in the journal",
    ),
    option_long("tty", "TTY", "Specify path to TTY to use"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// `None` if there is none.
fn acquire_first_emergency_log_message(continuous: bool) -> Result<Option<String>> {
    let mut flags = JournalFlags::LOCAL_ONLY;
    flags.set(JournalFlags::ASSUME_IMMUTABLE, !continuous);

    let mut j =
        sd_journal_open(flags).map_err(|e| log_error_errno!(e, "Failed to open journal"))?;
    add_match_this_boot(&mut j, None)
        .map_err(|e| log_error_errno!(e, "Failed to add boot ID filter"))?;
    sd_journal_add_match(&mut j, b"_UID=0")
        .map_err(|e| log_error_errno!(e, "Failed to add User ID filter"))?;
    sd_journal_add_match(&mut j, b"PRIORITY=0")
        .map_err(|e| log_error_errno!(e, "Failed to add Emergency filter"))?;
    sd_journal_seek_head(&mut j)
        .map_err(|e| log_error_errno!(e, "Failed to seek to start of journal"))?;

    while !sd_journal_next(&mut j)
        .map_err(|e| log_error_errno!(e, "Failed to read next journal entry"))?
    {
        if !continuous {
            log_debug!("No emergency level entries in the journal");
            return Ok(None);
        }
        sd_journal_wait(&mut j, USEC_INFINITY)
            .map_err(|e| log_error_errno!(e, "Failed to wait for changes"))?;
    }

    let d = sd_journal_get_data(&mut j, "MESSAGE")
        .map_err(|e| log_error_errno!(e, "Failed to read journal message"))?;
    Ok(Some(
        String::from_utf8_lossy(d.strip_prefix(b"MESSAGE=").unwrap_or(&d)).into_owned(),
    ))
}

const VT_GETSTATE: libc::Ioctl = 0x5603;
const VT_ACTIVATE: libc::Ioctl = 0x5606;

/// `struct vt_stat`
#[repr(C)]
#[derive(Default)]
struct VtStat {
    v_active: u16,
    v_signal: u16,
    v_state: u16,
}

/// A terminal that nobody uses, and the one that is active now
fn find_next_free_vt(fd: BorrowedFd<'_>) -> Result<(i32, i32)> {
    let mut status = VtStat::default();
    // SAFETY: stores a structure of this type.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), VT_GETSTATE, &raw mut status) })?;
    match status.v_state.trailing_ones() {
        n @ 0..16 => Ok((n as i32 + 1, i32::from(status.v_active))),
        _ => Err(Errno::ENOTTY),
    }
}

fn activate_vt(fd: BorrowedFd<'_>, vt: i32) -> Result {
    // SAFETY: takes a number.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), VT_ACTIVATE, vt) }).map(drop)
}

fn move_cursor(fd: BorrowedFd<'_>, row: u32, column: u32) {
    if let Err(e) = terminal_set_cursor_position(fd, row, column) {
        log_warning_errno!(e, "Failed to move terminal cursor position, ignoring");
    }
}

/// Clears the screen, shows the message on it, and waits for a key.
fn show(fd: BorrowedFd<'_>, message: &str, free_vt: Option<i32>) -> Result {
    let mut w = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the call stores a structure of this type.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &raw mut w) };
    if let Err(e) = Errno::result(r) {
        log_warning_errno!(e, "Failed to fetch tty size, ignoring");
        (w.ws_col, w.ws_row) = (80, 25);
    }
    let (columns, rows) = (u32::from(w.ws_col), u32::from(w.ws_row));

    if let Some(vt) = free_vt {
        activate_vt(fd, vt)
            .map_err(|e| log_error_errno!(e, "Failed to activate /dev/tty{vt}, ignoring"))?;
    }

    if let Err(e) = loop_write(fd, format!("{ANSI_BACKGROUND_BLUE}{ANSI_HOME_CLEAR}")) {
        log_warning_errno!(e, "Failed to clear terminal, ignoring");
    }
    move_cursor(fd, 2, 4);
    loop_write(fd, "The current boot has failed!")
        .map_err(|e| log_error_errno!(e, "Failed to write to terminal"))?;
    move_cursor(fd, 4, 4);
    loop_write(fd, message)
        .map_err(|e| log_error_errno!(e, "Failed to write emergency message to terminal"))?;

    let mut f = fd_reopen(fd, OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)
        .map(File::from)
        .map_err(|e| log_error_errno!(e, "Failed to open output file"))?;

    let position = QrcodePosition {
        row: Some(rows * 3 / 5),
        column: Some(columns * 3 / 4),
        tty_width: Some(columns),
        tty_height: Some(rows),
    };
    if let Err(e) = print_qrcode_full(
        &mut f,
        Some("Scan the error message"),
        message,
        position,
        false,
    ) {
        log_warning_errno!(e, "QR code could not be printed, ignoring");
    }

    move_cursor(fd, rows.saturating_sub(1), columns * 2 / 5);
    loop_write(
        fd,
        format!("{ANSI_BACKGROUND_BLUE}Press any key to exit..."),
    )
    .map_err(|e| log_error_errno!(e, "Failed to write to terminal"))?;

    match read_one_char(&mut BufReader::new(f), USEC_INFINITY, true) {
        Ok(_) | Err(Errno::EINTR) => {}
        Err(e) => {
            log_warning_errno!(e, "Failed to read character, ignoring");
        }
    }
    Ok(())
}

fn display_emergency_message_fullscreen(message: &str, arg_tty: Option<&str>) -> Result {
    let open = |tty: &str| {
        open_terminal(tty, OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)
            .map_err(|e| log_error_errno!(e, "Failed to open {tty}"))
    };
    if let Some(tty) = arg_tty {
        return show(open(tty)?.as_fd(), message, None);
    }

    let (free_vt, original_vt) = find_next_free_vt(open("/dev/tty1")?.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to find a free VT"))?;
    let tty = format!("/dev/tty{free_vt}");
    let fd = open(&tty)?;
    let r = show(fd.as_fd(), message, Some(free_vt));
    if original_vt > 0
        && let Err(e) = activate_vt(fd.as_fd(), original_vt)
    {
        log_warning_errno!(
            e,
            "Failed to switch back to original VT /dev/tty{original_vt}"
        );
    }
    r
}

/// `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        continuous: false,
        tty: None,
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "continuous" => args.continuous = true,
            "tty" => args.tty = parse_path_argument(opts.arg(), false)?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }
    if !opts.args_os().is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "{} takes no argument.",
            program_name()
        ));
    }
    Ok(Some(args))
}

extern "C" fn nop_signal_handler(_: i32) {}

/// Has these signals end read_one_char(), hence without SA_RESTART.
fn interrupt_reading() {
    let action = SigAction::new(
        SigHandler::Handler(nop_signal_handler),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for signal in [Signal::SIGTERM, Signal::SIGINT] {
        // SAFETY: the handler does nothing.
        let _ = unsafe { sigaction(signal, &action) };
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    journal_browse_prepare();

    let Some(message) = acquire_first_emergency_log_message(args.continuous)? else {
        log_debug!("No emergency-level entries");
        return Ok(0);
    };

    interrupt_reading();
    display_emergency_message_fullscreen(&message, args.tty.as_deref())?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
