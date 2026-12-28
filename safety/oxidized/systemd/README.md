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

On 2026-12-28, with all programs of the port and its shared library installed together:

| Upstream's integration suite, unmodified | C 262.2 | This port |
|-|-|-|
| Tests registered by upstream | 106 | 106 |
| Skip themselves, with C as well | 3 | 3 |
| Pass | 103 | 103 |
| Fail | 0 | 0 |

That was with our programs put into upstream's system. With the package as it is installed 102 tests passed at the first attempt.
TEST-07-PID1 failed because of a race that upstream's PID 1 has as well. Ours does not have it any more, and the test has passed since
([docs/TEST-OVERRIDES.md](docs/TEST-OVERRIDES.md#flaky-with-c-as-well)).

17 of the 103 tests consist of 246 subtests. They passed in one piece, as upstream runs them, and with each subtest in a boot of its
own, which makes 332 units. Passing means that upstream's own script says so in a virtual machine, with nothing in it patched, and that
the machine has confirmed that the programs in it are ours. No test is overridden, and each leaves out what it leaves out with C. What a
pass does not say is in [docs/TEST-OVERRIDES.md](docs/TEST-OVERRIDES.md): some tests leave parts out, and TEST-02-UNITTESTS mostly
runs upstream's compiled unit tests, which test C code.

On NixOS, with the [package](#on-nixos) as PID 1, in the initrd and for all daemons, these pass:

- All 87 tests that nixpkgs has for its systemd (`systemd.nixosTests`), unmodified, and two more of nixpkgs. The boot loader in them is
  upstream's. `systemd-machinectl`, which is not one of the 87, cannot run: it wants `systemd-vmspawn`.
- A test of our own that boots, logs in, starts a container, switches to another configuration and executes PID 1 again.
- One with upstream's PID 1 and five of our programs: networkd, resolved, timesyncd, sysusers and tmpfiles.

In numbers:

- 175 crates with about 800,000 lines, unit tests and generated tables included
- About 3,430 unit tests, and 94 more that need privileges, a TPM or upstream's programs and are ignored by `cargo test`. A Nix check
  runs all of them in a virtual machine
- The programs were compared with C directly as well, over tens of thousands of command lines and calls. That is not part of the
  suite and does not run by itself, see [docs/TESTING.md](docs/TESTING.md#comparing-with-c)

It runs in virtual machines. Nobody has used it on a real machine for any length of time.

## What is not there

- `libsystemd.so` and `libudev.so`, the C libraries for programs of others. Upstream's work together with these daemons.
- The boot loader and the stubs for unified kernel images. `crates/sd-boot` and `crates/sd-stub` are older, incomplete and not
  tested.
- `systemd-vmspawn`, SELinux and AppArmor. The build of upstream that this was compared with does not have them either.

Known differences are in [docs/DEVIATIONS.md](docs/DEVIATIONS.md), what was never tested is in [docs/ROADMAP.md](docs/ROADMAP.md).

## How much of it is Rust

All code in this repository is. There are three things to know:

- One dependency compiles code that is not Rust: `ring`, which rustls needs, has C and assembly. That concerns the journal's
  network programs and systemd-report.
- Libraries that are not reimplemented are loaded when they are needed, as upstream does it: OpenSSL, libcryptsetup, libblkid,
  libfdisk, libcurl, libarchive, PAM and others. [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#libraries-loaded-at-run-time) has the list.
  What they do with data from outside is as safe as they are.
- System calls and these libraries take `unsafe` blocks, about 2,300 of them. Each has a comment that says why it is sound.

## Build

```sh
cargo build --release                                         # everything
cargo build --release -p systemd-core -p systemd-executor     # PID 1 and what it starts services with
```

All programs have upstream's names, but PAM modules, NSS modules and token plugins have to be renamed:
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#what-is-installed-where).

That puts the common code into each program. `just build-shared` builds them as they are installed, with that code once in
`libsystemd-shared-262.so`, which takes 54 MB instead of 374: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#the-shared-library).

### On NixOS

`oxidized-systemd` of the monorepo's flake is a whole systemd, for the initrd as well. The programs are ours. Units, udev rules, D-Bus
files, manual pages and what else is no program come from the build of upstream's that nixpkgs has, with the same options:

```nix
systemd.package = inputs.overby-me.packages.x86_64-linux.oxidized-systemd;
```

A NixOS container has a configuration of its own, which needs the line as well. Compared with nixpkgs' systemd, `systemd-vmspawn` and
AppArmor are missing.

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

See [LICENSE](LICENSE).
