//! `src/shared/ptyfwd.c`: connects our terminal with a pseudo terminal, until the user presses ^]
//! three times or the other side is gone. Tints the background of what is shown, and marks the title
//! of the window.
//!
//! The forwarder is part of the state `M` of the event loop, see [`HasPtyForward`].

use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::OnceLock;

use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ColorMode, colors_enabled, get_color_mode};
use sd_basic::env_util::getenv_bool;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::fd_util::{fd_dup_or_reopen_stdio_nonblock, fd_nonblock};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::hostname_setup::gethostname_strict;
use sd_basic::io_util::{loop_write, pipe_eof};
use sd_basic::stat_util::fd_inode_same;
use sd_basic::string_util::ellipsize;
use sd_basic::terminal_util::{
    ANSI_ERASE_TO_END_OF_LINE, ANSI_WINDOW_TITLE_POP, ANSI_WINDOW_TITLE_PUSH, columns, isatty_safe,
    lines, tcgetattr, tcsetattr, terminal_reset_ansi_seq,
};
use sd_basic::time::{USEC_PER_SEC, Usec, now, usec_add};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_event::{Enabled, EventLoop, Fired, Handler, HasEventLoop, SourceId};

use crate::ansi_color::{ANSI_OSC, ANSI_ST};
use crate::event_util::event_add_signal;
use crate::pretty_print::shall_tint_background;

const ANSI_SEQUENCE_LENGTH_MAX: usize = 192;
const ANSI_SEQUENCE_WINDOW_TITLE_MAX: usize = 128;
const LINE_MAX: usize = 2048;
const ESCAPE_USEC: Usec = USEC_PER_SEC;

/// Without SIGHUP, which the kernel sends as well once we close the pty because our terminal is gone.
pub const PTY_FORWARD_SIGNALS: [i32; 7] = [
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGCONT,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PtyForwardFlags: u32 {
        /// Only output to STDOUT, never try to read from STDIN.
        const READ_ONLY = 1 << 0;
        /// Continue reading after hangup?
        const IGNORE_VHANGUP = 1 << 1;
        /// Continue reading after hangup but only if we never read anything else?
        const IGNORE_INITIAL_VHANGUP = 1 << 2;
        /// Don't tint the background, or set window title.
        const DUMB_TERMINAL = 1 << 3;
        /// Don't process input for escape hotkeys.
        const TRANSPARENT = 1 << 4;
    }
}

/// The state that contains the loop and the forwarder.
pub trait HasPtyForward: HasEventLoop + 'static {
    fn pty_forward(&mut self) -> &mut Option<PtyForward>;

    /// The forwarder is done and gone. ECANCELED if the user asked for that.
    fn pty_forward_hangup(&mut self, r: Result) -> Result;

    /// The user pressed ^] twice and then a letter.
    fn pty_forward_hotkey(&mut self, _key: u8) -> Result {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnsiColorState {
    Text,
    Esc,
    CsiSequence,
    OscSequence,
    OscSequenceTerminating,
}

/// A standard stream, or a copy of it that is not blocking.
struct Stream {
    fd: RawFd,
    _owned: Option<OwnedFd>,
}

impl Stream {
    fn original(fd: RawFd) -> Self {
        Self { fd, _owned: None }
    }

    /// Prefers a copy, so that others who use the stream do not find it in non-blocking mode, not even
    /// after we were killed.
    fn new_nonblock(fd: RawFd, mode: OFlag, what: &str) -> Result<Self> {
        match fd_dup_or_reopen_stdio_nonblock(borrow(fd), mode) {
            Ok(copy) => Ok(Self {
                fd: copy.as_raw_fd(),
                _owned: Some(copy),
            }),
            Err(e) => {
                log_debug_errno!(e, "Failed to reopen {what}, using original fd");
                fd_nonblock(borrow(fd), true)?;
                Ok(Self::original(fd))
            }
        }
    }

    fn borrow(&self) -> BorrowedFd<'_> {
        borrow(self.fd)
    }
}

pub struct PtyForward {
    input: Option<Stream>,
    output: Stream,
    master: RawFd,
    flags: PtyForwardFlags,

    stdin_event_source: Option<SourceId>,
    stdout_event_source: Option<SourceId>,
    master_event_source: Option<SourceId>,
    sigwinch_event_source: Option<SourceId>,
    defer_event_source: Option<SourceId>,

