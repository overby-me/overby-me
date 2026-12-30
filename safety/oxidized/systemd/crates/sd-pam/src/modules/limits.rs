//! `pam_limits.c`: /etc/security/limits.conf and the files in limits.d. Whether somebody has too many sessions is asked in /run/systemd/sessions.

use std::ffi::c_int;
use std::path::Path;

use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::pam_util::*;
use sd_basic::sd_login::{sd_get_sessions, sd_session_get_class, sd_session_get_username};
use sd_basic::user_util::{Passwd, getgrgid_malloc, getgrnam_malloc};
use sd_basic::{Errno, Result as ErrnoResult};

use super::{Call, account, in_group, strtol, strtoul};
use crate::Directories;
use crate::dispatch::{Choice, write_audit};

const AUDIT_ANOM_LOGIN_SESSIONS: c_int = 2102;

/// Who has set a limit. A line for something more specific, which comes first here, counts more than one for all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    User,
    Group,
    AllGroup,
    All,
    Default,
    Kernel,
    None,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::User => "USER",
            Self::Group => "GROUP",
            Self::AllGroup => "ALLGROUP",
            Self::All => "ALL",
            Self::Default => "DEFAULT",
            Self::Kernel => "KERNEL",
            Self::None => "NONE",
        }
    }
}

const N_LIMITS: usize = 16;

/// By their number. The second name is that in /proc/PID/limits.
const LIMITS: [(&str, &str); N_LIMITS] = [
    ("cpu", "Max cpu time"),
    ("fsize", "Max file size"),
    ("data", "Max data size"),
    ("stack", "Max stack size"),
    ("core", "Max core file size"),
    ("rss", "Max resident set"),
    ("nproc", "Max processes"),
    ("nofile", "Max open files"),
    ("memlock", "Max locked memory"),
    ("as", "Max address space"),
    ("locks", "Max file locks"),
    ("sigpending", "Max pending signals"),
    ("msgqueue", "Max msgqueue size"),
    ("nice", "Max nice priority"),
    ("rtprio", "Max realtime priority"),
    ("rttime", "Max realtime timeout"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Limit(libc::__rlimit_resource_t),
    MaxLogins,
    MaxSysLogins,
    Priority,
    NoNewPrivileges,
}

impl Item {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "maxlogins" => Self::MaxLogins,
            "maxsyslogins" => Self::MaxSysLogins,
            "priority" => Self::Priority,
            "nonewprivs" => Self::NoNewPrivileges,
            _ => {
                let i = LIMITS.iter().position(|(n, _)| *n == name)?;
                Self::Limit(i as libc::__rlimit_resource_t)
            }
        })
    }
}

#[derive(Clone, Copy)]
struct Limit {
    supported: bool,
    soft: Source,
    hard: Source,
    value: libc::rlimit,
}

struct Limits {
    login_limit: c_int,
    login_source: Source,
    all_logins: bool,
    login_group: Option<String>,
    priority: c_int,
    no_new_privileges: bool,
    limits: [Limit; N_LIMITS],
}

#[derive(Default)]
struct Options {
    debug: bool,
    no_audit: bool,
    set_all: bool,
    early: bool,
    file: Option<String>,
}

fn parse_args(call: &Call) -> Options {
    let mut o = Options::default();
    for arg in call.args() {
        match arg.as_str() {
            "debug" => o.debug = true,
            "utmp_early" => o.early = true,
            "noaudit" => o.no_audit = true,
            "set_all" => o.set_all = true,
            _ => match arg.strip_prefix("conf=") {
                Some(f) => o.file = Some(f.to_owned()),
                None => call.log(LOG_ERR, &format!("unknown option: {arg}")),
            },
        }
    }
    o
}

fn getrlimit(resource: libc::__rlimit_resource_t) -> ErrnoResult<libc::rlimit> {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: room for one.
    Errno::result(unsafe { libc::getrlimit(resource, &raw mut l) })?;
    Ok(l)
}

