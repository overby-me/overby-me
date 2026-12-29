//! Asks the policy whether something is allowed, remembers its answers, and reports denials: `selinux_check_access()`.
//!
//! Not a translation of the library's cache (`avc.c`), which is derived from the kernel's. The answers, their meaning and the texts of the
//! reports are the same: the interface is that of `/sys/fs/selinux/access`, and the reports have the form that audit tools look for.

use std::fmt::Write;
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use nix::dir::{Dir, Type};
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use super::status::{selinux_status_open, update};
use super::{
    ask, interface, is_selinux_enabled, lock, read_number, security_deny_unknown,
    security_getenforce,
};
use crate::{Errno, Result};

const CACHE_MAX: usize = 410;
/// How much of a report there is, what is longer is cut off
const REPORT_MAX: usize = 1023;

/// In an answer of the kernel: what is denied is only reported for this context.
const FLAG_PERMISSIVE: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Error,
    /// Something was denied, or granted and is to be reported.
    Avc,
    PolicyLoad,
    SetEnforce,
}

/// Where reports go. Nobody hears them by default.
type Log = fn(LogKind, &str);
/// More about who wanted what
pub type Audit<'a> = &'a dyn Fn() -> String;

struct Class {
    name: Box<str>,
    value: u16,
    permissions: [Option<Box<str>>; 32],
}

#[derive(Clone, Copy)]
struct Decision {
    allowed: u32,
    decided: u32,
    audit_allow: u32,
    audit_deny: u32,
    policy: u32,
    flags: u32,
}

impl Decision {
    /// "allowed decided auditallow auditdeny seqno flags", all but the last two hexadecimal
    fn parse(s: &str) -> Option<Self> {
        let mut words = s.split_ascii_whitespace();
        let mut hex = || u32::from_str_radix(words.next()?, 16).ok();
        let (allowed, decided, audit_allow, audit_deny) = (hex()?, hex()?, hex()?, hex()?);
        let policy = words.next()?.parse().ok()?;
        let flags = words.next().and_then(|w| u32::from_str_radix(w, 16).ok());
        Some(Self {
            allowed,
            decided,
            audit_allow,
            audit_deny,
            policy,
            flags: flags.unwrap_or(0),
        })
    }
}

/// Who, what, and the class of that
type Key = (Box<str>, Box<str>, u16);

struct Cache {
    enforcing: bool,
    /// Answers of older policies are not to be used.
    policy: u32,
    decisions: IndexMap<Key, Decision>,
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);
static CLASSES: Mutex<Vec<Arc<Class>>> = Mutex::new(Vec::new());
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

pub fn set_log(log: Option<Log>) {
    *lock(&LOG) = log;
}

fn report(kind: LogKind, message: &str) {
    let log = *lock(&LOG);
    if let Some(log) = log {
        log(kind, message);
    }
}

fn discover_class(name: &str) -> Result<Class> {
    if name.contains('/') {
        return Err(Errno::EINVAL);
    }
    let value = read_number(&format!("class/{name}/index"))?;
    let value = u16::try_from(value).map_err(|_e| Errno::EINVAL)?;

    let mut permissions = [const { None }; 32];
    let path = interface(&format!("class/{name}/perms"))?;
    let mut dir = Dir::open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    for entry in dir.iter() {
        let entry = entry?;
        if entry.file_type() == Some(Type::Directory)
            || entry.file_name().to_bytes().starts_with(b".")
        {
            continue;
        }
        let permission = entry.file_name().to_str().map_err(|_e| Errno::EINVAL)?;
        let n = read_number(&format!("class/{name}/perms/{permission}"))?;
        let n = usize::try_from(n).ok().and_then(|n| n.checked_sub(1));
        let place = n.and_then(|n| permissions.get_mut(n));
        *place.ok_or(Errno::EINVAL)? = Some(permission.into());
    }
    Ok(Class {
        name: name.into(),
        value,
        permissions,
    })
}

/// The class with this name, as the policy knows it. `EINVAL` if it does not.
fn class(name: &str) -> Result<Arc<Class>> {
    let mut classes = lock(&CLASSES);
    if let Some(class) = classes.iter().find(|c| *c.name == *name) {
        return Ok(Arc::clone(class));
    }
    let class = Arc::new(discover_class(name).map_err(|_e| Errno::EINVAL)?);
    classes.push(Arc::clone(&class));
    Ok(class)
}

