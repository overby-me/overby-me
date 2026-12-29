//! Configuration files made of sections and assignments. The caller provides a function that looks
//! up the parser of an assignment, usually [`config_item_table_lookup`] on a table or one made by
//! [`config_items!`](crate::config_items) which stands in for upstream's gperf tables.

use crate::calendarspec::{CalendarSpec, calendar_spec_from_string};
use crate::chase::{ChaseFlags, chase_and_openat};
use crate::conf_files::{ConfFilesFlags, conf_files_list_dropins, conf_files_list_strv};
use crate::constants::{CONF_PATHS, conf_paths};
use crate::errno::{Errno, Result, errno_of};
use crate::escape::cescape;
use crate::ether_addr_util::{
    EtherAddr, HwAddrData, HwAddrLength, parse_ether_addr, parse_hw_addr_full,
};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::XAT_FDROOT;
use crate::fileio::{LONG_LINE_MAX, ReadLineFlags, read_line_full};
use crate::id128::{Id128, id128_from_string_nonzero};
use crate::in_addr_util::{
    InAddrPrefix, InAddrPrefixLenMode, in_addr_from_string, in_addr_from_string_auto,
    in_addr_is_null, in_addr_prefix_from_string_auto, in_addr_prefix_from_string_auto_full,
};
use crate::ip_protocol_list::parse_ip_protocol_full;
use crate::log::{Cause, LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING, SyntaxLocation};
use crate::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use crate::parse_util::{
    IPV4_MIN_MTU, IPV6_MIN_MTU, LoadAvg, parse_boolean, parse_ip_port, parse_mode, parse_mtu,
    parse_pid, parse_size, safe_atod, safe_atoi, safe_atoi64, safe_atou, safe_atou_bounded,
    safe_atou8, safe_atou16, safe_atou64, store_loadavg_fixed_point,
};
use crate::path_util::{empty_or_root, path_extract_filename_full};
use crate::percent_util::{parse_percent, parse_permille, parse_permyriad};
use crate::process_util::{PERSONALITY_INVALID, personality_from_string};
use crate::rlimit_util::{RLIMIT_MAX, rlimit_parse};
use crate::signal_util::signal_from_string;
use crate::socket_util::{IfnameValidFlags, ifname_valid, ifname_valid_full};
use crate::stat_util::{null_or_empty, stat_inode_unmodified};
use crate::string_util::{COMMENTS, StringSafeFlags, WHITESPACE, in_set, string_is_safe, strstrip};
use crate::strv::strv_extend_strv;
use crate::syslog_util::{log_facility_unshifted_from_string, log_level_from_string};
use crate::time::{
    Nsec, Usec, parse_nsec, parse_sec, parse_sec_def_infinity, parse_sec_fix_0, verify_timezone,
};
use crate::utf8::{UTF8_BYTE_ORDER_MARK, ascii_is_valid, utf8_escape_invalid, utf8_is_valid};
use indexmap::IndexSet;
use nix::fcntl::OFlag;
use nix::sys::stat::FileStat;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::hash::Hash;
use std::io::{BufRead, BufReader};
use std::net::IpAddr;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::panic::Location;

/// Everything there is to know about one assignment, for its parser.
#[derive(Clone, Copy)]
pub struct ParseContext<'a> {
    pub unit: Option<&'a str>,
    pub filename: &'a str,
    pub line: u32,
    pub section: Option<&'a str>,
    pub section_line: u32,
    pub lvalue: &'a str,
    /// Tells apart what is parsed by the same function, given by the table.
    pub ltype: i32,
    pub rvalue: &'a str,
}

impl<'a> From<&ParseContext<'a>> for SyntaxLocation<'a> {
    fn from(c: &ParseContext<'a>) -> Self {
        Self {
            unit: c.unit,
            config_file: Some(c.filename),
            config_line: c.line,
        }
    }
}

impl<'a> ParseContext<'a> {
    pub fn at(&self) -> SyntaxLocation<'a> {
        self.into()
    }

    /// `log_syntax_parse_error()`. The assignment is ignored, hence this is a success for the
    /// caller to return.
    #[track_caller]
    pub fn parse_error(&self, error: Errno) -> Result<bool> {
        self.parse_error_full(Some(error), false)
    }

    /// If `critical` this returns the error.
    #[track_caller]
    pub fn parse_error_full(&self, error: Option<Errno>, critical: bool) -> Result<bool> {
        let Self { lvalue, rvalue, .. } = self;
        let location = Location::caller();
        let suffix = if critical { "" } else { ", ignoring" };
        let end = if error.is_none() { "." } else { "" };
        log_syntax_full(
            self.at(),
            if critical { LOG_ERR } else { LOG_WARNING },
            error,
            (location.file(), location.line(), module_path!()),
            format_args!("Failed to parse {lvalue}={rvalue}{suffix}{end}"),
        );
        match error {
            Some(e) if critical => Err(e),
            _ => Ok(false),
        }
    }
}

/// A complaint about the configuration, for the callback.
pub struct SyntaxMessage<'a> {
    pub at: SyntaxLocation<'a>,
    pub level: i32,
    pub error: Option<Errno>,
    /// Without the location.
    pub message: &'a str,
}

type SyntaxCallback = Box<dyn FnMut(&SyntaxMessage<'_>)>;

thread_local! {
    static CALLBACK: RefCell<Option<SyntaxCallback>> = const { RefCell::new(None) };
}

/// Has a function called for every message about the configuration, regardless of the log level, in addition
/// to logging it. Applies to the current thread.
pub fn set_log_syntax_callback(callback: Option<SyntaxCallback>) {
    CALLBACK.set(callback);
}

/// Behind [`conf_log!`](crate::conf_log) and [`log_syntax!`](crate::log_syntax).
pub fn log_syntax_full(
    at: SyntaxLocation<'_>,
    level: i32,
    cause: impl Into<Cause>,
    code: (&'static str, u32, &'static str),
    message: fmt::Arguments<'_>,
) {
    let cause = cause.into();
    CALLBACK.with_borrow_mut(|callback| {
        if let Some(callback) = callback {
            let message = cause.describe(message);
            callback(&SyntaxMessage {
                at,
                level,
                error: cause.errno(),
                message: &message,
            });
        }
    });
    crate::log::log_syntax_internal(at, level, cause, code, message);
}

/// `conf_log!(location, level, "format", args...)`, with a [`ParseContext`] or a
/// [`SyntaxLocation`].
#[macro_export]
macro_rules! conf_log {
    ($at:expr, $level:expr, $($arg:tt)+) => {
        $crate::conf_parser::log_syntax_full(
            $crate::log::SyntaxLocation::from($at),
            $level,
            None,
            (file!(), line!(), module_path!()),
            format_args!($($arg)+),
        )
    };
}

/// Like [`conf_log!`], with an error that is appended and returned.
#[macro_export]
macro_rules! conf_log_errno {
    ($at:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::conf_parser::log_syntax_full(
            $crate::log::SyntaxLocation::from($at),
            $level,
            Some(error),
            (file!(), line!(), module_path!()),
            format_args!($($arg)+),
        );
        error
    }};
}

