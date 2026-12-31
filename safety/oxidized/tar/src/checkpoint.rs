//! `--checkpoint`: something to see, or to do, after every so many records.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::compression::Finish;
use crate::{Args, metadata, names, output, totals};

/// In records, if there is only an action.
const DEFAULT_INTERVAL: u64 = 10;

#[derive(Debug, Clone)]
enum Action {
    Dot,
    Bell,
    Echo(Option<String>),
    Terminal(String),
    Run(String),
    Sleep(u64),
    Totals,
    Wait(libc::c_int),
}

#[derive(Debug, Clone, Default)]
pub struct Checkpoints {
    interval: Option<u64>,
    actions: Vec<Action>,
}

impl Checkpoints {
    /// `N`, or `.N` for a dot each time.
    pub fn set_interval(&mut self, text: Option<&str>) -> Option<()> {
        let mut text = text.unwrap_or("10");
        if let Some(rest) = text.strip_prefix('.') {
            self.actions.push(Action::Dot);
            text = rest;
        }
        self.interval = Some(text.parse().ok()?);
        Some(())
    }

    pub fn add_action(&mut self, text: &str) -> Option<()> {
        let (name, value) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (text, None),
        };
        self.actions.push(match (name, value) {
            ("." | "dot", None) => Action::Dot,
            ("bell", None) => Action::Bell,
            ("echo", format) => Action::Echo(format),
            ("ttyout", Some(format)) => Action::Terminal(format),
            ("exec", Some(command)) => Action::Run(command),
            ("sleep", Some(seconds)) => Action::Sleep(seconds.parse().ok()?),
            ("totals", None) => Action::Totals,
            ("wait", Some(signal)) => {
                let signal = match signal.trim_start_matches("SIG") {
                    "HUP" => libc::SIGHUP,
                    "QUIT" => libc::SIGQUIT,
                    "INT" => libc::SIGINT,
                    "USR1" => libc::SIGUSR1,
                    "USR2" => libc::SIGUSR2,
                    _ => return None,
                };
                hold_back(signal);
                Action::Wait(signal)
            }
            _ => return None,
        });
        Some(())
    }

    /// `inner` with a checkpoint after every so many of the records that go through it.
    pub fn watch<S>(&self, inner: S, is_written: bool, args: &Args) -> Stream<S> {
        let interval = self
            .interval
            .or(self.actions.first().map(|_| DEFAULT_INTERVAL));
        let mut actions = self.actions.clone();
        if actions.is_empty() {
            actions.push(Action::Echo(None));
        }
        Stream {
            inner,
            // An interval of 0 stands for none.
            interval: interval.filter(|interval| *interval > 0),
            actions,
            is_written,
            bytes: 0,
            records: 0,
            start: Instant::now(),
            args: args.clone(),
        }
    }
}

pub struct Stream<S> {
    inner: S,
    interval: Option<u64>,
    actions: Vec<Action>,
    is_written: bool,
    bytes: u64,
    records: u64,
    start: Instant,
    args: Args,
}

impl<S> Stream<S> {
    fn count(&mut self, length: usize) {
        let Some(interval) = self.interval else {
            return;
        };
        self.bytes += length as u64;
        while self.records < self.bytes / self.args.record_size() {
            self.records += 1;
            if self.records % interval == 0 {
                self.actions.iter().for_each(|action| self.run(action));
            }
        }
    }

    fn run(&self, action: &Action) {
        match action {
            Action::Dot => output::print_text("."),
            Action::Bell => to_terminal("\x07"),
            Action::Echo(format) => {
                let default = match self.is_written {
                    true => "Write checkpoint %u",
                    false => "Read checkpoint %u",
                };
                const START: usize = "tar: ".len();
                let text = self.text(format.as_deref().unwrap_or(default), START);
                eprintln!("tar: {text}");
            }
            Action::Terminal(format) => to_terminal(&self.text(format, 0)),
            Action::Run(command) => self.run_command(command),
            Action::Sleep(seconds) => std::thread::sleep(Duration::from_secs(*seconds)),
            Action::Totals => {
                let done = if self.is_written { "written" } else { "read" };
                eprintln!("Total bytes {done}: {}", self.totals());
            }
            Action::Wait(signal) => wait_for(*signal),
        }
    }

    fn totals(&self) -> String {
        totals(self.records * self.args.record_size(), self.start)
    }