pub fn class_is_known(name: &str) -> bool {
    class(name).is_ok()
}

pub(super) fn class_value(name: &str) -> Result<u16> {
    match class(name)?.value {
        0 => Err(Errno::EINVAL),
        n => Ok(n),
    }
}

/// Gets everything ready for [`selinux_check_access`].
pub fn avc_open() -> Result {
    if lock(&CACHE).is_some() {
        return Ok(());
    }
    let enforcing = security_getenforce()?;
    selinux_status_open(false)?;
    *lock(&CACHE) = Some(Cache {
        enforcing,
        policy: 0,
        decisions: IndexMap::new(),
    });
    Ok(())
}

/// Called with the lock of the status page. So nothing here may ask that, nor may a logger.
pub(super) fn set_enforcing(enforcing: bool) {
    {
        let mut cache = lock(&CACHE);
        let Some(cache) = cache.as_mut().filter(|c| c.enforcing != enforcing) else {
            return;
        };
        cache.enforcing = enforcing;
        if enforcing {
            cache.decisions.clear();
        }
    }
    report(
        LogKind::SetEnforce,
        &format!(
            "avc:  op=setenforce lsm=selinux enforcing={} res=1",
            u8::from(enforcing)
        ),
    );
}

/// See [`set_enforcing`].
pub(super) fn policy_was_loaded(policy: u32) {
    // Classes and permissions can have other numbers now.
    lock(&CLASSES).clear();
    {
        let mut cache = lock(&CACHE);
        let Some(cache) = &mut *cache else {
            return;
        };
        cache.decisions.clear();
        cache.policy = cache.policy.max(policy);
    }
    report(
        LogKind::PolicyLoad,
        &format!("avc:  op=load_policy lsm=selinux seqno={policy} res=1"),
    );
}

impl Cache {
    /// The answer that is remembered, or a new one
    fn decide(&mut self, key: &Key, requested: u32) -> Result<&mut Decision> {
        let known = self
            .decisions
            .get(key)
            .is_some_and(|d| d.decided & requested == requested);
        if !known {
            let (scon, tcon, class) = key;
            let answer = ask("access", &format!("{scon} {tcon} {class} {requested:x}"))?;
            let decision = Decision::parse(&answer).ok_or(Errno::EINVAL)?;
            if decision.policy < self.policy {
                return Err(Errno::EAGAIN);
            }
            if self.decisions.len() >= CACHE_MAX {
                self.decisions.shift_remove_index(0);
            }
            self.decisions.insert(key.clone(), decision);
        }
        self.decisions.get_mut(key).ok_or(Errno::ENOENT)
    }

    /// What the policy says, and whether that is binding.
    fn check(&mut self, key: &Key, requested: u32) -> (Decision, Result) {
        let nothing = Decision {
            allowed: 0,
            decided: 0,
            audit_allow: 0,
            audit_deny: u32::MAX,
            policy: 0,
            flags: 0,
        };
        let enforcing = self.enforcing;
        let decision = match self.decide(key, requested) {
            Ok(d) => d,
            // A context that the policy does not know
            Err(Errno::EINVAL) if !enforcing => return (nothing, Ok(())),
            Err(e) => return (nothing, Err(e)),
        };
        let said = *decision;
        if said.allowed & requested == requested {
            return (said, Ok(()));
        }
        if enforcing && said.flags & FLAG_PERMISSIVE == 0 {
            return (said, Err(Errno::EACCES));
        }
        // So that it is only reported once.
        decision.allowed |= requested;
        (said, Ok(()))
    }
}

fn cut(mut s: String, len: usize) -> String {
    s.truncate(s.floor_char_boundary(len));
    s
}

struct Report<'a> {
    scon: &'a str,
    tcon: &'a str,
    class: &'a str,
    permission: &'a str,
    /// Whether it was denied, and allowed nevertheless.
    denied: Option<bool>,
}

impl Report<'_> {
    fn message(&self, audit: Audit<'_>) -> String {
        let mut message = format!(
            "avc:  {}  {{ {} }} for ",
            if self.denied.is_some() {
                "denied"
            } else {
                "granted"
            },
            self.permission
        );
        let room = REPORT_MAX.saturating_sub(message.len());
        message += &cut(audit(), room);
        let _ = write!(
            message,
            " scontext={} tcontext={} tclass={}",
            self.scon, self.tcon, self.class
        );
        if let Some(permissive) = self.denied {
            let _ = write!(message, " permissive={}", u8::from(permissive));
        }
        cut(message, REPORT_MAX)
    }
}

