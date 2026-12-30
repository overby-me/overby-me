//! `src/basic/terminal-util.c`.

use std::ffi::{CStr, c_int, c_ulong};
use std::io::{BufRead, BufReader, Read, StdinLock, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::atomic::{AtomicU32, Ordering};

use nix::fcntl::{OFlag, open};
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use nix::sys::stat::Mode;

use crate::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_magenta, ansi_highlight_red, ansi_highlight_yellow,
    ansi_normal, colors_enabled, parse_systemd_colors, reset_ansi_feature_caches,
};
pub use crate::ansi_color::{getenv_terminal_is_dumb, on_tty, terminal_is_dumb};
use crate::chase::{ChaseFlags, chase};
use crate::devnum_util::{device_path_make_canonical, device_path_make_major_minor};
use crate::env_util::getenv;
use crate::errno::{Errno, Result, errno_is_not_supported, errno_is_transient, errno_of};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::{fd_nonblock, fd_reopen, make_null_stdio, rearrange_stdio, same_fd};
use crate::fileio::{
    LONG_LINE_MAX, ReadLineFlags, read_boolean_file, read_line_full, read_one_line_file,
};
use crate::hexdecoct::{undecchar, unhexchar, unhexmem};
use crate::io_util::{fd_wait_for_event, flush_fd, loop_write, loop_write_full, ppoll_usec_full};
use crate::ioctl::{NumberRequest, ioctl_arg};
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use crate::namespace_util::{NamespaceSelection, pidref_namespace_open};
use crate::parse_util::{safe_atoi, safe_atou, safe_atou_bounded};
use crate::path_util::{
    filename_is_valid, path_equal, path_join, path_startswith, skip_dev_prefix,
};
use crate::pidref::PidRef;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key, proc_cmdline_get_key_many};
use crate::process_util::{ForkFlags, ForkResult, getenv_for_pid, namespace_fork, procfs_file};
use crate::signal_util::{sigaction_new, sigprocmask};
use crate::socket_util::{receive_one_fd, send_one_fd};
use crate::string_util::{
    ALPHANUMERICAL, char_is_cc, ellipsize, in_charset, str_common_prefix, string_has_cc,
};
use crate::strv::strv_filter_prefix;
use crate::time::{
    USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, now, usec_add, usec_sub_unsigned, usleep_safe,
};
use crate::utf8::{utf8_console_width, utf8_last_length};

pub const ANSI_ERASE_TO_END_OF_LINE: &str = "\x1b[K";
pub const ANSI_ERASE_TO_END_OF_SCREEN: &str = "\x1b[J";
/// Moves the cursor up one line.
pub const ANSI_REVERSE_LINEFEED: &str = "\x1bM";
pub const ANSI_HOME_CLEAR: &str = "\x1b[H\x1b[2J";
pub const ANSI_WINDOW_TITLE_PUSH: &str = "\x1b[22;2t";
pub const ANSI_WINDOW_TITLE_POP: &str = "\x1b[23;2t";
/// Starts a "device control string".
pub const ANSI_DCS: &str = "\x1bP";
/// Starts an "operating system command".
pub const ANSI_OSC: &str = "\x1b]";
/// The string terminator. Of the three forms terminals accept, BEL might trigger signal handling of
/// the terminal and 0x9c is also part of UTF-8 characters.
pub const ANSI_ST: &str = "\x1b\\";

/// How long a terminal may take to accept or answer a sequence.
const CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC: Usec = 333 * USEC_PER_MSEC;

/// Upstream's build option `tty-mode`.
pub const TTY_MODE: libc::mode_t = 0o600;

/// The `$TERM` for terminals other than the Linux console.
pub const FALLBACK_TERM: &str = "vt220";

pub const VTNR_MAX: u32 = 63;

/// As in <limits.h>.
const LINE_MAX: usize = 2048;

// SAFETY: it takes a number.
const KDSETMODE: NumberRequest = unsafe { NumberRequest::new(0x4b3a) };
const KD_TEXT: c_ulong = 0;
// SAFETY: as above.
const KDSKBMODE: NumberRequest = unsafe { NumberRequest::new(0x4b45) };
const K_XLATE: c_ulong = 1;
const K_UNICODE: c_ulong = 3;
const VT_SETMODE: c_ulong = 0x5602;
const VT_AUTO: u8 = 0;
// SAFETY: it takes a number.
const VT_RELDISP: NumberRequest = unsafe { NumberRequest::new(0x5605) };
// SAFETY: as above.
const VT_ACTIVATE: NumberRequest = unsafe { NumberRequest::new(0x5606) };
// SAFETY: as above.
const VT_DISALLOCATE: NumberRequest = unsafe { NumberRequest::new(0x5608) };
const TIOCL_GETKMSGREDIRECT: c_int = 17;

#[repr(C)]
struct VtMode {
    mode: u8,
    waitv: u8,
    relsig: i16,
    acqsig: i16,
    frsig: i16,
}

// SAFETY: they are only used for system calls, which fail if a descriptor is closed.
pub const STDIN: BorrowedFd<'static> = unsafe { BorrowedFd::borrow_raw(libc::STDIN_FILENO) };
// SAFETY: as above.
pub const STDOUT: BorrowedFd<'static> = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };

static CACHED_COLUMNS: AtomicU32 = AtomicU32::new(0);
static CACHED_LINES: AtomicU32 = AtomicU32::new(0);

// SAFETY: it takes a number.
const TIOCSCTTY: NumberRequest = unsafe { NumberRequest::new(libc::TIOCSCTTY as _) };
// SAFETY: it takes nothing.
const TIOCNOTTY: NumberRequest = unsafe { NumberRequest::new(libc::TIOCNOTTY as _) };
// SAFETY: as above.
const TIOCNXCL: NumberRequest = unsafe { NumberRequest::new(libc::TIOCNXCL as _) };
// SAFETY: as above.
const TIOCVHANGUP: NumberRequest = unsafe { NumberRequest::new(libc::TIOCVHANGUP as _) };
// SAFETY: it takes flags.
const TIOCGPTPEER: NumberRequest = unsafe { NumberRequest::new(libc::TIOCGPTPEER as _) };

/// For the ioctls that take a pointer.
///
/// # Safety
/// `T` must be what the request reads or writes.
unsafe fn ioctl_ptr<T>(fd: BorrowedFd<'_>, request: c_ulong, arg: &mut T) -> Result<c_int> {
    // SAFETY: the caller guarantees that the argument fits the request.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request as _, std::ptr::from_mut(arg)) })
}

pub fn vtnr_is_valid(n: u32) -> bool {
    (1..=VTNR_MAX).contains(&n)
}

pub fn isatty_safe(fd: BorrowedFd<'_>) -> bool {
    // SAFETY: accepts any number.
    if unsafe { libc::isatty(fd.as_raw_fd()) } == 1 {
        return true;
    }
    // What a terminal that was hung up reports, which does not make it any less of one.
    Errno::last() == Errno::EIO
}

pub fn tcgetattr(fd: BorrowedFd<'_>) -> Result<libc::termios> {
    let mut t = std::mem::MaybeUninit::uninit();
    // SAFETY: there is room for the answer.
    Errno::result(unsafe { libc::tcgetattr(fd.as_raw_fd(), t.as_mut_ptr()) })?;
    // SAFETY: initialized if the call succeeds.
    Ok(unsafe { t.assume_init() })
}

/// `TCSANOW`.
pub fn tcsetattr(fd: BorrowedFd<'_>, t: &libc::termios) -> Result {
    // SAFETY: `t` is valid for reads.
    Errno::result(unsafe { libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, t) }).map(drop)
}

fn tcflush(fd: BorrowedFd<'_>, queue: c_int) {
    // SAFETY: no pointers involved.
    unsafe { libc::tcflush(fd.as_raw_fd(), queue) };
}

pub fn termios_disable_echo(t: &mut libc::termios) {
    t.c_lflag &= !(libc::ICANON | libc::ECHO);
    t.c_cc[libc::VMIN] = 1;
    t.c_cc[libc::VTIME] = 0;
}

/// Puts the settings back when dropped.
pub struct TermiosReset<'a> {
    fd: BorrowedFd<'a>,
    termios: libc::termios,
}

impl<'a> TermiosReset<'a> {
    pub fn new(fd: BorrowedFd<'a>, termios: libc::termios) -> Self {
        Self { fd, termios }
    }

    /// Turns off echo and line buffering until dropped.
    pub fn without_echo(fd: BorrowedFd<'a>) -> Result<Self> {
        let old =
            tcgetattr(fd).map_err(|e| log_debug_errno!(e, "Failed to get terminal settings"))?;
        let mut new = old;
        termios_disable_echo(&mut new);
        let reset = Self::new(fd, old);
        tcsetattr(fd, &new)
            .map_err(|e| log_debug_errno!(e, "Failed to set new terminal settings"))?;
        Ok(reset)
    }
}

impl Drop for TermiosReset<'_> {
    fn drop(&mut self) {
        let _ = tcsetattr(self.fd, &self.termios);
    }
}

/// Makes the descriptor non-blocking until dropped.
struct Nonblock<'a> {
    fd: BorrowedFd<'a>,
    reset: bool,
}

impl<'a> Nonblock<'a> {
    fn new(fd: BorrowedFd<'a>) -> Result<Self> {
        let reset = fd_nonblock(fd, true)
            .map_err(|e| log_debug_errno!(e, "Failed to set terminal to non-blocking mode"))?;
        Ok(Self { fd, reset })
    }
}

impl Drop for Nonblock<'_> {
    fn drop(&mut self) {
        if self.reset {
            let _ = fd_nonblock(self.fd, false);
        }
    }
}

