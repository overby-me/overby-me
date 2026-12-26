# Testing

Three layers: workspace unit tests, differential tests against real systemd, and the
upstream systemd integration suite in a NixOS VM.

## Unit tests

```sh
cargo test --workspace          # or: just test
cargo test -p libsystemd
cargo test -p libsystemd -- journal
```

About 9,700 test functions across 93 crates.

### Robustness fuzzers

Several parsers that consume attacker-influenced or corrupt input carry an in-tree,
dependency-free fuzzer: a seeded LCG assembles random inputs and each is run through the
parser under `std::panic::catch_unwind`. Where a parse can loop (calendar/time
`next_elapse` searches), a worker thread is joined under a 30s wall-clock budget so a
hang, not just a panic, fails the test. They take no new dependencies and run in a few
seconds each. Grep for `fn fuzz_`:

- binary journal objects (`c_journal`, `entry`) and the export format,
- the unit-file parser (`parse_file` + `parse_service`, including size/rlimit values),
- the calendar parser (`CalendarSpec::parse` + chained `next_elapse`),
- the `systemd-analyze` time parsers (`parse_timestamp`, `TimeSpan::parse`),
- the resolved/networkd wire parsers,
- the `systemd-network-generator` kernel-command-line parser + generator
  (`parse_cmdline` + `generate` over random `ip=`/`vlan=`/`bond=`/`rd.route=`/… soup),
- the `systemd-fstab-generator` fstab parser + emitters (`parse_fstab` + `emit_*`).

The time fuzzer caught a real overflow panic on an out-of-range year, and the journal
fuzzers caught amplification and underflow DoS bugs; the rest were clean nets. When adding
a parser over untrusted bytes, add a matching fuzzer.

## Differential tests

`crates/difftest` runs identical input through oxidized-systemd and through real systemd and
compares outputs, with built-in normalizers for timestamps, PIDs, boot IDs, machine IDs,
addresses and non-deterministic ordering.

```sh
just difftest                     # all
just difftest-list                # enumerate
just difftest-report              # JUnit + JSON + Markdown into result/
just difftest-update-snapshots    # approve current outputs as golden
```

### In-process differential oracles

A lighter-weight, host-independent complement runs a corpus through both the rust
binary and the corresponding C binary in the same process and asserts they agree. Each
oracle is a `#[test]` gated on an env var naming the C binary, so plain `cargo test` and
CI without the C tools skip it silently. `just differential` resolves the C binaries
from `nixpkgs#systemd` and sets every gate:

```sh
just differential
```

Covered so far:

- journal export-format parsing (`systemd-journal-remote`);
- unit-name escaping (`systemd-escape`: escape / path / mangle / template / suffix /
  unescape, plus the option-validation and path-warning error paths);
- `systemd-analyze` `timespan` / `calendar` / `timestamp` / `exit-status` /
  `condition` / `compare-versions` / `capability` / `architectures`;
- the `systemd-id128` `show` table, the `-a APP` app-specific derivation, and the
  pretty / JSON output formats;
- the `systemd-creds list` empty-set `ENXIO` exit contract;
- `systemd-network-generator`: `ip=`, `ifname=`, `net.ifname_policy=`, `net.ifnames=`,
  `rd.route=`, and the merged `vlan=`/`bond=`/`bridge=` per-interface `.netdev`/`.network`
  files (whole generated file trees, byte-for-byte);
- `systemd-fstab-generator`: device-node canonicalization, `blockdev@` ordering,
  `SourcePath`/`Documentation`/`Where`/`Type`, and the `.requires`/`.wants` symlink tree.

Together these have found and fixed roughly two dozen real drift bugs, from a unitless
`timespan` read as microseconds instead of seconds and a UTC-suffixed `timestamp`
silently zeroing its seconds, to `systemd-network-generator` dropping an `rd.route=`
that shared an interface with `ip=`, and `systemd-fstab-generator` leaving `UUID=`
device specs unresolved and never ordering mounts after their `blockdev@` target.

Each oracle compares the *semantic* result, not raw stdout, and deliberately does not
flag these intentional differences:

