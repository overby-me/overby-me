//! Compiles rules about system calls into a BPF program for the kernel, which upstream leaves to
//! libseccomp. Only what [`crate::seccomp_util`] needs, with the behavior of version 2.6.

use crate::syscall_list::{
    NATIVE_ARCH, SCMP_ARCH_X32, SCMP_ARCH_X86_64, is_multiplexable, is_multiplexed,
    seccomp_syscall_resolve_name_arch, seccomp_syscall_resolve_num_arch, syscall_number,
};
use crate::{Errno, Result};
use indexmap::IndexSet;
use libc::sock_filter;
use std::collections::BTreeMap;

pub const SCMP_ACT_KILL_PROCESS: u32 = 0x8000_0000;
pub const SCMP_ACT_KILL_THREAD: u32 = 0;
pub const SCMP_ACT_LOG: u32 = 0x7ffc_0000;
pub const SCMP_ACT_ALLOW: u32 = 0x7fff_0000;

/// The system call is not executed and returns this error, or success for 0.
pub const fn scmp_act_errno(e: i32) -> u32 {
    0x0005_0000 | e as u32 & 0xffff
}

/// Set in the numbers of all x32 system calls. The architecture the kernel reports is that of
/// x86-64 for both.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// How to compare an argument. All comparisons are unsigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compare {
    Ne(u64),
    Lt(u64),
    Le(u64),
    Eq(u64),
    Ge(u64),
    Gt(u64),
    /// Mask and expected value, of which only the bits in the mask count.
    MaskedEq(u64, u64),
}

/// How many arguments a system call has at most, which can be compared once each in a rule.
const ARGUMENTS_MAX: usize = 6;

/// An argument by its position and what it is compared with.
pub type Condition = (usize, Compare);

#[derive(Clone, Debug)]
struct Rule {
    /// All of them have to match.
    conditions: Vec<Condition>,
    action: u32,
}

#[derive(Clone, Debug)]
struct ArchFilter {
    arch: u32,
    /// By number. A rule without conditions is the only one.
    syscalls: BTreeMap<u32, Vec<Rule>>,
}

/// A filter under construction, `scmp_filter_ctx`.
#[derive(Clone, Debug)]
pub struct SeccompFilter {
    default_action: u32,
    /// For architectures the filter is not about.
    badarch_action: u32,
    /// Have the kernel log what the filter refuses.
    pub log: bool,
    archs: Vec<ArchFilter>,
}

impl SeccompFilter {
    pub fn new(default_action: u32, badarch_action: u32) -> Self {
        Self {
            default_action,
            badarch_action,
            log: false,
            archs: Vec::new(),
        }
    }

    pub fn add_arch(&mut self, arch: u32) {
        if !self.archs.iter().any(|a| a.arch == arch) {
            self.archs.push(ArchFilter {
                arch,
                syscalls: BTreeMap::new(),
            });
        }
    }

    /// `seccomp_rule_add_exact()`. `syscall` is a number for the native architecture, possibly a
    /// negative one. `EDOM` if an architecture of the filter does not have that system call,
    /// `EACCES` for the action that is taken anyway, `EINVAL` for two conditions on the same argument.
    pub fn rule_add_exact(
        &mut self,
        action: u32,
        syscall: i32,
        conditions: &[Condition],
    ) -> Result {
        self.rule_add_full(action, syscall, conditions, true)
    }

    /// `seccomp_rule_add_array()`: skips the architectures where the rule is not possible.
    pub fn rule_add(&mut self, action: u32, syscall: i32, conditions: &[Condition]) -> Result {
        self.rule_add_full(action, syscall, conditions, false)
    }