/// Ignores SIGHUP until dropped, since the kernel sends it to those who take or leave their own terminal.
struct IgnoreSighup(libc::sigaction);

impl IgnoreSighup {
    fn new() -> Self {
        let ignore = sigaction_new(libc::SIG_IGN, libc::SA_RESTART);
        let mut old = sigaction_new(libc::SIG_DFL, 0);
        // SAFETY: both structures outlive the call.
        let r = unsafe { libc::sigaction(libc::SIGHUP, &ignore, &mut old) };
        assert_eq!(r, 0, "SIGHUP can always be ignored");
        Self(old)
    }
}

impl Drop for IgnoreSighup {
    fn drop(&mut self) {
        // SAFETY: the structure comes from sigaction() itself.
        unsafe { libc::sigaction(libc::SIGHUP, &self.0, std::ptr::null_mut()) };
    }
}

/// Switches to a virtual terminal, or to the one kernel messages go to if `vt` is 0 or less.
pub fn chvt(mut vt: i32) -> Result {
    let fd = open_terminal(
        "/dev/tty0",
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
    )?;
    if vt <= 0 {
        let mut tiocl = [TIOCL_GETKMSGREDIRECT, 0];
        // SAFETY: the request reads and writes the first bytes of the array.
        unsafe { ioctl_ptr(fd.as_fd(), libc::TIOCLINUX as _, &mut tiocl)? };
        vt = if tiocl[0] <= 0 { 1 } else { tiocl[0] };
    }
    ioctl_arg(fd.as_fd(), VT_ACTIVATE, vt as c_ulong).map(drop)
}

/// A stream one can wait for, unless it is not backed by a descriptor.
pub trait TerminalInput: BufRead {
    fn descriptor(&self) -> Option<BorrowedFd<'_>>;
}

impl TerminalInput for StdinLock<'_> {
    fn descriptor(&self) -> Option<BorrowedFd<'_>> {
        Some(self.as_fd())
    }
}

impl<T: Read + AsFd> TerminalInput for BufReader<T> {
    fn descriptor(&self) -> Option<BorrowedFd<'_>> {
        Some(self.get_ref().as_fd())
    }
}

impl TerminalInput for &[u8] {
    fn descriptor(&self) -> Option<BorrowedFd<'_>> {
        None
    }
}

/// `None` at the end of the file.
fn fgetc(f: &mut impl BufRead) -> Result<Option<u8>> {
    let c = f.fill_buf().map_err(|e| errno_of(&e))?.first().copied();
    if c.is_some() {
        f.consume(1);
    }
    Ok(c)
}

/// `EIO` at the end of the file.
fn read_whole_line(f: &mut impl TerminalInput, limit: usize) -> Result<String> {
    let mut flags = ReadLineFlags::empty();
    flags.set(
        ReadLineFlags::IS_A_TTY,
        f.descriptor().is_some_and(isatty_safe),
    );
    let line = read_line_full(f, limit, flags)?.ok_or(Errno::EIO)?;
    Ok(String::from_utf8_lossy(&line).into_owned())
}

fn wait_for_input(fd: Option<BorrowedFd<'_>>, t: Usec) -> Result {
    match fd {
        Some(fd) if t != USEC_INFINITY => match fd_wait_for_event(fd, libc::POLLIN, t) {
            Ok(events) if events != 0 => Ok(()),
            _ => Err(Errno::ETIMEDOUT),
        },
        _ => Ok(()),
    }
}

/// Reads a key from a terminal, or a line with a single character from anything else. The boolean
/// tells whether the cursor is still on the same line.
pub fn read_one_char(f: &mut impl TerminalInput, t: Usec, echo: bool) -> Result<(u8, bool)> {
    if let Some(fd) = f.descriptor()
        && let Ok(old_termios) = tcgetattr(fd)
    {
        let mut new_termios = old_termios;
        new_termios.c_lflag &= !(libc::ICANON | if echo { 0 } else { libc::ECHO });
        new_termios.c_cc[libc::VMIN] = 1;
        new_termios.c_cc[libc::VTIME] = 0;

        if tcsetattr(fd, &new_termios).is_ok() {
            let r = wait_for_input(Some(fd), t).and_then(|()| fgetc(f));
            if let Some(fd) = f.descriptor() {
                let _ = tcsetattr(fd, &old_termios);
            }
            let c = r?.ok_or(Errno::EIO)?;
            return Ok((c, c != b'\n'));
        }
    }

    wait_for_input(f.descriptor(), t)?;

    // Longer than necessary, to swallow UTF-8 characters and key sequences.
    let line = read_whole_line(f, 16)?;
    match line.as_bytes() {
        [c] => Ok((*c, false)),
        _ => Err(Errno::EBADMSG),
    }
}

const DEFAULT_ASK_REFRESH_USEC: Usec = 2 * USEC_PER_SEC;

fn put(out: &mut impl Write, s: impl AsRef<[u8]>) {
    let _ = out.write_all(s.as_ref());
}

