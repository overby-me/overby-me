//! `context.c`: the parts of a context.

use std::fmt;

use crate::{Errno, Result};

/// `user:role:type`, and with multi-level security `:range`, which may have colons in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context<'a> {
    user: &'a str,
    role: &'a str,
    kind: &'a str,
    range: Option<&'a str>,
}

impl<'a> Context<'a> {
    pub fn new(s: &'a str) -> Result<Self> {
        let colons = s.bytes().filter(|c| *c == b':').count();
        if !(2..=5).contains(&colons) || s.contains(['\n', '\t', '\r']) {
            return Err(Errno::EINVAL);
        }
        let mut parts = s.splitn(4, ':');
        let mut part = || parts.next().unwrap_or_default();
        let (user, role, kind) = (part(), part(), part());
        if [user, role, kind].iter().any(|p| p.contains(' ')) {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            user,
            role,
            kind,
            range: parts.next().filter(|r| !r.is_empty()),
        })
    }

    pub fn range(&self) -> Option<&'a str> {
        self.range
    }

    pub fn set_range(&mut self, range: Option<&'a str>) {
        self.range = range;
    }
}

impl fmt::Display for Context<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.user, self.role, self.kind)?;
        self.range.map_or(Ok(()), |r| write!(f, ":{r}"))
    }
}