    saved_stdin_attr: Option<libc::termios>,
    saved_stdout_attr: Option<libc::termios>,

    stdin_readable: bool,
    stdin_hangup: bool,
    stdout_writable: bool,
    stdout_hangup: bool,
    master_readable: bool,
    master_writable: bool,
    master_hangup: bool,
    read_from_master: bool,
    drain: bool,

    last_char: Option<u8>,
    last_char_safe: Option<u8>,

    in_buffer: Vec<u8>,
    out_buffer: Vec<u8>,
    /// Whether anything went through already.
    started: bool,
    /// The length of the output without an incomplete sequence at its end.
    out_buffer_write_len: usize,

    escape_timestamp: Usec,
    escape_counter: u32,

    background_color: Option<String>,
    ansi_color_state: AnsiColorState,
    csi_sequence: Vec<u8>,
    osc_sequence: Vec<u8>,

    title: Option<String>,
    /// What to put before a title that comes from the other side.
    title_prefix: Option<String>,
}

fn borrow<'a>(fd: RawFd) -> BorrowedFd<'a> {
    // SAFETY: only used for the standard streams, our copies of them, and the master, which its owner
    // keeps open for as long as there is a forwarder.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

enum RequestOperation {
    Nop,
    Exit,
    Hotkey(u8),
}

/// Whether the arguments of a CSI "m" sequence reset the background color.
fn is_csi_background_reset_sequence(seq: &[u8]) -> bool {
    enum Token {
        No,
        Start,
        /// So many numbers are part of the color.
        Color(u32),
    }
    let mut state = Token::No;
    let mut b = false;
    for token in seq.split(|c| *c == b';') {
        state = match state {
            Token::No => {
                match token {
                    b"" | b"0" | b"00" | b"49" => b = true,
                    b"40" | b"41" | b"42" | b"43" | b"44" | b"45" | b"46" | b"47" | b"48" => {
                        b = false
                    }
                    _ => {}
                }
                if matches!(token, b"38" | b"48" | b"58") {
                    Token::Start
                } else {
                    Token::No
                }
            }
            Token::Start => match token {
                b"5" | b"05" => Token::Color(1),
                b"2" | b"02" => Token::Color(3),
                _ => Token::No,
            },
            Token::Color(n) if n > 1 => Token::Color(n - 1),
            Token::Color(_) => Token::No,
        };
    }
    b
}

pub fn shall_set_terminal_title() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| match getenv_bool("SYSTEMD_ADJUST_TERMINAL_TITLE") {
        Ok(b) => b,
        Err(Errno::ENXIO) => true,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to parse $SYSTEMD_ADJUST_TERMINAL_TITLE, leaving terminal title setting enabled"
            );
            true
        }
    })
}

impl PtyForward {
    /// The master hears about ^] presses of the user, and we about hotkeys.
    fn look_for_escape(&mut self, buffer: &[u8]) -> RequestOperation {
        for c in buffer {
            match c {
                0x1D => {
                    let nw = now(libc::CLOCK_MONOTONIC);
                    if self.escape_counter == 0 || nw > usec_add(self.escape_timestamp, ESCAPE_USEC)
                    {
                        self.escape_timestamp = nw;
                        self.escape_counter = 1;
                    } else {
                        self.escape_counter += 1;
                        if self.escape_counter >= 3 {
                            return RequestOperation::Exit;
                        }
                    }
                }
                _ => {
                    let hotkey = c.is_ascii_lowercase()
                        && self.escape_counter == 2
                        && now(libc::CLOCK_MONOTONIC)
                            <= usec_add(self.escape_timestamp, ESCAPE_USEC);
                    self.escape_timestamp = 0;
                    self.escape_counter = 0;
                    if hotkey {
                        return RequestOperation::Hotkey(*c);
                    }
                }
            }
        }
        RequestOperation::Nop
    }

    fn drained(&self) -> bool {
        if !self.out_buffer.is_empty() || self.master_readable {
            return false;
        }
        for (request, name) in [(libc::FIONREAD, "TIOCINQ"), (libc::TIOCOUTQ, "TIOCOUTQ")] {
            let mut q: libc::c_int = 0;
            // SAFETY: both store a number.
            match Errno::result(unsafe { libc::ioctl(self.master, request, &raw mut q) }) {
                Err(e) => {
                    log_debug_errno!(e, "{name} failed on master");
                }
                Ok(_) if q > 0 => return false,
                Ok(_) => {}
            }
        }
        true
    }