/// [`conf_log_errno!`] for messages that do not say what the error is.
#[macro_export]
macro_rules! conf_log_errno_field {
    ($at:expr, $level:expr, $error:expr, $($arg:tt)+) => {{
        let error = $crate::log::ToErrno::to_errno(&$error);
        $crate::conf_parser::log_syntax_full(
            $crate::log::SyntaxLocation::from($at),
            $level,
            $crate::log::Cause::Field(error),
            (file!(), line!(), module_path!()),
            format_args!($($arg)+),
        );
        error
    }};
}

/// `log_syntax_invalid_utf8()`.
pub fn log_syntax_invalid_utf8<'a>(
    at: impl Into<SyntaxLocation<'a>>,
    level: i32,
    rvalue: &[u8],
) -> Errno {
    let escaped = utf8_escape_invalid(rvalue);
    conf_log!(
        at.into(),
        level,
        "String is not UTF-8 clean, ignoring assignment: {escaped}"
    );
    Errno::EINVAL
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ConfigParseFlags: u32 {
        /// Do not warn about unknown sections and settings.
        const RELAXED = 1 << 0;
        /// Emit messages other than debug ones.
        const WARN = 1 << 1;
    }

    /// The `ltype` of [`config_parse_string`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ConfigParseStringFlags: i32 {
        const SAFE = 1 << 0;
        const ASCII = 1 << 1;
        const SAFE_AND_ASCII = Self::SAFE.bits() | Self::ASCII.bits();
    }
}

/// Parses the assignment into `data`. Returns whether something was set, or an error to give up on
/// the whole file; an assignment that is merely ignored is a success.
pub type ConfigParserCallback<T> = fn(&ParseContext<'_>, &mut T) -> Result<bool>;

pub struct ConfigItem<T> {
    pub parse: ConfigParserCallback<T>,
    pub ltype: i32,
}

impl<T> Clone for ConfigItem<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ConfigItem<T> {}

/// From section and setting to its parser.
pub type ConfigItemLookup<'a, T> = &'a dyn Fn(Option<&str>, &str) -> Option<ConfigItem<T>>;

pub struct ConfigTableItem<T> {
    pub section: Option<&'static str>,
    pub lvalue: &'static str,
    pub parse: ConfigParserCallback<T>,
    pub ltype: i32,
}

/// Searches a small table from the beginning to the end.
pub fn config_item_table_lookup<T>(
    table: &[ConfigTableItem<T>],
) -> impl Fn(Option<&str>, &str) -> Option<ConfigItem<T>> + '_ {
    |section, lvalue| {
        table
            .iter()
            .find(|t| t.lvalue == lvalue && t.section == section)
            .map(|t| ConfigItem {
                parse: t.parse,
                ltype: t.ltype,
            })
    }
}

/// Adapts a function that takes `Section.Setting`, or `Setting` for a file without sections.
pub fn config_item_perf_lookup<T>(
    lookup: impl Fn(&str) -> Option<ConfigItem<T>>,
) -> impl Fn(Option<&str>, &str) -> Option<ConfigItem<T>> {
    move |section, lvalue| match section {
        Some(section) => lookup(&format!("{section}.{lvalue}")),
        None => lookup(lvalue),
    }
}

