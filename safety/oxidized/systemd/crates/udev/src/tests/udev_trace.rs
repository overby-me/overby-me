//! A tracer in the same process: it finds the note, says that it is there, and puts a breakpoint where the "nop" is.
#![cfg(target_arch = "x86_64")]

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicUsize, Ordering::Relaxed};

use super::*;

struct Note {
    provider: String,
    name: String,
    location: usize,
    base: usize,
    semaphore: usize,
    arguments: String,
}

fn number(b: &[u8], at: usize, size: usize) -> usize {
    let mut n = [0; 8];
    n[..size].copy_from_slice(&b[at..at + size]);
    usize::from_le_bytes(n)
}

/// What is in the section .note.stapsdt of this program.
fn notes() -> Vec<Note> {
    let elf = std::fs::read("/proc/self/exe").unwrap();
    let (headers, size) = (number(&elf, 0x28, 8), number(&elf, 0x3a, 2));
    let section = |i: usize| {
        let h = &elf[headers + i * size..][..size];
        let (offset, length) = (number(h, 0x18, 8), number(h, 0x20, 8));
        (number(h, 0, 4), number(h, 4, 4), offset..offset + length)
    };
    let names = &elf[section(number(&elf, 0x3e, 2)).2];
    let mut l = Vec::new();
    for i in 0..number(&elf, 0x3c, 2) {
        let (name, kind, range) = section(i);
        if kind != 7 || !names[name..].starts_with(b".note.stapsdt\0") {
            continue;
        }
        let mut b = &elf[range];
        while !b.is_empty() {
            let (owner, length) = (number(b, 0, 4), number(b, 4, 4));
            assert_eq!((owner, number(b, 8, 4)), (8, 3));
            assert!(b[12..].starts_with(b"stapsdt\0"));
            let data = &b[20..20 + length];
            let mut texts = data[24..]
                .split(|b| *b == 0)
                .map(|t| str::from_utf8(t).unwrap().to_owned());
            l.push(Note {
                location: number(data, 0, 8),
                base: number(data, 8, 8),
                semaphore: number(data, 16, 8),
                provider: texts.next().unwrap(),
                name: texts.next().unwrap(),
                arguments: texts.next().unwrap(),
            });
            b = &b[20 + length.next_multiple_of(4)..];
        }
    }
    l
}

/// Where the program is in memory, compared with what the notes say.
fn bias() -> usize {
    unsafe extern "C" fn first(
        info: *mut libc::dl_phdr_info,
        _: usize,
        data: *mut c_void,
    ) -> c_int {
        // SAFETY: the C library passes a valid structure, and we passed the place for the result.
        unsafe { data.cast::<usize>().write((*info).dlpi_addr as usize) };
        1
    }
    let mut bias = 0usize;
    // SAFETY: the function above only uses its arguments.
    unsafe { libc::dl_iterate_phdr(Some(first), (&raw mut bias).cast()) };
    bias
}

const REGISTERS: [(&str, c_int); 14] = [
    ("ax", libc::REG_RAX),
    ("bx", libc::REG_RBX),
    ("cx", libc::REG_RCX),
    ("dx", libc::REG_RDX),
    ("si", libc::REG_RSI),
    ("di", libc::REG_RDI),
    ("8", libc::REG_R8),
    ("9", libc::REG_R9),
    ("10", libc::REG_R10),
    ("11", libc::REG_R11),
    ("12", libc::REG_R12),
    ("13", libc::REG_R13),
    ("14", libc::REG_R14),
    ("15", libc::REG_R15),
];

/// The register of an argument like "4@%r8d", as a number in the context of a signal.
fn register(argument: &str) -> usize {
    let (_, register) = argument.split_once("@%").unwrap();
    let register = register.strip_prefix(['r', 'e']).unwrap();
    let register = register.strip_suffix('d').unwrap_or(register);
    let (_, i) = REGISTERS.iter().find(|(n, _)| *n == register).unwrap();
    usize::try_from(*i).unwrap()
}

