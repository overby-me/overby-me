//! The functions of libseccomp that systemd calls, by means of ours, so that libseccomp's own tests run with [`sd_basic::seccomp_bpf`].
//! Written from its manual pages. Never installed, and only for x86-64: see `tests/libseccomp.rs`.
//!
//! What systemd does not use ends the program with status 99 and a line in `$SECCOMP_NOT_THERE`, so that no such test can pass by
//! accident.

#![cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
#![expect(clippy::missing_safety_doc, reason = "the manual pages say it")]

use sd_basic::Errno;
use sd_basic::seccomp_bpf::{Compare, Condition, SeccompFilter};
use sd_basic::syscall_list::{self, NATIVE_ARCH, SCMP_ARCH_NATIVE};
use std::ffi::{CStr, CString, c_char, c_int, c_uint};
use std::io::Write;
use std::os::fd::FromRawFd;
use std::ptr::null_mut;

const NR_SCMP_ERROR: c_int = -1;
const SCMP_ACT_KILL: u32 = 0;
/// systemd does not know this one. Filters may name it, but the test leaves out what they say about it.
const SH: u32 = 0x4000_002a;

/// `enum scmp_filter_attr`
const ACT_DEFAULT: c_uint = 1;
const ACT_BADARCH: c_uint = 2;
const CTL_NNP: c_uint = 3;
const CTL_LOG: c_uint = 6;
const CTL_OPTIMIZE: c_uint = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ArgCmp {
    arg: c_uint,
    op: c_uint,
    a: u64,
    b: u64,
}

/// Structures in place of `...` are on the stack one after the other, which is also where one large structure goes.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Arguments([ArgCmp; 6]);

enum Step {
    Arch(u32),
    Rule(u32, c_int, Vec<Condition>, bool),
}

pub struct Context {
    default: u32,
    bad_arch: u32,
    no_new_privileges: bool,
    log: bool,
    /// Our filters forget nothing, but `seccomp_arch_remove()` does.
    steps: Vec<Step>,
    archs: Vec<u32>,
}

impl Context {
    fn new(default: u32) -> Self {
        Self {
            default,
            bad_arch: SCMP_ACT_KILL,
            no_new_privileges: true,
            log: false,
            steps: vec![Step::Arch(NATIVE_ARCH)],
            archs: vec![NATIVE_ARCH],
        }
    }

    fn filter(&self) -> Result<SeccompFilter, Errno> {
        let mut filter = SeccompFilter::new(self.default, self.bad_arch);
        filter.log = self.log;
        for step in &self.steps {
            match step {
                Step::Arch(a) if self.archs.contains(a) => filter.add_arch(*a),
                Step::Arch(_) => {}
                Step::Rule(action, syscall, conditions, true) => {
                    filter.rule_add_exact(*action, *syscall, conditions)?;
                }
                Step::Rule(action, syscall, conditions, false) => {
                    filter.rule_add(*action, *syscall, conditions)?;
                }
            }
        }
        Ok(filter)
    }

    fn program(&self) -> Result<Vec<u8>, Errno> {
        let program = self.filter()?.compile();
        Ok(program
            .iter()
            .flat_map(|i| {
                let [a, b] = i.code.to_ne_bytes();
                let [c, d, e, f] = i.k.to_ne_bytes();
                [a, b, i.jt, i.jf, c, d, e, f]
            })
            .collect())
    }
}

#[expect(clippy::exit, reason = "the test is over")]
fn not_there(what: &str) -> ! {
    if let Some(path) = std::env::var_os("SECCOMP_NOT_THERE")
        && let Ok(mut f) = std::fs::File::options()
            .append(true)
            .create(true)
            .open(path)
    {
        let program = std::env::args().next().unwrap_or_default();
        let program = program.rsplit('/').next().unwrap_or_default();
        let _ = f.write_all(format!("{program} {what}\n").as_bytes());
    }
    eprintln!("not in our counterpart of libseccomp: {what}");
    std::process::exit(99)
}

fn status(r: Result<(), Errno>) -> c_int {
    r.map_or_else(|e| -(e as c_int), |()| 0)
}

unsafe fn context<'a>(ctx: *mut Context) -> Result<&'a mut Context, Errno> {
    // SAFETY: the caller got it from seccomp_init().
    unsafe { ctx.as_mut() }.ok_or(Errno::EINVAL)
}

fn token(arch: u32) -> u32 {
    if arch == SCMP_ARCH_NATIVE {
        NATIVE_ARCH
    } else {
        arch
    }
}

fn is_action(action: u32) -> bool {
    const PLAIN: [u32; 6] = [
        0x8000_0000,
        SCMP_ACT_KILL,
        0x0003_0000,
        0x7fc0_0000,
        0x7ffc_0000,
        0x7fff_0000,
    ];
    PLAIN.contains(&action) || matches!(action & 0xffff_0000, 0x0005_0000 | 0x7ff0_0000)
}

