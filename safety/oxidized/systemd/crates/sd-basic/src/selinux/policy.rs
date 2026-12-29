//! `load_policy.c`: loads the policy that is configured into the kernel.
//!
//! libselinux asks libsepol to make a policy smaller for a kernel that is older than it. [`downgrade`] does that after libsepol 3.11
//! (`write.c`, LGPL-2.1-or-later) down to version 33, which every kernel knows that systemd supports.

use std::fs::read;

use nix::mount::{MntFlags, MsFlags, mount, umount, umount2};

use super::{
    OLDSELINUXMNT, SELINUXFS, SELINUXMNT, io, read_number, security_getenforce,
    security_setenforce, selinux_getenforcemode, selinux_policy_root, selinux_reset_config,
    selinuxfs_exists, system, write_interface,
};
use crate::{Errno, Result};

const POLICYDB_MAGIC: u32 = 0xf97c_ff8c;
const VERSION_MIN: u32 = 15;
const VERSION_COMP_FTRANS: u32 = 33;
const VERSION_COND_XPERMS: u32 = 34;
const VERSION_NEVERAUDIT: u32 = 35;

const CEXPR_NAMES: u32 = 5;
const AVTAB_XPERMS: u16 = 0x0700;

/// No policy was loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotLoaded {
    /// Whether the administrator wants one that is enforced, and the system should not go on without it.
    pub enforce: bool,
}

/// The mode on a kernel command line. The last one counts.
fn enforcing_of(cmdline: &str) -> Option<bool> {
    let mut found = None;
    for (at, _) in cmdline.match_indices("enforcing=") {
        let before = cmdline[..at].chars().next_back();
        if before.is_none_or(char::is_whitespace) {
            let value = &cmdline[at + "enforcing=".len()..];
            found = Some(number_is_not_zero(value));
        }
    }
    found
}

/// `strtol(s, &end, 0) != 0`, false if it is no number.
fn number_is_not_zero(s: &str) -> bool {
    let s = s.trim_ascii_start();
    let s = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (digits, radix) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(s) => (s, 16),
        None if s.starts_with('0') => (s, 8),
        None => (s, 10),
    };
    digits
        .chars()
        .take_while(|c| c.is_digit(radix))
        .any(|c| c != '0')
}

fn mount_selinuxfs() -> Result<&'static str> {
    let try_mount = |path: &str, flags| {
        mount(Some(SELINUXFS), path, Some(SELINUXFS), flags, None::<&str>).or_else(|e| match e {
            Errno::EBUSY => Ok(()),
            e => Err(e),
        })
    };
    match try_mount(SELINUXMNT, MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID) {
        Ok(()) => Ok(SELINUXMNT),
        Err(_) => try_mount(OLDSELINUXMNT, MsFlags::empty()).map(|()| OLDSELINUXMNT),
    }
}

/// Mounts the interface of the kernel, sets the mode and loads the policy, as the configuration and the kernel command line want it.
pub fn selinux_init_load_policy() -> std::result::Result<(), NotLoaded> {
    selinux_reset_config();
    // `None` if it says nothing, `Some(None)` for "disabled"
    let configured = selinux_getenforcemode().ok();

    let mounted_proc = mount(
        Some("proc"),
        "/proc",
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )
    .is_ok();
    let cmdline = read("/proc/cmdline").unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline);
    let cmdline = cmdline.lines().next().and_then(enforcing_of);
    let enforce = cmdline.unwrap_or(configured == Some(Some(true)));

    let _ = mount(
        Some("sysfs"),
        "/sys",
        Some("sysfs"),
        MsFlags::empty(),
        None::<&str>,
    );
    let mounted = mount_selinuxfs();
    let disabled_in_kernel = match mounted {
        Ok(_) => false,
        Err(e) => e == Errno::ENODEV || !selinuxfs_exists(),
    };
    if mounted_proc {
        let _ = umount2("/proc", MntFlags::MNT_DETACH);
    }
    let Ok(mounted) = mounted else {
        return Err(NotLoaded {
            enforce: enforce && !disabled_in_kernel,
        });
    };
    system(|s| s.mount = Some(mounted.into()));
    let forget_mount = || {
        let _ = umount(mounted);
        system(|s| s.mount = None);
    };

    if configured == Some(None) {
        if write_interface("disable", b"1").is_ok() {
            forget_mount();
            return Err(NotLoaded { enforce });
        }
        // Kernels since 6.4 cannot do that any more. The most is that it is not enforced.
        if security_getenforce().is_ok_and(|e| e) {
            let _ = security_setenforce(false);
        }
        forget_mount();
        return Err(NotLoaded { enforce: false });
    }

    let not_loaded = NotLoaded { enforce };
    let now = security_getenforce().map_err(|_e| not_loaded)?;
    if now != enforce && security_setenforce(enforce).is_err() && enforce {
        return Err(not_loaded);
    }
    selinux_mkload_policy().map_err(|_e| not_loaded)
}

