//! What is specific to x86-64: the entry point, system calls, new stacks. Another processor needs this file, `Tcb` and the relocations again.
use core::arch::{asm, naked_asm};
use core::ffi::{c_int, c_long, c_void};

#[inline(always)]
pub unsafe fn syscall6(n: c_long, a: [usize; 6]) -> isize {
    let r: isize;
    asm!("syscall", inlateout("rax") n as isize => r, in("rdi") a[0], in("rsi") a[1], in("rdx") a[2], in("r10") a[3], in("r8") a[4], in("r9") a[5],
        lateout("rcx") _, lateout("r11") _, options(nostack));
    r
}

/// The kernel starts here, with `argc`, `argv`, `environ` and the auxiliary vector on the stack. In a static program that may be loaded anywhere
/// nobody has relocated anything yet.
#[unsafe(naked)]
#[unsafe(no_mangle)]
unsafe extern "C" fn _start() -> ! {
    naked_asm!(
        ".weak _DYNAMIC",
        ".hidden _DYNAMIC",
        ".hidden __ehdr_start",
        "xor ebp, ebp",
        "mov rdi, rsp",
        "lea rsi, [rip + _DYNAMIC]",
        "lea rdx, [rip + __ehdr_start]",
        "and rsp, -16",
        "call {start}",
        "ud2",
        start = sym crate::start::start,
    )
}

/// clone(2) with a stack of its own, on which the child calls `f(arg)` and ends when that returns.
#[unsafe(naked)]
pub unsafe extern "C" fn clone(
    f: unsafe extern "C" fn(*mut c_void) -> c_int,
    stack: *mut c_void,
    flags: usize,
    arg: *mut c_void,
    ptid: *mut c_int,
    tls: *mut c_void,
    ctid: *mut c_int,
) -> c_long {
    naked_asm!(
        "mov r11, rdi",
        "and rsi, -16",
        "sub rsi, 16",
        "mov [rsi], rcx",
        "mov [rsi + 8], r11",
        "mov rdi, rdx",
        "mov rdx, r8",
        "mov r8, r9",
        "mov r10, [rsp + 8]",
        "mov eax, 56",
        "syscall",
        "test rax, rax",
        "jnz 2f",
        "xor ebp, ebp",
        "pop rdi",
        "pop rax",
        "call rax",
        "mov edi, eax",
        "mov eax, 60",
        "syscall",
        "ud2",
        "2:",
        "ret",
    )
}

/// clone3(2), if the arguments have a stack for the child.
#[unsafe(naked)]
pub unsafe extern "C" fn clone3(
    args: *const libc::clone_args,
    size: usize,
    f: unsafe extern "C" fn(*mut c_void) -> c_int,
    arg: *mut c_void,
) -> c_long {
    naked_asm!(
        "mov r8, rdx",
        "mov r9, rcx",
        "mov eax, 435",
        "syscall",
        "test rax, rax",
        "jnz 2f",
        "xor ebp, ebp",
        "mov rdi, r9",
        "call r8",
        "mov edi, eax",
        "mov eax, 60",
        "syscall",
        "ud2",
        "2:",
        "ret",
    )
}

/// Ends a thread and gives back the stack that it stands on.
#[unsafe(naked)]
pub unsafe extern "C" fn unmap_and_exit(map: *mut c_void, len: usize) -> ! {
    naked_asm!(
        "mov eax, 11",
        "syscall",
        "xor edi, edi",
        "mov eax, 60",
        "syscall",
        "ud2"
    )
}

/// `SA_RESTORER`: the kernel returns from handlers through this.
#[unsafe(naked)]
pub unsafe extern "C" fn restore_rt() {
    naked_asm!("mov eax, 15", "syscall")
}

#[inline(always)]
pub fn thread_pointer() -> *mut crate::thread::Tcb {
    let p;
    // SAFETY: start() has set the register, and the first word it points to is its own address.
    unsafe { asm!("mov {}, fs:0", out(reg) p, options(nostack, preserves_flags, readonly)) };
    p
}

pub unsafe fn set_thread_pointer(p: *mut crate::thread::Tcb) -> bool {
    const ARCH_SET_FS: usize = 0x1002;
    syscall6(libc::SYS_arch_prctl, [ARCH_SET_FS, p as usize, 0, 0, 0, 0]) == 0
}

#[inline(always)]
pub fn pause() {
    core::hint::spin_loop();
}

pub fn trap() -> ! {
    // SAFETY: it does not return.
    unsafe { asm!("ud2", options(noreturn, nostack)) }
}