    fn rule_add_full(
        &mut self,
        action: u32,
        syscall: i32,
        conditions: &[Condition],
        exact: bool,
    ) -> Result {
        if action == self.default_action {
            return Err(Errno::EACCES);
        }
        // This also keeps the jumps short enough.
        let arguments: IndexSet<usize> = conditions.iter().map(|(arg, _)| *arg).collect();
        if arguments.len() < conditions.len() || arguments.iter().any(|arg| *arg >= ARGUMENTS_MAX) {
            return Err(Errno::EINVAL);
        }
        let name = seccomp_syscall_resolve_num_arch(NATIVE_ARCH, syscall);
        for i in 0..self.archs.len() {
            let arch = self.archs[i].arch;
            let nr = match name {
                Some(name) => seccomp_syscall_resolve_name_arch(arch, name),
                // We may be older than the kernel. What it is called elsewhere nobody can say then.
                None if arch == NATIVE_ARCH && syscall >= 0 => Some(syscall),
                None => return Err(Errno::EFAULT),
            };
            let nr = match nr {
                Some(nr) => nr,
                None if exact => return Err(Errno::EDOM),
                None => continue,
            };
            if let Some(name) = name
                && is_multiplexed(arch)
                && is_multiplexable(nr)
            {
                // The arguments are in memory for one of the ways to make these calls.
                if exact && !conditions.is_empty() {
                    return Err(Errno::EINVAL);
                }
                let (entry, base) = if nr > -200 {
                    ("socketcall", 100)
                } else {
                    ("ipc", 200)
                };
                if let Some(entry) = syscall_number(arch, entry) {
                    // Which call it is takes the place of the first condition. The others mean nothing here, but
                    // libseccomp has them as well.
                    let subcall = (0, Compare::Eq((-nr - base) as u64));
                    let others = conditions.iter().copied().filter(|(arg, _)| *arg != 0);
                    self.archs[i].add(
                        entry,
                        Rule::new(std::iter::once(subcall).chain(others).collect(), action),
                    )?;
                }
                if let Some(direct) = syscall_number(arch, name) {
                    self.archs[i].add(direct, Rule::new(conditions.to_vec(), action))?;
                }
            } else {
                let nr = match u32::try_from(nr) {
                    Ok(nr) => nr,
                    Err(_) if exact => return Err(Errno::EDOM),
                    Err(_) => continue,
                };
                self.archs[i].add(nr, Rule::new(conditions.to_vec(), action))?;
            }
        }
        Ok(())
    }

    /// The program, for `struct seccomp_data`.
    pub fn compile(&self) -> Vec<sock_filter> {
        let tokens: IndexSet<u32> = self.archs.iter().map(|a| audit_arch(a.arch)).collect();
        let mut program = vec![load(OFFSET_ARCH)];
        for token in tokens {
            let mut body = vec![load(OFFSET_NR)];
            body.extend(tree(&self.segments(token)));
            program.push(jump(libc::BPF_JEQ, token, 1, 0));
            program.push(skip(body.len()));
            program.extend(body);
        }
        program.push(ret(self.badarch_action));
        program
    }

    /// What happens from which system call number on. The first one is 0.
    fn segments(&self, token: u32) -> Vec<(u32, Vec<sock_filter>)> {
        let archs: Vec<&ArchFilter> = self
            .archs
            .iter()
            .filter(|a| audit_arch(a.arch) == token)
            .collect();
        let has = |arch| archs.iter().any(|a| a.arch == arch);
        let bad = vec![ret(self.badarch_action)];
        let default = vec![ret(self.default_action)];

        let mut starts: BTreeMap<u32, Vec<sock_filter>> = BTreeMap::new();
        starts.insert(0, default.clone());
        if token == audit_arch(SCMP_ARCH_X86_64) {
            if !has(SCMP_ARCH_X86_64) {
                starts.insert(0, bad.clone());
            }
            starts.insert(
                X32_SYSCALL_BIT,
                if has(SCMP_ARCH_X32) {
                    default.clone()
                } else {
                    bad
                },
            );
            // What a debugger sets to skip a system call.
            starts.insert(u32::MAX, default.clone());
        }
        for arch in archs {
            for (nr, rules) in &arch.syscalls {
                let after = starts.range(..=nr + 1).next_back().map(|s| s.1.clone());
                starts
                    .entry(nr + 1)
                    .or_insert(after.unwrap_or_else(|| default.clone()));
                starts.insert(*nr, self.rules(arch.arch, rules));
            }
        }
        let mut segments: Vec<(u32, Vec<sock_filter>)> = Vec::new();
        for (start, code) in starts {
            // Neighbors that are treated the same are one range.
            if segments.last().is_none_or(|last| !same(&last.1, &code)) {
                segments.push((start, code));
            }
        }
        segments
    }

    fn rules(&self, arch: u32, rules: &[Rule]) -> Vec<sock_filter> {
        let mut code = Vec::new();
        for rule in rules {
            let mut body = vec![ret(rule.action)];
            for condition in rule.conditions.iter().rev() {
                let test = compare(arch, *condition, body.len());
                body.splice(0..0, test);
            }
            code.extend(body);
        }
        if rules.iter().all(|r| !r.conditions.is_empty()) {
            code.push(ret(self.default_action));
        }
        code
    }