/// Asks until one of the characters in `replies` is given.
pub fn ask_char(replies: &str, text: &str) -> Result<u8> {
    loop {
        let mut out = crate::stdio::stdout();
        put(
            &mut out,
            format!("{}\r{text}{}", ansi_highlight(), ansi_normal()),
        );
        let _ = out.flush();

        let (c, need_nl) =
            match read_one_char(&mut std::io::stdin().lock(), DEFAULT_ASK_REFRESH_USEC, true) {
                Ok(r) => r,
                // Ask again, in case the question scrolled away.
                Err(Errno::ETIMEDOUT) => continue,
                Err(Errno::EBADMSG) => {
                    put(&mut out, "Bad input, please try again.\n");
                    continue;
                }
                Err(e) => {
                    put(&mut out, "\n");
                    return Err(e);
                }
            };
        if need_nl {
            put(&mut out, "\n");
        }
        if replies.as_bytes().contains(&c) {
            return Ok(c);
        }
        put(&mut out, "Read unexpected character, please try again.\n");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompletionResult {
    Already,
    Full,
    Partial,
    None,
}

/// The longest string all completions of `string` start with.
fn pick_completion<T: AsRef<str>>(string: &str, completions: &[T]) -> (CompletionResult, String) {
    let mut found: Option<&str> = None;
    let mut partial = false;
    for c in completions
        .iter()
        .map(AsRef::as_ref)
        .filter(|c| c.starts_with(string))
    {
        let Some(f) = found else {
            found = Some(c);
            continue;
        };
        if let Some(mut n) = str_common_prefix(f, c) {
            while !f.is_char_boundary(n) {
                n -= 1;
            }
            found = Some(&f[..n]);
            partial = true;
        }
    }
    let Some(found) = found else {
        return (CompletionResult::None, String::new());
    };
    let result = if partial {
        CompletionResult::Partial
    } else if found == string {
        CompletionResult::Already
    } else {
        CompletionResult::Full
    };
    (result, found.into())
}

fn clear_by_backspace(out: &mut crate::stdio::Stdout, n: usize) {
    put(out, "\x08 \x08".repeat(n));
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct GetCompletionsFlags: u32 {
        /// Only what may be preselected: leave out entries such as "list".
        const PRESELECT = 1 << 0;
    }
}

/// Given what was entered so far, returns what it could become.
pub type GetCompletionsCallback<'a> =
    &'a mut dyn FnMut(&str, GetCompletionsFlags) -> Result<Vec<String>>;

/// Asks for a line. If on a terminal, offers completions when Tab is pressed, and fails with
/// `ECANCELED` when Ctrl-D is.
pub fn ask_string_full(
    prefill: Option<&str>,
    mut get_completions: Option<GetCompletionsCallback<'_>>,
    text: &str,
) -> Result<String> {
    let mut string: Vec<u8> = if let Some(p) = prefill {
        p.into()
    } else if let Some(get) = &mut get_completions {
        pick_completion("", &get("", GetCompletionsFlags::PRESELECT)?)
            .1
            .into()
    } else {
        Vec::new()
    };

    let prompt = format!("{}{text}{}", ansi_highlight(), ansi_normal());
    let mut out = crate::stdio::stdout();
    let mut input = std::io::stdin().lock();
    put(&mut out, &prompt);
    put(&mut out, &string);
    let _ = out.flush();

    // Interactive only if both sides are the same thing, and a terminal.
    let old_termios = match same_fd(STDIN, STDOUT) {
        Ok(true) => tcgetattr(STDIN).ok(),
        _ => None,
    };
    let Some(old_termios) = old_termios else {
        return read_whole_line(&mut input, LONG_LINE_MAX);
    };

    let mut new_termios = old_termios;
    termios_disable_echo(&mut new_termios);
    let _reset = TermiosReset::new(STDIN, old_termios);
    tcsetattr(STDIN, &new_termios)?;

    let text_of = |s: &[u8]| String::from_utf8_lossy(s).into_owned();

    while let Ok(Some(c)) = fgetc(&mut input) {
        match c {
            0 => break,
            b'\n' | b'\r' => {
                put(&mut out, "\n");
                break;
            }
            b'\t' => {
                let current = text_of(&string);
                let completions = match &mut get_completions {
                    Some(get) => get(&current, GetCompletionsFlags::empty())?,
                    None => Vec::new(),
                };
                let (result, new_string) = pick_completion(&current, &completions);
                if matches!(result, CompletionResult::Partial | CompletionResult::Full) {
                    put(&mut out, &new_string[current.len()..]);
                    string = new_string.into();
                }
                if result == CompletionResult::None {
                    put(&mut out, "\x07");
                }
                // The latter shows the only choice, for those who hit Tab although it is complete.
                if matches!(
                    result,
                    CompletionResult::Partial | CompletionResult::Already
                ) {
                    put(&mut out, "\n");
                    let current = text_of(&string);
                    show_menu(
                        &strv_filter_prefix(&completions, &current),
                        None,
                        None,
                        0,
                        Some(&current),
                        false,
                    )?;
                    put(&mut out, &prompt);
                    put(&mut out, &string);
                }
            }
            8 | 127 => {
                if string.is_empty() {
                    put(&mut out, "\x07");
                } else {
                    let e = string.split_off(string.len() - utf8_last_length(&string));
                    clear_by_backspace(&mut out, utf8_console_width(&e).unwrap_or(0));
                }
            }
            // Ctrl-U
            21 => {
                clear_by_backspace(&mut out, utf8_console_width(&string).unwrap_or(0));
                string.clear();
            }
            // Ctrl-D
            4 => return Err(Errno::ECANCELED),
            c if char_is_cc(c) || string.len() >= LINE_MAX => put(&mut out, "\x07"),
            c => {
                string.push(c);
                put(&mut out, [c]);
            }
        }
        let _ = out.flush();
    }

    Ok(text_of(&string))
}

pub fn ask_string(text: &str) -> Result<String> {
    ask_string_full(None, None, text)
}

/// Waits for a key. False if it was "q".
pub fn any_key_to_proceed() -> bool {
    // With empty lines around it, since status messages may show up in between during boot.
    let mut out = crate::stdio::stdout();
    put(
        &mut out,
        format!(
            "\n{}-- Press any key to proceed --{}\n",
            ansi_highlight_magenta(),
            ansi_normal()
        ),
    );
    let _ = out.flush();
    let key = read_one_char(&mut std::io::stdin().lock(), USEC_INFINITY, false);
    put(&mut out, "\n");
    let _ = out.flush();
    !matches!(key, Ok((b'q', _)))
}

/// Lists the items in columns, numbered from 1 if asked for, with `grey_prefix` in grey where an item
/// starts with it. The default is 3 columns of the width that is needed and available.
pub fn show_menu<T: AsRef<str>>(
    x: &[T],
    n_columns: Option<usize>,
    column_width: Option<usize>,
    ellipsize_percentage: usize,
    grey_prefix: Option<&str>,
    with_numbers: bool,
) -> Result {
    let screen = (columns() as usize, lines() as usize);
    let mut out = crate::stdio::stdout();
    write_menu(
        &mut out,
        screen,
        x,
        n_columns,
        column_width,
        ellipsize_percentage,
        grey_prefix,
        with_numbers,
    )
}

#[expect(
    clippy::too_many_arguments,
    clippy::panic_in_result_fn,
    reason = "the parameters and the assertion are those of C's show_menu()"
)]
fn write_menu<T: AsRef<str>>(
    out: &mut impl Write,
    (screen_columns, screen_lines): (usize, usize),
    x: &[T],
    n_columns: Option<usize>,
    column_width: Option<usize>,
    ellipsize_percentage: usize,
    grey_prefix: Option<&str>,
    with_numbers: bool,
) -> Result {
    let mut n_columns = n_columns.unwrap_or(3);
    assert!(n_columns > 0, "a menu has at least one column");

    let column_width = column_width.unwrap_or_else(|| {
        let widest = x
            .iter()
            .map(|s| utf8_console_width(s.as_ref()).unwrap_or(usize::MAX))
            .max()
            .unwrap_or(0);
        let numbers = if with_numbers { 6 } else { 0 };
        let mut column_max = ((screen_columns - 1) / n_columns).saturating_sub(numbers);
        // A plain list if columns would get too narrow.
        if column_max < 10 && widest > 10 {
            n_columns = 1;
            column_max = (screen_columns - 1).saturating_sub(numbers);
        }
        widest.wrapping_add(1).clamp(10, column_max.max(10))
    });

    let per_column = x.len().div_ceil(n_columns);

    let mut break_lines = screen_lines;
    if break_lines > 2 {
        break_lines -= 1;
    }
    // Leaves room for a title on the first page.
    let mut break_modulo = break_lines;
    if break_modulo > 3 {
        break_modulo -= 3;
    }

    for i in 0..per_column {
        for p in (0..n_columns)
            .map(|j| j * per_column + i)
            .take_while(|p| *p < x.len())
        {
            let e = ellipsize(x[p].as_ref(), column_width, ellipsize_percentage)
                .ok_or(Errno::ENOMEM)?;
            if with_numbers {
                put(
                    out,
                    format!("{}{:4}){} ", ansi_grey(), p + 1, ansi_normal()),
                );
            }
            let e = e.as_bytes();
            let k = match grey_prefix {
                Some(prefix) if e.starts_with(prefix.as_bytes()) => {
                    let k = prefix.len().min(column_width);
                    put(out, ansi_grey());
                    put(out, &e[..k]);
                    put(out, ansi_normal());
                    k
                }
                _ => 0,
            };
            put(out, &e[k..]);
            put(out, " ".repeat(column_width.saturating_sub(e.len())));
        }
        put(out, "\n");

        if i % break_lines == break_modulo && !any_key_to_proceed() {
            return Ok(());
        }
    }
    Ok(())
}

/// Tries again for a second while the terminal is being closed, which the kernel reports as `EIO`.
fn retry_while_closing(mut open: impl FnMut() -> Result<OwnedFd>) -> Result<OwnedFd> {
    let mut attempts = 0;
    loop {
        match open() {
            Err(Errno::EIO) if attempts < 20 => attempts += 1,
            r => return r,
        }
        let _ = usleep_safe(50 * USEC_PER_MSEC);
    }
}

/// `ENOTTY` if it is something else.
pub fn open_terminal(name: &str, mode: OFlag) -> Result<OwnedFd> {
    let fd = retry_while_closing(|| open(name, mode, Mode::empty()))?;
    if !isatty_safe(fd.as_fd()) {
        return Err(Errno::ENOTTY);
    }
    Ok(fd)
}

bitflags::bitflags! {
    /// `TRY`, `FORCE` or `WAIT`, combined with any of the others.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct AcquireTerminalFlags: u32 {
        /// `EPERM` if the terminal is taken.
        const TRY = 0;
        /// Take it away from whoever has it. `EPERM` if the kernel does not let us.
        const FORCE = 1;
        /// Wait until it is free.
        const WAIT = 2;
        /// Return the terminal even if we cannot become its controlling process.
        const PERMISSIVE = 1 << 2;
        /// Let SIGTERM, which must be blocked, interrupt the wait.
        const WATCH_SIGTERM = 1 << 3;
    }
}

/// Opens a terminal and makes it the controlling one of the process.
///
/// # Panics
///
/// With both `FORCE` and `WAIT`, and with `WATCH_SIGTERM` if SIGTERM is not blocked.
#[expect(clippy::panic_in_result_fn, reason = "the assertions are C's")]
pub fn acquire_terminal(name: &str, flags: AcquireTerminalFlags, timeout: Usec) -> Result<OwnedFd> {
    let force = flags.contains(AcquireTerminalFlags::FORCE);
    let wait = flags.contains(AcquireTerminalFlags::WAIT);
    assert!(!(force && wait), "FORCE and WAIT exclude each other");

    // Watched before the first attempt, so that nothing gets lost. This tells when the device is
    // closed, not whether it loses its controlling process, which is good enough unless somebody
    // detaches from the terminal after closing it.
    let watch = if wait {
        let notify = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
        let wd = notify.add_watch(name, AddWatchFlags::IN_CLOSE)?;
        Some((notify, wd))
    } else {
        None
    };
    let ts = now(libc::CLOCK_MONOTONIC);

    let mut poll_ss = sigprocmask(libc::SIG_SETMASK, None)?;
    if flags.contains(AcquireTerminalFlags::WATCH_SIGTERM) {
        // SAFETY: the set was initialized by sigprocmask().
        let blocked = unsafe { libc::sigismember(&poll_ss, libc::SIGTERM) };
        assert_eq!(blocked, 1, "SIGTERM must be blocked");
        // SAFETY: as above.
        unsafe { libc::sigdelset(&mut poll_ss, libc::SIGTERM) };
    }

    loop {
        if let Some((notify, _)) = &watch {
            flush_fd(notify.as_fd())?;
        }

        // O_NOCTTY only so that TIOCSCTTY tells reliably whether we got it.
        let fd = open_terminal(name, OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)?;
        let r = {
            let _ignore = IgnoreSighup::new();
            ioctl_arg(fd.as_fd(), TIOCSCTTY, force.into())
        };
        match r {
            Ok(_) => return Ok(fd),
            // Also what we get if we own the terminal already.
            Err(Errno::EPERM) if flags.contains(AcquireTerminalFlags::PERMISSIVE) => return Ok(fd),
            Err(Errno::EPERM) => {}
            Err(e) => return Err(e),
        }
        let Some((notify, wd)) = &watch else {
            return Err(Errno::EPERM);
        };

        loop {
            let left = if timeout == USEC_INFINITY {
                USEC_INFINITY
            } else {
                let n = usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), ts);
                if n >= timeout {
                    return Err(Errno::ETIMEDOUT);
                }
                timeout - n
            };

            let mut pollfd = [libc::pollfd {
                fd: notify.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            if ppoll_usec_full(&mut pollfd, left, Some(&poll_ss))? == 0 {
                return Err(Errno::ETIMEDOUT);
            }

            let events = match notify.read_events() {
                Ok(events) => events,
                Err(e) if errno_is_transient(e) => continue,
                Err(e) => return Err(e),
            };
            for e in events {
                // Some events are lost, so simply check whether the terminal is free now.
                if e.mask.contains(AddWatchFlags::IN_Q_OVERFLOW) {
                    break;
                }
                if e.wd != *wd || !e.mask.intersects(AddWatchFlags::IN_CLOSE) {
                    return Err(Errno::EIO);
                }
            }
            break;
        }
        // The terminal is closed here, after the wait, because it is dead if the old session ended,
        // and closing it before the wait would end the wait.
    }
}