#[unsafe(no_mangle)]
pub extern "C" fn seccomp_init(default: u32) -> *mut Context {
    if is_action(default) {
        Box::into_raw(Box::new(Context::new(default)))
    } else {
        null_mut()
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_reset(ctx: *mut Context, default: u32) -> c_int {
    status((|| {
        // SAFETY: the caller has one.
        let ctx = unsafe { context(ctx) }?;
        if !is_action(default) {
            return Err(Errno::EINVAL);
        }
        *ctx = Context::new(default);
        Ok(())
    })())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_release(ctx: *mut Context) {
    if !ctx.is_null() {
        // SAFETY: the caller has it from seccomp_init(), and does not use it again.
        drop(unsafe { Box::from_raw(ctx) });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn seccomp_arch_native() -> u32 {
    NATIVE_ARCH
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_arch_resolve_name(name: *const c_char) -> u32 {
    if name.is_null() {
        return 0;
    }
    // SAFETY: the caller has a string.
    let name = unsafe { CStr::from_ptr(name) };
    name.to_str()
        .ok()
        .and_then(|n| {
            // systemd has dashes in some of the names.
            let n = match n {
                "sh" => return Some(SH),
                "x86_64" => "x86-64",
                "aarch64" => "arm64",
                "ppc64le" => "ppc64-le",
                "mipsel" => "mips-le",
                "mipsel64" => "mips64-le",
                "mipsel64n32" => "mips64-le-n32",
                "mips64n32" => "mips64-n32",
                n => n,
            };
            sd_basic::seccomp_util::seccomp_arch_from_string(n).ok()
        })
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_arch_exist(ctx: *mut Context, arch: u32) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.and_then(|ctx| {
        if ctx.archs.contains(&token(arch)) {
            Ok(())
        } else {
            Err(Errno::EEXIST)
        }
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_arch_add(ctx: *mut Context, arch: u32) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.and_then(|ctx| {
        let arch = token(arch);
        if arch & 0x4000_0000 == 0 {
            not_there("the other byte order");
        }
        if ctx.archs.contains(&arch) {
            return Err(Errno::EEXIST);
        }
        if arch == SH {
            ctx.archs.push(arch);
            return Ok(());
        }
        if syscall_list::seccomp_syscall_resolve_name_arch(arch, "read").is_none() {
            return Err(Errno::EINVAL);
        }
        ctx.archs.push(arch);
        ctx.steps.push(Step::Arch(arch));
        Ok(())
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_arch_remove(ctx: *mut Context, arch: u32) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.and_then(|ctx| {
        let arch = token(arch);
        if !ctx.archs.contains(&arch) {
            return Err(Errno::EEXIST);
        }
        ctx.archs.retain(|a| *a != arch);
        ctx.steps
            .retain(|s| !matches!(s, Step::Arch(a) if *a == arch));
        Ok(())
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_attr_set(ctx: *mut Context, attr: c_uint, value: u32) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.and_then(|ctx| {
        match attr {
            ACT_DEFAULT => return Err(Errno::EACCES),
            ACT_BADARCH if is_action(value) => ctx.bad_arch = value,
            ACT_BADARCH => return Err(Errno::EINVAL),
            CTL_NNP => ctx.no_new_privileges = value != 0,
            CTL_LOG => ctx.log = value != 0,
            // Ours is always the tree that 2 stands for, with the same meaning as the list that 1 does.
            CTL_OPTIMIZE if matches!(value, 1 | 2) => {}
            4 => not_there("SCMP_FLTATR_CTL_TSYNC"),
            5 => not_there("SCMP_FLTATR_API_TSKIP"),
            9 => not_there("SCMP_FLTATR_API_SYSRAWRC"),
            _ => not_there(&format!("attribute {attr}")),
        }
        Ok(())
    }))
}

fn conditions(arguments: &[ArgCmp]) -> Result<Vec<Condition>, Errno> {
    arguments
        .iter()
        .map(|c| {
            let compare = match c.op {
                1 => Compare::Ne(c.a),
                2 => Compare::Lt(c.a),
                3 => Compare::Le(c.a),
                4 => Compare::Eq(c.a),
                5 => Compare::Ge(c.a),
                6 => Compare::Gt(c.a),
                7 => Compare::MaskedEq(c.a, c.b),
                _ => return Err(Errno::EINVAL),
            };
            Ok((c.arg as usize, compare))
        })
        .collect()
}

unsafe fn add(
    ctx: *mut Context,
    action: u32,
    syscall: c_int,
    arguments: &[ArgCmp],
    exact: bool,
) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.and_then(|ctx| {
        if !is_action(action) {
            return Err(Errno::EINVAL);
        }
        let conditions = conditions(arguments)?;
        ctx.steps
            .push(Step::Rule(action, syscall, conditions, exact));
        let r = ctx.filter();
        if r.is_err() {
            ctx.steps.pop();
        }
        r.map(drop)
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_rule_add(
    ctx: *mut Context,
    action: u32,
    syscall: c_int,
    n: c_uint,
    arguments: Arguments,
) -> c_int {
    match arguments.0.get(..n as usize) {
        // SAFETY: the caller has a context.
        Some(a) => unsafe { add(ctx, action, syscall, a, false) },
        None => -libc::EINVAL,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_rule_add_exact(
    ctx: *mut Context,
    action: u32,
    syscall: c_int,
    n: c_uint,
    arguments: Arguments,
) -> c_int {
    match arguments.0.get(..n as usize) {
        // SAFETY: the caller has a context.
        Some(a) => unsafe { add(ctx, action, syscall, a, true) },
        None => -libc::EINVAL,
    }
}

unsafe fn array<'a>(n: c_uint, arguments: *const ArgCmp) -> Option<&'a [ArgCmp]> {
    match n {
        0 => Some(&[]),
        1..=6 if !arguments.is_null() => {
            // SAFETY: the caller has that many.
            Some(unsafe { std::slice::from_raw_parts(arguments, n as usize) })
        }
        _ => None,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_rule_add_array(
    ctx: *mut Context,
    action: u32,
    syscall: c_int,
    n: c_uint,
    arguments: *const ArgCmp,
) -> c_int {
    // SAFETY: the caller has as many as he says.
    unsafe { array(n, arguments) }.map_or(-libc::EINVAL, |a| {
        // SAFETY: the caller has a context.
        unsafe { add(ctx, action, syscall, a, false) }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_rule_add_exact_array(
    ctx: *mut Context,
    action: u32,
    syscall: c_int,
    n: c_uint,
    arguments: *const ArgCmp,
) -> c_int {
    // SAFETY: the caller has as many as he says.
    unsafe { array(n, arguments) }.map_or(-libc::EINVAL, |a| {
        // SAFETY: the caller has a context.
        unsafe { add(ctx, action, syscall, a, true) }
    })
}

/// Only a hint about the order of tests, which a search does not have.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_syscall_priority(
    ctx: *mut Context,
    _syscall: c_int,
    _priority: u8,
) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.map(drop))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_export_bpf(ctx: *mut Context, fd: c_int) -> c_int {
    // SAFETY: the caller has one.
    status(
        unsafe { context(ctx) }
            .and_then(|ctx| ctx.program())
            .and_then(|program| {
                // SAFETY: the caller has it open, and keeps it.
                let mut f = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
                f.write_all(&program).map_err(|_e| Errno::ECANCELED)
            }),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_load(ctx: *mut Context) -> c_int {
    // SAFETY: the caller has one.
    status(unsafe { context(ctx) }.and_then(|ctx| {
        let filter = ctx.filter()?;
        if ctx.no_new_privileges {
            // SAFETY: only numbers.
            let r = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
            if r < 0 {
                return Err(Errno::ECANCELED);
            }
        }
        filter.load()
    }))
}

unsafe fn resolve(name: *const c_char, f: impl FnOnce(&str) -> Option<i32>) -> c_int {
    if name.is_null() {
        return NR_SCMP_ERROR;
    }
    // SAFETY: the caller has a string.
    let name = unsafe { CStr::from_ptr(name) };
    name.to_str().ok().and_then(f).unwrap_or(NR_SCMP_ERROR)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_syscall_resolve_name(name: *const c_char) -> c_int {
    // SAFETY: as above.
    unsafe { resolve(name, syscall_list::seccomp_syscall_resolve_name) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn seccomp_syscall_resolve_name_arch(
    arch: u32,
    name: *const c_char,
) -> c_int {
    // SAFETY: as above.
    unsafe {
        resolve(name, |n| {
            syscall_list::seccomp_syscall_resolve_name_arch(token(arch), n)
        })
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn seccomp_syscall_resolve_num_arch(arch: u32, number: c_int) -> *mut c_char {
    let name = syscall_list::seccomp_syscall_resolve_num_arch(token(arch), number);
    // The caller calls free().
    name.and_then(|n| CString::new(n).ok())
        .map_or(null_mut(), |n| {
            // SAFETY: it is a string.
            unsafe { libc::strdup(n.as_ptr()) }
        })
}

/// Tests set it so that they get what an old kernel cannot do either. Ours always has all of what systemd uses.
#[unsafe(no_mangle)]
pub extern "C" fn seccomp_api_set(_level: c_uint) -> c_int {
    0
}

macro_rules! not_there {
    ($($name:ident)+) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name() {
                not_there(stringify!($name))
            }
        )+
    };
}

not_there! {
    seccomp_api_get
    seccomp_attr_get
    seccomp_export_bpf_mem
    seccomp_export_pfc
    seccomp_merge
    seccomp_notify_alloc
    seccomp_notify_fd
    seccomp_notify_free
    seccomp_notify_id_valid
    seccomp_notify_receive
    seccomp_notify_respond
    seccomp_precompute
    seccomp_syscall_resolve_name_rewrite
    seccomp_transaction_commit
    seccomp_transaction_reject
    seccomp_transaction_start
    seccomp_version
}