fn security_policyvers() -> Result<u32> {
    match read_number("policyvers") {
        Err(Errno::ENOENT) => Ok(VERSION_MIN),
        r => u32::try_from(r?).map_err(|_e| Errno::EINVAL),
    }
}

/// `selinux_mkload_policy()`: the newest one that this kernel, or this code, knows.
fn selinux_mkload_policy() -> Result {
    let kernel = security_policyvers()?;
    let root = selinux_policy_root();
    for version in (VERSION_MIN..=kernel.max(VERSION_NEVERAUDIT)).rev() {
        let mut policy = match read(format!("{root}/policy/policy.{version}")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            r => io(r)?,
        };
        if version > kernel {
            match downgrade(&policy, kernel) {
                Ok(p) => policy = p,
                Err(_) => continue,
            }
        }
        return write_interface("load", &policy);
    }
    Err(Errno::ENOENT)
}

/// Goes through a policy without looking at most of it.
struct Reader<'a> {
    policy: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn skip(&mut self, n: usize) -> Result {
        let at = self.at.checked_add(n).filter(|at| *at <= self.policy.len());
        self.at = at.ok_or(Errno::EINVAL)?;
        Ok(())
    }

    fn u32(&mut self) -> Result<u32> {
        let at = self.at;
        self.skip(4)?;
        let bytes = self.policy[at..self.at].try_into();
        bytes.map(u32::from_le_bytes).map_err(|_e| Errno::EINVAL)
    }

    fn numbers<const N: usize>(&mut self) -> Result<[u32; N]> {
        let mut n = [0; N];
        for n in &mut n {
            *n = self.u32()?;
        }
        Ok(n)
    }

    fn each(&mut self, n: u32, mut f: impl FnMut(&mut Self) -> Result) -> Result {
        (0..n).try_for_each(|_| f(self))
    }

    /// `ebitmap_write()`
    fn bitmap(&mut self) -> Result {
        let [size, _highbit, count] = self.numbers()?;
        if size != 64 {
            return Err(Errno::EINVAL);
        }
        self.each(count, |r| r.skip(12))
    }

    fn permissions(&mut self, n: u32) -> Result {
        self.each(n, |r| {
            let [len, _value] = r.numbers()?;
            r.skip(len as usize)
        })
    }

    /// `write_cons_helper()`
    fn constraints(&mut self, n: u32) -> Result {
        self.each(n, |r| {
            let [_permissions, n_expressions] = r.numbers()?;
            r.each(n_expressions, |r| {
                let [kind, _attribute, _op] = r.numbers()?;
                if kind == CEXPR_NAMES {
                    // The names, the types, the types that are left out, and flags
                    r.each(3, Self::bitmap)?;
                    r.skip(4)?;
                }
                Ok(())
            })
        })
    }

    fn level(&mut self) -> Result {
        self.skip(4)?;
        self.bitmap()
    }

    /// An entry of one of the eight tables of symbols
    fn symbol(&mut self, table: u32) -> Result {
        match table {
            // Permissions that classes have in common
            0 => {
                let [len, _value, _nprim, n] = self.numbers()?;
                self.skip(len as usize)?;
                self.permissions(n)
            }
            // Classes
            1 => {
                let [len, len_common, _value, _nprim, n, n_constraints] = self.numbers()?;
                self.skip(len as usize)?;
                self.skip(len_common as usize)?;
                self.permissions(n)?;
                self.constraints(n_constraints)?;
                let n = self.u32()?;
                self.constraints(n)?;
                self.skip(16)
            }
            // Roles
            2 => {
                let [len, _value, _bounds] = self.numbers()?;
                self.skip(len as usize)?;
                self.each(2, Self::bitmap)
            }
            // Types
            3 => {
                let [len, _value, _properties, _bounds] = self.numbers()?;
                self.skip(len as usize)
            }
            // Users
            4 => {
                let [len, _value, _bounds] = self.numbers()?;
                self.skip(len as usize)?;
                self.bitmap()?;
                let n = self.u32()?;
                if !(1..=2).contains(&n) {
                    return Err(Errno::EINVAL);
                }
                self.skip(4 * n as usize)?;
                self.each(n, Self::bitmap)?;
                self.level()
            }
            // Booleans
            5 => {
                let [_value, _state, len] = self.numbers()?;
                self.skip(len as usize)
            }
            // Levels
            6 => {
                let [len, _is_alias] = self.numbers()?;
                self.skip(len as usize)?;
                self.level()
            }
            // Categories
            _ => {
                let [len, _value, _is_alias] = self.numbers()?;
                self.skip(len as usize)
            }
        }
    }

    /// `avtab_write_item()`. Returns whether it is about extended permissions.
    fn rule(&mut self) -> Result<bool> {
        self.skip(8)?;
        let specified = &self.policy[self.at - 2..self.at];
        let extended = u16::from_le_bytes([specified[0], specified[1]]) & AVTAB_XPERMS != 0;
        self.skip(if extended { 2 + 32 } else { 4 })?;
        Ok(extended)
    }

    /// Whether a rule about extended permissions depends on a boolean. Begins after the bitmaps in front.
    fn has_conditional_extended_permissions(&mut self, n_tables: u32) -> Result<bool> {
        for table in 0..n_tables {
            let [_nprim, n] = self.numbers()?;
            self.each(n, |r| r.symbol(table))?;
        }
        let n = self.u32()?;
        self.each(n, |r| r.rule().map(drop))?;

        let mut found = false;
        let n = self.u32()?;
        self.each(n, |r| {
            let [_state, n_expressions] = r.numbers()?;
            r.each(n_expressions, |r| r.skip(8))?;
            // What holds if the condition is true, and if it is not
            r.each(2, |r| {
                let n = r.u32()?;
                r.each(n, |r| {
                    found |= r.rule()?;
                    Ok(())
                })
            })
        })?;
        Ok(found)
    }
}