    fn insert(&mut self, offset: usize, s: &[u8]) -> usize {
        self.out_buffer.splice(offset..offset, s.iter().copied());
        s.len()
    }

    /// The color to tint with, if we do that.
    fn tint(&self) -> Option<&str> {
        let color = self.background_color.as_deref()?;
        (!self.flags.contains(PtyForwardFlags::DUMB_TERMINAL) && shall_tint_background())
            .then_some(color)
    }

    fn insert_background_color(&mut self, offset: usize) -> usize {
        let Some(s) = self.tint().map(|c| format!("\x1B[{c}m")) else {
            return 0;
        };
        self.insert(offset, s.as_bytes())
    }

    fn insert_background_fix(&mut self, offset: usize) -> usize {
        let Some(s) = self.tint().map(|c| format!(";{c}")) else {
            return 0;
        };
        if !is_csi_background_reset_sequence(&self.csi_sequence) {
            return 0;
        }
        self.insert(offset, s.as_bytes())
    }

    fn insert_window_title_fix(&mut self, offset: usize) -> usize {
        if self.flags.contains(PtyForwardFlags::DUMB_TERMINAL) {
            return 0;
        }
        let (Some(prefix), Some(t)) = (&self.title_prefix, self.osc_sequence.strip_prefix(b"0;"))
        else {
            return 0;
        };
        let joined = [
            ANSI_OSC.as_bytes(),
            b"0;",
            prefix.as_bytes(),
            t,
            ANSI_ST.as_bytes(),
        ]
        .concat();
        self.insert(offset, &joined)
    }

    /// Looks at what was added at `offset`, and patches in our color and title.
    fn ansi_process(&mut self, offset: usize) {
        let mut i = offset;
        while i < self.out_buffer.len() {
            let c = self.out_buffer[i];
            match self.ansi_color_state {
                AnsiColorState::Text => match c {
                    b'\n' | b'\r' => {
                        i += self.insert_background_color(i + 1);
                        self.last_char_safe = Some(c);
                    }
                    0x1B => self.ansi_color_state = AnsiColorState::Esc,
                    _ if !c.is_ascii_control() => self.last_char_safe = Some(c),
                    _ => {}
                },
                AnsiColorState::Esc => {
                    self.ansi_color_state = match c {
                        b'[' => AnsiColorState::CsiSequence,
                        b']' => AnsiColorState::OscSequence,
                        _ => {
                            // "Full reset"
                            if c == b'c' {
                                i += self.insert_background_color(i + 1);
                            }
                            AnsiColorState::Text
                        }
                    };
                }
                AnsiColorState::CsiSequence => {
                    if (0x20..=0x3F).contains(&c) {
                        // Refuse sequences of unbounded length.
                        if self.csi_sequence.len() >= ANSI_SEQUENCE_LENGTH_MAX {
                            self.csi_sequence.clear();
                            self.ansi_color_state = AnsiColorState::Text;
                        } else {
                            self.csi_sequence.push(c);
                        }
                    } else {
                        if c == b'p' && self.csi_sequence == b"!" {
                            // "Soft reset"
                            i += self.insert_background_color(i + 1);
                        } else if c == b'm' {
                            i += self.insert_background_fix(i);
                        }
                        self.csi_sequence.clear();
                        self.ansi_color_state = AnsiColorState::Text;
                    }
                }
                AnsiColorState::OscSequence => match c {
                    b' '.. => {
                        if self.osc_sequence.len() >= ANSI_SEQUENCE_LENGTH_MAX {
                            self.osc_sequence.clear();
                            self.ansi_color_state = AnsiColorState::Text;
                        } else {
                            self.osc_sequence.push(c);
                        }
                    }
                    // The third way to end the sequence, 0x9c, is also part of UTF-8 characters.
                    0x1B => self.ansi_color_state = AnsiColorState::OscSequenceTerminating,
                    _ => {
                        if c == 0x07 {
                            i += self.insert_window_title_fix(i + 1);
                        }
                        self.osc_sequence.clear();
                        self.ansi_color_state = AnsiColorState::Text;
                    }
                },
                AnsiColorState::OscSequenceTerminating => {
                    if c == 0x5c {
                        i += self.insert_window_title_fix(i + 1);
                    }
                    self.osc_sequence.clear();
                    self.ansi_color_state = AnsiColorState::Text;
                }
            }
            if self.ansi_color_state == AnsiColorState::Text {
                self.out_buffer_write_len = i + 1;
            }
            i += 1;
        }
    }