pub fn release_terminal() -> Result {
    let flags = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let fd = open("/dev/tty", flags, Mode::empty())?;
    let _ignore = IgnoreSighup::new();
    ioctl_arg(fd.as_fd(), TIOCNOTTY, 0).map(drop)
}

/// Starts a session with standard input as its controlling terminal. Standard input, because the
/// signals this is about, on Ctrl-C and hangup, are a form of input.
pub fn terminal_new_session() -> Result {
    if !isatty_safe(STDIN) {
        return Err(Errno::ENXIO);
    }
    let _ = nix::unistd::setsid();
    ioctl_arg(STDIN, TIOCSCTTY, 0).map(drop)
}

pub fn terminal_detach_session() {
    let _ = nix::unistd::setsid();
    let _ = release_terminal();
}

pub fn terminal_vhangup_fd(fd: BorrowedFd<'_>) -> Result {
    ioctl_arg(fd, TIOCVHANGUP, 0).map(drop)
}

pub fn terminal_vhangup(tty: &str) -> Result {
    let fd = open_terminal(tty, OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC)?;
    terminal_vhangup_fd(fd.as_fd())
}

/// Frees a virtual terminal. Clears it, scrollback included, if that is not possible, for example
/// because it is the active one.
pub fn vt_disallocate(tty_path: &str) -> Result {
    if let Ok(ttynr) = vtnr_from_tty(tty_path) {
        let fd = open_terminal(
            "/dev/tty0",
            OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        )?;
        match ioctl_arg(fd.as_fd(), VT_DISALLOCATE, ttynr.into()) {
            Ok(_) => return Ok(()),
            Err(Errno::EBUSY) => {}
            Err(e) => return Err(e),
        }
    }

    let fd = open_terminal(
        tty_path,
        OFlag::O_WRONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
    )?;
    loop_write_full(
        fd.as_fd(),
        concat!(
            "\x1b[r",  // clear scrolling region
            "\x1b[H",  // move home
            "\x1b[3J", // clear screen including scrollback
            "\x1bc",   // reset to initial state
        )
        .as_bytes(),
        CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC,
    )
}

fn vt_reset_keyboard(fd: BorrowedFd<'_>) -> Result {
    let utf8 = read_boolean_file("/sys/module/vt/parameters/default_utf8").unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to determine kernel VT UTF-8 mode, assuming enabled"
        );
        true
    });
    ioctl_arg(fd, KDSKBMODE, if utf8 { K_UNICODE } else { K_XLATE }).map(drop)
}

/// Sets what matters to software to sane defaults, and leaves alone what depends on the hardware,
/// and what somebody (Plymouth, say) has locked.
fn terminal_reset_ioctl(fd: BorrowedFd<'_>, switch_to_text: bool) -> Result {
    if let Err(e) = ioctl_arg(fd, TIOCNXCL, 0) {
        log_debug_errno!(e, "TIOCNXCL ioctl failed on TTY, ignoring");
    }
    if switch_to_text && let Err(e) = ioctl_arg(fd, KDSETMODE, KD_TEXT) {
        log_debug_errno!(
            e,
            "KDSETMODE ioctl for switching to text mode failed on TTY, ignoring"
        );
    }
    if let Err(e) = vt_reset_keyboard(fd) {
        log_debug_errno!(e, "Failed to reset VT keyboard, ignoring");
    }

    let r = tcgetattr(fd).map_err(|e| log_debug_errno!(e, "Failed to get terminal parameters")).and_then(|mut t| {
        #[rustfmt::skip]
        use libc::{
            BRKINT, CREAD, ECHO, ECHOCTL, ECHOE, ECHOK, ECHOKE, ICANON, ICRNL, IEXTEN, IGNBRK, IGNCR, IMAXBEL, INLCR,
            ISIG, ISTRIP, IUCLC, IUTF8, ONLCR, OPOST, VEOF, VEOL, VEOL2, VERASE, VINTR, VKILL, VLNEXT, VMIN, VQUIT,
            VREPRINT, VSTART, VSTOP, VSUSP, VTIME, VWERASE,
        };
        t.c_iflag &= !(IGNBRK | BRKINT | ISTRIP | INLCR | IGNCR | IUCLC);
        t.c_iflag |= ICRNL | IMAXBEL | IUTF8;
        t.c_oflag |= ONLCR | OPOST;
        t.c_cflag |= CREAD;
        t.c_lflag = ISIG | ICANON | IEXTEN | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE;
        for (i, c) in [
            (VINTR, 0o3),
            (VQUIT, 0o34),
            (VERASE, 0o177),
            (VKILL, 0o25),
            (VEOF, 0o4),
            (VSTART, 0o21),
            (VSTOP, 0o23),
            (VSUSP, 0o32),
            (VLNEXT, 0o26),
            (VWERASE, 0o27),
            (VREPRINT, 0o22),
            (VEOL, 0),
            (VEOL2, 0),
            (VTIME, 0),
            (VMIN, 1),
        ] {
            t.c_cc[i] = c;
        }
        tcsetattr(fd, &t).map_err(|e| log_debug_errno!(e, "Failed to set terminal parameters"))
    });

    tcflush(fd, libc::TCIOFLUSH);
    r
}

pub fn terminal_reset_ansi_seq(fd: BorrowedFd<'_>) -> Result {
    if getenv_terminal_is_dumb() {
        return Ok(());
    }
    terminal_reset_ansi_seq_unconditionally(fd)
}

fn terminal_reset_ansi_seq_unconditionally(fd: BorrowedFd<'_>) -> Result {
    let _nonblock = Nonblock::new(fd)?;
    loop_write_full(
        fd,
        concat!(
            "\x1b[!p",        // soft terminal reset
            "\x1b]104\x1b\\", // reset color palette
            "\x1b[0m",        // reset colors
            "\x1b[?7h",       // enable line wrapping
            "\x1b[1G",        // place cursor at beginning of current line
            "\x1b[0J",        // erase till end of screen
        )
        .as_bytes(),
        CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to reset terminal through ANSI sequences"))
}

pub fn reset_dev_console_fd(fd: BorrowedFd<'_>, switch_to_text: bool) {
    let _lock = lock_dev_console().inspect_err(|e| {
        log_debug_errno!(*e, "Failed to lock /dev/console, ignoring");
    });

    if let Err(e) = terminal_reset_ioctl(fd, switch_to_text) {
        log_warning_errno!(e, "Failed to reset /dev/console, ignoring");
    }

    match proc_cmdline_tty_size("/dev/console") {
        Err(e) => {
            log_warning_errno!(e, "Failed to get /dev/console size, ignoring");
        }
        Ok(Some((rows, cols))) => {
            if let Err(e) = terminal_set_size_fd(fd, None, rows, cols) {
                log_warning_errno!(
                    e,
                    "Failed to set configured terminal size on /dev/console, ignoring"
                );
            }
        }
        Ok(None) => {
            let _ = terminal_fix_size(fd, fd);
        }
    }

    if let Err(e) = terminal_reset_ansi_seq(fd) {
        log_warning_errno!(
            e,
            "Failed to reset /dev/console using ANSI sequences, ignoring"
        );
    }
}

/// The lock lasts as long as the descriptor.
pub fn lock_dev_console() -> Result<OwnedFd> {
    // Follows symlinks, since container managers may point /dev/console at a pty.
    let fd = open_terminal(
        "/dev/console",
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
    )?;
    crate::lock_util::lock_generic(fd.as_fd(), crate::lock_util::LockType::Bsd, libc::LOCK_EX)?;
    Ok(fd)
}

/// Makes /dev/console the controlling terminal and connects the standard streams to it, or to
/// /dev/null if there is no usable console, for example with `console=null`.
pub fn make_console_stdio(switch_to_text: bool) -> Result {
    match acquire_terminal(
        "/dev/console",
        AcquireTerminalFlags::FORCE | AcquireTerminalFlags::PERMISSIVE,
        USEC_INFINITY,
    ) {
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to acquire terminal, using /dev/null stdin/stdout/stderr instead"
            );
            make_null_stdio()
                .map_err(|e| log_error_errno!(e, "Failed to make /dev/null stdin/stdout/stderr"))?;
        }
        Ok(fd) => {
            reset_dev_console_fd(fd.as_fd(), switch_to_text);
            let fd = fd.into_raw_fd();
            // SAFETY: it is ours.
            unsafe { rearrange_stdio(fd, fd, fd) }
                .map_err(|e| log_error_errno!(e, "Failed to make terminal stdin/stdout/stderr"))?;
        }
    }
    reset_terminal_feature_caches();
    Ok(())
}

fn vtnr_from_tty_raw(tty: &str) -> Result<u32> {
    safe_atou(
        skip_dev_prefix(tty)
            .strip_prefix("tty")
            .ok_or(Errno::EINVAL)?,
    )
}

pub fn vtnr_from_tty(tty: &str) -> Result<u32> {
    let u = vtnr_from_tty_raw(tty)?;
    if !vtnr_is_valid(u) {
        return Err(Errno::ERANGE);
    }
    Ok(u)
}

/// Whether this is the name of a virtual terminal, even if one with a number out of range.
pub fn tty_is_vc(tty: &str) -> bool {
    vtnr_from_tty_raw(tty).is_ok()
}