/// Defines a function for [`config_item_perf_lookup`](crate::conf_parser::config_item_perf_lookup)
/// from a list of settings.
///
/// Each line has the name, the parser, optionally the `ltype`, and after `=>` the place the parser
/// writes to. Without a place the parser gets the whole object. The parser can also be a closure
/// that takes the context and the object, for example to pass it more arguments.
///
/// ```
/// use sd_basic::conf_parser::*;
///
/// #[derive(Default)]
/// struct Settings {
///     name: Option<String>,
///     timeout: u64,
///     levels: Vec<String>,
/// }
///
/// fn parse_level(c: &ParseContext, s: &mut Settings, prefix: &str) -> sd_basic::Result<bool> {
///     s.levels.push(format!("{prefix}{}", c.rvalue));
///     Ok(true)
/// }
///
/// sd_basic::config_items! {
///     fn settings_lookup(s: &mut Settings) {
///         "Main.Name": config_parse_string, 1 => s.name;
///         "Main.TimeoutSec": config_parse_sec => s.timeout;
///         "Main.Level": |c, s| parse_level(c, s, "+");
///         "Main.Obsolete": config_parse_warn_compat, Disabled::Legacy as i32;
///     }
/// }
///
/// let mut s = Settings::default();
/// let mut file = "[Main]\nName=foo\nTimeoutSec=2min\nLevel=1\n".as_bytes();
/// config_parse_stream(
///     None, "example", &mut file, Some(&["Main"]), &config_item_perf_lookup(settings_lookup),
///     ConfigParseFlags::WARN, &mut s,
/// )?;
/// assert_eq!((s.name.as_deref(), s.timeout, &s.levels[..]), (Some("foo"), 120_000_000, &["+1".into()][..]));
/// # Ok::<(), sd_basic::Errno>(())
/// ```
#[macro_export]
macro_rules! config_items {
    ($(#[$meta:meta])* $vis:vis fn $name:ident $(<$($lifetime:lifetime),+>)? ($object:ident : &mut $data:ty) {
        $($key:literal : $parse:expr $(, $ltype:expr)? $(=> $place:expr)?;)*
    }) => {
        $(#[$meta])*
        $vis fn $name $(<$($lifetime),+>)? (key: &str) -> Option<$crate::conf_parser::ConfigItem<$data>> {
            Some(match key {
                $($key => $crate::conf_parser::ConfigItem {
                    parse: $crate::config_items!(@parse $object $data; $parse $(=> $place)?),
                    ltype: 0 $(+ $ltype)?,
                },)*
                _ => return None,
            })
        }
    };
    (@parse $object:ident $data:ty; $parse:expr => $place:expr) => {
        |c: &$crate::conf_parser::ParseContext<'_>, $object: &mut $data| $parse(c, &mut $place)
    };
    (@parse $object:ident $data:ty; $parse:expr) => { $parse };
}

fn next_assignment<T>(
    c: &mut ParseContext<'_>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result {
    if let Some(item) = lookup(c.section, c.lvalue) {
        c.ltype = item.ltype;
        return (item.parse)(c, userdata).map(drop);
    }
    if !flags.contains(ConfigParseFlags::RELAXED) && !c.lvalue.starts_with("X-") {
        let section = c
            .section
            .map(|s| format!(" in section [{s}]"))
            .unwrap_or_default();
        conf_log!(
            &*c,
            LOG_WARNING,
            "Unknown key '{}'{section}, ignoring.",
            c.lvalue
        );
    }
    Ok(())
}

#[derive(Default)]
struct SectionState {
    section: Option<String>,
    line: u32,
    ignored: bool,
}

fn parse_line<T>(
    at: SyntaxLocation<'_>,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    state: &mut SectionState,
    line: &[u8],
    userdata: &mut T,
) -> Result {
    let is_text = |b: &u8| !in_set(WHITESPACE, *b);
    let line = match (
        line.iter().position(is_text),
        line.iter().rposition(is_text),
    ) {
        (Some(first), Some(last)) => &line[first..=last],
        _ => return Ok(()),
    };
    // Stricter than str, which may have noncharacters such as U+FFFE.
    let Some(l) = std::str::from_utf8(line).ok().filter(|l| utf8_is_valid(l)) else {
        return Err(log_syntax_invalid_utf8(at, LOG_WARNING, line));
    };

    if let Some(n) = l.strip_prefix('[') {
        let Some(n) = n.strip_suffix(']') else {
            conf_log!(at, LOG_ERR, "Invalid section header '{l}'");
            return Err(Errno::EBADMSG);
        };
        if !string_is_safe(n, StringSafeFlags::empty()) {
            conf_log!(at, LOG_ERR, "Section header invalid '{l}'");
            return Err(Errno::EBADMSG);
        }
        if let Some(sections) = sections
            && !sections.contains(&n)
        {
            // A leading "-" marks sections to be ignored silently.
            let expected = flags.contains(ConfigParseFlags::RELAXED)
                || n.starts_with("X-")
                || sections.iter().any(|t| t.strip_prefix('-') == Some(n));
            if !expected {
                conf_log!(at, LOG_WARNING, "Unknown section '{n}'. Ignoring.");
            }
            *state = SectionState {
                section: None,
                line: 0,
                ignored: true,
            };
        } else {
            *state = SectionState {
                section: Some(n.into()),
                line: at.config_line,
                ignored: false,
            };
        }
        return Ok(());
    }

    if sections.is_some() && state.section.is_none() {
        if !flags.contains(ConfigParseFlags::RELAXED) && !state.ignored {
            conf_log!(at, LOG_WARNING, "Assignment outside of section. Ignoring.");
        }
        return Ok(());
    }

    let Some((lvalue, rvalue)) = l.split_once('=') else {
        conf_log!(at, LOG_WARNING, "Missing '=', ignoring line.");
        return Ok(());
    };
    if lvalue.is_empty() {
        conf_log!(
            at,
            LOG_WARNING,
            "Missing key name before '=', ignoring line."
        );
        return Ok(());
    }

    let mut c = ParseContext {
        unit: at.unit,
        filename: at.config_file.unwrap_or_default(),
        line: at.config_line,
        section: state.section.as_deref(),
        section_line: state.line,
        lvalue: strstrip(lvalue),
        ltype: 0,
        rvalue: strstrip(rvalue),
    };
    next_assignment(&mut c, lookup, flags, userdata)
}

/// Parses a stream, for example `&mut text.as_bytes()`. `filename` is for messages.
///
/// `sections` lists the known sections, `None` for a file that has none; assignments outside of
/// them are ignored. Lines ending in a backslash are continued by the next one that is not a
/// comment.
pub fn config_parse_stream<T>(
    unit: Option<&str>,
    filename: &str,
    f: &mut impl BufRead,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result {
    let warn = flags.contains(ConfigParseFlags::WARN);
    let mut state = SectionState::default();
    let mut continuation: Option<Vec<u8>> = None;
    let mut line = 0;
    let mut bom_seen = false;

    let mut parse = |line: u32, l: &[u8]| {
        let at = SyntaxLocation {
            unit,
            config_file: Some(filename),
            config_line: line,
        };
        parse_line(at, sections, lookup, flags, &mut state, l, userdata).inspect_err(|e| {
            if warn {
                crate::log_warning_errno!(e, "{filename}:{line}: Failed to parse file");
            }
        })
    };

    loop {
        let buf = match read_line_full(f, LONG_LINE_MAX, ReadLineFlags::empty()) {
            Ok(None) => break,
            Ok(Some(buf)) => buf,
            Err(e) => {
                if warn && e == Errno::ENOBUFS {
                    crate::log_full_errno_field!(LOG_ERR, e, "{filename}:{line}: Line too long");
                } else if warn {
                    crate::log_error_errno!(
                        e,
                        "{filename}:{line}: Error while reading configuration file"
                    );
                }
                return Err(e);
            }
        };
        line += 1;

        let first = buf.iter().find(|b| !in_set(WHITESPACE, **b));
        if first.is_some_and(|b| in_set(COMMENTS, *b)) {
            continue;
        }

        let mut l = &buf[..];
        if !bom_seen && let Some(rest) = l.strip_prefix(UTF8_BYTE_ORDER_MARK.as_bytes()) {
            l = rest;
            bom_seen = true;
        }

        let mut p = continuation.take().unwrap_or_default();
        if p.len() + l.len() > LONG_LINE_MAX {
            if warn {
                crate::log_error!("{filename}:{line}: Continuation line too long");
            }
            return Err(Errno::ENOBUFS);
        }
        p.extend_from_slice(l);

        let escaped = p.iter().fold(false, |escaped, b| !escaped && *b == b'\\');
        if escaped {
            p.pop();
            p.push(b' ');
            continuation = Some(p);
            continue;
        }
        parse(line, &p)?;
    }

    if let Some(p) = continuation {
        parse(line + 1, &p)?;
    }
    Ok(())
}

/// Parses `f`, or if there is none the file called `filename`. Returns `None` if that does not
/// exist. See [`config_parse_stream`].
pub fn config_parse<T>(
    unit: Option<&str>,
    filename: &str,
    f: Option<File>,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result<Option<FileStat>> {
    let warn = flags.contains(ConfigParseFlags::WARN);
    let f = match f {
        Some(f) => f,
        None => match File::open(filename) {
            Ok(f) => f,
            Err(e) => {
                let e = errno_of(&e);
                let level = if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_ERR
                };
                if warn || e == Errno::ENOENT {
                    crate::log_full_errno!(
                        level,
                        e,
                        "Failed to open configuration file '{filename}'"
                    );
                }
                return if e == Errno::ENOENT { Ok(None) } else { Err(e) };
            }
        },
    };
    let st = nix::sys::stat::fstat(&f).map_err(|e| {
        crate::log_full_errno!(
            if warn { LOG_ERR } else { LOG_DEBUG },
            e,
            "Failed to fstat({filename})"
        )
    })?;
    crate::fs_util::stat_warn_permissions(filename, &st);

    config_parse_stream(
        unit,
        filename,
        &mut BufReader::new(f),
        sections,
        lookup,
        flags,
        userdata,
    )?;
    Ok(Some(st))
}

/// The files that were read, to find out later whether they changed.
pub type StatsByPath = HashMap<String, FileStat>;

/// What [`config_parse_many_full`] read.
#[derive(Default)]
pub struct ParsedFiles {
    pub stats_by_path: StatsByPath,
    pub dropin_files: Vec<String>,
}

fn open_conf_file(root_fd: BorrowedFd<'_>, path: &str, level: i32) -> Result<Option<File>> {
    match chase_and_openat(
        root_fd,
        root_fd,
        path,
        ChaseFlags::MUST_BE_REGULAR,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
    ) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(crate::log_full_errno!(level, e, "Failed to open {path}")),
    }
}

fn config_parse_many_files<T>(
    root_fd: BorrowedFd<'_>,
    conf_files: &[String],
    files: &[String],
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result<StatsByPath> {
    let level = if flags.contains(ConfigParseFlags::WARN) {
        LOG_WARNING
    } else {
        LOG_DEBUG
    };
    let mut stats_by_path = StatsByPath::new();
    let stat = |f: &File, path: &str| {
        nix::sys::stat::fstat(f)
            .map_err(|e| crate::log_full_errno!(level, e, "Failed to stat {path}"))
    };
    let inode = |st: &FileStat| (st.st_dev, st.st_ino, st.st_mode & libc::S_IFMT);

    // Open all drop-ins first. The main file may be a symlink to or symlinked as one of them, in
    // which case it is read as a drop-in only.
    let mut dropins = Vec::new();
    let mut inodes = HashSet::new();
    for path in files {
        let Some(f) = open_conf_file(root_fd, path, level)? else {
            continue;
        };
        inodes.insert(inode(&stat(&f, path)?));
        dropins.push((path, f));
    }

    for path in conf_files {
        let Some(f) = open_conf_file(root_fd, path, level)? else {
            continue;
        };
        if !inodes.is_empty() && inodes.contains(&inode(&stat(&f, path)?)) {
            crate::log_debug!("{path}: symlink to/symlinked as drop-in, will be read later.");
            break;
        }
        if let Some(st) = config_parse(None, path, Some(f), sections, lookup, flags, userdata)? {
            stats_by_path.insert(path.clone(), st);
        }
        break;
    }

    for (path, f) in dropins {
        if let Some(st) = config_parse(None, path, Some(f), sections, lookup, flags, userdata)? {
            stats_by_path.insert(path.clone(), st);
        }
    }
    Ok(stats_by_path)
}

fn normalize_root_fd(root: Option<&str>) -> Result<Option<OwnedFd>> {
    let Some(root) = root.filter(|_| !empty_or_root(root)) else {
        return Ok(None);
    };
    let flags = OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_DIRECTORY;
    nix::fcntl::open(root, flags, nix::sys::stat::Mode::empty())
        .map(Some)
        .map_err(|e| crate::log_error_errno!(e, "Failed to open root directory '{root}'"))
}

/// Parses the first of `conf_files` that exists, and then all files ending in `.conf` in the
/// directories called `dropin_dirname` below `conf_file_dirs`. Those are sorted by name, and ones
/// in the directories listed first hide others of the same name.
///
/// The root directory is opened if there is no descriptor for it.
#[allow(clippy::too_many_arguments)]
pub fn config_parse_many_full<T>(
    conf_files: &[String],
    conf_file_dirs: &[&str],
    dropin_dirname: &str,
    root: Option<&str>,
    root_fd: Option<BorrowedFd<'_>>,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result<ParsedFiles> {
    let warn = flags.contains(ConfigParseFlags::WARN);
    let opened = if root_fd.is_some() {
        None
    } else {
        normalize_root_fd(root)?
    };
    let root_fd = root_fd.unwrap_or_else(|| opened.as_ref().map_or(XAT_FDROOT, AsFd::as_fd));

    let list_flags = if warn {
        ConfFilesFlags::WARN
    } else {
        ConfFilesFlags::empty()
    };
    let dropin_files =
        conf_files_list_dropins(dropin_dirname, root, root_fd, list_flags, conf_file_dirs)
            .map_err(|e| {
                let level = if warn { LOG_WARNING } else { LOG_DEBUG };
                crate::log_full_errno!(level, e, "Failed to list drop-ins in {dropin_dirname}")
            })?;
    let stats_by_path = config_parse_many_files(
        root_fd,
        conf_files,
        &dropin_files,
        sections,
        lookup,
        flags,
        userdata,
    )?;
    Ok(ParsedFiles {
        stats_by_path,
        dropin_files,
    })
}

/// See [`config_parse_many_full`].
pub fn config_parse_many<T>(
    conf_files: &[String],
    conf_file_dirs: &[&str],
    dropin_dirname: &str,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result<ParsedFiles> {
    config_parse_many_full(
        conf_files,
        conf_file_dirs,
        dropin_dirname,
        None,
        Some(XAT_FDROOT),
        sections,
        lookup,
        flags,
        userdata,
    )
}

/// `main_file` is relative to the configuration directories, like `systemd/system.conf`.
pub fn config_parse_standard_file_with_dropins_full<T>(
    root: Option<&str>,
    root_fd: Option<BorrowedFd<'_>>,
    main_file: &str,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result<ParsedFiles> {
    let conf_files = conf_paths(main_file);
    let dropin_dirname = format!("{main_file}.d");
    config_parse_many_full(
        &conf_files,
        CONF_PATHS,
        &dropin_dirname,
        root,
        root_fd,
        sections,
        lookup,
        flags,
        userdata,
    )
}

/// See [`config_parse_standard_file_with_dropins_full`].
pub fn config_parse_standard_file_with_dropins<T>(
    main_file: &str,
    sections: Option<&[&str]>,
    lookup: ConfigItemLookup<'_, T>,
    flags: ConfigParseFlags,
    userdata: &mut T,
) -> Result<ParsedFiles> {
    config_parse_standard_file_with_dropins_full(
        None,
        Some(XAT_FDROOT),
        main_file,
        sections,
        lookup,
        flags,
        userdata,
    )
}

fn stat_or_missing(path: &str) -> Result<Option<FileStat>> {
    match nix::sys::stat::stat(path) {
        Ok(st) => Ok(Some(st)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

fn dropins_get_stats_by_path(
    conf_file: &str,
    dirs: &[&str],
    stats_by_path: &mut StatsByPath,
) -> Result {
    let (name, is_directory) = path_extract_filename_full(conf_file)?;
    if is_directory {
        return Err(Errno::EINVAL);
    }
    for path in conf_files_list_dropins(
        &format!("{name}.d"),
        None,
        XAT_FDROOT,
        ConfFilesFlags::empty(),
        dirs,
    )? {
        if let Some(st) = stat_or_missing(&path)? {
            stats_by_path.insert(path, st);
        }
    }
    Ok(())
}

pub fn config_get_stats_by_path(
    suffix: &str,
    root: Option<&str>,
    flags: ConfFilesFlags,
    dirs: &[&str],
    check_dropins: bool,
) -> Result<StatsByPath> {
    let mut stats_by_path = StatsByPath::new();
    for path in conf_files_list_strv(Some(suffix), root, flags, dirs)? {
        let Some(st) = stat_or_missing(&path)?.filter(|st| !null_or_empty(st)) else {
            continue;
        };
        if check_dropins {
            dropins_get_stats_by_path(&path, dirs, &mut stats_by_path)?;
        }
        stats_by_path.insert(path, st);
    }
    Ok(stats_by_path)
}

pub fn stats_by_path_equal(a: &StatsByPath, b: &StatsByPath) -> bool {
    a.len() == b.len()
        && a.iter().all(|(path, st)| {
            b.get(path)
                .is_some_and(|other| stat_inode_unmodified(st, other))
        })
}

/// For objects that are allocated per section, the parsers of whose settings are in a table of
/// their own which `ltype` is an index into.
pub fn config_section_parse<T>(
    parsers: &[ConfigItem<T>],
    c: &ParseContext<'_>,
    object: &mut T,
) -> Result<bool> {
    let e = usize::try_from(c.ltype)
        .ok()
        .and_then(|i| parsers.get(i))
        .ok_or(Errno::EINVAL)?;
    (e.parse)(
        &ParseContext {
            ltype: e.ltype,
            ..*c
        },
        object,
    )
}

/// Where a section begins, the key of what was configured in it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigSection {
    pub filename: String,
    pub line: u32,
}

impl ConfigSection {
    pub fn new(filename: &str, line: u32) -> Self {
        Self {
            filename: filename.into(),
            line,
        }
    }
}

impl<'a> From<&'a ConfigSection> for SyntaxLocation<'a> {
    fn from(s: &'a ConfigSection) -> Self {
        Self {
            unit: None,
            config_file: Some(&s.filename),
            config_line: s.line,
        }
    }
}

/// A line that no section of the file (or of any, if `None`) begins at, for a section made up by
/// the program.
pub fn by_section_find_unused_line<'a>(
    sections: impl IntoIterator<Item = &'a ConfigSection>,
    filename: Option<&str>,
) -> Result<u32> {
    let lines = sections
        .into_iter()
        .filter(|s| filename.is_none_or(|f| f == s.filename))
        .map(|s| s.line);
    lines.max().unwrap_or(0).checked_add(1).ok_or(Errno::EFBIG)
}

/// `DEFINE_CONFIG_PARSE_PTR()`: any setting that a function can parse.
#[track_caller]
pub fn config_parse_value<T>(
    c: &ParseContext<'_>,
    data: &mut T,
    parse: impl FnOnce(&str) -> Result<T>,
) -> Result<bool> {
    match parse(c.rvalue) {
        Ok(v) => {
            *data = v;
            Ok(true)
        }
        Err(e) => c.parse_error(e),
    }
}

/// `DEFINE_CONFIG_PARSE_ENUM()`, to be used with the functions made by `string_table!`.
#[track_caller]
pub fn config_parse_enum<T>(
    c: &ParseContext<'_>,
    data: &mut T,
    from_string: impl FnOnce(&str) -> Option<T>,
) -> Result<bool> {
    config_parse_value(c, data, |s| from_string(s).ok_or(Errno::EINVAL))
}

/// `DEFINE_CONFIG_PARSE_ENUM_WITH_DEFAULT()`: the empty string stands for the default.
#[track_caller]
pub fn config_parse_enum_with_default<T>(
    c: &ParseContext<'_>,
    data: &mut T,
    from_string: impl FnOnce(&str) -> Option<T>,
    default: T,
) -> Result<bool> {
    config_parse_value(c, data, |s| {
        if s.is_empty() {
            Ok(default)
        } else {
            from_string(s).ok_or(Errno::EINVAL)
        }
    })
}

/// `DEFINE_CONFIG_PARSE_ENUMV()`: replaces the list by the valid ones among the words.
pub fn config_parse_enumv<T: PartialEq>(
    c: &ParseContext<'_>,
    data: &mut Vec<T>,
    from_string: impl Fn(&str) -> Option<T>,
) -> Result<bool> {
    let mut l = Vec::new();
    let mut p = Some(c.rvalue);
    loop {
        let en = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(en)) => en,
            Ok(None) => break,
            Err(e) => return c.parse_error(e),
        };
        match from_string(&en) {
            None => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    Errno::EINVAL,
                    "Failed to parse {en} in {}=, ignoring.",
                    c.lvalue
                );
            }
            Some(x) if l.contains(&x) => {
                conf_log!(
                    c,
                    LOG_NOTICE,
                    "Duplicate entry {en} in {}=, ignoring.",
                    c.lvalue
                );
            }
            Some(x) => l.push(x),
        }
    }
    *data = l;
    Ok(true)
}