    fn start(&mut self) {
        if std::mem::replace(&mut self.started, true)
            || self.flags.contains(PtyForwardFlags::DUMB_TERMINAL)
        {
            return;
        }
        if let Some(color) = self.tint() {
            self.out_buffer = format!("\x1B[{color}m{ANSI_ERASE_TO_END_OF_LINE}").into_bytes();
        }
        if let Some(title) = &self.title {
            self.out_buffer.extend_from_slice(
                format!("{ANSI_WINDOW_TITLE_PUSH}{ANSI_OSC}2;{title}{ANSI_ST}").as_bytes(),
            );
        }
        self.out_buffer_write_len = self.out_buffer.len();
    }

    pub fn vhangup_honored(&self) -> bool {
        !self.flags.contains(PtyForwardFlags::IGNORE_VHANGUP)
            && (!self.flags.contains(PtyForwardFlags::IGNORE_INITIAL_VHANGUP)
                || self.read_from_master)
    }

    /// Restores the terminal. The event sources have to be gone.
    fn disconnect(&mut self) {
        let output = borrow(self.output.fd);
        if let Some(t) = &self.saved_stdout_attr.take() {
            let _ = tcsetattr(output, t);
        }
        if self.last_char.is_some_and(|c| c != b'\n') {
            let s = if isatty_safe(output) && self.last_char != Some(b'\r') {
                "\r\n"
            } else {
                "\n"
            };
            let _ = loop_write(output, s);
        }
        if colors_enabled() {
            if self.title.is_some() {
                let _ = loop_write(output, ANSI_WINDOW_TITLE_POP);
            }
            let _ = terminal_reset_ansi_seq(output);
        }
        let _ = fd_nonblock(output, false);

        if let Some(input) = &self.input {
            if let Some(t) = &self.saved_stdin_attr.take() {
                let _ = tcsetattr(input.borrow(), t);
            }
            let _ = fd_nonblock(input.borrow(), false);
        }
    }

    pub fn set_background_color(&mut self, color: Option<&str>) {
        self.background_color = color.map(Into::into);
    }

    /// The title to show by default. EBUSY once we started.
    pub fn set_title(&mut self, title: Option<&str>) -> Result {
        if self.started {
            return Err(Errno::EBUSY);
        }
        // Some terminals do not like overly long sequences.
        self.title = title.map(|t| {
            ellipsize(t, ANSI_SEQUENCE_WINDOW_TITLE_MAX, 66).unwrap_or_else(|| t.to_string())
        });
        Ok(())
    }

    pub fn set_title_prefix(&mut self, prefix: Option<&str>) {
        self.title_prefix = prefix.map(Into::into);
    }

    /// Something like "● COMMAND on HOST". Our own host name is the default.
    pub fn set_window_title(
        &mut self,
        circle: Option<Glyph>,
        hostname: Option<&str>,
        msg: &[String],
    ) -> Result {
        if !shall_set_terminal_title() {
            return Ok(());
        }
        let hostname = hostname
            .map(Into::into)
            .or_else(|| gethostname_strict().ok());
        let dot = circle
            .filter(|_| emoji_enabled())
            .map(|c| format!("{} ", glyph(c)));
        let on = hostname.map(|h| format!(" on {h}")).unwrap_or_default();
        self.set_title(Some(&format!(
            "{}{}{on}",
            dot.as_deref().unwrap_or(""),
            msg.join(" ")
        )))?;
        if dot.is_some() {
            self.set_title_prefix(dot.as_deref());
        }
        Ok(())
    }
}