/// Which registers are looked at, what was in them, and the texts to which the first five point.
static ARGUMENTS: [AtomicUsize; 6] = [const { AtomicUsize::new(0) }; 6];
static VALUES: [AtomicI64; 6] = [const { AtomicI64::new(0) }; 6];
static TEXTS: [[AtomicU8; 32]; 5] = [const { [const { AtomicU8::new(0) }; 32] }; 5];

extern "C" fn on_trap(_: c_int, _: *mut libc::siginfo_t, context: *mut c_void) {
    // SAFETY: with SA_SIGINFO the kernel passes one.
    let registers = unsafe { &(*context.cast::<libc::ucontext_t>()).uc_mcontext.gregs };
    for (value, argument) in VALUES.iter().zip(&ARGUMENTS) {
        value.store(registers[argument.load(Relaxed)], Relaxed);
    }
    for (text, value) in TEXTS.iter().zip(&VALUES) {
        let p = std::ptr::with_exposed_provenance::<u8>(value.load(Relaxed) as usize);
        for (i, to) in text.iter().enumerate().take_while(|_| !p.is_null()) {
            // SAFETY: a string that is there while the trace point is hit, and all of them are shorter than the place for it.
            let b = unsafe { p.add(i).read() };
            to.store(b, Relaxed);
            if b == 0 {
                break;
            }
        }
    }
}

#[test]
fn a_tracer_gets_the_arguments() {
    let Ok(dev) = Device::new_from_syspath("/sys/class/net/lo") else {
        println!("No /sys, skipping.");
        return;
    };
    let point = |line: u32| device_trace_point!(of_the_test, &dev, "50-ä.rules", line);
    // Nobody is there.
    point(1);

    let notes = notes();
    let mine: Vec<_> = notes.iter().filter(|n| n.name == "of_the_test").collect();
    let [note] = mine[..] else {
        panic!("{} notes", mine.len());
    };
    assert_eq!(note.provider, "udev");
    assert_ne!(note.base, 0);

    let arguments: Vec<_> = note.arguments.split(' ').collect();
    assert_eq!(arguments.len(), ARGUMENTS.len());
    for (i, a) in arguments.iter().enumerate() {
        assert!(a.starts_with(if i < 5 { "8@" } else { "4@" }), "{a}");
        ARGUMENTS[i].store(register(a), Relaxed);
    }

    let bias = bias();
    let nop = std::ptr::with_exposed_provenance_mut::<u8>(bias + note.location);
    let semaphore = std::ptr::with_exposed_provenance_mut::<u16>(bias + note.semaphore);
    let page = nop.map_addr(|a| a & !0xfff);
    let all = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
    // SAFETY: the page is code of this program, which nobody else changes. The breakpoint has a handler, and goes on behind it.
    unsafe {
        assert_eq!(nop.read(), 0x90);
        assert_eq!(semaphore.read_volatile(), 0);
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_trap as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO;
        assert_eq!(
            libc::sigaction(libc::SIGTRAP, &raw const action, std::ptr::null_mut()),
            0
        );
        if libc::mprotect(page.cast(), 4096, all) < 0 {
            println!("Code cannot be changed here, skipping.");
            return;
        }
        nop.write_volatile(0xcc);
        semaphore.write_volatile(1);
    }
    point(77);

    assert_eq!(
        VALUES[0].load(Relaxed),
        0,
        "nothing has happened to the device"
    );
    let text = |i: usize| {
        let text = TEXTS[i].iter().map(|b| b.load(Relaxed)).collect();
        let text = String::from_utf8(text).unwrap();
        text.trim_end_matches('\0').to_owned()
    };
    assert_eq!(text(1), "lo");
    assert_eq!(text(2), dev.syspath());
    assert_eq!(text(3), "net");
    assert_eq!(text(4), "50-ä.rules");
    assert_eq!(VALUES[5].load(Relaxed) as u32, 77);
}