pub fn tty_is_console(tty: &str) -> bool {
    skip_dev_prefix(tty) == "console"
}

/// Where /dev/console leads to: its target if it is a symlink, otherwise what sysfs says, provided
/// that /sys is ours and not that of a container manager, i.e. not read-only.
pub fn resolve_dev_console() -> Result<String> {
    let chased = chase("/dev/console", None, ChaseFlags::empty())?.path;
    if !path_equal(&chased, "/dev/console") {
        return Ok(chased);
    }
    if crate::stat_util::path_is_read_only_fs("/sys")? {
        return Err(Errno::ENOMEDIUM);
    }

    // With several consoles /dev/console is the last one.
    let active = read_one_line_file("/sys/class/tty/console/active")?;
    let mut tty = active.rsplit(' ').next().unwrap_or_default().to_owned();
    if tty == "tty0" {
        tty = read_one_line_file("/sys/class/tty/tty0/active")?;
    }
    if tty.is_empty() {
        return Err(Errno::ENXIO);
    }
    Ok(path_join(&["/dev", &tty]))
}

/// All consoles of the kernel, or just /dev/console if they are not known, which the boolean tells.
pub fn get_kernel_consoles() -> Result<(Vec<String>, bool)> {
    let fallback = || Ok((vec!["/dev/console".to_owned()], false));

    if crate::stat_util::path_is_read_only_fs("/sys").unwrap_or(false) {
        return fallback();
    }

    let line = read_one_line_file("/sys/class/tty/console/active")?;
    let mut l = Vec::new();
    let mut p = Some(line.as_str());
    while let Some(mut tty) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        if tty == "tty0" {
            tty = read_one_line_file("/sys/class/tty/tty0/active")?;
            if tty.is_empty() {
                log_debug!("No VT active, skipping /dev/tty0.");
                continue;
            }
        }
        let path = path_join(&["/dev", &tty]);
        if let Err(e) = nix::unistd::access(path.as_str(), nix::unistd::AccessFlags::F_OK) {
            log_debug_errno!(e, "Console device {path} is not accessible, skipping");
            continue;
        }
        l.push(path);
    }
    if l.is_empty() {
        log_debug!("No devices found for system console");
        return fallback();
    }
    Ok((l, true))
}

pub fn tty_is_vc_resolve(tty: &str) -> bool {
    if tty_is_console(tty) {
        return resolve_dev_console().is_ok_and(|tty| tty_is_vc(&tty));
    }
    tty_is_vc(tty)
}

fn get_winsize(fd: BorrowedFd<'_>) -> Result<libc::winsize> {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the request writes a winsize.
    unsafe { ioctl_ptr(fd, libc::TIOCGWINSZ as _, &mut ws)? };
    Ok(ws)
}

fn set_winsize(fd: BorrowedFd<'_>, mut ws: libc::winsize) -> Result {
    // SAFETY: the request reads a winsize.
    unsafe { ioctl_ptr(fd, libc::TIOCSWINSZ as _, &mut ws).map(drop) }
}

/// `ENODATA` if the terminal does not know its size.
pub fn fd_columns(fd: BorrowedFd<'_>) -> Result<u32> {
    match get_winsize(fd)?.ws_col {
        0 => Err(Errno::ENODATA),
        n => Ok(n.into()),
    }
}

/// `ENODATA` if the terminal does not know its size.
pub fn fd_lines(fd: BorrowedFd<'_>) -> Result<u32> {
    match get_winsize(fd)?.ws_row {
        0 => Err(Errno::ENODATA),
        n => Ok(n.into()),
    }
}

pub fn getenv_columns() -> Result<u32> {
    safe_atou_bounded(&getenv("COLUMNS").ok_or(Errno::ENXIO)?, 1, u16::MAX.into())
}

pub fn columns() -> u32 {
    match CACHED_COLUMNS.load(Ordering::Relaxed) {
        0 => {
            let c = getenv_columns()
                .or_else(|_| fd_columns(STDOUT))
                .unwrap_or(80);
            CACHED_COLUMNS.store(c, Ordering::Relaxed);
            c
        }
        c => c,
    }
}

pub fn lines() -> u32 {
    match CACHED_LINES.load(Ordering::Relaxed) {
        0 => {
            let l = getenv("LINES")
                .and_then(|e| safe_atoi(&e).ok())
                .and_then(|l| u16::try_from(l).ok())
                .filter(|l| *l > 0)
                .map(u32::from)
                .unwrap_or_else(|| fd_lines(STDOUT).unwrap_or(24));
            CACHED_LINES.store(l, Ordering::Relaxed);
            l
        }
        l => l,
    }
}

/// Fit to be a handler of SIGWINCH.
pub extern "C" fn columns_lines_cache_reset(_signum: c_int) {
    CACHED_COLUMNS.store(0, Ordering::Relaxed);
    CACHED_LINES.store(0, Ordering::Relaxed);
}

/// To be called when the environment or the standard streams change.
pub fn reset_terminal_feature_caches() {
    columns_lines_cache_reset(0);
    reset_ansi_feature_caches();
}

/// `u32::MAX` leaves a dimension as it is.
pub fn terminal_set_size_fd(
    fd: BorrowedFd<'_>,
    ident: Option<&str>,
    rows: u32,
    cols: u32,
) -> Result {
    let ident = ident.unwrap_or("TTY");
    if rows == u32::MAX && cols == u32::MAX {
        return Ok(());
    }

    let mut ws = get_winsize(fd).map_err(|e| {
        log_debug_errno!(
            e,
            "TIOCGWINSZ ioctl for getting {ident} size failed, not setting terminal size"
        )
    })?;
    let clamp = |n: u32, old: u16| {
        if n == u32::MAX {
            old
        } else {
            u16::try_from(n).unwrap_or(u16::MAX)
        }
    };
    let rows = clamp(rows, ws.ws_row);
    let cols = clamp(cols, ws.ws_col);
    if (rows, cols) == (ws.ws_row, ws.ws_col) {
        return Ok(());
    }
    ws.ws_row = rows;
    ws.ws_col = cols;
    set_winsize(fd, ws)
        .map_err(|e| log_debug_errno!(e, "TIOCSWINSZ ioctl for setting {ident} size failed"))
}

/// Rows and columns from `systemd.tty.rows.*` and `systemd.tty.columns.*`, `u32::MAX` for the one that
/// is not given. `None` if neither is.
pub fn proc_cmdline_tty_size(tty: &str) -> Result<Option<(u32, u32)>> {
    let tty = skip_dev_prefix(tty);
    if path_startswith(tty, "pts/").is_some() {
        return Err(Errno::EMEDIUMTYPE);
    }
    if !in_charset(tty, ALPHANUMERICAL) {
        log_debug!(
            "TTY name '{tty}' contains non-alphanumeric characters, not searching kernel cmdline for size."
        );
        return Err(Errno::EINVAL);
    }

    let rowskey = format!("systemd.tty.rows.{tty}");
    let colskey = format!("systemd.tty.columns.{tty}");
    let [rowsvalue, colsvalue] =
        proc_cmdline_get_key_many(ProcCmdlineFlags::empty(), &[&rowskey, &colskey]).map_err(
            |e| log_debug_errno!(e, "Failed to read TTY size of {tty} from kernel cmdline"),
        )?;
    let parse = |key: &str, value: Option<String>| match value {
        Some(v) => safe_atou(&v).map_err(|e| log_debug_errno!(e, "Failed to parse {key}={v}")),
        None => Ok(u32::MAX),
    };
    let rows = parse(&rowskey, rowsvalue)?;
    let cols = parse(&colskey, colsvalue)?;
    Ok((rows != u32::MAX || cols != u32::MAX).then_some((rows, cols)))
}

/// The terminal a descriptor refers to, without "/dev/".
pub fn getttyname_malloc(fd: BorrowedFd<'_>) -> Result<String> {
    let mut path = [0; libc::PATH_MAX as usize];
    // SAFETY: the buffer is as long as said. The function returns the error.
    match unsafe { libc::ttyname_r(fd.as_raw_fd(), path.as_mut_ptr(), path.len()) } {
        0 => {}
        libc::ERANGE => return Err(Errno::ENAMETOOLONG),
        r => return Err(Errno::from_raw(r)),
    }
    // SAFETY: the function terminated the string.
    let path = unsafe { CStr::from_ptr(path.as_ptr()) }
        .to_str()
        .map_err(|_e| Errno::EILSEQ)?;
    Ok(skip_dev_prefix(path).into())
}

/// Like `getttyname_malloc()`, but knows what /dev/tty stands for.
pub fn getttyname_harder(fd: BorrowedFd<'_>) -> Result<String> {
    let s = getttyname_malloc(fd)?;
    if s == "tty" {
        return get_ctty(0).map(|(_, name)| name);
    }
    Ok(s)
}

/// The controlling terminal of a process, 0 being our own. `ENXIO` if it has none.
pub fn get_ctty_devnr(pid: libc::pid_t) -> Result<libc::dev_t> {
    let line = read_one_line_file(&procfs_file(pid, "stat"))?;
    // The name of the process may contain anything.
    let (_, p) = line.rsplit_once(')').ok_or(Errno::EIO)?;
    let ttynr = p
        .split_whitespace()
        .nth(4)
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or(Errno::EIO)?;
    if ttynr == 0 {
        return Err(Errno::ENXIO);
    }
    Ok(ttynr as libc::dev_t)
}