impl Drop for PtyForward {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn remove_sources<M>(f: &mut PtyForward, event: &mut EventLoop<M>) {
    for source in [
        &mut f.stdin_event_source,
        &mut f.stdout_event_source,
        &mut f.master_event_source,
        &mut f.sigwinch_event_source,
        &mut f.defer_event_source,
    ] {
        event.drop_source(source);
    }
}

pub fn pty_forward_free<M: HasPtyForward>(m: &mut M) {
    if let Some(mut f) = m.pty_forward().take() {
        remove_sources(&mut f, m.event_loop());
    }
}

fn pty_forward_done<M: HasPtyForward>(m: &mut M, r: Result) -> Result {
    pty_forward_free(m);
    m.pty_forward_hangup(r)
}

/// Moving data, one side at a time. Those that return a boolean tell whether they did anything.
impl PtyForward {
    fn read_stdin(&mut self) -> Result<RequestOperation> {
        let Some(input) = &self.input else {
            return Ok(RequestOperation::Nop);
        };
        let mut buffer = [0u8; LINE_MAX];
        let room = LINE_MAX - self.in_buffer.len();
        match nix::unistd::read(input.borrow(), &mut buffer[..room]) {
            Err(Errno::EAGAIN) => self.stdin_readable = false,
            Err(e) if e != Errno::EIO && !errno_is_disconnect(e) => {
                return Err(log_error_errno!(e, "Failed to read from pty input fd"));
            }
            Err(_) | Ok(0) => (self.stdin_readable, self.stdin_hangup) = (false, true),
            Ok(k) => {
                self.in_buffer.extend_from_slice(&buffer[..k]);
                if !self.flags.contains(PtyForwardFlags::TRANSPARENT) {
                    return Ok(self.look_for_escape(&buffer[..k]));
                }
            }
        }
        Ok(RequestOperation::Nop)
    }

    fn master_gone(&mut self) {
        (
            self.master_readable,
            self.master_writable,
            self.master_hangup,
        ) = (false, false, true);
    }

    fn write_master(&mut self) -> Result<bool> {
        if !self.master_writable || self.in_buffer.is_empty() {
            return Ok(false);
        }
        match nix::unistd::write(borrow(self.master), &self.in_buffer) {
            Ok(k) => drop(self.in_buffer.drain(..k)),
            Err(Errno::EAGAIN | Errno::EIO) => self.master_writable = false,
            Err(Errno::EPIPE | Errno::ECONNRESET) => self.master_gone(),
            Err(e) => return Err(log_error_errno!(e, "write()")),
        }
        Ok(true)
    }

    fn read_master(&mut self) -> Result<bool> {
        if !self.master_readable || self.out_buffer.len() >= LINE_MAX {
            return Ok(false);
        }
        let mut buffer = [0u8; LINE_MAX];
        let room = LINE_MAX - self.out_buffer.len();
        match nix::unistd::read(borrow(self.master), &mut buffer[..room]) {
            Ok(k) => {
                self.read_from_master = true;
                let offset = self.out_buffer.len();
                self.out_buffer.extend_from_slice(&buffer[..k]);
                self.ansi_process(offset);
            }
            Err(Errno::EAGAIN) => self.master_readable = false,
            // Also the result of vhangup(), or if nobody has the other side open at the moment.
            Err(Errno::EIO) if !self.vhangup_honored() => self.master_readable = false,
            Err(Errno::EPIPE | Errno::ECONNRESET | Errno::EIO) => self.master_gone(),
            Err(e) => return Err(log_error_errno!(e, "Failed to read from pty master fd")),
        }
        Ok(true)
    }