macro_rules! define_parser {
    ($($name:ident $type:ty, $parse:expr;)*) => {
        $(pub fn $name(c: &ParseContext<'_>, data: &mut $type) -> Result<bool> {
            config_parse_value(c, data, $parse)
        })*
    };
}

define_parser! {
    config_parse_int i32, safe_atoi;
    config_parse_long i64, safe_atoi64;
    config_parse_uint8 u8, safe_atou8;
    config_parse_uint16 u16, safe_atou16;
    config_parse_uint32 u32, safe_atou;
    config_parse_int32 i32, safe_atoi;
    config_parse_uint64 u64, safe_atou64;
    config_parse_unsigned u32, safe_atou;
    config_parse_double f64, safe_atod;
    config_parse_nsec Nsec, parse_nsec;
    config_parse_sec Usec, parse_sec;
    config_parse_sec_def_infinity Usec, parse_sec_def_infinity;
    config_parse_sec_fix_0 Usec, parse_sec_fix_0;
    config_parse_mode libc::mode_t, parse_mode;
    config_parse_pid libc::pid_t, parse_pid;
    config_parse_iec_size u64, |s| parse_size(s, 1024);
    config_parse_iec_size_long i64, |s| i64::try_from(parse_size(s, 1024)?).map_err(|_e| Errno::ERANGE);
    config_parse_si_uint64 u64, |s| parse_size(s, 1000);
    config_parse_iec_uint64 u64, |s| parse_size(s, 1024);
    config_parse_iec_uint64_infinity u64, |s| if s == "infinity" { Ok(u64::MAX) } else { parse_size(s, 1024) };
    config_parse_percent i32, parse_percent;
    config_parse_permille u32, |s| parse_permille(s).map(|v| v as u32);
    config_parse_permyriad i32, parse_permyriad;
}