/// Number and name, without "/dev/", of the controlling terminal of a process, 0 being our own.
pub fn get_ctty(pid: libc::pid_t) -> Result<(libc::dev_t, String)> {
    let devnr = get_ctty_devnr(pid)?;
    let path = match device_path_make_canonical(libc::S_IFCHR, devnr) {
        Ok(path) => path,
        Err(Errno::ENOENT) => {
            // Ptys are not listed in /dev/char/. Rather than hardcoding their major number, check
            // whether there is one with the matching minor number, which is what they are named after.
            let pty = format!("/dev/pts/{}", libc::minor(devnr));
            match nix::sys::stat::stat(pty.as_str()) {
                Ok(st) if st.st_mode & libc::S_IFMT == libc::S_IFCHR && st.st_rdev == devnr => pty,
                Ok(_) | Err(Errno::ENOENT) => device_path_make_major_minor(libc::S_IFCHR, devnr)?,
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let name = path_startswith(&path, "/dev/").ok_or(Errno::EINVAL)?;
    Ok((devnr, name.into()))
}

pub fn ptsname_malloc(fd: BorrowedFd<'_>) -> Result<String> {
    let mut c = [0; 128];
    // SAFETY: the buffer is as long as said. The function returns the error.
    let r = unsafe { libc::ptsname_r(fd.as_raw_fd(), c.as_mut_ptr(), c.len()) };
    if r != 0 {
        return Err(Errno::from_raw(r));
    }
    // SAFETY: the function terminated the string.
    let name = unsafe { CStr::from_ptr(c.as_ptr()) };
    Ok(name.to_str().map_err(|_e| Errno::EILSEQ)?.into())
}

/// Like `openpt_allocate()`, without the path of the peer, for the pty may be out of reach.
pub fn openpt_allocate_fd(flags: OFlag) -> Result<OwnedFd> {
    let flags = flags | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    // SAFETY: no pointers involved.
    let fd = Errno::result(unsafe { libc::posix_openpt(flags.bits()) })?;
    // SAFETY: the descriptor was just opened and belongs to nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: no pointers involved.
    Errno::result(unsafe { libc::unlockpt(fd.as_raw_fd()) })?;
    Ok(fd)
}

/// A new pty and the path of its peer.
pub fn openpt_allocate(flags: OFlag) -> Result<(OwnedFd, String)> {
    let fd = openpt_allocate_fd(flags)?;
    let p = ptsname_malloc(fd.as_fd())?;
    if path_startswith(&p, "/dev/pts/").is_none() {
        return Err(Errno::EINVAL);
    }
    Ok((fd, p))
}

/// Like `openpt_allocate()`, in the namespaces and root directory of another process, where the path
/// is valid.
pub fn openpt_allocate_in_namespace(pidref: &PidRef, flags: OFlag) -> Result<(OwnedFd, String)> {
    let which = NamespaceSelection::PIDNS
        | NamespaceSelection::MNTNS
        | NamespaceSelection::USERNS
        | NamespaceSelection::ROOT;
    let namespaces = pidref_namespace_open(pidref, which)
        .map_err(|e| log_debug_errno!(e, "Failed to open namespaces of PID {}", pidref.pid))?;
    let (ours, theirs) = nix::sys::socket::socketpair(
        nix::sys::socket::AddressFamily::Unix,
        nix::sys::socket::SockType::Datagram,
        None,
        nix::sys::socket::SockFlag::SOCK_CLOEXEC,
    )?;

    let fork_flags = ForkFlags::RESET_SIGNALS | ForkFlags::DEATHSIG_SIGKILL | ForkFlags::WAIT;
    if let ForkResult::Child(_) = namespace_fork(
        "(sd-openptns)",
        "(sd-openpt)",
        fork_flags,
        namespaces.borrow(),
    )? {
        let r = openpt_allocate_fd(flags).and_then(|fd| send_one_fd(theirs.as_fd(), fd.as_fd(), 0));
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe {
            libc::_exit(if r.is_ok() {
                libc::EXIT_SUCCESS
            } else {
                libc::EXIT_FAILURE
            })
        };
    }
    drop(theirs);
    let fd = receive_one_fd(ours.as_fd(), 0)?;

    let mut no: c_int = -1;
    // SAFETY: the request writes an integer.
    unsafe { ioctl_ptr(fd.as_fd(), libc::TIOCGPTN as _, &mut no)? };
    if no < 0 {
        return Err(Errno::EIO);
    }
    Ok((fd, format!("/dev/pts/{no}")))
}

/// Whether to pass this `$TERM` on: not empty, not "unknown" as is common in CI, and with the
/// characters terminal types consist of.
pub fn term_env_valid(term: Option<&str>) -> bool {
    term.is_some_and(|t| {
        !t.is_empty()
            && t != "unknown"
            && t.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'+' | b'.'))
    })
}

/// Whether to use color on /dev/console: what `$SYSTEMD_COLORS` says, else unless the `$TERM` of
/// PID 1 or that on the kernel command line is "dumb".
pub fn dev_console_colors_enabled() -> bool {
    if let Some(m) = parse_systemd_colors() {
        return m != crate::ansi_color::ColorMode::Off;
    }
    if getenv("NO_COLOR").is_some() {
        return false;
    }
    let term = getenv_for_pid(1, "TERM").ok().flatten().or_else(|| {
        proc_cmdline_get_key("TERM", ProcCmdlineFlags::empty())
            .ok()
            .flatten()
    });
    term.as_deref() != Some("dumb")
}

/// Puts a virtual terminal back into text mode with automatic switching, owned by root.
pub fn vt_restore(fd: BorrowedFd<'_>) -> Result {
    if !isatty_safe(fd) {
        log_debug!("Asked to restore the VT for an fd that does not refer to a terminal.");
        return Err(Errno::ENOTTY);
    }

    let mut ret = Ok(());
    if let Err(e) = ioctl_arg(fd, KDSETMODE, KD_TEXT) {
        ret = ret.and(Err(log_debug_errno!(
            e,
            "Failed to set VT to text mode, ignoring"
        )));
    }
    if let Err(e) = vt_reset_keyboard(fd) {
        ret = ret.and(Err(log_debug_errno!(
            e,
            "Failed to reset keyboard mode, ignoring"
        )));
    }
    let mut mode = VtMode {
        mode: VT_AUTO,
        waitv: 0,
        relsig: 0,
        acqsig: 0,
        frsig: 0,
    };
    // SAFETY: the request reads a vt_mode.
    if let Err(e) = unsafe { ioctl_ptr(fd, VT_SETMODE, &mut mode) } {
        ret = ret.and(Err(log_debug_errno!(
            e,
            "Failed to set VT_AUTO mode, ignoring"
        )));
    }
    if let Err(e) = crate::fs_util::fchmod_and_chown(fd, TTY_MODE, 0, libc::gid_t::MAX) {
        ret = ret.and(Err(log_debug_errno!(
            e,
            "Failed to chmod()/chown() VT, ignoring"
        )));
    }
    ret
}

/// Acknowledges the signal the kernel sends when another virtual terminal is to be activated, and
/// restores this one if asked to.
pub fn vt_release(fd: BorrowedFd<'_>, restore: bool) -> Result {
    if !isatty_safe(fd) {
        log_debug!("Asked to release the VT for an fd that does not refer to a terminal.");
        return Err(Errno::ENOTTY);
    }
    ioctl_arg(fd, VT_RELDISP, 1)?;
    if restore { vt_restore(fd) } else { Ok(()) }
}

/// Sequences for a log message, for the end of it, and for highlighting a part of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogColors {
    pub on: &'static str,
    pub off: &'static str,
    pub highlight: &'static str,
}

/// Empty strings for the priorities that are not colored.
pub fn get_log_colors(priority: i32) -> LogColors {
    let (on, highlight) = match priority {
        ..=LOG_ERR => (ansi_highlight_red(), ansi_highlight()),
        LOG_WARNING => (ansi_highlight_yellow(), ansi_highlight()),
        LOG_NOTICE => (ansi_highlight(), ansi_highlight_red()),
        LOG_DEBUG.. => (ansi_grey(), ansi_highlight_red()),
        _ => return LogColors::default(),
    };
    LogColors {
        on,
        off: ansi_normal(),
        highlight,
    }
}

pub fn terminal_set_cursor_position(fd: BorrowedFd<'_>, row: u32, column: u32) -> Result {
    loop_write(fd, format!("\x1b[{row};{column}H").as_bytes())
}

fn terminal_verify_same(input_fd: BorrowedFd<'_>, output_fd: BorrowedFd<'_>) -> Result {
    if input_fd.as_raw_fd() != output_fd.as_raw_fd() {
        let sti = nix::sys::stat::fstat(input_fd)?;
        crate::stat_util::stat_verify_char(&sti)?;
        let sto = nix::sys::stat::fstat(output_fd)?;
        crate::stat_util::stat_verify_char(&sto)?;
        if sti.st_rdev != sto.st_rdev {
            return Err(Errno::ENOLINK);
        }
    }
    // It is a character device, but not necessarily a terminal.
    if !isatty_safe(input_fd) {
        return Err(Errno::ENOTTY);
    }
    Ok(())
}

/// Opens the input a second time, non-blocking, so that read() does not hang if somebody else takes
/// away what poll() announced.
fn reopen_nonblock(input_fd: BorrowedFd<'_>) -> Result<OwnedFd> {
    fd_reopen(
        input_fd,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY,
    )
}

