# Oxidized Libc

A C library in Rust for programs in Rust: `libc.a`, which takes the place of glibc's when a program is linked statically. Rust's standard library for
`x86_64-unknown-linux-gnu` stands on it as the compiler brings it along, with not a line changed, and so does everything that calls `libc::...` by
name. Such a program is one file without a dynamic linker, and nothing in it was ever C.

Its first user is [`../systemd`](../systemd), as a build option. What that needs is here, and little beyond it.

## State

| | |
|-|-|
| Functions | 744, in 11,900 lines. 260 of them are a system call and nothing else |
| Processors | x86-64. `src/arch.rs`, `Tcb` and the relocations would have to be written again for another one |
| Compared with glibc 2.44 | `tests/compare.nu` calls both and compares what they do: 5.2 million results, all equal but for the [differences](#differences) |
| Tests of others | those of Rust for its own library, musl's libc-test, the Open POSIX Test Suite and two more: [below](#tests) |
| Crates | `libc` (types and constants), `libm`, `unwinding` and `gimli` (panics and backtraces). All are MIT or Apache-2.0 |

It is new, and the only programs that have ever run on it are those of this repository. Do not trust it with anything that matters.

## Use

```sh
nix build .#oxidized-libc       # lib/libc.a, and empty archives for what glibc has in others
rustc -C target-feature=+crt-static -C link-arg=-nostartfiles -L native=result/lib --target x86_64-unknown-linux-gnu main.rs
```

`--target` matters with cargo, even if it is the machine that compiles: without it build scripts and macros get the flags as well.

A project of its own takes the derivation as a sysroot. There is no crate to depend on, since the linker is where it comes in.

## What is not there

- **Loading libraries.** `dlopen()` fails. A module in C needs glibc, and two C libraries in one process do not work.
- **Languages.** There are `C` and `C.UTF-8`. Names of months, numbers and messages are English, whatever `$LANG` says.
- **Modules for names.** `/etc/nsswitch.conf` is not read. Users and groups come from the files in `/etc`, and from `_nss_systemd_*()` if the program has these
  functions linked in. Hosts come from `/etc/hosts` and the servers in `/etc/resolv.conf`.
- **Reading with stdio**, `printf()` with positions or `%n`, wide characters, `long double`, cancelling threads, `SIGEV_THREAD`. Nothing in Rust calls these.
- **`setuid()` and its relatives in a program with several threads**: `EAGAIN`. glibc makes the other threads follow with a signal.

What is missing is missing when a program is linked, not when it runs: there is no function that only pretends. A `printf()` that is asked for what it does not know ends
the program, since it cannot tell where the next argument is.

## Tests

```sh
nix build .#checks.x86_64-linux.oxidized-libc-compare -L    # the same calls with glibc, a minute
nix build .#checks.x86_64-linux.oxidized-libc-rust -L       # Rust's own tests, six minutes and much to compile
nix build .#checks.x86_64-linux.oxidized-libc-upstream -L   # the other suites, in a virtual machine, eight minutes
```

The last two run the tests that others have written for their libraries, each once with glibc and once with this. Their sources are fetched when they run, and nothing of them is in this
repository. On 2026-12-30:

| Tests | All | Apply | Pass | With glibc |
|-|-|-|-|-|
| Rust 1.99.1, for `std` | 917 | 914 | 913 | 914 |
| for `alloc` | 1,822 | 1,822 | 1,822 | 1,822 |
| for `core` | 2,783 | 2,781 | 2,781 | 2,781 |
| [libc-test](https://github.com/bytecodealliance/libc-test) of musl: `functional`, `regression`, `math` | 339 | 154 | 124 | 146 |
| [Open POSIX Test Suite](https://github.com/linux-test-project/ltp): `conformance/interfaces`, `conformance/behavior`, `functional` | 1,626 | 1,094 | 1,016 | 1,017 |
| picolibc: its own but for mathematics, libc-testsuite, newlib's | 113 | 46 | 25 | 27 |
| wasi-libc | 90 | 46 | 30 | 29 |

**Why the others do not apply.** Rust ignores five itself, as they take long or fail by chance. A test in C does not apply if it calls a function that is not here, or is about one:

- libc-test: 57 want `long double`, 47 mathematics that Rust does not call (`j0()`, `nextafter()`), 20 reading with stdio, 11 wide characters, 42 something else, first of all
  `regcomp()`. Four load a shared library, and four do not compile with glibc's headers. Its directory `api` is about headers, of which there are none here.
- Open POSIX: 121 are about semaphores and memory with names (`sem_open()`, `shm_open()`), 111 about barriers, spin locks and attributes of locks, 67 about cancelling
  threads, 65 about attributes of threads for scheduling, 61 about `aio_read()` and the like, 54 about `mq_timedsend()` and `mq_notify()`, 53 about others. `conformance/definitions` is about
  headers, and `stress` runs until somebody stops it.
- picolibc and wasi-libc: reading with stdio and wide characters for the most part. 16 of wasi-libc are one half of a pair of programs, and 20 do not compile here.
- The tests of the crate `libc` compare its declarations with headers in C. This library has none: it takes its declarations from that crate.

Functions that a test only uses on its way, such as `strerror()`, are in [`tests/upstream/support.c`](tests/upstream/support.c), which is no part of the library.

**What applies and does not pass**, though it does with glibc. Each has its reason in [`tests/upstream/expected.nuon`](tests/upstream/expected.nuon) or `tests/rust.nu`, and any other fails the check:

- One of `std` looks for a function with `dlsym()`, and a static program has no table of names.
- 21 of `math`: nobody looks at the flags of the processor and at other ways to round than the usual one, as everywhere in Rust. In four of these a result is wrong by up to 3.2 units
  in the last place, where the test allows 1.5: `sinh()`, `tgamma()` and `lgamma_r()` of the crate `libm`.
- Three use `%n`, which writes to memory by order of a text. It is left out on purpose.
- One wants a timer that starts a thread, one more than 128 keys, and one asks for a thread that is gone, which is undefined.

The tests that pass with neither want what the system does not give them (a scheduler for real time, root), or have another library in mind.

They were worth it: they found a division by a function that was not linked, waits without end for times that are none, threads that waited for themselves, `sysconf()` that denied
signals and clocks, and signs of 0. All of that is corrected, and has its cases in `examples/compare.rs`.

## Differences

From glibc, as far as `tests/compare.nu` has found any:

- A sum of `strtod()` that is too small for all of its digits does not set `ERANGE`, unless it becomes 0.
- `mktime()`: another hour if the clock on the wall was never there and `tm_isdst` contradicts, or for zones with a negative summer time.
- `fnmatch()` with `FNM_PATHNAME`: a slash in brackets ends them.
- `getaddrinfo()` asks for IPv6 and IPv4 one after the other. `x.localhost` is always this machine.
- `glob("file/")` finds nothing, where glibc finds the file.
- `sinh()`, `tgamma()` and `lgamma_r()` are less exact, and mathematics in general does not care for the flags of the processor or another way to round.
- `tcgetattr()` leaves out the second speed (`CIBAUD`).
- The table of the allocator for `malloc_info()` has no arenas and bins, because there are none.

## Security

Honestly, against glibc:

| | glibc | here |
|-|-|-|
| Metadata of the allocator | next to the blocks, with checks | apart from them. A block that is given back twice, or never was one, ends the program |
| Position independent, `relro`, `now` | yes | yes. There is no PLT, and no pointers of a dynamic linker |
| Stack protector | in glibc itself, and for C that asks for it | for C that asks for it. Rust code has none in either case |
| Shadow stack (CET) | yes, if everything has it | no |
| `setjmp()` pointers, `atexit()` lists | encrypted | no `setjmp()`. The list is as it is |
| fork(), signals, threads at the same time | thirty years of reports | weeks of tests |
| Who looks for mistakes in it | many | nobody yet |

The last two lines weigh more than all others together.

## Documentation

- [ARCHITECTURE.md](ARCHITECTURE.md): how it works, and why it is not Eyra
- [PLAN.md](PLAN.md): what this is for beyond systemd

## License

MIT OR Apache-2.0 WITH LLVM-exception, with one exception: [`src/texts.rs`](src/texts.rs) has the texts of `strerror()` and `gai_strerror()` of glibc 2.44 word for word,
because people and scripts look for them, and is LGPL-2.1-or-later like these ([LICENSE-LGPL-2.1](LICENSE-LGPL-2.1)). So whoever gives away a program with this library has to
keep to that license for this file. With other texts in it that would go away.

Everything else was written from the manual of glibc, POSIX, the documentation of the kernel and of ELF, and from what glibc does when it is called. No code of glibc or musl
was looked at for it or copied, and of c-scape only which functions it has and which of them give up. The author has seen such code before, as everybody has: the order in which `mktime()` tries offsets, for one, is an idea of glibc's.