/// `ltype` tells whether a bad value is an error, `ENOEXEC`.
pub fn config_parse_bool(c: &ParseContext<'_>, data: &mut bool) -> Result<bool> {
    let fatal = c.ltype != 0;
    match parse_boolean(c.rvalue) {
        Ok(b) => {
            *data = b;
            Ok(true)
        }
        Err(e) => c
            .parse_error_full(Some(e), fatal)
            .map_err(|_e| Errno::ENOEXEC),
    }
}

/// `ltype` is the flag to change.
pub fn config_parse_uint32_flag(c: &ParseContext<'_>, data: &mut u32) -> Result<bool> {
    parse_flag(c, data, false)
}

/// `ltype` is the flag to change, which is set by a false value.
pub fn config_parse_uint32_invert_flag(c: &ParseContext<'_>, data: &mut u32) -> Result<bool> {
    parse_flag(c, data, true)
}

#[track_caller]
fn parse_flag(c: &ParseContext<'_>, data: &mut u32, invert: bool) -> Result<bool> {
    let flag = c.ltype as u32;
    let old = *data;
    config_parse_value(c, data, |s| {
        let b = !s.is_empty() && parse_boolean(s)?;
        Ok(if b != invert { old | flag } else { old & !flag })
    })
}

/// A boolean, or `None` for the empty string.
pub fn config_parse_tristate(c: &ParseContext<'_>, data: &mut Option<bool>) -> Result<bool> {
    config_parse_value(c, data, |s| {
        if s.is_empty() {
            Ok(None)
        } else {
            parse_boolean(s).map(Some)
        }
    })
}