/// Reads the response to a sequence until `scan` finds the end of it. The first read is for
/// `shortest` bytes, the length of the shortest response, and the others for one each, so as to not
/// swallow what follows. `scan` gets the newly read bytes only.
fn read_response<T>(
    fd: BorrowedFd<'_>,
    shortest: usize,
    mut scan: impl FnMut(&[u8]) -> Result<Option<T>>,
) -> Result<T> {
    let end = usec_add(
        now(libc::CLOCK_MONOTONIC),
        CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC,
    );
    let mut buf = vec![0; shortest];
    loop {
        let n = now(libc::CLOCK_MONOTONIC);
        if n >= end || fd_wait_for_event(fd, libc::POLLIN, usec_sub_unsigned(end, n))? == 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        match nix::unistd::read(fd, &mut buf) {
            Ok(l) => {
                if let Some(result) = scan(&buf[..l])? {
                    return Ok(result);
                }
                if l > 0 {
                    buf.truncate(1);
                }
            }
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum CursorPositionState {
    Text,
    Escape,
    Row,
    Column,
}

/// Looks for "\x1b[<row>;<column>R" in the input.
struct CursorPositionScanner {
    state: CursorPositionState,
    row: u32,
    column: u32,
}

impl CursorPositionScanner {
    const SHORTEST: usize = "\x1b[1;1R".len();

    fn new() -> Self {
        Self {
            state: CursorPositionState::Text,
            row: 0,
            column: 0,
        }
    }

    fn scan(&mut self, buf: &[u8]) -> Option<(u32, u32)> {
        use CursorPositionState::*;

        let append =
            |n: u32, c: u8| undecchar(c).and_then(|d| n.checked_mul(10)?.checked_add(d.into()));
        for &c in buf {
            self.state = match self.state {
                Text if c == 0x1b => Escape,
                Escape if c == b'[' => Row,
                Row if c == b';' => {
                    if self.row > 0 {
                        Column
                    } else {
                        Text
                    }
                }
                Row => append(self.row, c).map_or(Text, |n| {
                    self.row = n;
                    Row
                }),
                Column if c == b'R' => {
                    if self.column > 0 {
                        return Some((self.row, self.column));
                    }
                    Text
                }
                Column => append(self.column, c).map_or(Text, |n| {
                    self.column = n;
                    Column
                }),
                _ => Text,
            };
            if matches!(self.state, Text | Escape) {
                self.row = 0;
                self.column = 0;
            }
        }
        None
    }
}

/// Row and column.
pub fn terminal_get_cursor_position(
    input_fd: BorrowedFd<'_>,
    output_fd: BorrowedFd<'_>,
) -> Result<(u32, u32)> {
    if getenv_terminal_is_dumb() {
        return Err(Errno::EOPNOTSUPP);
    }
    terminal_verify_same(input_fd, output_fd)
        .map_err(|e| log_debug_errno!(e, "Called with distinct input/output fds"))?;
    let _reset = TermiosReset::without_echo(input_fd)?;

    loop_write(output_fd, b"\x1b[6n")?;
    let nonblock_input_fd = reopen_nonblock(input_fd)?;
    let mut scanner = CursorPositionScanner::new();
    let (row, column) = read_response(
        nonblock_input_fd.as_fd(),
        CursorPositionScanner::SHORTEST,
        |b| Ok(scanner.scan(b)),
    )?;
    if row >= 32766 || column >= 32766 {
        return Err(Errno::ENODATA);
    }
    Ok((row, column))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TerminalResetFlags: u32 {
        const SWITCH_TO_TEXT = 1 << 0;
        const AVOID_ANSI_SEQ = 1 << 1;
        const FORCE_ANSI_SEQ = 1 << 2;
    }
}

/// Resets the terminal with ioctls, and with ANSI sequences unless it is a dumb one.
///
/// # Panics
///
/// With both `AVOID_ANSI_SEQ` and `FORCE_ANSI_SEQ`.
#[expect(clippy::panic_in_result_fn, reason = "the assertion is C's")]
pub fn terminal_reset_defensive(fd: BorrowedFd<'_>, flags: TerminalResetFlags) -> Result {
    assert!(
        !flags.contains(TerminalResetFlags::AVOID_ANSI_SEQ | TerminalResetFlags::FORCE_ANSI_SEQ),
        "AVOID_ANSI_SEQ and FORCE_ANSI_SEQ exclude each other"
    );
    if !isatty_safe(fd) {
        return Err(Errno::ENOTTY);
    }
    let mut r = terminal_reset_ioctl(fd, flags.contains(TerminalResetFlags::SWITCH_TO_TEXT));
    if !flags.contains(TerminalResetFlags::AVOID_ANSI_SEQ)
        && (flags.contains(TerminalResetFlags::FORCE_ANSI_SEQ) || !getenv_terminal_is_dumb())
    {
        r = r.and(terminal_reset_ansi_seq(fd));
    }
    r
}

pub fn terminal_reset_defensive_locked(fd: BorrowedFd<'_>, flags: TerminalResetFlags) -> Result {
    let _lock = lock_dev_console().inspect_err(|e| {
        log_debug_errno!(*e, "Failed to acquire lock for /dev/console, ignoring");
    });
    terminal_reset_defensive(fd, flags)
}

/// A color as written in the response, with 4 bits per digit.
#[derive(Clone, Copy, Default)]
struct HexColor {
    value: u32,
    bits: u32,
}

impl HexColor {
    fn append(self, c: u8) -> Option<Self> {
        let d = unhexchar(c)?;
        (self.bits < u32::BITS).then(|| Self {
            value: self.value << 4 | u32::from(d),
            bits: self.bits + 4,
        })
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "at most 32 bits, which f64 represents exactly"
    )]
    fn as_fraction(self) -> f64 {
        f64::from(self.value) / ((1u64 << self.bits) - 1) as f64
    }
}

#[derive(Clone, Copy, PartialEq)]
enum BackgroundColorState {
    Text,
    Escape,
    /// So many bytes of "11;rgb:" were seen.
    Prefix(usize),
    Color(usize),
    StringTerminator,
}

/// Looks for "\x1b]11;rgb:<red>/<green>/<blue>" and BEL or ST in the input.
struct BackgroundColorScanner {
    state: BackgroundColorState,
    colors: [HexColor; 3],
}

impl BackgroundColorScanner {
    const PREFIX: &'static [u8] = b"11;rgb:";
    const SHORTEST: usize = "\x1b]11;rgb:0/0/0\x1b\\".len();

    fn new() -> Self {
        Self {
            state: BackgroundColorState::Text,
            colors: Default::default(),
        }
    }

    fn scan(&mut self, buf: &[u8]) -> Option<(f64, f64, f64)> {
        use BackgroundColorState::*;

        for &c in buf {
            self.state = match self.state {
                Text if c == 0x1b => Escape,
                Escape if c == b']' => Prefix(0),
                Prefix(n) if c == Self::PREFIX[n] => {
                    if n + 1 == Self::PREFIX.len() {
                        Color(0)
                    } else {
                        Prefix(n + 1)
                    }
                }
                Color(i @ (0 | 1)) if c == b'/' => {
                    if self.colors[i].bits > 0 {
                        Color(i + 1)
                    } else {
                        Text
                    }
                }
                Color(2) if c == 0x07 => {
                    if self.colors[2].bits > 0 {
                        return Some(self.result());
                    }
                    Text
                }
                Color(2) if c == 0x1b => {
                    if self.colors[2].bits > 0 {
                        StringTerminator
                    } else {
                        Text
                    }
                }
                Color(i) => self.colors[i].append(c).map_or(Text, |color| {
                    self.colors[i] = color;
                    Color(i)
                }),
                StringTerminator if c == b'\\' => return Some(self.result()),
                StringTerminator if c == b']' => Escape,
                _ => Text,
            };
            if matches!(self.state, Text | Escape) {
                self.colors = Default::default();
            }
        }
        None
    }

    fn result(&self) -> (f64, f64, f64) {
        let [red, green, blue] = self.colors.map(HexColor::as_fraction);
        (red, green, blue)
    }
}

/// Red, green and blue, between 0 and 1, of the terminal on standard input and output.
pub fn get_default_background_color() -> Result<(f64, f64, f64)> {
    if !colors_enabled() {
        return Err(Errno::EOPNOTSUPP);
    }
    terminal_verify_same(STDIN, STDOUT)?;
    if getenv("TERM").as_deref() == Some("linux") {
        // The Linux console is black.
        return Ok((0.0, 0.0, 0.0));
    }

    let nonblock_input_fd = reopen_nonblock(STDIN)?;
    let _reset = TermiosReset::without_echo(nonblock_input_fd.as_fd())?;
    loop_write(STDOUT, b"\x1b]11;?\x1b\\")?;
    let mut scanner = BackgroundColorScanner::new();
    read_response(
        nonblock_input_fd.as_fd(),
        BackgroundColorScanner::SHORTEST,
        |b| Ok(scanner.scan(b)),
    )
}

/// Moves the cursor as far to the bottom right as the terminal allows and asks where it ended up. The
/// cursor is restored by the same write, so also if there is no answer.
fn terminal_query_size_by_dsr(
    nonblock_input_fd: BorrowedFd<'_>,
    output_fd: BorrowedFd<'_>,
) -> Result<(u32, u32)> {
    loop_write_full(
        output_fd,
        concat!(
            "\x1b7",             // save cursor position
            "\x1b[32766;32766H", // stays within the range of signed 16 bit
            "\x1b[6n",           // request cursor position
            "\x1b8",             // restore cursor position
        )
        .as_bytes(),
        CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC,
    )?;
    let mut scanner = CursorPositionScanner::new();
    let (row, column) = read_response(nonblock_input_fd, CursorPositionScanner::SHORTEST, |b| {
        Ok(scanner.scan(b))
    })?;
    // 4 is an arbitrary limit for what is unreasonably small.
    if !(4..32766).contains(&row) || !(4..32766).contains(&column) {
        return Err(Errno::ENODATA);
    }
    Ok((row, column))
}

/// The response to "report the size of the text area in characters". `EAGAIN` if it is not complete.
fn scan_text_area_size_response(buf: &[u8]) -> Result<(u32, u32)> {
    if buf.len() < "\x1b[8;1;1t".len() || !buf.ends_with(b"t") {
        return Err(Errno::EAGAIN);
    }
    let number = |s: &str| s.parse::<u16>().map(u32::from).map_err(|_e| Errno::EINVAL);
    let (rows, columns) = std::str::from_utf8(buf)
        .ok()
        .and_then(|s| {
            s.strip_prefix("\x1b[8;")?
                .strip_suffix('t')?
                .split_once(';')
        })
        .ok_or(Errno::EINVAL)?;
    Ok((number(rows)?, number(columns)?))
}

/// Reads until `scan`, which gets everything read so far, returns something else than `EAGAIN`, at
/// most `longest` bytes.
fn read_whole_response<T>(
    fd: BorrowedFd<'_>,
    shortest: usize,
    longest: usize,
    scan: impl Fn(&[u8]) -> Result<T>,
) -> Result<T> {
    let mut buf = Vec::with_capacity(longest);
    read_response(fd, shortest, |b| {
        buf.extend_from_slice(b);
        match scan(&buf) {
            // Some unrelated bytes must have got into the response.
            Err(Errno::EAGAIN) if buf.len() >= longest => Err(Errno::EOPNOTSUPP),
            Err(Errno::EAGAIN) => Ok(None),
            r => r.map(Some),
        }
    })
}

/// See <https://terminalguide.namepad.de/seq/csi_st-18/>.
fn terminal_query_size_by_csi18(
    nonblock_input_fd: BorrowedFd<'_>,
    output_fd: BorrowedFd<'_>,
) -> Result<(u32, u32)> {
    loop_write_full(output_fd, b"\x1b[18t", CONSOLE_ANSI_SEQUENCE_TIMEOUT_USEC)?;
    read_whole_response(
        nonblock_input_fd,
        "\x1b[8;1;1t".len(),
        "\x1b[8;32766;32766t".len(),
        scan_text_area_size_response,
    )
}

/// Asks the terminal for its rows and columns.
///
/// # Panics
///
/// If neither way of asking is permitted.
#[expect(clippy::panic_in_result_fn, reason = "the assertion is C's")]
pub fn terminal_get_size(
    input_fd: BorrowedFd<'_>,
    output_fd: BorrowedFd<'_>,
    try_dsr: bool,
    try_csi18: bool,
) -> Result<(u32, u32)> {
    assert!(
        try_dsr || try_csi18,
        "there has to be a way to ask the terminal"
    );

    if getenv_terminal_is_dumb() {
        return Err(Errno::EOPNOTSUPP);
    }
    terminal_verify_same(input_fd, output_fd)
        .map_err(|e| log_debug_errno!(e, "Called with distinct input/output fds"))?;
    let input = reopen_nonblock(input_fd)?;
    let input = input.as_fd();
    let _reset = TermiosReset::without_echo(input)?;
    // The terminal might not consume anything, for example a serial console with flow control.
    let _nonblock = Nonblock::new(output_fd)?;

    tcflush(input, libc::TCIFLUSH);
    let mut r = Err(Errno::EOPNOTSUPP);
    if try_csi18 {
        r = terminal_query_size_by_csi18(input, output_fd);
        if r.is_ok() {
            return r;
        }
        tcflush(input, libc::TCIFLUSH);
        if !matches!(r, Err(Errno::EOPNOTSUPP | Errno::EINVAL)) {
            return r;
        }
    }
    if try_dsr {
        r = terminal_query_size_by_dsr(input, output_fd);
        if r.is_err() {
            tcflush(input, libc::TCIFLUSH);
        }
    }
    r
}

/// Tells the kernel the size the terminal reports. True if it was wrong before.
pub fn terminal_fix_size(input_fd: BorrowedFd<'_>, output_fd: BorrowedFd<'_>) -> Result<bool> {
    // The kernel draws virtual consoles itself, so it cannot be wrong about them.
    match getttyname_harder(input_fd).map(|name| tty_is_vc_resolve(&name)) {
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to determine whether terminal is a virtual console, assuming it is not"
            );
        }
        Ok(true) => {
            log_debug!(
                "Not querying dimensions of a virtual console, kernel dimensions are authoritative."
            );
            return Ok(false);
        }
        Ok(false) => {}
    }

    let mut ws = get_winsize(output_fd)
        .map_err(|e| log_debug_errno!(e, "Failed to query terminal dimensions, ignoring"))?;
    let (rows, columns) = terminal_get_size(input_fd, output_fd, true, true).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to acquire terminal dimensions via ANSI sequences, not adjusting terminal dimensions"
        )
    })?;
    if (u32::from(ws.ws_row), u32::from(ws.ws_col)) == (rows, columns) {
        log_debug!(
            "Terminal dimensions reported via ANSI sequences match currently set terminal dimensions, not changing."
        );
        return Ok(false);
    }

    ws.ws_row = rows as u16;
    ws.ws_col = columns as u16;
    set_winsize(output_fd, ws)
        .map_err(|e| log_debug_errno!(e, "Failed to update terminal dimensions, ignoring"))?;
    log_debug!("Fixed terminal dimensions to {columns}x{rows} based on ANSI sequence information.");
    Ok(true)
}

