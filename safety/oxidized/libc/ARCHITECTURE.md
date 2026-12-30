# Architecture

## Where it comes in

The linker gets `-lc` from Rust's standard library, finds our `libc.a` before glibc's, and takes `_start` from it, since `-nostartfiles` keeps glibc's away.
Nothing else is special: the compiler, its target and its precompiled standard library are the ordinary ones.

- **Why not a target of its own?** The standard library would have to be compiled for it, by everybody, for each version of the compiler, and all crates that
  ask for `target_env = "gnu"` would find something else.
- **Why not the standard library without a C library?** It calls one in about 150 places. A patched copy has to be carried along with each version of the
  compiler, every six weeks. And programs that call `libc::...` by name would still need one.
- **Why the interface of glibc, and not musl's?** The structures, constants and symbols are chosen by the target. That of musl would do as well. With glibc's
  the same sources and the same standard library work with both, so that every program can be compared with itself.

## Why it is not Eyra

[PLAN.md](PLAN.md) wanted to adopt Eyra, c-ward (`c-scape`, `c-gull`) and origin. Measured by what systemd needs, on 2026-12-30 with `c-scape` 0.22.3:

- Of the 447 functions 394 exist by name, but these end the program: `sendmsg()` and `recvmsg()` with descriptors, `setuid()`, `setgid()`, `setgroups()`, `posix_spawnp()`,
  `__tls_get_addr()`, mutexes that check for errors, `syscall()`, `prctl()`, `fcntl()`, `getsockopt()` and `setsockopt()` with anything that is not in their lists.
- The lists are the reason. Each system call goes through `rustix`, whose types know which flags and options exist. That is right for a program, and wrong for a
  C library, which has to pass on what it does not know. systemd uses system calls in the year in which they are new.
- Users, groups and hosts are looked up by starting `getent`, a program of glibc.

So system calls are a table here (`src/calls.rs`), with one line for each. What Eyra has shown is that the standard library works like this, and the design of
`start()` and of `Tcb` is the one of origin. No code of it is in here. From the family of crates around it is `unwinding`.

## The parts

| Module | Contents |
|-|-|
| `arch` | assembly: `_start`, system calls, `clone()`, leaving a stack that is given back |
| `start` | relocation, the auxiliary vector, `.init_array`, `exit()` |
| `thread`, `sync` | threads and their variables, futexes, mutexes and the like for C code |
| `calls`, `signal`, `process`, `spawn`, `ipc` | the kernel |
| `mem` | `memcpy()` and strings, with SSE2 |
| `malloc` | the allocator |
| `fs`, `glob`, `terminal`, `utmp` | directories, `realpath()`, patterns, terminals, who is logged in |
| `time`, `tz`, `vdso` | calendars, time zones, the clock without a system call |
| `passwd`, `net`, `resolve` | users and groups, interfaces, hosts |
| `printf`, `stdio`, `strtod`, `locale`, `math`, `env`, `sysconf`, `dl` | what the name says |

**Until `relocate()` is done no `static` with a pointer in it may be used**, and until `start_main()` is done no thread variable, `errno` first of all.

**The allocator.** Blocks up to 32 KiB come from spans of 64 KiB with one size each. All spans are in a range of 16 GiB of addresses, of which a megabyte at a time
becomes usable. The sizes and the bits that say what is free are in another range, with a page without access in between. Larger blocks are mappings, with
a page in front. There is one lock, which a program with one thread does not take.

**Threads** are created with `clone()` and not `clone3()`, which systemd's filters refuse: a daemon with `RestrictNamespaces=` could not start any. Only a process in
another control group needs `clone3()`, `pidfd_spawn()` with `POSIX_SPAWN_SETCGROUP`.

**`posix_spawn()`** shares its memory with the child and stops until that has executed the program, so it takes as long in a process with a gigabyte as in a small one.

**Users.** After the files the functions `_nss_systemd_getpwnam_r()` and so on are asked, if the program has them: the ones of `libnss_systemd.so.2`, linked in
instead of loaded. The references to them are weak, and the only ones that are: `tests/check-calls.nu` sees to that, in the archive and in each program that is linked.

## Rules

- A function does what glibc's does, and `examples/compare.rs` shows it. If there is a difference, it is in README.md.
- What cannot be done returns an error or does not exist. No `todo!()`.
- `#![no_builtins]` has to stay, or the compiler makes a call of `memcpy()` out of the loop in it.
- Edition 2021, in which the body of an `unsafe fn` is unsafe: nearly every line here is.

## AArch64

A design with numbers. There is no code for it. The numbers are counted in the sources on 2026-12-30, of 11,900 lines, and the times measured.