/// The empty string removes the value. `ltype` has [`ConfigParseStringFlags`].
pub fn config_parse_string(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    let flags = ConfigParseStringFlags::from_bits_truncate(c.ltype);
    if c.rvalue.is_empty() {
        *data = None;
        return Ok(true);
    }
    if flags.contains(ConfigParseStringFlags::SAFE)
        && !string_is_safe(c.rvalue, StringSafeFlags::ALLOW_GLOBS)
    {
        let escaped = cescape(c.rvalue);
        conf_log!(
            c,
            LOG_WARNING,
            "Specified string contains unsafe characters, ignoring: {escaped}"
        );
        return Ok(false);
    }
    if flags.contains(ConfigParseStringFlags::ASCII) && !ascii_is_valid(c.rvalue) {
        let escaped = cescape(c.rvalue);
        conf_log!(
            c,
            LOG_WARNING,
            "Specified string contains invalid ASCII characters, ignoring: {escaped}"
        );
        return Ok(false);
    }
    *data = Some(c.rvalue.into());
    Ok(true)
}

/// `ltype` tells whether a bad value is an error, `ENOEXEC`.
pub fn config_parse_path(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    let fatal = c.ltype != 0;
    if c.rvalue.is_empty() {
        *data = None;
        return Ok(true);
    }
    let mut flags = PathSimplifyWarnFlags::CHECK_ABSOLUTE;
    flags.set(PathSimplifyWarnFlags::CHECK_FATAL, fatal);
    match path_simplify_and_warn(c.rvalue, flags, c, c.lvalue) {
        Ok(n) => {
            *data = Some(n);
            Ok(true)
        }
        Err(_) if fatal => Err(Errno::ENOEXEC),
        Err(_) => Ok(false),
    }
}

/// Adds to the list, or empties it. `ltype` tells whether duplicates are filtered.
pub fn config_parse_strv(c: &ParseContext<'_>, data: &mut Vec<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(true);
    }
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RETAIN_ESCAPE;
    match crate::strv::strv_split_full(c.rvalue, None, flags) {
        Ok(l) => {
            strv_extend_strv(data, &l, c.ltype != 0);
            Ok(true)
        }
        Err(e) => c.parse_error(e),
    }
}

