# Oxidized Libc

A C library in Rust for programs in Rust: `libc.a`, which takes the place of glibc's when a program is linked statically. Rust's standard library for
`x86_64-unknown-linux-gnu` stands on it as the compiler brings it along, with not a line changed, and so does everything that calls `libc::...` by
name. Such a program is one file without a dynamic linker, and nothing in it was ever C.

Its first user is [`../systemd`](../systemd), as a build option. What that needs is here, and little beyond it.

## State

| | |
|-|-|
| Functions | 651, in 10,200 lines. 260 of them are a system call and nothing else |
| Processors | x86-64. `src/arch.rs`, `Tcb` and the relocations would have to be written again for another one |
| Compared with glibc 2.44 | `tests/compare.nu` calls both and compares what they do: 3.5 million results, all equal but for the [differences](#differences) |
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
- **Reading with stdio**, `printf()` with positions, wide characters, `long double`, cancelling threads, `SIGEV_THREAD`. Nothing in Rust calls these.
- **`setuid()` and its relatives in a program with several threads**: `EAGAIN`. glibc makes the other threads follow with a signal.

What is missing is missing when a program is linked, not when it runs: there is no function that only pretends.

## Differences

From glibc, as far as `tests/compare.nu` has found any:

- A sum of `strtod()` that is too small for all of its digits does not set `ERANGE`, unless it becomes 0.
- `mktime()`: another hour if the clock on the wall was never there and `tm_isdst` contradicts, or for zones with a negative summer time.
- `fnmatch()` with `FNM_PATHNAME`: a slash in brackets ends them.
- `getaddrinfo()` asks for IPv6 and IPv4 one after the other. `x.localhost` is always this machine.
- `glob("file/")` finds nothing, where glibc finds the file.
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