    /// `seccomp_load()`. The kernel's own errors are `ECANCELED`, as libseccomp has it, so that
    /// they can be told from ours.
    pub fn load(&self) -> Result {
        let mut program = self.compile();
        let fprog = libc::sock_fprog {
            len: u16::try_from(program.len()).map_err(|_e| Errno::ENOMEM)?,
            filter: program.as_mut_ptr(),
        };
        let flags = if self.log {
            libc::SECCOMP_FILTER_FLAG_LOG
        } else {
            0
        };
        // SAFETY: the kernel copies the program, whose length is right.
        let r = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                flags,
                &raw const fprog,
            )
        };
        if r < 0 {
            log_debug!(
                "The kernel refused a seccomp filter: {}",
                crate::errno::strerror(Errno::last())
            );
            return Err(Errno::ECANCELED);
        }
        Ok(())
    }
}

impl ArchFilter {
    /// `EEXIST` if the rule would apply to all that another one does, with another action: libseccomp has no place for both then.
    fn add(&mut self, nr: u32, rule: Rule) -> Result {
        let rules = self.syscalls.entry(nr).or_default();
        if rules.iter().any(|r| r.conditions.is_empty()) {
            return Ok(());
        }
        if rule.conditions.is_empty() {
            rules.clear();
        } else if rules
            .iter()
            .any(|r| r.action != rule.action && r.conditions.starts_with(&rule.conditions))
        {
            return Err(Errno::EEXIST);
        }
        let at = rules.partition_point(|r| !rule.goes_before(r));
        rules.insert(at, rule);
        Ok(())
    }
}

impl Rule {
    fn new(mut conditions: Vec<Condition>, action: u32) -> Self {
        conditions.sort_by_key(|(argument, _)| *argument);
        Self { conditions, action }
    }

    /// Which of two rules is tried first if both may match, as libseccomp 2.6 does it: later arguments before earlier ones, equality
    /// before order, and then the value that fewer numbers match. Among equals it is the one that was there first.
    fn goes_before(&self, other: &Self) -> bool {
        let pairs = self.conditions.iter().zip(&other.conditions);
        for (i, ((a, x), (b, y))) in pairs.enumerate() {
            if a != b {
                return a > b;
            }
            if x == y {
                continue;
            }
            return match (x.precedence(), y.precedence()) {
                ((c, _), (d, _)) if c != d => c < d,
                ((0, Some(v)), (0, Some(w))) => v > w,
                ((1, Some(v)), (1, Some(w))) => v < w,
                // Unless the other one wants nothing else.
                ((2, Some(v)), (2, Some(w))) => {
                    v > w && (other.conditions.len() > i + 1 || self.conditions.len() == i + 1)
                }
                _ => false,
            };
        }
        false
    }
}

impl Compare {
    fn precedence(self) -> (u8, Option<u64>) {
        match self {
            Self::Ne(v) | Self::Eq(v) => (0, Some(v)),
            Self::MaskedEq(mask, v) => (0, (mask == u64::MAX).then_some(v)),
            Self::Lt(v) | Self::Le(v) => (1, Some(v)),
            Self::Ge(v) | Self::Gt(v) => (2, Some(v)),
        }
    }
}

fn audit_arch(arch: u32) -> u32 {
    if arch == SCMP_ARCH_X32 {
        SCMP_ARCH_X86_64
    } else {
        arch
    }
}

fn is_64bit(arch: u32) -> bool {
    // __AUDIT_ARCH_64BIT, which is also set for the MIPS ABI with 32-bit pointers.
    arch & 0x8000_0000 != 0 && arch & 0x2000_0000 == 0
}

const OFFSET_NR: usize = 0;
const OFFSET_ARCH: usize = 4;

/// The lower or upper half of a system call argument.
fn offset_arg(i: usize, upper: bool) -> usize {
    16 + 8 * i
        + if upper == cfg!(target_endian = "little") {
            4
        } else {
            0
        }
}

fn stmt(code: u32, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn load(offset: usize) -> sock_filter {
    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset as u32)
}

fn ret(action: u32) -> sock_filter {
    stmt(libc::BPF_RET | libc::BPF_K, action)
}