/// Why a setting has no effect, the `ltype` of [`config_parse_warn_compat`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Disabled {
    Configuration,
    Legacy,
    Experimental,
}

pub fn config_parse_warn_compat<T>(c: &ParseContext<'_>, _: &mut T) -> Result<bool> {
    let (level, reason) = match c.ltype {
        0 => (LOG_DEBUG, "has been disabled at compile time"),
        1 => (LOG_INFO, "has been removed"),
        _ => (LOG_INFO, "has not yet been enabled"),
    };
    conf_log!(
        c,
        level,
        "Support for option {}= {reason} and it is ignored",
        c.lvalue
    );
    Ok(false)
}

/// For settings that are known but not of interest, where upstream's tables have NULL.
pub fn config_parse_noop<T>(_: &ParseContext<'_>, _: &mut T) -> Result<bool> {
    Ok(false)
}

/// Keeps the facility that is there. Negative stands for unset.
pub fn config_parse_log_level(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    let old = *data;
    config_parse_value(c, data, |s| {
        let x = log_level_from_string(s).ok_or(Errno::EINVAL)?;
        // If it was not initialized so far, assume facility zero.
        Ok(if old < 0 {
            x
        } else {
            (old & libc::LOG_FACMASK) | x
        })
    })
}

/// Keeps the level that is there.
pub fn config_parse_log_facility(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    let level = *data & libc::LOG_PRIMASK;
    config_parse_enum(c, data, |s| {
        log_facility_unshifted_from_string(s).map(|facility| facility << 3 | level)
    })
}

pub fn config_parse_signal(c: &ParseContext<'_>, data: &mut i32) -> Result<bool> {
    config_parse_value(c, data, signal_from_string)
}

/// `ltype` is the resource, an index into the array.
pub fn config_parse_rlimit(
    c: &ParseContext<'_>,
    data: &mut [Option<libc::rlimit>; RLIMIT_MAX],
) -> Result<bool> {
    match rlimit_parse(c.ltype as u32, c.rvalue) {
        Ok(limit) => {
            data[c.ltype as usize] = Some(limit);
            Ok(true)
        }
        Err(Errno::EILSEQ) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EILSEQ,
                "Soft resource limit chosen higher than hard limit, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
        Err(e) => c.parse_error(e),
    }
}

/// The empty string is unset, `PERSONALITY_INVALID`.
pub fn config_parse_personality(c: &ParseContext<'_>, data: &mut u64) -> Result<bool> {
    let personality = if c.rvalue.is_empty() {
        Some(PERSONALITY_INVALID)
    } else {
        personality_from_string(c.rvalue)
    };
    match personality {
        Some(p) => {
            *data = p;
            Ok(true)
        }
        None => c.parse_error_full(None, false),
    }
}

/// The empty string is 0.
pub fn config_parse_ip_port(c: &ParseContext<'_>, data: &mut u16) -> Result<bool> {
    config_parse_value(c, data, |s| {
        if s.is_empty() {
            Ok(0)
        } else {
            parse_ip_port(s)
        }
    })
}

/// `ltype` is the address family.
pub fn config_parse_mtu(c: &ParseContext<'_>, data: &mut u32) -> Result<bool> {
    match parse_mtu(c.ltype, c.rvalue) {
        Ok(v) => {
            *data = v;
            Ok(true)
        }
        Err(Errno::ERANGE) => {
            let min = if c.ltype == libc::AF_INET6 {
                IPV6_MIN_MTU
            } else {
                IPV4_MIN_MTU
            };
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ERANGE,
                "Maximum transfer unit (MTU) value out of range. Permitted range is {min}…{}, ignoring: {}",
                u32::MAX,
                c.rvalue
            );
            Ok(false)
        }
        Err(e) => c.parse_error(e),
    }
}

/// The value of the ethernet header, `None` for the empty string.
pub fn config_parse_vlanprotocol(c: &ParseContext<'_>, data: &mut Option<u16>) -> Result<bool> {
    *data = match c.rvalue {
        "" => None,
        "802.1ad" | "802.1AD" => Some(libc::ETH_P_8021AD as u16),
        "802.1q" | "802.1Q" => Some(libc::ETH_P_8021Q as u16),
        _ => return c.parse_error_full(None, false),
    };
    Ok(true)
}

/// Out of range values are an error unless `ignoring`.
pub fn config_parse_unsigned_bounded(
    c: &ParseContext<'_>,
    min: u32,
    max: u32,
    ignoring: bool,
    data: &mut u32,
) -> Result<bool> {
    match safe_atou_bounded(c.rvalue, min, max) {
        Ok(v) => {
            *data = v;
            Ok(true)
        }
        Err(Errno::ERANGE) => {
            let suffix = if ignoring { ", ignoring" } else { "" };
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ERANGE,
                "Invalid '{}={}', allowed range is {min}..{max}{suffix}.",
                c.lvalue,
                c.rvalue
            );
            if ignoring {
                Ok(false)
            } else {
                Err(Errno::ERANGE)
            }
        }
        Err(e) => c.parse_error_full(Some(e), !ignoring),
    }
}

pub fn config_parse_loadavg(c: &ParseContext<'_>, data: &mut LoadAvg) -> Result<bool> {
    config_parse_value(c, data, |s| {
        let r = parse_permyriad(s)? as u64;
        store_loadavg_fixed_point(r / 100, r % 100)
    })
}

pub fn config_parse_id128(c: &ParseContext<'_>, data: &mut Id128) -> Result<bool> {
    match id128_from_string_nonzero(c.rvalue) {
        Ok(id) => {
            *data = id;
            Ok(true)
        }
        Err(Errno::ENXIO) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::ENXIO,
                "128-bit ID/UUID is all 0, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
        Err(e) => c.parse_error(e),
    }
}

/// The empty string removes the value, anything else is parsed.
#[track_caller]
fn parse_or_reset<T>(
    c: &ParseContext<'_>,
    data: &mut Option<T>,
    parse: impl FnOnce(&str) -> Result<T>,
) -> Result<bool> {
    config_parse_value(c, data, |s| {
        if s.is_empty() {
            Ok(None)
        } else {
            parse(s).map(Some)
        }
    })
}