/// `parse_kernel_limits()`: what PID 1 got from the kernel. The names have blanks in them, so the values are taken from the end of a line.
fn parse_kernel_limits(call: &Call, debug: bool, limits: &mut [Limit; N_LIMITS]) {
    let contents = match std::fs::read_to_string("/proc/1/limits") {
        Ok(c) => c,
        Err(e) => {
            let e = sd_basic::errno::errno_of(&e);
            let message = format!(
                "Could not read /proc/1/limits ({}), using PAM defaults",
                e.desc()
            );
            return call.log(LOG_WARNING, &message);
        }
    };
    let mut width = None;
    for line in contents.split('\n') {
        if width.is_none() && line.starts_with("Limit") {
            width = Some(line.len());
            continue;
        }
        // Only a line of full length has a unit at its end.
        let last_word = |rest: &mut &str| {
            let trimmed = rest.trim_end_matches(' ');
            let at = trimmed.rfind(' ').filter(|i| *i > 0)?;
            let (before, word) = trimmed.split_at(at);
            *rest = before;
            Some(word[1..].to_owned())
        };
        let mut rest = line;
        if Some(line.len()) == width && last_word(&mut rest).is_none() {
            continue;
        }
        let (Some(hard), Some(soft)) = (last_word(&mut rest), last_word(&mut rest)) else {
            continue;
        };
        let name = rest.trim_end_matches(' ');
        let Some(i) = LIMITS.iter().position(|(_, n)| *n == name) else {
            if debug {
                call.log(
                    LOG_DEBUG,
                    &format!("Unknown kernel rlimit '{name}' ignored"),
                );
            }
            continue;
        };
        let value = |s: &str| {
            if s == "unlimited" {
                libc::RLIM_INFINITY
            } else {
                strtoul(s, 10).0
            }
        };
        limits[i].value = libc::rlimit {
            rlim_cur: value(&soft),
            rlim_max: value(&hard),
        };
        (limits[i].soft, limits[i].hard) = (Source::Kernel, Source::Kernel);
    }
}

