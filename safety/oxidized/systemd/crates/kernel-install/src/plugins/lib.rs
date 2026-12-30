//! What the plugins of kernel-install share: what it tells them, and what upstream's scripts leave to `install`, `rm` and `stat`.
//!
//! A plugin is a program of its own, which gets the verb, the version, the directory for the entry, the kernel and its initrds as arguments. It
//! is replaced or masked by its name in /etc/kernel/install.d.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::errno::{errno_of, strerror};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_shared::main_func::main_function_with_positive_failure;

/// The text of an error, after which the plugin ends and kernel-install with it
pub type Result<T = ()> = std::result::Result<T, String>;

pub fn main(run: fn(&[OsString]) -> Result) -> ExitCode {
    static RUN: std::sync::OnceLock<fn(&[OsString]) -> Result> = std::sync::OnceLock::new();
    let _ = RUN.set(run);
    main_function_with_positive_failure(|args| {
        let r = RUN.get().map_or(Ok(()), |run| run(&args));
        Ok(match r {
            Ok(()) => 0,
            Err(e) => {
                if !e.is_empty() {
                    sd_basic::eprintln!("{e}");
                }
                1
            }
        })
    })
}

/// None if it is empty, too, since upstream's scripts make no difference.
pub fn variable(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

pub fn is_verbose() -> bool {
    variable("KERNEL_INSTALL_VERBOSE")
        .and_then(|v| v.to_str()?.trim().parse::<i64>().ok())
        .is_some_and(|n| n > 0)
}

/// Prints a line if kernel-install is called with `--verbose`.
#[macro_export]
macro_rules! verbose {
    ($($arg:tt)*) => {
        if $crate::is_verbose() {
            sd_basic::println!($($arg)*);
        }
    };
}
/// Without it the plugin was not called by kernel-install.
fn missing(args: &[OsString], what: &str) -> String {
    let name = args.first().map_or(OsStr::new(""), OsString::as_os_str);
    format!("{}: {what}: parameter null or not set", name.display())
}

pub fn argument(args: &[OsString], n: usize) -> Result<&OsStr> {
    args.get(n)
        .map(OsString::as_os_str)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| missing(args, &n.to_string()))
}

pub fn required_variable(args: &[OsString], name: &str) -> Result<OsString> {
    variable(name).ok_or_else(|| missing(args, name))
}

pub fn concat<T: AsRef<OsStr>>(parts: &[T]) -> OsString {
    let mut s = OsString::new();
    for part in parts {
        s.push(part);
    }
    s
}

/// What the entry is called, by default the token and the version.
pub fn entry_name(token: &OsStr, version: &OsStr) -> OsString {
    variable("KERNEL_INSTALL_ENTRY_NAME")
        .unwrap_or_else(|| concat(&[token, OsStr::new("-"), version]))
}

/// `$KERNEL_INSTALL_CONF_ROOT` takes the place of /etc/kernel and all other directories.
pub fn conf_root() -> Option<PathBuf> {
    variable("KERNEL_INSTALL_CONF_ROOT").map(PathBuf::from)
}

/// The configuration file with that name, if there is one
pub fn config_file(name: &str) -> Option<PathBuf> {
    let dirs = match conf_root() {
        Some(root) => vec![root],
        None => vec!["/etc/kernel".into(), "/usr/lib/kernel".into()],
    };
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// Its first line, without whitespace around it. Empty if the file cannot be read.
pub fn first_line(path: &Path) -> OsString {
    let data = fs::read(path).unwrap_or_default();
    let line = data.split(|b| *b == b'\n').next().unwrap_or_default();
    let line: Vec<u8> = line.iter().copied().filter(|b| *b != 0).collect();
    let blank = |b: &u8| matches!(b, b' ' | b'\t');
    let start = line.iter().position(|b| !blank(b)).unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|b| !blank(b))
        .map_or(start, |e| e + 1);
    OsStr::from_bytes(&line[start..end]).into()
}

/// How often the boot loader tries a new entry, if it is to count that.
pub fn tries() -> Result<Option<OsString>> {
    let path = conf_root()
        .unwrap_or_else(|| "/etc/kernel".into())
        .join("tries");
    if !path.is_file() {
        return Ok(None);
    }
    let tries = first_line(&path);
    if tries.is_empty() || !tries.as_bytes().iter().all(u8::is_ascii_digit) {
        return Err(format!("{} does not contain an integer.", path.display()));
    }
    Ok(Some(tries))
}