| What | Here, on x86-64 | There | Change |
|-|-|-|-|
| `src/arch.rs` | 138 lines, 8 pieces of assembly: `_start`, a system call, `clone()`, `clone3()`, `unmap_and_exit()`, the return from handlers, the thread pointer, a trap | the same pieces: `svc 0` with the number in `x8`, `mrs` and `msr` of `tpidr_el0`, for which no system call is needed | becomes `arch/x86_64.rs`, and a file of the same size beside it |
| Assembly elsewhere | 4 pieces in `mem.rs` and `passwd.rs`. The aliases in `env.rs` and `tz.rs` fit every processor | `rep movsb` and `rep stosb` have no counterpart that all processors have, a weak function is loaded with `adrp` and `ldr` | 3 places |
| `Tcb` | the thread pointer is the address of `Tcb`, and the thread's variables are in front of it | the thread pointer is the address of 16 bytes that belong to the ABI, with the variables behind them, at a multiple of their alignment. `Tcb` has to be in front | `Template::room()` and `set_up()`, `thread_pointer()`, and where `pthread_create()` and `start_main()` place it: about 40 lines. `me`, `canary` and `guard` are not needed there |
| Relocations | `R_X86_64_RELATIVE` (8), and `RELR` | `R_AARCH64_RELATIVE` (1027), and `RELR` | one number. A program that is linked statically has no other kind |
| vDSO | `__vdso_clock_gettime` | `__kernel_clock_gettime`. The reader knows both kinds of hash tables already | one name |
| System calls | 251 by name | 24 of them do not exist: `poll`, `pipe`, `dup2`, `epoll_wait`, `rename`, `unlink`, `mkdir`, `readlink`, `chmod`, `pause`, `alarm` and the like | 30 places call `ppoll`, `pipe2`, `renameat2`, `unlinkat` and so on instead. That would do for x86-64 as well, so there would be one table |
| Pages | 4096, in 48 lines of 9 files. 7 of these are about errors of system calls, and 4 about buffers | 4, 16 or 64 KiB, which only the kernel knows | 37 lines take it from the auxiliary vector: the allocator, stacks, `relro`, `sysconf()` |
| `memcpy()` and strings | 475 lines, with 23 uses of SSE2, `_mm_movemask_epi8` among them | NEON, which has no such mask. Shifting pairs into 64 bits does its work | the helpers, and the loops that count bits of a mask: about 60 lines |
| `char` | has a sign | has none | `c_char` is an alias that the compiler checks. What compares with 0 has to be looked at |
| Memory order | 70 atomic operations say what they need, 42 of them `Relaxed`. The processor gives more than they ask for, so a mistake would never show | the processor does what they say | each has to be read again. No test on x86-64 finds a mistake, and QEMU on x86-64 does not either |
| Crates | `libc`, `libm`, `unwinding`, `gimli` | all of them know AArch64 | none |
| Constants and structures | of the crate `libc` | the same crate, other numbers | our own structures in the place of glibc's have assertions about their size |
| `tests/check-calls.nu` | reads `call` and `jmp` | `bl`, `blr`, and an address made of two instructions | a second reader |

That is about 350 lines, and the review of the 70 atomic operations, which is the larger part of the work.

**What compiles it.** nixpkgs has a compiler for it that runs on x86-64, of the same version and with the standard library, in its binary cache
(`pkgsCross.aarch64-multiplatform.buildPackages.rustc`, 2 GB).

**What the tests run on.** Nobody here has the hardware, so QEMU has to do. The same small program, once each, on a computer that had other work as well:

| | x86-64 | User mode | A whole machine, without KVM |
|-|-|-|-|
| Computing, a loop in Python | 0.36 s | 9.7 s | 14.1 s |
| SHA-256 of 64 MB | 0.42 s | 0.72 s | 0.5 s |
| 300 times `fork()` | 0.30 s | 2.5 s | 4.9 s |
| 2,000 threads, one after the other | 0.29 s | 10.4 s | 4.6 s |
| 300,000 system calls | 0.06 s | 0.68 s | 2.0 s |
| Until the first program runs | | at once | 4.1 s |

- **User mode** for what only computes: memory, numbers, printing, time, patterns, locales, users, names of hosts. `examples/compare.rs` runs there with glibc's library for AArch64 as the
  other side. It takes a tenth of the parts and most of the results.
- **A whole machine** for what is about the kernel: processes, signals, threads, files, terminals. User mode translates system calls and does not know all of them. It has no `clone3()`, and
  makes an ordinary `fork()` of a child that shares its memory until it executes something, on which `posix_spawn()` here is built.
- **Real hardware** for the order in which threads see memory, before anybody depends on it. QEMU gives the guarantees of the computer that it runs on.

The tests of others mostly wait, so in a whole machine they would take longer than the eight minutes of today, but by less than the table suggests. That was not measured.

**In which order.** The calls that both have, and the size of pages, on x86-64 first: that is most of the lines, and all tests are there to watch it. Then `arch` and `Tcb`, until a program without
threads runs in user mode. Then the machine.