    fn write_stdout(&mut self) -> Result<bool> {
        if !self.stdout_writable || self.out_buffer_write_len == 0 {
            return Ok(false);
        }
        match nix::unistd::write(
            self.output.borrow(),
            &self.out_buffer[..self.out_buffer_write_len],
        ) {
            Ok(k) => {
                if k > 0 && self.last_char_safe.is_some() {
                    let all = k == self.out_buffer_write_len;
                    self.last_char = if all {
                        self.last_char_safe
                    } else {
                        Some(self.out_buffer[k - 1])
                    };
                }
                self.out_buffer.drain(..k);
                self.out_buffer_write_len -= k;
            }
            Err(Errno::EAGAIN) => self.stdout_writable = false,
            Err(e) if e == Errno::EIO || errno_is_disconnect(e) => {
                (self.stdout_writable, self.stdout_hangup) = (false, true);
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to write to pty output fd")),
        }
        Ok(true)
    }
}

fn do_shovel<M: HasPtyForward>(m: &mut M) -> Result {
    loop {
        let Some(f) = m.pty_forward() else {
            return Ok(());
        };
        f.start();

        let mut did_something = false;
        if f.stdin_readable && f.in_buffer.len() < LINE_MAX {
            match f.read_stdin()? {
                RequestOperation::Nop => {}
                RequestOperation::Exit => return Err(Errno::ECANCELED),
                RequestOperation::Hotkey(key) => m.pty_forward_hotkey(key)?,
            }
            did_something = true;
        }

        let Some(f) = m.pty_forward() else {
            return Ok(());
        };
        did_something |= f.write_master()?;
        did_something |= f.read_master()?;
        did_something |= f.write_stdout()?;

        let mut gone = [
            f.stdin_hangup
                .then(|| f.stdin_event_source.take())
                .flatten(),
            f.stdout_hangup
                .then(|| f.stdout_event_source.take())
                .flatten(),
            f.master_hangup
                .then(|| f.master_event_source.take())
                .flatten(),
        ];
        for source in &mut gone {
            m.event_loop().drop_source(source);
        }
        if !did_something {
            return Ok(());
        }
    }
}

fn shovel<M: HasPtyForward>(m: &mut M) -> Result {
    if let Err(e) = do_shovel(m) {
        return pty_forward_done(m, Err(e));
    }
    let Some(f) = m.pty_forward() else {
        return Ok(());
    };

    let hangup = f.stdin_hangup || f.stdout_hangup || f.master_hangup;
    let nothing_left = (f.out_buffer_write_len == 0 || f.stdout_hangup)
        && (f.in_buffer.is_empty() || f.master_hangup);
    if (hangup && nothing_left) || (f.drain && f.drained()) {
        return pty_forward_done(m, Ok(()));
    }
    Ok(())
}

fn shovel_force<M: HasPtyForward>(m: &mut M) -> Result {
    let Some(f) = m.pty_forward() else {
        return Ok(());
    };
    if !f.master_hangup {
        (f.master_readable, f.master_writable) = (true, true);
    }
    if !f.stdin_hangup && f.input.is_some() {
        f.stdin_readable = true;
    }
    if !f.stdout_hangup {
        f.stdout_writable = true;
    }
    shovel(m)
}

/// To be called from [`crate::event_util::HasExit::on_exit`]: writes whatever is still buffered.
pub fn pty_forward_on_exit<M: HasPtyForward>(m: &mut M) {
    if let Some(f) = m.pty_forward() {
        f.drain = true;
        let _ = shovel_force(m);
    }
}

fn pty_forward_add_defer<M: HasPtyForward>(m: &mut M) -> Result {
    let source = m.pty_forward().as_ref().and_then(|f| f.defer_event_source);
    if let Some(source) = source {
        return m.event_loop().set_enabled(source, Enabled::OneShot);
    }
    let source = m
        .event_loop()
        .add_defer(Rc::new(|m: &mut M, _, _| shovel_force(m)))?;
    if let Some(f) = m.pty_forward() {
        f.defer_event_source = Some(source);
    }
    Ok(())
}

/// From now on a vhangup() of the other side is its end.
pub fn pty_forward_honor_vhangup<M: HasPtyForward>(m: &mut M) -> Result {
    let ignore = PtyForwardFlags::IGNORE_VHANGUP | PtyForwardFlags::IGNORE_INITIAL_VHANGUP;
    let Some(f) = m.pty_forward() else {
        return Ok(());
    };
    if !f.flags.intersects(ignore) {
        return Ok(());
    }
    f.flags -= ignore;
    if f.master_hangup {
        return Ok(());
    }
    // There might be one already.
    pty_forward_add_defer(m)
}

/// Calls the hangup handler as soon as there is nothing left to forward.
pub fn pty_forward_drain<M: HasPtyForward>(m: &mut M) -> Result {
    let Some(f) = m.pty_forward() else {
        return Ok(());
    };
    f.drain = true;
    pty_forward_add_defer(m)
}

pub fn pty_forward_set_priority<M: HasPtyForward>(m: &mut M, priority: i64) -> Result {
    let Some(f) = m.pty_forward() else {
        return Ok(());
    };
    let sources = [
        f.stdin_event_source,
        f.stdout_event_source,
        f.master_event_source,
        f.sigwinch_event_source,
    ];
    sources
        .into_iter()
        .flatten()
        .try_for_each(|s| m.event_loop().set_priority(s, priority))
}

fn winsize(fd: RawFd) -> Result<libc::winsize> {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the kernel fills in the structure.
    Errno::result(unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut ws) })?;
    Ok(ws)
}

fn set_winsize(fd: RawFd, ws: &libc::winsize) -> Result {
    // SAFETY: the kernel only reads the structure.
    Errno::result(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &raw const *ws) }).map(drop)
}