impl Limits {
    /// `init_limits()`
    fn new(call: &Call, o: &Options) -> ErrnoResult<Self> {
        let mut limits = [Limit {
            supported: false,
            soft: Source::None,
            hard: Source::None,
            value: libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            },
        }; N_LIMITS];
        let mut result = Ok(());
        for (i, l) in limits.iter_mut().enumerate() {
            match getrlimit(i as libc::__rlimit_resource_t) {
                Ok(value) => (l.supported, l.value) = (true, value),
                Err(Errno::EINVAL) => {}
                Err(e) => result = Err(e),
            }
        }
        if o.set_all {
            parse_kernel_limits(call, o.debug, &mut limits);
            for (l, (name, _)) in limits.iter().zip(&LIMITS) {
                if l.supported && (l.soft == Source::None || l.hard == Source::None) {
                    let message =
                        format!("Did not find kernel RLIMIT for {name}, using PAM default");
                    call.log(LOG_WARNING, &message);
                }
            }
        }
        Errno::clear();
        // SAFETY: a plain call. -1 can be the priority, too.
        let priority = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        if priority == -1 && Errno::last() != Errno::from_raw(0) {
            result = Err(Errno::last());
        }
        result?;
        Ok(Self {
            login_limit: -2,
            login_source: Source::None,
            all_logins: false,
            login_group: None,
            priority,
            no_new_privileges: false,
            limits,
        })
    }

    /// `process_limit()`
    fn process(
        &mut self,
        call: &Call,
        debug: bool,
        source: Source,
        kind: &str,
        item: &str,
        value: &str,
    ) {
        if debug {
            let message = format!(
                "process_limit: processing {kind} {item} {value} for {}",
                source.name()
            );
            call.log(LOG_DEBUG, &message);
        }
        let Some(what) = Item::from_name(item) else {
            return call.log(LOG_DEBUG, &format!("unknown limit item '{item}'"));
        };
        let (soft, hard) = match kind {
            "soft" => (true, false),
            "hard" => (false, true),
            "-" => (true, true),
            _ if matches!(
                what,
                Item::MaxLogins | Item::MaxSysLogins | Item::NoNewPrivileges
            ) =>
            {
                (false, false)
            }
            _ => return call.log(LOG_DEBUG, &format!("unknown limit type '{kind}'")),
        };
        let wrong = || {
            let message =
                format!("wrong limit value '{value}' for limit item '{item}' of type '{kind}'");
            call.log(LOG_WARNING, &message);
        };

        const NICE: Item = Item::Limit(libc::RLIMIT_NICE);
        let unlimited = matches!(value, "-1" | "-" | "unlimited" | "infinity");
        let (mut number, mut limit) = (0, 0);
        if what == Item::NoNewPrivileges {
            match value {
                "0" => {}
                "1" => number = 1,
                // It counts as 0 nevertheless.
                _ => wrong(),
            }
        } else if unlimited && what != Item::Priority && what != NICE {
            (number, limit) = (-1, libc::RLIM_INFINITY);
        } else if !matches!(what, Item::Limit(_)) || what == NICE {
            let (n, rest, _) = strtol(value, 10);
            number = n.clamp(c_int::MIN.into(), c_int::MAX.into()) as c_int;
            if number == 0 && rest.len() == value.len() {
                return wrong();
            }
        } else {
            let (n, rest, _) = strtoul(value, 10);
            limit = n;
            if limit == 0 && rest.len() == value.len() {
                return wrong();
            }
        }

        if matches!(source, Source::All | Source::AllGroup) && what != Item::MaxLogins {
            if debug {
                call.log(LOG_DEBUG, "'%' domain valid for maxlogins type only");
            }
            return;
        }

        let resource = match what {
            Item::Priority => {
                self.priority = number;
                return;
            }
            Item::NoNewPrivileges => {
                self.no_new_privileges = number != 0;
                return;
            }
            Item::MaxLogins | Item::MaxSysLogins => {
                if self.login_source >= source {
                    self.all_logins = what == Item::MaxSysLogins;
                    self.login_limit = number;
                    self.login_source = source;
                }
                return;
            }
            Item::Limit(resource) => resource,
        };
        let scale = |by: u64| {
            if limit == libc::RLIM_INFINITY || limit >= libc::RLIM_INFINITY / by {
                libc::RLIM_INFINITY
            } else {
                limit * by
            }
        };
        limit = match resource {
            libc::RLIMIT_CPU => scale(60),
            libc::RLIMIT_FSIZE
            | libc::RLIMIT_DATA
            | libc::RLIMIT_STACK
            | libc::RLIMIT_CORE
            | libc::RLIMIT_RSS
            | libc::RLIMIT_MEMLOCK
            | libc::RLIMIT_AS => scale(1024),
            libc::RLIMIT_NICE => (20 - number.clamp(-20, 19)).unsigned_abs().into(),
            libc::RLIMIT_NOFILE if limit == libc::RLIM_INFINITY => match max_open_files() {
                Some(n) => {
                    if debug {
                        call.log(LOG_DEBUG, &format!("Setting \"nofile\" limit to {n}"));
                    }
                    n
                }
                None => {
                    call.log(LOG_WARNING, "Cannot set \"nofile\" to a sensible value");
                    limit
                }
            },
            _ => limit,
        };
        let l = &mut self.limits[resource as usize];
        if soft {
            if l.soft < source {
                return;
            }
            (l.value.rlim_cur, l.soft) = (limit, source);
        }
        if hard && l.hard >= source {
            (l.value.rlim_max, l.hard) = (limit, source);
        }
    }
}

/// `value_from_file()`
fn max_open_files() -> Option<u64> {
    let contents = std::fs::read_to_string("/proc/sys/fs/nr_open").ok()?;
    let (n, rest, fits) = strtoul(&contents, 10);
    (rest.len() < contents.len() && fits).then_some(n)
}