    fn run_command(&self, command: &str) {
        let archive = self.args.file.as_deref().unwrap_or("-");
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(names::to_path(command))
            .env("TAR_VERSION", "1.35")
            .env("TAR_ARCHIVE", names::to_path(archive))
            .env("TAR_CHECKPOINT", self.records.to_string())
            .env("TAR_BLOCKING_FACTOR", self.args.blocking_factor.to_string())
            .env("TAR_SUBCOMMAND", self.args.subcommand())
            .env("TAR_FORMAT", self.args.format().name())
            .status();
        if let Err(e) = status {
            output::report(&format!("/bin/sh: Cannot exec: {e}"));
        }
    }

    /// `%u` and the like, for a line that has `width` characters already.
    fn text(&self, format: &str, mut width: usize) -> String {
        let mut text = String::new();
        let mut rest = format;
        while let Some((before, after)) = rest.split_once('%') {
            text += before;
            let (value, after) = match after.strip_prefix('{').and_then(|a| a.split_once('}')) {
                Some((value, after)) => (Some(value), after),
                None => (None, after),
            };
            let mut chars = after.chars();
            let kind = chars.next();
            rest = chars.as_str();
            // The line starts again after a `\r`.
            let line = text.rsplit('\r').next().unwrap_or_default();
            if line.len() < text.len() {
                width = 0;
            }
            let column = width + line.chars().count();
            match kind {
                Some('u') => text += &self.records.to_string(),
                Some('s') => text += if self.is_written { "write" } else { "read" },
                Some('d') => text += &self.start.elapsed().as_secs().to_string(),
                Some('t') => text += &metadata::format_now(value.unwrap_or("%c")),
                Some('T') => {
                    let mut labels = value.unwrap_or("R,W").split(',');
                    let label = labels.nth(usize::from(self.is_written)).unwrap_or_default();
                    text += &format!("{label}: {}", self.totals());
                }
                Some('*') => {
                    let columns = value.and_then(|value| value.parse().ok());
                    let columns = columns.unwrap_or_else(terminal_width);
                    text += &" ".repeat(columns.saturating_sub(column));
                }
                Some('c') => {
                    const LONG: &str = "%{%Y-%m-%d %H:%M:%S}t: %ds, %{read,wrote}T%*\r";
                    text += &self.text(LONG, column);
                }
                Some(other) => text.extend(['%', other]),
                None => text.push('%'),
            }
        }
        text + rest
    }
}

impl<W: Write> Write for Stream<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let length = self.inner.write(bytes)?;
        self.count(length);
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Finish for Stream<Box<dyn Finish>> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        self.inner.finish()
    }
}

impl<R: Read> Read for Stream<R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let length = self.inner.read(bytes)?;
        self.count(length);
        Ok(length)
    }
}

fn to_terminal(text: &str) {
    let terminal = OpenOptions::new().write(true).open("/dev/tty");
    // Without a terminal there is nobody to tell.
    let _ = terminal.and_then(|mut terminal| terminal.write_all(text.as_bytes()));
}

fn terminal_width() -> usize {
    let from_terminal = File::open("/dev/tty").ok().and_then(|terminal| {
        use std::os::fd::AsRawFd;
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
        (result == 0 && size.ws_col > 0).then_some(usize::from(size.ws_col))
    });
    let from_environment = || std::env::var("COLUMNS").ok()?.parse().ok();
    from_terminal.or_else(from_environment).unwrap_or(80)
}

fn only(signal: libc::c_int) -> libc::sigset_t {
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, signal);
        set
    }
}

/// From now on the signal stays until `wait_for`, so it does not matter which of the two is first.
fn hold_back(signal: libc::c_int) {
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, &only(signal), std::ptr::null_mut()) };
}

fn wait_for(signal: libc::c_int) {
    let mut received = 0;
    unsafe { libc::sigwait(&only(signal), &mut received) };
}

#[cfg(test)]
mod tests {
    use super::Checkpoints;
    use crate::Args;

    #[test]
    fn counts_records() {
        let args = Args {
            blocking_factor: 2,
            ..Args::default()
        };
        let mut checkpoints = Checkpoints::default();
        checkpoints.set_interval(Some("3")).unwrap();
        let mut stream = checkpoints.watch(std::io::sink(), true, &args);
        std::io::Write::write_all(&mut stream, &[0; 5 * 1024 + 5]).unwrap();
        assert_eq!(stream.records, 5);
        assert_eq!(stream.text("%s %u%{12}*|%% %x", 0), "write 5     |%% %x");
        assert_eq!(stream.text("abc\r%{4}*|", 9), "abc\r    |");
    }

    #[test]
    fn refuses_what_is_no_action() {
        for action in ["", "foo", "sleep=x", "wait=KILL", "exec", "dot=1"] {
            assert_eq!(Checkpoints::default().add_action(action), None, "{action}");
        }
    }
}