/// A fixed size, `None` leaves a dimension as it is. Our own terminal is not looked at any more.
pub fn pty_forward_set_width_height<M: HasPtyForward>(
    m: &mut M,
    width: Option<u32>,
    height: Option<u32>,
) -> Result {
    if width.is_none() && height.is_none() {
        return Ok(());
    }
    let check = |v: Option<u32>| {
        v.map(|v| {
            u16::try_from(v)
                .ok()
                .filter(|v| *v > 0)
                .ok_or(Errno::ERANGE)
        })
        .transpose()
    };
    let (width, height) = (check(width)?, check(height)?);
    let Some(f) = m.pty_forward() else {
        return Ok(());
    };
    let mut ws = match (width, height) {
        (Some(_), Some(_)) => libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
        _ => winsize(f.master)?,
    };
    ws.ws_col = width.unwrap_or(ws.ws_col);
    ws.ws_row = height.unwrap_or(ws.ws_row);
    set_winsize(f.master, &ws)?;

    let mut source = f.sigwinch_event_source.take();
    m.event_loop().drop_source(&mut source);
    Ok(())
}

fn on_sigwinch_event<M: HasPtyForward>(m: &mut M, _: &libc::signalfd_siginfo) -> Result {
    if let Some(f) = m.pty_forward()
        && let Ok(ws) = winsize(f.output.fd)
    {
        let _ = set_winsize(f.master, &ws);
    }
    Ok(())
}

/// Whether there is no use in reading from it: it is closed, for writing only, or at its end.
fn stdin_is_useless() -> Result<bool> {
    let stdin = borrow(libc::STDIN_FILENO);
    // SAFETY: a system call without pointers.
    match Errno::result(unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL) }) {
        Err(Errno::EBADF) => Ok(true),
        Err(e) => Err(log_debug_errno!(e, "Failed to query stdin flags")),
        Ok(f) if f & (libc::O_ACCMODE | libc::O_PATH) == libc::O_WRONLY => Ok(true),
        Ok(_) => Ok(pipe_eof(stdin).unwrap_or_else(|e| {
            log_debug_errno!(e, "Failed to check whether stdin is at EOF, ignoring");
            false
        })),
    }
}

/// Raw mode for our side of the terminal.
fn setup_terminal(f: &mut PtyForward) -> Result {
    let Some(input) = &f.input else { return Ok(()) };
    let output = f.output.borrow();
    let same = fd_inode_same(input.borrow(), output)?;

    let raw = |t: &libc::termios| {
        let mut raw = *t;
        // SAFETY: only changes the structure.
        unsafe { libc::cfmakeraw(&raw mut raw) };
        raw
    };
    if let Ok(saved) = tcgetattr(input.borrow()) {
        let mut attr = raw(&saved);
        if !same {
            attr.c_oflag = saved.c_oflag;
        }
        let _ = tcsetattr(input.borrow(), &attr);
        f.saved_stdin_attr = Some(saved);
    }
    if !same && let Ok(saved) = tcgetattr(output) {
        let mut attr = raw(&saved);
        attr.c_iflag = saved.c_iflag;
        attr.c_lflag = saved.c_lflag;
        let _ = tcsetattr(output, &attr);
        f.saved_stdout_attr = Some(saved);
    }
    Ok(())
}

fn on_io<M: HasPtyForward>(
    update: fn(&mut PtyForward, readable: bool, writable: bool),
) -> Handler<M> {
    Rc::new(move |m, _, fired| {
        let Fired::Io { revents, .. } = fired else {
            return Ok(());
        };
        if let Some(f) = m.pty_forward() {
            let hup = libc::EPOLLHUP as u32;
            let has = |flags: libc::c_int| revents & (flags as u32 | hup) != 0;
            update(f, has(libc::EPOLLIN), has(libc::EPOLLOUT));
        }
        shovel(m)
    })
}

