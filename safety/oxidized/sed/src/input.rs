//! The lines of all input files, one after another, each read only when it is needed.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::process;
use std::rc::Rc;

use crate::text::to_os;
use crate::{fmt_io_err, resolve_symlinks};

pub struct Line {
    pub text: Vec<u8>,
    /// Whether the separator was there. Only the last line can lack it.
    pub terminated: bool,
    /// Whether it is the first one of a file.
    pub is_first: bool,
    pub file: Rc<str>,
}

pub struct Input {
    files: VecDeque<String>,
    open: Option<(Box<dyn BufRead>, Rc<str>)>,
    is_first: bool,
    /// Read ahead, to know whether another one is the last.
    upcoming: Option<Line>,
    separator: u8,
    follow_symlinks: bool,
    unbuffered: bool,
    /// Where standard input would be if nothing was read ahead. None if it has no places, like a pipe.
    stdin_position: Option<i64>,
    /// Whether a file could not be read. There was a message then.
    pub failed: bool,
}

impl Input {
    pub fn new(files: Vec<String>, separator: u8, follow_symlinks: bool, unbuffered: bool) -> Self {
        Self {
            files: files.into(),
            open: None,
            is_first: true,
            upcoming: None,
            separator,
            follow_symlinks,
            unbuffered,
            stdin_position: None,
            failed: false,
        }
    }

    pub fn of(content: Vec<u8>, name: &str, separator: u8) -> Self {
        let mut input = Self::new(Vec::new(), separator, false, false);
        input.open = Some((Box::new(io::Cursor::new(content)), name.into()));
        input
    }

    pub fn next(&mut self) -> Option<Line> {
        let line = self.upcoming.take().or_else(|| self.read())?;
        if let Some(position) = self
            .stdin_position
            .as_mut()
            .filter(|_| &line.file[..] == "-")
        {
            *position += (line.text.len() + usize::from(line.terminated)) as i64;
        }
        Some(line)
    }

    /// Who reads standard input after this program, as in `(sed 5q; cat) < file`, goes on where it has stopped.
    pub fn give_back(&self) {
        if let Some(position) = self.stdin_position {
            unsafe { libc::lseek(0, position, libc::SEEK_SET) };
        }
    }

    pub fn peek(&mut self) -> Option<&Line> {
        if self.upcoming.is_none() {
            self.upcoming = self.read();
        }
        self.upcoming.as_ref()
    }

    fn read(&mut self) -> Option<Line> {
        loop {
            let Some((reader, file)) = &mut self.open else {
                let name = self.files.pop_front()?;
                self.open(name);
                continue;
            };
            let mut text = Vec::new();
            if let Err(e) = reader.read_until(self.separator, &mut text) {
                eprintln!("sed: couldn't read {file}: {}", fmt_io_err(&e));
                self.failed = true;
                self.open = None;
                continue;
            }
            if text.is_empty() {
                self.open = None;
                continue;
            }
            let terminated = text.last() == Some(&self.separator);
            if terminated {
                text.pop();
            }
            return Some(Line {
                text,
                terminated,
                is_first: std::mem::replace(&mut self.is_first, false),
                file: Rc::clone(file),
            });
        }
    }

    fn open(&mut self, name: String) {
        if name == "-" {
            let position = unsafe { libc::lseek(0, 0, libc::SEEK_CUR) };
            self.stdin_position = Some(position).filter(|position| *position >= 0);
            // Unbuffered, it takes no more than it needs: what is left is for the next program.
            let reader: Box<dyn BufRead> = if self.unbuffered {
                use std::os::unix::io::FromRawFd;
                let stdin = unsafe { File::from_raw_fd(0) };
                Box::new(BufReader::with_capacity(1, stdin))
            } else {
                Box::new(io::stdin().lock())
            };
            self.open = Some((reader, "-".into()));
            self.is_first = true;
            return;
        }
        let path = if self.follow_symlinks {
            resolve_symlinks(&name)
        } else {
            name.clone()
        };
        let opened = File::open(to_os(&path)).and_then(|file| {
            if file.metadata()?.is_dir() {
                return Err(io::Error::from_raw_os_error(21)); // EISDIR
            }
            Ok(file)
        });
        match opened {
            Ok(file) => {
                let shown = if self.follow_symlinks { path } else { name };
                self.open = Some((Box::new(BufReader::new(file)), shown.into()));
                self.is_first = true;
            }
            Err(e) => {
                let message = fmt_io_err(&e);
                const ELOOP: i32 = 40;
                if self.follow_symlinks
                    && (!std::path::Path::new(&name).exists() || e.raw_os_error() == Some(ELOOP))
                {
                    eprintln!(
                        "{}",
                        format!("sed: couldn't readlink {name}: {message}").trim_end()
                    );
                    process::exit(4);
                }
                if e.raw_os_error() == Some(21) {
                    eprintln!("sed: read error on {name}: {message}");
                    process::exit(4);
                } else {
                    eprintln!("sed: can't read {name}: {message}");
                }
                self.failed = true;
            }
        }
    }
}
