# Libc-rs — Plan

Goal: a monorepo-owned, all-Rust libc substrate for Linux that
(a) runs the `rust/` tree's own tools, (b) becomes fully instrumentable under
Fe-C, and (c) feeds the NixOS-rs Rust-userspace trajectory.

## 1. Not vendored after all

The plan was to adopt Eyra, c-ward and origin. Their measured gaps for a program like systemd are in [ARCHITECTURE.md](ARCHITECTURE.md#why-it-is-not-eyra).
The substrate is therefore written here, with system calls as a table, and takes `unwinding`, `gimli`, `libm` and `libc` from crates.io.

## 2. Bring-up phases

| Phase | Deliverable | Gate |
| ----- | ----------- | ---- |
| **P0**, done | `packages.libc`: an archive that any version of the compiler links | `checks.compare`: the same results as with glibc, `checks.rust` and `checks.upstream`: the tests of others |
| **P1**, begun | Runs the monorepo's own tools | systemd as a build option: `../systemd/docs/ARCHITECTURE.md`. Then `bash`, `make`, `grep` |
| **P2** | Fe-C `case`-mode substrate | `fe-c-sysroot-case-*` builds the substrate instrumented; whole-process demo: one P1 tool, every crate incl. libc checked; RustSec-style FFI repro traps end to end |
| **P3** | NixOS-rs integration | Substrate consumable from `safety/oxidized/nixos`; static-service scope first |
| **P4** | `through`-mode substrate | Tracks Fe-C v1; the libc itself dialed up |

## 3. Policy

- Missing surface is added here, never as an ad-hoc hack in callers.
- A function comes with a call in `examples/compare.rs`.

## 4. Nix integration ❄️

Other projects take `packages.libc` as a sysroot, `-L native=`. They are published on their own and cannot depend on a path here.

## 5. Risks & mitigations

| Risk | Position |
| ---- | -------- |
| Unstable features | One, `thread_local`, with `RUSTC_BOOTSTRAP=1`; users of the archive need none |
| Missing libc surface | Fails when a program is linked, or returns an error; nothing pretends |
| No dynamic linking | Scope P3 to static services first; dynamic linking is an open question for the distro ambition, tracked, not hand-waved |
| Miri gap (asm syscalls) | Fe-C `case` mode covers what Miri can't reach here; Miri still runs on everything above the substrate |
| glibc compat edges | Static NSS/DNS is upstream-solved; PAM/NSS plugin ecosystems are explicitly out of scope |

## 6. Relationship to ../fe-c

This directory is why Fe-C gets to say "whole process." Fe-C's v0 gate builds
this substrate under `case` mode; this plan's P2 gate is that same event from
the other side. The two `rust-toolchain.toml` pins are one file.