- **Presentation.** Labels and column widths differ; `timespan` compares the μs value,
  `calendar`/`timestamp` the `Normalized form:` line, `exit-status` the name/class
  columns. rust's `timestamp` also prints an extra `(in UTC):` line, and the wall-clock
  `From now:` line is not compared.
- **Lenient vs strict arguments.** `systemd-analyze exit-status` warns and continues on a
  non-numeric argument where C errors and aborts, so the corpus feeds only numeric
  statuses.
- **No timezone database.** `systemd-analyze timestamp` evaluates in UTC and rejects a
  non-UTC zone rather than misparsing it; the corpus uses UTC-anchored inputs.
- **Environment-gated wiring.** `systemd-fstab-generator`'s fsck dependencies (both the
  per-mount `systemd-fsck@` and the root `systemd-fsck-root.service`) are gated in C on
  `sysfs_check()`, so their presence depends on the host and is excluded; the oracle
  compares a per-unit set of the environment-independent fields plus the non-fsck symlink
  tree, so header field order and section layout are also ignored.
- **Parsed-but-dropped inputs.** `systemd-network-generator` accepts `team=` and
  `net.ifnames=` but, like C, writes no file for them (`team=` is not even a C
  kernel-command-line option, and `net.ifnames=` is udev's concern). C also parses
  `bond=` options and then drops them, so the `.netdev` carries no `[Bond]` section.
  Everything the generator *does* emit — `ip=`/`ifname=`/`net.ifname_policy=`/`rd.route=`
  and the merged `vlan=`/`bond=`/`bridge=` `70-<ifname>.netdev`/`.network` files — is
  byte-faithful.

## Upstream's integration suite

`upstream/` runs the integration tests of the pinned systemd release exactly as upstream
ships them: no test script or unit is patched, skipped or replaced.

```sh
nix build .#checks.x86_64-linux.oxidized-systemd-upstream-TEST-07-PID1 -L    # our binaries
nix build .#checks.x86_64-linux.c-systemd-upstream-TEST-07-PID1 -L           # the C oracle
```

| File | Role |
|------|------|
| `systemd.nix` | Upstream's tree, unpatched, with prefix `/usr` and its tests installed. |
| `tree.nix`, `image.nix`, `initrd.nix`, `fixtures.nix`, `files/` | A distribution-like image, following upstream's `mkosi/` configuration, made of Nix packages. Our binaries replace upstream's of the same name. |
| `esp.nix` | Its EFI system partition: systemd-boot and a unified kernel image, signed for Secure Boot and with expected PCR values by upstream's `ukify`. |
| `kernel.nix` | nixpkgs' latest kernel, configured as the tests expect it. |
| `programs.nix` | Programs the tests use that nixpkgs does not have: dfuzzer and ISC's `dhcpd`. |
| `run.nix`, `run.nu` | Boot the image into one `TEST-*.service`. |
| `patch/` | The unit with which the guest confirms `--patch`. |
| `tests.txt` | Every test upstream registers. The `upstream-registry` check fails when it is stale. |

The registration (storage, firmware, kernel command line, credentials, qemu arguments) is
what `meson introspect` reports, so nothing about a test is transcribed by hand. The
verdict is upstream's as well: the guest's `EXIT_STATUS=`, sent over `AF_VSOCK`, has to
match the registered exit code, and the journal, which the guest forwards the same way,
must not contain a core dump the registration does not allow for.

As with mkosi, `firmware: auto` means a boot through OVMF and systemd-boot with Secure
Boot on, and the keys of the image enrolled. `linux` boots the kernel directly with the
initrd, and `linux-noinitrd` without one.

That last one is why the kernel is not nixpkgs' own: the drivers for the root file system
have to be built in. It also creates loop devices on demand only and supports 6rd tunnels,
as the kernels of the distributions do that upstream tests on. Drivers for hardware that
QEMU does not have are off, which keeps the image small. No binary cache has this kernel, so
a new version of nixpkgs costs a kernel build of about half an hour.

`boot` of `run.nix` is a script that runs a test outside of a Nix build:

```sh
boot TEST-07-PID1 OUTPUT-DIRECTORY --match-subtest '[.]exec-context[.]sh$' --timeout 120
```

`--patch TREE` tries out programs without a new image. The tree goes over the root file
system and, for tests that boot with one, over the initrd as well, whose unified kernel
image is rebuilt and signed for that. `--patch-root-only` and `--patch-initrd-only` tell the
two apart when something fails. Every system that boots, the initrd included, then compares
the checksums of the files, and of the running PID 1 if the tree has one. Unless all of them
confirm the tree, the result is `patch-missing`, whatever the test says, and the lines
starting with `patch:` tell why. A system that hangs before `basic.target` counts as well.

`--keep-journal` leaves the guest's journal in the output directory even if the test passes.
`serial.txt` has what the firmware and the kernel print before the console is up.

When a test fails, run it against the oracle first. A failure there is a gap in the image;
anything else is ours.

The whole suite is about three and a half hours of VM time on a busy machine with 20
threads, so under two hours with two VMs at a time. The longest tests are TEST-21-DFUZZER
(half an hour) and TEST-07-PID1 and TEST-85-NETWORK-NetworkdDHCPClientTests (12 minutes
each). A boot through UEFI adds 10 to 20 seconds, and minutes if the host is busy and the
test has a TPM, because the firmware then measures the kernel image into it.

Three tests skip themselves (exit status 77, result `skipped`), as they do in upstream's
own runs on a machine and a distribution like this one. Their checks do not build, so that
a skip never counts as a pass.

| Test | Why |
|------|-----|
| TEST-06-SELINUX | Wants the policy of CentOS, Fedora or openSUSE. Upstream's wrapper skips it on all others. |
| TEST-88-UPGRADE | Wants two sets of the distribution's rpm or deb packages to upgrade between. |
| TEST-94-COCO | Wants a host with confidential computing (SEV-SNP or TDX), and `systemd-vmspawn`. |

TEST-87-AUX-UTILS-VM passes, but its subtests `bind-volume`, `replace-storage` and
`vmspawn*` skip themselves: they need `systemd-vmspawn`, which upstream does not build in
release mode. TEST-21-DFUZZER only does something with a sanitizer or with
`TEST_RUN_DFUZZER=1`, which the runner sets, and then takes half an hour.

Differences from upstream's own runs: every test runs in a VM, as upstream's do when they
are not started by root, and the image has a `/nix/store` for the paths that are compiled
into nixpkgs' programs. The programs and libraries themselves are in `/usr` and work
without it, because many tests copy parts of `/usr` into a container.

## NixOS integration tests

The older harness. It boots a NixOS VM with oxidized-systemd as PID 1, installs the upstream
systemd test scripts and testdata, runs one test, and checks for the `/testok` marker. Many
of its wrappers patch the scripts, which [TEST-OVERRIDES.md](TEST-OVERRIDES.md) accounts for.

```sh
nix build .#checks.x86_64-linux.oxidized-systemd-test-01-basic -L
nix build .#checks.x86_64-linux.oxidized-systemd-test-74-aux-utils-cat -L
```

Never run plain `nix flake check`: this repo has thousands of check derivations and a
single evaluator peaks over 30 GiB. Use `just check` from the repo root, which drives
memory-capped `nix-eval-jobs` workers. A full run takes about an hour.

### The C systemd oracle

Every test is registered twice. `c-systemd-test-<name>` runs the same wrapper against
upstream C systemd instead of oxidized-systemd:

```sh
nix build .#checks.x86_64-linux.c-systemd-test-54-creds -L
```

This is the way to settle whether a failure is a oxidized-systemd defect or an artefact of
the NixOS VM. If the C build fails the same way with the override removed, the problem
is environmental and belongs in the permanent-exclusion list rather than the fix list.

### How a test is registered

`default.nix` reads every `*.nix` in `integration-tests/` (`lib.readDir`, no central
list) and turns each into a check named after the file. Adding a file is enough.

Each file is an attribute set consumed by `testsuite.nix`:

| Key | Purpose |
|-----|---------|
| `name` | Upstream family, e.g. `"07-PID1"`. Selects `test/units/TEST-<name>.sh`. |
| `testEnv.TEST_MATCH_SUBTEST` | Regex selecting one subtest of a multi-subtest family. |
| `patchScript` | Shell run in the unpacked test directory before execution. |
| `extraPackages` | Extra packages on the VM's PATH. |
| `testTimeout` | Seconds, default 1800. |
| `enableTpm` | Attach a software TPM at `/dev/tpmrm0`. Needed by TEST-70-TPM2. |
| `allowReboot` | Guest `systemctl reboot` restarts the VM instead of terminating QEMU. |
| `useBootLoader` | Boot through a real bootloader from a disk image, so a reboot re-runs the full boot and the driver's backdoor is re-established. Implies `allowReboot`. |

**A new `.nix` file is invisible to Nix until git tracks it.** In this colocated jj repo,
`jj commit` alone has not been sufficient. Run `git add <file>` and confirm with
`git ls-files` before spending a VM run. Edits to already-tracked files are picked up
without this.

### Why testsuite.nix patches stage 2

`testsuite.nix:143` overrides `system.build.bootStage2` with a copy of NixOS's
`stage-2-init.sh` that has this block stripped:

```bash
if test -w /dev/kmsg; then
    exec > >(tee -i /proc/self/fd/"$logOutFd" | while read -r line; do
        echo "<7>stage-2-init: $line" > /dev/kmsg
    done) 2>&1
fi
```

The process-substitution fd setup races against parallel kernel module auto-load during
early boot. If the subshell does not hook up fd 1 before the parent's next write, init
stalls with no panic and never execs `systemd`. This caused roughly a 30% VM-test flake
rate. NixOS on C systemd never hits it because `boot.initrd.systemd.enable` short-circuits
past the block, and oxidized-systemd does not ship a stage-1 systemd initrd. Everything else
in stage 2 is preserved verbatim; the only loss is the `<7>stage-2-init:` kmsg re-log.

Do not remove this override without re-measuring the flake rate.

### patchScript policy

`patchScript` exists for facts about the NixOS VM that differ from upstream's test
image, not for hiding failures. Legitimate uses:

- Absolute paths for bare commands in inline unit files (NixOS has no `/bin`, and
  inline units are subject to a compiled-in `DEFAULT_PATH_NORMAL`).
- Deleting upstream's `systemctl --no-block exit 123` line, which is its own VM-teardown
  convention; the NixOS driver uses the `/testok` marker instead.
- Appending `touch /testok` to a subtest that upstream runs under a parent harness.
- Genuine upstream typos, with the upstream line cited.

Anything that deletes an assertion, replaces a subtest, or short-circuits to `exit 77`
is an override and must be recorded in [TEST-OVERRIDES.md](TEST-OVERRIDES.md) with what
it would take to remove it.

### Known trap: a skip currently scores as a pass

`testsuite.nix` asserts `test -f /testok -o -f /skipped`, and exit code 77 creates
`/skipped` automatically. A test that runs zero lines therefore reports success. Until
that is changed, a green check is not by itself evidence that a test ran. Check
[TEST-OVERRIDES.md](TEST-OVERRIDES.md).

## Boot testing with rust-nixos

`../nixos` builds a minimal NixOS image with oxidized-systemd as PID 1 and boots it under
cloud-hypervisor with the serial console captured. From `rust-nixos/`:

```sh
just run                       # interactive, serial output on your terminal
just test                      # automated, streams output, pass/fail
just test-log /tmp/boot.log    # save the full boot log
just test-keep                 # keep the VM up afterwards for poking at it
```

## Debugging early boot failures

When a service crashes during early boot, stderr and the journal are usually gone
already: the mount namespace has hidden `/dev/console` and the journal socket. The exec
helper writes to `/dev/kmsg` through `libsystemd::kmsg_log`, which survives mount
namespace changes and shows up on the serial console.

Enable tracing for one unit:

```ini
[Service]
Environment=SYSTEMD_LOG_LEVEL=trace
```

Level resolution in the exec helper, highest priority first: the `SYSTEMD_LOG_LEVEL`
environment variable, then the level the manager passed in `ExecHelperConfig`, then the
built-in default of `warn`. Numeric syslog levels 0 to 7 are accepted.

Then filter the log:

```sh
grep 'oxidized-systemd\[systemd-timesyncd\]' /tmp/boot.log
```

After `ProtectKernelLogs=` hides `/dev/kmsg` the logger degrades silently and only
stderr remains. That is intended: the messages that matter for diagnosing sandbox setup
are the ones emitted before that point.
