# Oxidized Systemd

<!-- publish:begin -->
> Part of the [overby.me monorepo](https://tangled.org/overby.me/overby.me), where this lives in
> [`safety/oxidized/systemd`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/systemd) and where all development happens.
>
> It is also published on its own, as
> [tangled.org/overby.me/oxidized-systemd](https://tangled.org/overby.me/oxidized-systemd) and
> [github.com/overby-me/oxidized-systemd](https://github.com/overby-me/oxidized-systemd). Both
> are read-only mirrors, rebuilt from the monorepo with
> [josh](https://github.com/josh-project/josh): a commit made to either is
> overwritten by the next sync, so please open issues and pull requests on the
> monorepo.
<!-- publish:end -->

[systemd](https://github.com/systemd/systemd) 262.2 in Rust: PID 1, the daemons, the command line tools, the generators, the
PAM modules and the NSS modules, under upstream's names and with upstream's interfaces.

The programs are ported from upstream's C sources file by file and function by function: same order of steps, same messages, same
error codes, same formats on disk and on the wire. Each of them can replace its C counterpart alone, in a system where all the
others are C. Units, rules, configuration files and the like are upstream's, unchanged.

## State

On 2026-12-31, with all programs of the port and its shared library installed together, as the package does it:

| Upstream's integration suite, unmodified | C 262.2 | This port |
|-|-|-|
| Tests registered by upstream | 106 | 106 |
| Skip themselves, with C as well | 1 | 1 |
| Pass | 105 | 104 |
| Fail | 0 | 1 |

TEST-65-ANALYZE fails, and will as long as this port does without libmount: it wants libsystemd-shared to declare that it loads that library. With
[one word of it changed](docs/TEST-OVERRIDES.md#tests-that-are-changed) all of it passes. The others passed at the first attempt. TEST-06-SELINUX and TEST-88-UPGRADE ran in
Fedora 45, with packages made of our programs, the others in an image of our own. The one that skips itself is TEST-94-COCO, which wants a processor with SEV-SNP or TDX.

17 of the tests consist of 246 subtests. They passed in one piece, as upstream runs them, and on 2026-12-29 with each subtest in a boot of its
own as well, which makes 334 units. Passing means that upstream's own script says so in a virtual machine, with nothing in it patched, whose
systemd is our package. Each leaves out what it leaves out with C. What a pass does not say is in
[docs/TEST-OVERRIDES.md](docs/TEST-OVERRIDES.md): some tests leave parts out, and TEST-02-UNITTESTS mostly runs upstream's compiled unit
tests, which test C code.

On NixOS, with the [package](#on-nixos) as PID 1, in the initrd and for all daemons, these pass:

- All 87 tests that nixpkgs has for its systemd (`systemd.nixosTests`), unmodified, and three more of nixpkgs. 21 of them are about
  the boot loader, which is ours as well.
- A test of our own that boots, logs in, starts a container, switches to another configuration and executes PID 1 again.
- Nineteen more of our own for what the others do not reach, with hardware that QEMU and the kernel emulate: sleep, graphical sessions, wifi,
  security tokens, questions at a terminal, disks and more: [docs/TESTING.md](docs/TESTING.md#on-nixos). Upstream's systemd passes the same.
- One with upstream's PID 1 and five of our programs: networkd, resolved, timesyncd, sysusers and tmpfiles.

`libsystemd.so.0` and `libudev.so.1`, for the programs of others, have all of upstream's 887 and 92 symbols:

- 19 C programs call them, in a virtual machine as root, and print the same 412,520 lines with upstream's libraries and with ours.
- NetworkManager, both D-Bus daemons, polkit, PipeWire, WirePlumber, UDisks, UPower and three Python bindings from nixpkgs run with ours.
- In the two tests with Fedora all of its programs use them.

In numbers:

- 203 crates with about 1,030,000 lines, unit tests and generated tables included
- 4,216 unit tests, and 441 more that need privileges, a TPM, upstream's programs or time and are ignored by `cargo test`. A Nix check
  runs all of them in a virtual machine, where they passed on 2026-12-31, the 4,216 as root and as another user
- All 43 of upstream's fuzz corpora are among them, each with input that is made from it
- The programs were compared with C directly as well, over tens of thousands of command lines and calls. A Nix check does that with the
  parsers of the command line tools, unit files, journals and the network's configuration, the rest does not run by itself, see
  [docs/TESTING.md](docs/TESTING.md#comparing-with-c)

It runs in virtual machines. Nobody has used it on a real machine for any length of time.

## What is not there

No program of upstream's build for x86-64 is missing. The boot loader has not been built for other processors.

Known differences are in [docs/DEVIATIONS.md](docs/DEVIATIONS.md), what was never tested is in [docs/ROADMAP.md](docs/ROADMAP.md).

## How much of it is Rust

All code in this repository is. There are four things to know:

- The standard library stands on glibc, as in every program in Rust. A [build option](docs/ARCHITECTURE.md#without-a-c-library), an experiment, links them with a
  C library in Rust: NixOS boots with that. Together with the options for crates in the place of OpenSSL and libcryptsetup these are 173 programs, PID 1 among them, in three
  files in which nothing was ever C. Three more need glibc, for modules in C.
- One dependency compiles code that is not Rust: `ring`, which rustls needs, has C and assembly. That concerns the journal's
  network programs, systemd-report, systemd-pull and systemd-imdsd. A [build option](docs/ARCHITECTURE.md#cryptography) does without it, and
  without OpenSSL, but experts have to look at that first.
- Libraries that are not reimplemented are loaded when they are needed, as upstream does it: OpenSSL, libcryptsetup,
  PAM and others. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#libraries-loaded-at-run-time) has the list.
  What they do with data from outside is as safe as they are.
- System calls and these libraries take `unsafe` blocks, about 3,000 of them. Each has a comment that says why it is sound.

## Build

```sh
cargo build --release                                         # everything
cargo build --release -p systemd-core -p systemd-executor     # PID 1 and what it starts services with
```

All programs have upstream's names, but PAM modules, NSS modules and token plugins have to be renamed:
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#what-is-installed-where).

That puts the common code into each program. `just build-shared` builds them as they are installed, with that code once in
`libsystemd-shared-262.so`, which takes 53 MB instead of 374: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#the-shared-library).

### On NixOS

`oxidized-systemd` of the monorepo's flake is a whole systemd, for the initrd as well. The programs are ours. Units, udev rules, D-Bus
files, manual pages and what else is no program come from the build of upstream's that nixpkgs has, with the same options:

```nix
systemd.package = inputs.overby-me.packages.x86_64-linux.oxidized-systemd;
```

A NixOS container has a configuration of its own, which needs the line as well.

To replace single services only, and keep upstream's PID 1, see `rung1.nix` in
[`safety/oxidized/nixos`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/nixos).

## Test

```sh
cargo test --workspace                                                       # unit tests
nix build .#checks.x86_64-linux.oxidized-systemd-upstream-TEST-01-BASIC -L   # one of upstream's tests, our programs
nix build .#checks.x86_64-linux.c-systemd-upstream-TEST-01-BASIC -L          # the same with upstream's programs
```

Do not run `nix flake check` in the monorepo, it needs more than 30 GiB of memory. See [docs/TESTING.md](docs/TESTING.md).

## Documentation

| File | Contents |
|-|-|
| [docs/DEVIATIONS.md](docs/DEVIATIONS.md) | Every known difference from upstream |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Crates, how the C sources map to them, PID 1, libraries, conventions for contributors |
| [docs/TESTING.md](docs/TESTING.md) | Unit tests, upstream's suite, comparisons with C |
| [docs/TEST-OVERRIDES.md](docs/TEST-OVERRIDES.md) | The ledger: every test that is skipped, incomplete, not ported or gone |
| [docs/ROADMAP.md](docs/ROADMAP.md) | What is left, by weight |
| [CHANGELOG.md](CHANGELOG.md) | Changes |

## License

[LGPL-2.1-or-later](LICENSE) like systemd, from whose sources this was rewritten, and GPL-2.0-or-later for udev. See
[LICENSES](LICENSES/README.md).