/// The files `PREFIX*SUFFIX` in a directory, sorted
pub fn find(dir: &Path, prefix: &OsStr, suffix: &str) -> Vec<PathBuf> {
    let (prefix, suffix) = (prefix.as_bytes(), suffix.as_bytes());
    let matches = |name: &[u8]| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.ends_with(suffix))
            && (!name.starts_with(b".") || prefix.starts_with(b"."))
    };
    let mut names: Vec<OsString> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| matches(n.as_bytes()))
        .collect();
    names.sort();
    names.into_iter().map(|n| dir.join(n)).collect()
}

/// What is behind the last slash
pub fn basename(path: &Path) -> &OsStr {
    let name = path.as_os_str().as_bytes().rsplit(|b| *b == b'/').next();
    OsStr::from_bytes(name.unwrap_or_default())
}

/// The path with something behind it, such as `.extra.d`
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    concat(&[path.as_os_str(), OsStr::new(suffix)]).into()
}

/// `rm -f`: goes on after an error, and says in the end whether there was one.
pub fn remove_files(paths: impl IntoIterator<Item = PathBuf>) -> Result {
    let mut result = Ok(());
    for path in paths {
        match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                sd_basic::eprintln!(
                    "rm: cannot remove '{}': {}",
                    path.display(),
                    strerror(errno_of(&e))
                );
                result = Err(String::new());
            }
            _ => {}
        }
    }
    result
}

fn copy(from: &Path, to: &Path) -> Result {
    let shown = |p: &Path| p.display().to_string();
    let error =
        |what: String, e: &std::io::Error| format!("install: {what}: {}", strerror(errno_of(e)));
    let meta =
        fs::metadata(from).map_err(|e| error(format!("cannot stat '{}'", shown(from)), &e))?;
    if meta.is_dir() {
        return Err(format!("install: omitting directory '{}'", shown(from)));
    }
    if fs::metadata(to).is_ok_and(|there| (there.dev(), there.ino()) == (meta.dev(), meta.ino())) {
        return Err(format!(
            "install: '{}' and '{}' are the same file",
            shown(from),
            shown(to)
        ));
    }
    let source = File::open(from)
        .map_err(|e| error(format!("cannot open '{}' for reading", shown(from)), &e))?;
    match fs::remove_file(to) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(error(format!("cannot remove '{}'", shown(to)), &e));
        }
        _ => {}
    }
    let target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(|e| error(format!("cannot create regular file '{}'", shown(to)), &e))?;
    copy_bytes(source.as_fd(), target.as_fd(), u64::MAX, CopyFlags::empty())
        .map_err(|e| format!("install: error writing '{}': {}", shown(to), strerror(e)))?;
    target
        .set_permissions(Permissions::from_mode(0o644))
        .map_err(|e| error(format!("cannot change permissions of '{}'", shown(to)), &e))
}

/// `install -m 0644`. An error is followed by a line that says which file it was, as upstream has it.
pub fn install_file(from: &Path, to: &Path) -> Result {
    copy(from, to).map_err(|e| {
        format!(
            "{e}\nError: could not copy '{}' to '{}'.",
            from.display(),
            to.display()
        )
    })
}

/// Only root can do it, but it does not matter if this fails.
pub fn chown_root(path: &Path) {
    let r = File::open(path).and_then(|f| fchown(f, Some(0), Some(0)));
    if let Err(e) = r {
        sd_basic::eprintln!(
            "chown: changing ownership of '{}': {}",
            path.display(),
            strerror(errno_of(&e))
        );
    }
}

/// `stat -c %m`: where the file system with this directory is mounted
pub fn mount_point(path: &Path) -> Result<PathBuf> {
    let error = |e: std::io::Error| {
        format!(
            "stat: cannot statx '{}': {}",
            path.display(),
            strerror(errno_of(&e))
        )
    };
    let mut dir = fs::canonicalize(path).map_err(error)?;
    if dir
        .to_str()
        .is_some_and(|d| path_is_mount_point(d) == Ok(true))
    {
        return Ok(dir);
    }
    let device = fs::metadata(&dir).map_err(error)?.dev();
    while let Some(parent) = dir.parent() {
        if fs::metadata(parent).map_err(error)?.dev() != device {
            break;
        }
        dir = parent.into();
    }
    Ok(dir)
}
