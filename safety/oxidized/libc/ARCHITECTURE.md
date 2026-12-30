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
instead of loaded. The references to them are weak.

## Rules

- A function does what glibc's does, and `examples/compare.rs` shows it. If there is a difference, it is in README.md.
- What cannot be done returns an error or does not exist. No `todo!()`.
- `#![no_builtins]` has to stay, or the compiler makes a call of `memcpy()` out of the loop in it.
- Edition 2021, in which the body of an `unsafe fn` is unsafe: nearly every line here is.