const MAX_TERMINFO_LENGTH: usize = 64;
/// "name", in hexadecimal, is the capability that is asked for.
const DCS_TERMINFO_Q: &str = "\x1bP+q6E616D65\x1b\\";
const DCS_TERMINFO_INVALID: &str = "\x1bP0+r\x1b\\";
const DCS_TERMINFO_PREFIX: &str = "\x1bP1+r6E616D65=";

fn scan_terminfo_response(buf: &[u8]) -> Result<String> {
    if buf.len() < DCS_TERMINFO_INVALID.len() || !buf.ends_with(ANSI_ST.as_bytes()) {
        return Err(Errno::EAGAIN);
    }
    let hex = buf
        .strip_prefix(DCS_TERMINFO_PREFIX.as_bytes())
        .and_then(|b| b.strip_suffix(ANSI_ST.as_bytes()))
        .filter(|b| !b.is_empty())
        .ok_or(Errno::EINVAL)?;
    String::from_utf8(unhexmem(hex)?)
        .ok()
        .filter(|name| !name.contains('\0') && !string_has_cc(name, "") && filename_is_valid(name))
        .ok_or(Errno::EUCLEAN)
}

/// Asks the terminal for its type. The descriptor must be open for reading and writing, non-blocking.
pub fn terminal_get_terminfo_by_dcs(fd: BorrowedFd<'_>) -> Result<String> {
    let _reset = TermiosReset::without_echo(fd)?;
    loop_write(fd, DCS_TERMINFO_Q.as_bytes())?;
    read_whole_response(
        fd,
        DCS_TERMINFO_INVALID.len(),
        DCS_TERMINFO_PREFIX.len() + MAX_TERMINFO_LENGTH + ANSI_ST.len(),
        scan_terminfo_response,
    )
}

/// Whether there is an entry at the usual place.
pub fn have_terminfo_file(name: &str) -> Result<bool> {
    let first = name.chars().next().ok_or(Errno::EINVAL)?.to_string();
    let p = path_join(&["/usr/share/terminfo", &first, name]);
    match nix::unistd::access(p.as_str(), nix::unistd::AccessFlags::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// A `$TERM` for the terminal, by asking it. This does not work everywhere, so have a fallback.
pub fn query_term_for_tty(tty: &str) -> Result<String> {
    if tty_is_vc_resolve(tty) {
        return Ok("linux".into());
    }
    let tty_fd = open_terminal(
        tty,
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to open {tty} to query terminfo"))?;
    let dcs_term = terminal_get_terminfo_by_dcs(tty_fd.as_fd())
        .map_err(|e| log_debug_errno!(e, "Failed to query {tty} for terminfo"))?;
    let have = have_terminfo_file(&dcs_term)
        .map_err(|e| log_debug_errno!(e, "Failed to look for terminfo {dcs_term}"))?;
    if !have {
        log_info!("Terminfo {dcs_term} not found for {tty}.");
        return Err(Errno::ENODATA);
    }
    Ok(dcs_term)
}

/// Whether this is either side of a pty.
pub fn terminal_is_pty_fd(fd: BorrowedFd<'_>) -> Result<bool> {
    if !isatty_safe(fd) {
        return Ok(false);
    }
    if crate::stat_util::fd_is_fs_type(fd, libc::DEVPTS_SUPER_MAGIC as _)? {
        return Ok(true);
    }
    // There is a second ptmx device outside of devpts. This works on ptmx devices only.
    let mut v: c_int = 0;
    // SAFETY: the request writes an integer.
    match unsafe { ioctl_ptr(fd, libc::TIOCGPKT as _, &mut v) } {
        Ok(_) => Ok(true),
        Err(e) if errno_is_not_supported(e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Opens the other side of a pty, which may belong to another namespace.
pub fn pty_open_peer(fd: BorrowedFd<'_>, mode: OFlag) -> Result<OwnedFd> {
    retry_while_closing(|| {
        let peer = ioctl_arg(fd, TIOCGPTPEER, mode.bits() as c_ulong)?;
        // SAFETY: the descriptor was just opened and belongs to nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(peer) })
    })
}

#[cfg(test)]
#[path = "tests/terminal_util.rs"]
pub(crate) mod tests;
