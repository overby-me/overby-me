//! What goes wrong is reported like Python does it, whose exceptions upstream leaves to the user: the last line of its traceback.

use std::fmt;
use std::io;

use nix::errno::Errno;
use sd_basic::errno::errno_of;

pub type Result<T = ()> = std::result::Result<T, Error>;

/// What the callers have to tell apart. The rest is [`Kind::Other`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `ValueError` and those derived from it
    Value,
    NotImplemented,
    /// `pefile.PEFormatError`
    PeFormat,
    /// A command line that makes no sense. The message is complete, and the exit status 2.
    Usage,
    Other,
}

#[derive(Debug)]
pub struct Error {
    pub kind: Kind,
    /// The name of the exception
    class: &'static str,
    pub message: String,
}

impl Error {
    pub fn new(kind: Kind, class: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            class,
            message: message.into(),
        }
    }

    pub fn value(message: impl Into<String>) -> Self {
        Self::new(Kind::Value, "ValueError", message)
    }

    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new(Kind::NotImplemented, "NotImplementedError", message)
    }

    pub fn other(class: &'static str, message: impl Into<String>) -> Self {
        Self::new(Kind::Other, class, message)
    }

    /// Without the name of an exception, and with the exit status 2
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Kind::Usage, "", message)
    }

    /// `path` is None if there is none in the message.
    pub fn os(e: Errno, path: Option<&std::path::Path>) -> Self {
        let class = match e {
            Errno::ENOENT => "FileNotFoundError",
            Errno::EEXIST => "FileExistsError",
            Errno::EACCES | Errno::EPERM => "PermissionError",
            Errno::EISDIR => "IsADirectoryError",
            Errno::ENOTDIR => "NotADirectoryError",
            Errno::EPIPE => "BrokenPipeError",
            _ => "OSError",
        };
        let name = path.map_or_else(String::new, |p| {
            format!(": {}", crate::python::repr_os(p.as_os_str()))
        });
        let text = sd_basic::errno::strerror(e);
        Self::other(class, format!("[Errno {}] {text}{name}", e as i32))
    }

    pub fn io(e: &io::Error, path: &std::path::Path) -> Self {
        Self::os(errno_of(e), Some(path))
    }

    pub fn exit_status(&self) -> u8 {
        if self.kind == Kind::Usage { 2 } else { 1 }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.kind == Kind::Usage {
            f.write_str(&self.message)
        } else if self.message.is_empty() {
            f.write_str(self.class)
        } else {
            write!(f, "{}: {}", self.class, self.message)
        }
    }
}