pub fn config_parse_calendar(
    c: &ParseContext<'_>,
    data: &mut Option<CalendarSpec>,
) -> Result<bool> {
    parse_or_reset(c, data, calendar_spec_from_string)
}

pub fn config_parse_timezone(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    parse_or_reset(c, data, |s| {
        verify_timezone(s, LOG_WARNING).map(|()| s.into())
    })
}

pub fn config_parse_ifname(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    if !c.rvalue.is_empty() && !ifname_valid(c.rvalue) {
        conf_log!(
            c,
            LOG_WARNING,
            "Interface name is not valid or too long, ignoring assignment: {}",
            c.rvalue
        );
        return Ok(false);
    }
    *data = Some(c.rvalue).filter(|s| !s.is_empty()).map(Into::into);
    Ok(true)
}

/// Calls `f` for every word, until it fails or the quoting is broken.
fn for_each_word(c: &ParseContext<'_>, mut f: impl FnMut(String)) -> Result<bool> {
    let mut p = Some(c.rvalue);
    loop {
        match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => f(word),
            Ok(None) => return Ok(true),
            Err(e) => return c.parse_error(e),
        }
    }
}

/// Adds to the list, or empties it. `ltype` has [`IfnameValidFlags`].
pub fn config_parse_ifnames(c: &ParseContext<'_>, data: &mut Vec<String>) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(true);
    }
    let flags = IfnameValidFlags::from_bits_truncate(c.ltype as u32);
    let mut names = Vec::new();
    let complete = for_each_word(c, |word| {
        if ifname_valid_full(&word, flags) {
            names.push(word);
        } else {
            conf_log!(
                c,
                LOG_WARNING,
                "Interface name is not valid or too long, ignoring assignment: {word}"
            );
        }
    })?;
    if complete {
        strv_extend_strv(data, &names, true);
    }
    Ok(complete)
}

/// `ltype` tells whether numbers without a name are accepted. The empty string is 0.
pub fn config_parse_ip_protocol(c: &ParseContext<'_>, data: &mut u8) -> Result<bool> {
    let r = if c.rvalue.is_empty() {
        Ok(0)
    } else {
        parse_ip_protocol_full(c.rvalue, c.ltype != 0)
    };
    match r.map(u8::try_from) {
        Ok(Ok(protocol)) => {
            *data = protocol;
            Ok(true)
        }
        Ok(Err(_)) => {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid '{}={}', allowed range is 0..255, ignoring.",
                c.lvalue,
                c.rvalue
            );
            Ok(false)
        }
        Err(e) => c.parse_error(e),
    }
}

/// `ltype` is the address family.
pub fn config_parse_in_addr_non_null(
    c: &ParseContext<'_>,
    data: &mut Option<IpAddr>,
) -> Result<bool> {
    let mut address = None;
    if !parse_or_reset(c, &mut address, |s| in_addr_from_string(c.ltype, s))? {
        return Ok(false);
    }
    if address.is_some_and(in_addr_is_null) {
        conf_log!(
            c,
            LOG_WARNING,
            "{}= cannot be the ANY address, ignoring: {}",
            c.lvalue,
            c.rvalue
        );
        return Ok(false);
    }
    *data = address;
    Ok(true)
}

pub fn config_parse_in_addr_data(c: &ParseContext<'_>, data: &mut Option<IpAddr>) -> Result<bool> {
    parse_or_reset(c, data, in_addr_from_string_auto)
}

/// `ltype` tells whether to warn about a missing prefix length.
pub fn config_parse_in_addr_prefix(
    c: &ParseContext<'_>,
    data: &mut Option<InAddrPrefix>,
) -> Result<bool> {
    parse_or_reset(c, data, |s| {
        let mode = if c.ltype != 0 {
            InAddrPrefixLenMode::Refuse
        } else {
            InAddrPrefixLenMode::Full
        };
        match in_addr_prefix_from_string_auto_full(s, mode) {
            Err(Errno::ENOANO) => {
                let p = in_addr_prefix_from_string_auto(s)?;
                conf_log!(
                    c,
                    LOG_WARNING,
                    "{}={s} is specified without prefix length. Assuming the prefix length is {}. Please specify the prefix length explicitly.",
                    c.lvalue,
                    p.prefixlen
                );
                Ok(p)
            }
            r => r,
        }
    })
}

/// As upstream's `ltype`: 0 for the lengths that are known, negative for any, or the length.
fn expected_length(ltype: i32) -> HwAddrLength {
    match usize::try_from(ltype) {
        Ok(0) => HwAddrLength::Known,
        Ok(n) => HwAddrLength::Exactly(n),
        Err(_) => HwAddrLength::Any,
    }
}

/// `ltype` is the length, 0 for those of known kinds of addresses, or -1 for any.
pub fn config_parse_hw_addr(c: &ParseContext<'_>, data: &mut Option<HwAddrData>) -> Result<bool> {
    parse_or_reset(c, data, |s| parse_hw_addr_full(s, expected_length(c.ltype)))
}

/// Adds to the set, or empties it. `ltype` as for [`config_parse_hw_addr`].
pub fn config_parse_hw_addrs(
    c: &ParseContext<'_>,
    data: &mut IndexSet<HwAddrData>,
) -> Result<bool> {
    parse_address_set(c, data, "hardware", |s| {
        parse_hw_addr_full(s, expected_length(c.ltype))
    })
}

pub fn config_parse_ether_addr(c: &ParseContext<'_>, data: &mut Option<EtherAddr>) -> Result<bool> {
    parse_or_reset(c, data, parse_ether_addr)
}

/// Adds to the set, or empties it.
pub fn config_parse_ether_addrs(
    c: &ParseContext<'_>,
    data: &mut IndexSet<EtherAddr>,
) -> Result<bool> {
    parse_address_set(c, data, "MAC", parse_ether_addr)
}

fn parse_address_set<T: Hash + Eq>(
    c: &ParseContext<'_>,
    data: &mut IndexSet<T>,
    kind: &str,
    parse: impl Fn(&str) -> Result<T>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        data.clear();
        return Ok(true);
    }
    for_each_word(c, |word| match parse(&word) {
        Ok(address) => {
            data.insert(address);
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Not a valid {kind} address, ignoring: {word}"
            );
        }
    })
}

#[cfg(test)]
#[path = "tests/conf_parser.rs"]
mod tests;