/// Starts forwarding between the standard streams and `master`, which has to stay open until the
/// forwarder is gone.
pub fn pty_forward_new<M: HasPtyForward>(
    m: &mut M,
    master: RawFd,
    mut flags: PtyForwardFlags,
) -> Result {
    if !flags.contains(PtyForwardFlags::READ_ONLY) && stdin_is_useless()? {
        flags |= PtyForwardFlags::READ_ONLY;
    }

    let (input, output) = if flags.contains(PtyForwardFlags::READ_ONLY) {
        (None, Stream::original(libc::STDOUT_FILENO))
    } else {
        let input = Stream::new_nonblock(libc::STDIN_FILENO, OFlag::O_RDONLY, "stdin")?;
        (
            Some(input),
            Stream::new_nonblock(libc::STDOUT_FILENO, OFlag::O_WRONLY, "stdout")?,
        )
    };
    fd_nonblock(borrow(master), true)?;

    if !isatty_safe(output.borrow()) || get_color_mode() == ColorMode::Off {
        flags |= PtyForwardFlags::DUMB_TERMINAL;
    }

    let mut f = PtyForward {
        input,
        output,
        master,
        flags,
        stdin_event_source: None,
        stdout_event_source: None,
        master_event_source: None,
        sigwinch_event_source: None,
        defer_event_source: None,
        saved_stdin_attr: None,
        saved_stdout_attr: None,
        stdin_readable: false,
        stdin_hangup: false,
        stdout_writable: false,
        stdout_hangup: false,
        master_readable: false,
        master_writable: false,
        master_hangup: false,
        read_from_master: false,
        drain: false,
        last_char: None,
        last_char_safe: None,
        in_buffer: Vec::new(),
        out_buffer: Vec::new(),
        started: false,
        out_buffer_write_len: 0,
        escape_timestamp: 0,
        escape_counter: 0,
        background_color: None,
        ansi_color_state: AnsiColorState::Text,
        csi_sequence: Vec::new(),
        osc_sequence: Vec::new(),
        title: None,
        title_prefix: None,
    };

    let ws = winsize(f.output.fd).unwrap_or_else(|_| libc::winsize {
        ws_row: lines() as u16,
        ws_col: columns() as u16,
        ws_xpixel: 0,
        ws_ypixel: 0,
    });
    let _ = set_winsize(master, &ws);
    setup_terminal(&mut f)?;

    let r = add_sources(&mut f, m.event_loop());
    if r.is_err() {
        remove_sources(&mut f, m.event_loop());
    }
    r?;
    *m.pty_forward() = Some(f);
    Ok(())
}

fn add_sources<M: HasPtyForward>(f: &mut PtyForward, event: &mut EventLoop<M>) -> Result {
    let (pollin, pollout, edge) = (
        libc::EPOLLIN as u32,
        libc::EPOLLOUT as u32,
        libc::EPOLLET as u32,
    );

    if let Some(input) = &f.input {
        match event.add_io(
            input.fd,
            pollin | edge,
            on_io(|f, readable, _| f.stdin_readable |= readable),
        ) {
            Ok(source) => {
                event.set_description(source, "ptyfwd-stdin");
                f.stdin_event_source = Some(source);
            }
            Err(Errno::EPERM) => {}
            Err(e) => return Err(e),
        }
    }
    match event.add_io(
        f.output.fd,
        pollout | edge,
        on_io(|f, _, writable| f.stdout_writable |= writable),
    ) {
        Ok(source) => {
            event.set_description(source, "ptyfwd-stdout");
            f.stdout_event_source = Some(source);
        }
        // A regular file, most likely.
        Err(Errno::EPERM) => f.stdout_writable = true,
        Err(e) => return Err(e),
    }
    let master = on_io(|f, readable, writable| {
        f.master_readable |= readable;
        f.master_writable |= writable;
    });
    let source = event.add_io(f.master, pollin | pollout | edge, master)?;
    event.set_description(source, "ptyfwd-master");
    f.master_event_source = Some(source);

    let source = event_add_signal(event, &[libc::SIGWINCH], on_sigwinch_event)?;
    event.set_description(source, "ptyfwd-sigwinch");
    f.sigwinch_event_source = Some(source);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csi_background_reset_sequence() {
        for seq in [
            "",
            "0",
            "00",
            "49",
            "1;0",
            "41;49",
            "48;5;3;0",
            "38;2;1;2;3;0",
            "48;2;1;2;3;;",
            "38;7;0",
        ] {
            assert!(is_csi_background_reset_sequence(seq.as_bytes()), "{seq}");
        }
        // Numbers that are part of a color do not count.
        for seq in [
            "1",
            "41",
            "0;41",
            "48;5;0",
            "38;2;0;0;0",
            "48;2;49;49;49",
            "0;48;5;0",
        ] {
            assert!(!is_csi_background_reset_sequence(seq.as_bytes()), "{seq}");
        }
    }
}