/// What stands in the first column for IDs, both ends of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Range {
    None,
    One(u32),
    From(u32),
    Between(u32, u32),
}

impl Range {
    /// `parse_uid_range()`
    fn parse(call: &Call, domain: &str) -> Result<Self, ()> {
        let Some((first, last)) = domain.split_once(':') else {
            return Ok(Self::None);
        };
        let number = |s: &str, which: &str| {
            let (n, rest, fits) = strtoul(s, 10);
            if fits && rest.len() < s.len() && rest.is_empty() {
                // As in C, larger numbers are cut off.
                return Ok(n as u32);
            }
            call.log(
                LOG_DEBUG,
                &format!("wrong {which}_uid/gid value in '{domain}'"),
            );
            Err(())
        };
        let first = first.strip_prefix(['@', '%']).unwrap_or(first);
        if first.is_empty() {
            return if last.is_empty() {
                Err(())
            } else {
                Ok(Self::One(number(last, "max")?))
            };
        }
        let min = number(first, "min")?;
        if last.is_empty() {
            return Ok(Self::From(min));
        }
        Ok(Self::Between(min, number(last, "max")?))
    }

    fn contains(self, id: u32) -> bool {
        match self {
            Self::None => false,
            Self::One(n) => id == n,
            Self::From(min) => id >= min,
            Self::Between(min, max) => (min..=max).contains(&id),
        }
    }
}

/// Whether the user is in the group that is meant, by its name or by its ID.
fn is_member(user: &Passwd, range: Range, name: &str) -> bool {
    match range {
        Range::None => in_group(user, getgrnam_malloc(name).ok().as_ref()),
        Range::One(gid) => in_group(user, getgrgid_malloc(gid).ok().as_ref()),
        // Only the first group of the user is compared with a range.
        r => r.contains(user.gid),
    }
}

/// `split()`: three words, and the rest of the line without blanks around it.
fn split(line: &str) -> [&str; 4] {
    let blank = |c| c == ' ' || c == '\t';
    let mut rest = line;
    let mut word = || {
        rest = rest.trim_start_matches(blank);
        let (word, after) = rest.split_at(rest.find(blank).unwrap_or(rest.len()));
        // Without the blank that ends it.
        rest = after.get(1..).unwrap_or_default();
        word
    };
    let (domain, kind, item) = (word(), word(), word());
    [domain, kind, item, rest.trim_matches(blank)]
}