/// Whether the policy lets `scon` do `permission` with something of this class and the context `tcon`. If it does not, that is reported,
/// and an error unless the policy is not enforced.
pub fn selinux_check_access(
    scon: &str,
    tcon: &str,
    class_name: &str,
    permission: &str,
    audit: Audit<'_>,
) -> Result {
    if !is_selinux_enabled() {
        return Ok(());
    }
    avc_open()?;
    update();

    let unknown = |what: String| {
        report(LogKind::Error, &what);
        // Nor does it say what is to be done then, if this fails.
        if security_deny_unknown() == Ok(false) {
            Ok(())
        } else {
            Err(Errno::EINVAL)
        }
    };
    let Some(class) = class(class_name).ok().filter(|c| c.value != 0) else {
        return unknown(format!("Unknown class {class_name}"));
    };
    let n = class
        .permissions
        .iter()
        .map_while(|p| p.as_deref())
        .position(|p| p == permission);
    let Some(n) = n else {
        return unknown(format!(
            "Unknown permission {permission} for class {class_name}"
        ));
    };
    let requested = 1_u32 << n;

    let key = (scon.into(), tcon.into(), class.value);
    let (decision, result) = lock(&CACHE)
        .as_mut()
        .ok_or(Errno::EINVAL)?
        .check(&key, requested);

    let denied = requested & !decision.allowed;
    let reported = if denied != 0 {
        denied & decision.audit_deny
    } else if result.is_err() {
        requested
    } else {
        requested & decision.audit_allow
    };
    if reported == 0 {
        return result;
    }
    let message = Report {
        scon,
        tcon,
        class: class_name,
        permission,
        denied: (denied != 0 || result.is_err()).then_some(result.is_ok()),
    }
    .message(audit);
    report(LogKind::Avc, &message);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        let d = Decision::parse("1f ffffffff 0 fffffffe 3 1").unwrap();
        assert_eq!(
            (d.allowed, d.audit_deny, d.policy, d.flags),
            (0x1f, 0xffff_fffe, 3, 1)
        );
        assert_eq!(Decision::parse("0 1 2 3 10").unwrap().policy, 10);
        assert!(Decision::parse("0 1 2 3").is_none());
        assert!(Decision::parse("").is_none());
    }

    #[test]
    fn reports() {
        let mut report = Report {
            scon: "u:r:a_t:s0",
            tcon: "u:r:b_t:s0",
            class: "service",
            permission: "start",
            denied: Some(true),
        };
        assert_eq!(
            report.message(&|| "uid=1".into()),
            "avc:  denied  { start } for uid=1 scontext=u:r:a_t:s0 tcontext=u:r:b_t:s0 tclass=service permissive=1"
        );
        report.denied = None;
        assert_eq!(
            report.message(&String::new),
            "avc:  granted  { start } for  scontext=u:r:a_t:s0 tcontext=u:r:b_t:s0 tclass=service"
        );
        let long = report.message(&|| "x".repeat(2000));
        assert_eq!(long.len(), REPORT_MAX);
        assert!(long.ends_with('x'));
    }

    #[test]
    fn what_is_denied_and_nevertheless_allowed() {
        let key = || -> Key { ("a".into(), "b".into(), 1) };
        let mut cache = Cache {
            enforcing: true,
            policy: 0,
            decisions: IndexMap::new(),
        };
        cache
            .decisions
            .insert(key(), Decision::parse("1 ffffffff 0 ffffffff 1 0").unwrap());
        assert_eq!(cache.check(&key(), 1).1, Ok(()));
        assert_eq!(cache.check(&key(), 2).1, Err(Errno::EACCES));
        assert_eq!(cache.check(&key(), 2).0.allowed, 1);
        cache.enforcing = false;
        // Reported the first time only
        assert_eq!(cache.check(&key(), 2).0.allowed, 1);
        assert_eq!(cache.check(&key(), 2).0.allowed, 3);
        assert_eq!(cache.check(&key(), 2).1, Ok(()));
    }
}
