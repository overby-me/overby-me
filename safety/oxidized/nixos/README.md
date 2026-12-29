# Oxidized NixOS

NixOS with a Rust user space.

## Overview

`rust-nixos` is a NixOS configuration that systematically replaces core C user space components with Rust alternatives using NixOS's `system.replaceDependencies.replacements` mechanism. The result is a bootable NixOS system where the init system, shell, privilege escalation, and core utilities are all written in Rust.

This serves as both a proof-of-concept for an oxidized Linux distribution and as an integration test bed for Rust system components — particularly [oxidized-systemd](../systemd), which replaces PID 1 and the entire systemd suite.

## Replacements

| Component | C Original | Rust Replacement | Module | Status |
|-----------|-----------|-----------------|--------|--------|
| Init / service manager | [systemd](https://github.com/systemd/systemd) | [oxidized-systemd](../systemd) | [`systemd.nix`](systemd.nix) | ✅ Active |
| Privilege escalation | [sudo](https://www.sudo.ws/) | [sudo-rs](https://github.com/trifectatechfoundation/sudo-rs) | [`sudo.nix`](sudo.nix) | ✅ Active |
| Shell | [bash](https://www.gnu.org/software/bash/) | [brush](https://github.com/reubeno/brush) | [`bash.nix`](bash.nix) | 🚧 Experimental |
| Core utilities | [coreutils](https://www.gnu.org/software/coreutils/) | [uutils](https://github.com/uutils/coreutils) | [`coreutils.nix`](coreutils.nix) | 🚧 Experimental |

Modules marked **Active** are enabled in the default `rust-nixos` configuration. **Experimental** modules are available but commented out in [`default.nix`](default.nix) pending further integration work.

## How It Works

NixOS's `system.replaceDependencies.replacements` performs a closure-wide substitution — every package in the system closure that depends on the original package gets rebuilt (or binary-patched) to reference the replacement instead. This means the swap is not just surface-level; the entire dependency graph is rewritten.

systemd does not need that: `systemd.nix` sets `systemd.package = pkgs.oxidized-systemd`, which NixOS uses for the initrd as well. Units, udev rules, configuration and manual pages in that package are upstream's, all programs are ours. The build fails if one of upstream's is left over without a reason in [`../systemd/package/upstream.nuon`](../systemd/package/upstream.nuon).

Two modules are for real machines, where upstream's systemd stays what boots by default. [`rung1.nix`](rung1.nix) swaps the programs of single services. [`rung2.nix`](rung2.nix) puts oxidized-systemd as a whole into an entry of its own in the boot menu, so that every restart leads back. [`faults.nu`](faults.nu) lists what went wrong during a boot.

The `bash.nix` module is more involved — it builds a small C wrapper that translates bash's CLI conventions (single-character flags like `-eu`) into brush's option syntax, handles signal setup for serial consoles, and `execv`s into brush.

## Configurations

| Configuration | Description |
|--------------|-------------|
| `nixos-nix` | Vanilla NixOS baseline (no Rust replacements) |
| `rust-nixos` | NixOS with Rust user space (active replacements enabled) |

Both configurations share [`base.nix`](base.nix), which sets up a QEMU guest with systemd-networkd, systemd-resolved, and an auto-login user.

## Usage

### Prerequisites

- [Nix](https://nixos.org/) with flakes enabled
- [just](https://github.com/casey/just) (available in the dev shell)
- [cloud-hypervisor](https://www.cloudhypervisor.org/) for VM execution
- A TAP network device (`vmtap0`) for VM networking, or `sudo` access for automatic setup

### Build & Run

```shell
# Build the disk image
just build

# Boot the VM interactively (serial console)
just run
```

### Testing

```shell
# Boot, log in, start a container, switch to another configuration
just test

# The same machine with a Python prompt
just test-interactive
```

[`nixos-test.nix`](nixos-test.nix) has `systemd.nix` and `sudo.nix` in its machine, not the experimental modules. [`rung1-test.nix`](rung1-test.nix) boots upstream's systemd with the services of `rung1.nix`. [`rung2-test.nix`](rung2-test.nix) goes through the boot menu and back, and changes PID 1 in both directions while the system runs.

### Analysis

```shell
# Compare closure sizes between vanilla and oxidized NixOS
just compare-closure

# Diff package lists between the two configurations
just compare-packages

# Explore the dependency tree
just tree
```

## Project Structure

```text
rust-nixos/
├── default.nix      # Nix entry point: dev shell + NixOS configurations
├── base.nix         # Shared NixOS config (QEMU guest, networkd, resolved, users)
├── systemd.nix      # systemd → oxidized-systemd replacement
├── sudo.nix         # sudo → sudo-rs replacement
├── bash.nix         # bash → brush replacement (experimental)
├── coreutils.nix    # coreutils → uutils replacement (experimental)
├── nixos-test.nix   # VM test of systemd.nix and sudo.nix
├── rung1.nix        # Single services of oxidized-systemd under upstream's PID 1
├── rung1-test.nix   # VM test of rung1.nix
└── justfile         # Build, run, and test commands
```

## Related Projects

- [oxidized-systemd](../systemd) — The Rust systemd replacement that powers this configuration
- [oxidized-pkg-config](../pkg-config) — A Rust pkg-config implementation used in the build toolchain