/// `parse_config_file()`: `Ok(false)` if the file says that there are no limits for this user, which ends everything.
fn parse_file(
    call: &Call,
    o: &Options,
    user: &Passwd,
    limits: &mut Limits,
    path: &str,
) -> Result<bool, c_int> {
    if o.debug {
        call.log(LOG_DEBUG, &format!("reading settings from '{path}'"));
    }
    let contents = match std::fs::read(path) {
        Ok(c) => c,
        Err(e) => {
            let e = sd_basic::errno::errno_of(&e);
            if e == Errno::ENOENT && o.file.is_none() {
                return Ok(true);
            }
            let message = format!("cannot read settings from {path}: {}", e.desc());
            call.log(LOG_WARNING, &message);
            return Err(PAM_SERVICE_ERR);
        }
    };
    let contents = String::from_utf8_lossy(&contents);
    for (number, line) in contents.split('\n').enumerate() {
        let line = line.split(['#', '\0']).next().unwrap_or_default();
        let line = line.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
        if line.is_empty() {
            continue;
        }
        let [domain, kind, item, value] = split(line);
        let missing = [domain, kind, item, value]
            .iter()
            .filter(|s| s.is_empty())
            .count();
        let kind = kind.to_ascii_lowercase();
        let Ok(range) = Range::parse(call, domain) else {
            let message = format!("invalid uid range '{domain}' - skipped");
            call.log(LOG_WARNING, &message);
            continue;
        };
        let group = domain.strip_prefix('@');

        if missing == 2 && kind.starts_with('-') {
            let applies = match group {
                _ if domain == user.name => true,
                Some(name) => is_member(user, range, name),
                None => range.contains(user.uid),
            };
            if applies {
                if o.debug {
                    let of = group.filter(|_| domain != user.name);
                    let of = of.map_or_else(String::new, |g| format!(" in group '{g}'"));
                    call.log(LOG_DEBUG, &format!("no limits for '{}'{of}", user.name));
                }
                return Ok(false);
            }
            continue;
        }
        if missing != 0 {
            let message = format!("invalid line {} in '{path}' - skipped", number + 1);
            call.log(LOG_WARNING, &message);
            continue;
        }

        let source = if domain == user.name {
            Some(Source::User)
        } else if let Some(name) = domain.strip_prefix(['@', '%']) {
            if o.debug {
                let message = format!("checking if {} is in group {name}", user.name);
                call.log(LOG_DEBUG, &message);
            }
            match range {
                _ if group.is_some() => is_member(user, range, name).then_some(Source::Group),
                Range::None if name.is_empty() => Some(Source::All),
                Range::From(_) | Range::Between(..) => {
                    let message = "range unsupported for %group matching - ignored";
                    call.log(LOG_WARNING, message);
                    None
                }
                _ if !is_member(user, range, name) => None,
                Range::One(gid) => {
                    limits.login_group = getgrgid_malloc(gid).ok().map(|g| g.name);
                    Some(Source::AllGroup)
                }
                Range::None => {
                    limits.login_group = Some(name.to_owned());
                    Some(Source::AllGroup)
                }
            }
        } else if range == Range::None {
            (domain == "*").then_some(Source::Default)
        } else {
            range.contains(user.uid).then_some(Source::User)
        };
        if let Some(source) = source {
            let (item, value) = (item.to_ascii_lowercase(), value.to_ascii_lowercase());
            limits.process(call, o.debug, source, &kind, &item, &value);
        }
    }
    Ok(true)
}

/// `read_limits_dir()`: by their names, where a file of the administrator stands in for one of the distribution.
fn files_in_directories(d: &Directories) -> Vec<String> {
    let list = |dir: &Path| {
        let pattern = format!("{}/limits.d/*.conf", dir.display());
        sd_basic::glob_util::safe_glob(&pattern, libc::GLOB_ERR).unwrap_or_default()
    };
    let mut files = list(&d.settings);
    let name = |p: &str| p.rsplit('/').next().unwrap_or_default().to_owned();
    if let Some(v) = &d.vendor {
        let own: Vec<String> = files.iter().map(|f| name(f)).collect();
        let vendor = list(&v.join("security"));
        files.extend(vendor.into_iter().filter(|f| !own.contains(&name(f))));
    }
    files.sort_by_key(|f| name(f));
    files
}

/// `check_logins()`: whether there are more than allowed.
fn has_too_many_logins(call: &Call, o: &Options, user: &Passwd, limits: &Limits) -> bool {
    let limit = limits.login_limit;
    if o.debug {
        let message = format!("checking logins for '{}' (maximum of {limit})", user.name);
        call.log(LOG_DEBUG, &message);
    }
    if limit == 1 {
        // The manager of the user has a session as well.
        let message = "Maxlogin limit needs to be 2 or higher with systemd-logind";
        call.log(LOG_WARNING, message);
        return false;
    }
    let sessions = match sd_get_sessions() {
        Ok(s) => s,
        Err(e) => {
            let message = format!("logind error getting session list: {}", e.desc());
            call.log(LOG_ERR, &message);
            return false;
        }
    };
    let mut count = usize::from(!o.early);
    if limits.all_logins || sessions.is_empty() {
        count = sessions.len();
    } else {
        for id in &sessions {
            let class = sd_session_get_class(Some(id));
            if !class.is_ok_and(|c| c.starts_with("user")) {
                continue;
            }
            let Ok(name) = sd_session_get_username(Some(id)) else {
                // Not the error, but the number of sessions, as in C.
                let message = format!(
                    "logind error getting username: Unknown error -{}",
                    sessions.len()
                );
                call.log(LOG_ERR, &message);
                return false;
            };
            let counts = match (limits.login_source, &limits.login_group) {
                (Source::User | Source::Group | Source::Default, _) => name == user.name,
                (Source::AllGroup, Some(group)) => account(&name)
                    .is_some_and(|u| in_group(&u, getgrnam_malloc(group).ok().as_ref())),
                _ => true,
            };
            count += usize::from(counts);
        }
    }
    let too_many = limit >= 0 && count > limit.unsigned_abs() as usize;
    if too_many {
        let message = format!("Too many logins (max {limit}) for {}", user.name);
        call.log(LOG_NOTICE, &message);
    }
    too_many
}

