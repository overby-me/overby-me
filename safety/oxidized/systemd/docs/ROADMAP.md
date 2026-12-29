# What is left

Ordered by what it means for somebody who wants to use this. What is different from upstream on purpose is not here but in
[DEVIATIONS.md](DEVIATIONS.md).

## 1. A real machine

Everything so far ran in virtual machines. That is the largest gap, and no further green number closes it.

- One daemon under C's PID 1 on one machine that does not matter much, with a way back. `safety/oxidized/nixos/rung1.nix` is a
  module for that, with networkd, resolved, timesyncd, sysusers and tmpfiles to choose from. All five work in a VM.
- Then PID 1 with all programs, from an entry of its own in the boot menu: `safety/oxidized/nixos/rung2.nix`. `faults.nu` next to it lists
  what went wrong. Then a machine that somebody works on.

**When to stop.** If PID 1 still needs fixes for hangs or crashes at a steady rate after a month on a real machine, ship the daemons
under C's PID 1 and leave it at that. Decide it then, by the list of faults, and write the decision down here.

## 2. Missing parts

| What                              | Who misses it                                                                                 | Remarks                                                                                                     |
| --------------------------------- | --------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| Boot loader and stubs             | nobody who keeps upstream's                                                                   | `crates/sd-boot` and `crates/sd-stub` are from before the rewrite. Either port `src/boot` or remove them    |

## 3. Never seen to work

Ported and compared by reading, but no test or comparison has reached it. The first ones are what a laptop needs.

- **Sleep**: hibernation and resuming from a real image, suspend-then-hibernate with a battery. Suspend was seen in a VM.
- **Graphics**: logind handing the DRM master from one session to the next, and hidraw devices. The VM's kernel has no DRM.
- **Batteries, radios**: the warning of battery-check, saving and restoring rfkill, chassis types from ACPI and device trees.
- **Security tokens**: a real FIDO2 token, a PKCS#11 token with a PIN pad. Tests use a mock and SoftHSM. The TPM was always `swtpm`.
- **Network**: wifi, a real ModemManager, NetLabel, teql, SR-IOV on real cards. DNS over TLS was only tried against `openssl s_server`,
  LLMNR over TCP only in unit tests.
- **Questions at a terminal**: firstboot asking for the root password, cryptenroll for a PIN, password agents on several consoles, with
  Plymouth and with `--wall`.
- **polkit** that asks a user who answers. Only refusals and rules that say yes were tried.
- **Disks**: ATA, SCSI, optical, MTD. BitLocker volumes, lock-gpt and lock-file-system of pcrlock on real disks, btrfs behind
  `/dev/root`.
- **Shutdown**: a hanging unmount, remount or sync, a swap that is in use, a hardware watchdog.
- **Homes** on CIFS.
- **Machines**: `machinectl login`, `restart`, vsock names of machines that are VMs, `/run/host/unix-export` in a real container.
- **vmspawn**: `--coco=` on a host with SEV-SNP or TDX (TEST-94-COCO wants one). QEMU's command line is the same as with C, but no
  confidential machine was ever started. `--console=gui` with a window, a directory that belongs to the foreign UID range, and other
  architectures than x86-64.
- **Clouds**: imds with a real provider, attestation reports from confidential virtual machines, credentials in SMBIOS data.
- **Remote hosts**: `--host=` over ssh, and `systemd-stdio-bridge --machine=` with a container.
- **Services**: host names that need DNS, and the watchdog, in socket-proxyd. Upload targets of systemd-report.
- **Desktop**: a session that starts the units of the autostart generator.
- **PID 1**: a core dump of PID 1 itself.
- **Old kernels**: nsresourced before Linux 6.2.
- **The C libraries**: a desktop whose programs all use them, big-endian and 32-bit systems, and AArch64. sd-bus with a container or over `ssh`.
- One comparison ran once and with mistakes in its script: systemd-import and importd as root and as a user with foreign UIDs. The
  corrected script has not run.

## 4. Worse than C

- Compressed journal fields and core dumps are larger: the zstd encoder has one level. A binding to libzstd would do, or a better
  encoder.
- `--grep=` and `LogFilterPatterns=` lack parts of PCRE2, among them recursion.
- The journal's network programs: P-521, Ed448, HTTPS and SOCKS proxies, HTTP/2.
- Messages about JSON do not say where the mistake is. `sd_varlink::json::Value` would have to carry positions.
- `ERRNO=` is missing in some messages.
- machined and hostnamed on machines with a special vsock CID: `machined.rs` has to call `vsock_check_available()`, hostnamed the
  function of the same name in sd-hwdb.
- Size: 54 MB for all programs and their shared library, C has 29.
- Memory: 2.0 MB for each process of a booted system (proportional set size), C has 1.7. PID 1 and journald differ most, by 1.3 and
  1.8 MB. Nobody has looked into why.

All of these are entries in [DEVIATIONS.md](DEVIATIONS.md) with the mark "Gap".

## 5. Keeping it right

- **Security.** Memory safety covers what is Rust. What was written anew instead of using a library that many eyes have seen deserves
  a review by somebody else: the seccomp compiler, the X.509 code, the TPM command layer, the PKCS#7 writer, the 2,300 `unsafe` blocks.
- **Fuzzing.** Unit tests replay 16 of upstream's 43 corpora. Those of unit files, calendar expressions, D-Bus messages, JSON,
  Varlink and user records are missing, and nothing generates new input.
- **Comparisons with C** found more than the suite did, and are not in the repository. They would have to go in, run against a
  pinned C build, and fail on a new difference only.
- **Tests that only run by hand**: 77 of the 87 that nixpkgs has for its systemd: [TESTING.md](TESTING.md#on-nixos).
- **Unit tests** of upstream that could be ported: 22 files, [TEST-OVERRIDES.md](TEST-OVERRIDES.md#upstreams-unit-tests).
- **New releases of systemd.** The version is pinned: a check fails when nixpkgs moves on. Then `tools/upstream-changes.nu OLD NEW` lists
  the files of upstream that differ, with their ports. Without tests, 262.3 has 337 of them with 8,300 new lines and 3,000 removed, and
  263 another 1,579 with 96,000 and 29,000. So a stable release is some work, and a new version about an eighth of this port again.
  Nobody has done either yet.
- **Upstream begins with Rust as well.** 263 can be built with programs in Rust (`-Drust=`): systemd-keyring-setup is the first, on
  bindings to C's libsystemd-shared. What becomes of that decides what this port is good for in the long run.
- **Upstream** should hear about the mistakes that were found: the entries marked "Fixed" in [DEVIATIONS.md](DEVIATIONS.md), and those
  at its end. Nothing has been sent.