fn skip(n: usize) -> sock_filter {
    stmt(libc::BPF_JMP | libc::BPF_JA, n as u32)
}

/// Skips `jt` or `jf` instructions. Only used where these are small.
fn jump(op: u32, k: u32, jt: usize, jf: usize) -> sock_filter {
    debug_assert!(
        jt < 256 && jf < 256,
        "too far for a conditional jump: {jt}, {jf}"
    );
    sock_filter {
        code: (libc::BPF_JMP | op | libc::BPF_K) as u16,
        jt: jt as u8,
        jf: jf as u8,
        k,
    }
}

fn same(a: &[sock_filter], b: &[sock_filter]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| (a.code, a.jt, a.jf, a.k) == (b.code, b.jt, b.jf, b.k))
}

/// A binary search for the segment of the number in the accumulator. Every segment returns.
fn tree(segments: &[(u32, Vec<sock_filter>)]) -> Vec<sock_filter> {
    if let [(_, code)] = segments {
        return code.clone();
    }
    let (lower, upper) = segments.split_at(segments.len() / 2);
    let (pivot, lower, upper) = (upper[0].0, tree(lower), tree(upper));
    let mut code = if lower.len() < 256 {
        vec![jump(libc::BPF_JGE, pivot, lower.len(), 0)]
    } else {
        vec![jump(libc::BPF_JGE, pivot, 0, 1), skip(lower.len())]
    };
    code.extend(lower);
    code.extend(upper);
    code
}

/// Falls through if the argument matches, otherwise skips `rest` instructions after this code.
fn compare(arch: u32, (arg, op): Condition, rest: usize) -> Vec<sock_filter> {
    /// The machine has no jumps for less, less or equal and not equal, so these are negations.
    enum Test {
        MaskedEq(u64, u64),
        /// `BPF_JGE` or `BPF_JGT`, and the value.
        Order(u32, u64),
    }
    let (test, negate) = match op {
        Compare::Ne(v) => (Test::MaskedEq(u64::MAX, v), true),
        Compare::Lt(v) => (Test::Order(libc::BPF_JGE, v), true),
        Compare::Le(v) => (Test::Order(libc::BPF_JGT, v), true),
        Compare::Eq(v) => (Test::MaskedEq(u64::MAX, v), false),
        Compare::Ge(v) => (Test::Order(libc::BPF_JGE, v), false),
        Compare::Gt(v) => (Test::Order(libc::BPF_JGT, v), false),
        // Bits of the value that the mask does not have say nothing, as in libseccomp.
        Compare::MaskedEq(mask, v) => (Test::MaskedEq(mask, v & mask), false),
    };
    let halves: &[bool] = if is_64bit(arch) {
        &[true, false]
    } else {
        &[false]
    };
    let half = |v: u64, upper: bool| if upper { (v >> 32) as u32 } else { v as u32 };
    // Where to go from an instruction with that many of this code after it.
    let (matched, failed) = if negate { (rest, 0) } else { (0, rest) };

    let mut code: Vec<sock_filter> = Vec::new();
    match test {
        Test::MaskedEq(mask, value) => {
            for upper in halves.iter().rev() {
                let (mask, value) = (half(mask, *upper), half(value, *upper));
                if mask == 0 {
                    continue;
                }
                let after = code.len();
                let on_match = if after == 0 { matched } else { 0 };
                let mut test = vec![load(offset_arg(arg, *upper))];
                if mask != u32::MAX {
                    test.push(stmt(libc::BPF_ALU | libc::BPF_AND | libc::BPF_K, mask));
                }
                test.push(jump(libc::BPF_JEQ, value, on_match, after + failed));
                code.splice(0..0, test);
            }
            if code.is_empty() && negate {
                code.push(skip(rest));
            }
        }
        Test::Order(last, v) => {
            code.push(load(offset_arg(arg, false)));
            code.push(jump(last, half(v, false), matched, failed));
            if halves.len() > 1 {
                let upper = [
                    load(offset_arg(arg, true)),
                    jump(libc::BPF_JGT, half(v, true), 3 + matched, 0),
                    jump(libc::BPF_JEQ, half(v, true), 0, 2 + failed),
                ];
                code.splice(0..0, upper);
            }
        }
    }
    code
}

#[cfg(test)]
#[path = "tests/seccomp_bpf.rs"]
mod tests;