/// `setup_limits()`
fn set_up(call: &Call, o: &Options, user: &Passwd, limits: &mut Limits) -> Result<(), c_int> {
    let mut good = true;
    let mut check = |r: ErrnoResult, what: &str| {
        if let Err(e) = r {
            call.log(LOG_ERR, &format!("Could not set {what}: {}", e.desc()));
            good = false;
        }
    };
    for (i, (l, (name, _))) in limits.limits.iter_mut().zip(&LIMITS).enumerate() {
        if !l.supported || (l.soft == Source::None && l.hard == Source::None) {
            continue;
        }
        l.value.rlim_cur = l.value.rlim_cur.min(l.value.rlim_max);
        let r = sd_basic::rlimit_util::setrlimit(i as libc::__rlimit_resource_t, &l.value);
        check(r, &format!("limit for '{name}'"));
    }
    // SAFETY: a plain call.
    let r = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, limits.priority) };
    check(Errno::result(r).map(drop), "limit for PRIO_PROCESS");

    let too_many = match limits.login_limit {
        _ if user.uid == 0 => false,
        0 => true,
        1.. => {
            let too_many = has_too_many_logins(call, o, user, limits);
            if too_many && !o.no_audit {
                let message = "PAM:pam_limits";
                let _ = write_audit(
                    call.handle,
                    AUDIT_ANOM_LOGIN_SESSIONS,
                    message,
                    PAM_PERM_DENIED,
                );
            }
            too_many
        }
        _ => false,
    };
    if limits.no_new_privileges {
        let r = nix::sys::prctl::set_no_new_privs();
        check(r, "prctl(PR_SET_NO_NEW_PRIVS)");
    }
    if too_many {
        let message = format!("There were too many logins for '{}'.", user.name);
        call.say(PAM_ERROR_MSG, &message);
    }
    if good && !too_many {
        Ok(())
    } else {
        Err(PAM_PERM_DENIED)
    }
}

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    if call.choice == Choice::CloseSession {
        return Ok(());
    }
    let o = parse_args(call);
    let Some(name) = call.handle.item_text(PAM_USER) else {
        call.log(LOG_ERR, "open_session - error recovering username");
        return Err(PAM_SESSION_ERR);
    };
    let Some(user) = account(&name) else {
        if o.debug {
            let message = format!("open_session username '{name}' does not exist");
            call.log(LOG_WARNING, &message);
        }
        return Err(PAM_USER_UNKNOWN);
    };
    let mut limits = Limits::new(call, &o).map_err(|_e| {
        call.log(LOG_ERR, "cannot initialize");
        PAM_ABORT
    })?;

    let files = if let Some(f) = &o.file {
        vec![f.clone()]
    } else {
        let mut files = vec![call.settings("limits.conf").to_string_lossy().into_owned()];
        files.extend(files_in_directories(&call.handle.directories));
        files
    };
    for f in &files {
        let more = parse_file(call, &o, &user, &mut limits, f).inspect_err(|_| {
            let message = format!("error parsing the configuration file: '{f}' ");
            call.log(LOG_ERR, &message);
        })?;
        if !more {
            return Ok(());
        }
    }
    set_up(call, &o, &user, &mut limits)
}