/// A policy for an older kernel. Types that are never audited are forgotten, as nothing but messages depends on them. A rule that the
/// kernel would not enforce is an error.
fn downgrade(policy: &[u8], version: u32) -> Result<Vec<u8>> {
    let mut r = Reader { policy, at: 0 };
    let [magic, len] = r.numbers()?;
    r.skip(len as usize)?;
    let version_at = r.at;
    let [old, _config, n_tables, _n_contexts] = r.numbers()?;
    if magic != POLICYDB_MAGIC
        || n_tables != 8
        || !(VERSION_COMP_FTRANS..old).contains(&version)
        || old > VERSION_NEVERAUDIT
    {
        return Err(Errno::EOPNOTSUPP);
    }
    // Capabilities, and types whose violations are allowed
    r.each(2, Reader::bitmap)?;
    let never_audited = r.at;
    if old >= VERSION_NEVERAUDIT {
        r.bitmap()?;
    }
    let rest = r.at;
    if version < VERSION_COND_XPERMS && r.has_conditional_extended_permissions(n_tables)? {
        return Err(Errno::EOPNOTSUPP);
    }

    Ok([
        &policy[..version_at],
        &version.to_le_bytes(),
        &policy[version_at + 4..never_audited],
        &policy[rest..],
    ]
    .concat())
}

#[cfg(test)]
#[path = "../tests/selinux_policy.rs"]
mod tests;
