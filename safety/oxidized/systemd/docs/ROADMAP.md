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

No program is missing. The boot loader and the stubs were only built for x86-64.

### 100 % Rust

All programs are, but they load C libraries. `tools/check-pure.nu PACKAGE` lists what is left. On 2026-12-31 that were 13 things in the package for
NixOS: four libraries, four parts of the C library, the start files of GCC, `ring`, which contains C and assembly, and the interfaces to modules that others
write in C, for PAM, for PKCS#11 and for TPMs. No script is left.

With all options in Rust it names eight: no library is loaded then but glibc, and by systemd-driver-host the drivers of others. With the C library of point 3 below these are the same eight, but in another number of files. **173 of 176 programs are in three files in which there is no object
file of a C compiler, no C library, no libgcc_s, no dynamic linker and no start file of anybody else**: `systemd`, `systemd-executor`, `systemd-programs`. What is not Rust in them is
assembly inside of Rust: some 60 instructions in the C library, for starting, system calls and threads, and single ones in the crate `cmov`, in `zeroize`, in the standard library
and in our `sd_basic::dlopen_note` and probes of udev. What is left in the other 18 files:

| Files | Not Rust | Why |
|-|-|-|
| `systemd-userwork`, `systemd-executor-c`, `systemd-driver-host`, `libsystemd-shared` for these, two wrappers of nixpkgs | glibc, the dynamic linker, libgcc_s, start files | they load modules in C: NSS, PAM, and drivers for tokens and TPMs |
| `libsystemd.so.0`, `libudev.so.1`, three modules for PAM, four for NSS | glibc, start files | programs of others load them, and have it anyway |
| three token plugins | glibc, start files, and libcryptsetup | only libcryptsetup loads them, whose interface they are. `systemd-cryptsetup` does without them |

The way from there:

1. Cryptography: libcryptsetup, OpenSSL and `ring`, libfido2. The options `$SYSTEMD_OPTION_CRYPTSETUP=rust` and `$SYSTEMD_OPTION_CRYPTO=rust` choose
   ours, and are off until somebody with experience has reviewed the crates that do it.
2. What connects to the rest of the system: modules for PAM, tokens and TPMs that others write in C. They need a C library in the process that loads
   them, so that has to be a program of its own. For tokens and TPMs there is [one](ARCHITECTURE.md#drivers-in-a-process-of-their-own), see below. For
   [PAM](ARCHITECTURE.md#pam) it is `systemd-executor-c`, in the build of the next point. libpam and libp11-kit are not needed any more, and the
   modules of PAM that most services have are there in Rust. They wait for a review as well (`$SYSTEMD_OPTION_PAM_MODULES=rust`).
3. The C library itself, which Rust's standard library stands on. `safety/oxidized/libc` is one in Rust, and most programs run on it if the package has the
   option `cLibrary`: [ARCHITECTURE.md](ARCHITECTURE.md#without-a-c-library).

`libsystemd.so.0`, `libudev.so.1`, and the modules for PAM and NSS are Rust, but the programs that load them bring their own C library.

**Drivers in a process of their own by default?** `$SYSTEMD_OPTION_DRIVERS=process` works without the rest of this. For it: a driver that crashes or hangs
does not take systemd-cryptsetup along at boot, and its mistakes do not reach the key of the disk. Against it, and what would have to happen:

- An initrd lists its files one by one. dracut, mkinitcpio and the module for NixOS have to know `systemd-driver-host`, or a disk with a token cannot be
  opened any more. Its absence is a warning in the log, and the passphrase still works.
- SELinux and AppArmor: the policies of distributions have no rule for it.
- Nobody has tried it with a real token, only with SoftHSM, and with TPMs in software. A PIN pad and a driver with a dialog of its own should be among the first.
- Each module that is configured costs a process, and so 2 ms: `systemd-cryptenroll --pkcs11-token-uri=list` takes 3.4 ms instead of 1.8.

### The C library

**Go on, but do not make it the default yet.** [Without a C library](ARCHITECTURE.md#without-a-c-library) has the design and the measurements. What spoke for it on 2026-12-30: NixOS
boots with 173 of the programs, all unit tests pass that do not load a library, and 72 of the 90 tests of nixpkgs pass that the glibc build passes. It is not slower. Of the
other 18, 17 are more variants of the four for `systemd-boot` that pass and `switchTest` is the sum of three that pass: these were not run. Ten of the 72 want LUKS, and
ran with libcryptsetup, where the programs for it stay on glibc. Since there is `sd-luks`, four of them have passed with `cryptsetupLibrary = "rust"` as well:
`systemd-cryptenroll`, `systemd-initrd-luks-password`, `systemd-initrd-luks-tpm2` and `systemd-repart-factory-reset`. Two of the 72 fail now and then, with upstream's systemd
as well: [TESTING.md](TESTING.md#on-nixos). What is left:

| Group | State | Left |
|-|-|-|
| system calls, files, terminals, formats, math | done | nothing known |
| start, processes, threads, signals, memory | done for x86-64 | a review by somebody who has written a C library. For another processor `arch.rs`, the relocations and `Tcb`: some hundred lines |
| time zones | done | nothing known |
| users and groups | done, by way of `nss-systemd` and systemd-userdbd. Users of LDAP have a test | nothing known |
| names of hosts | done, compared with glibc on 13 names and 8 services | asking for IPv4 and IPv6 at once. `/etc/gai.conf`, if anybody uses it |
| locales | `C.UTF-8` | dates in other languages: glibc's files would have to be read. Better leave it |
| loading modules | not possible | the three programs of `package/c-library.nuon`, which is as few as it gets while others write modules in C. A review of the PAM modules in Rust |
| one program | done | smaller private memory: 1.6 MB of pointers are relocated in each process, of which it needs a third. SELinux, which cannot tell the programs apart |

**When to make it the default**: after the options for cryptography, on which it depends for PID 1, and when a machine has run with it for a month without a fault that glibc would not have had. **When to
stop**: if that month shows faults in threads, signals or fork(), which tests are bad at finding. The daemons under glibc lose nothing by it, as the sources are the same.

## 3. Never seen to work

Ported and compared by reading, but no test or comparison has reached it, because a virtual machine on x86-64 cannot show it. What one
can show, with the hardware that QEMU and the kernel emulate, is in the tests in `nixos/`: [TESTING.md](TESTING.md#on-nixos).

- **Real hardware**: the lid, the battery, graphics cards, radios, tokens and disks of these tests are emulated. Real firmware and drivers
  have habits of their own, first of all with sleep.
- **Chassis types** from device trees, which x86-64 does not have.
- **Security tokens**: a FIDO2 token that has to be touched or checks a fingerprint, a PKCS#11 token with a PIN pad. QEMU's CanoKey
  is always touched, and SoftHSM has no pad, which only a module made for tests said it has. The TPM was always `swtpm`.
- **Network**: a real ModemManager, since nothing emulates a modem. An answer over LLMNR that is cut short: resolved never sends one.
- **Disks**: writable discs, since QEMU's drives only read, tapes and DASD.
- **Boot loader and stub**: real firmware, first of all, and that of Apple's computers. A real shim, whose protocols were only imitated.
  A driver that works in `EFI/systemd/drivers/`, and a real Windows: programs of our own were in their places. Confidential virtual
  machines and their measurements. A TPM that fails in the middle.
- **vmspawn**: `--coco=` on a host with SEV-SNP or TDX (TEST-94-COCO wants one). QEMU's command line is the same as with C, but no
  confidential machine was ever started.
- **Clouds**: imds with a real provider, attestation reports from confidential virtual machines.
- **Other architectures** than x86-64, for the programs and for the C libraries: AArch64, big-endian and 32-bit systems. They need builds
  of their own, which nobody has made.

## 4. Worse than C

- Size: 53 MB for all programs and their shared library, C has 29. With `opt-level = "s"` it would be 48, and `journalctl --verify`
  would take a third longer.
  The HTTP client with TLS is in six programs, a megabyte each: in the shared library it would be mapped by PID 1 as well.
- Memory: 2.0 MB for each process of a booted system (proportional set size), C has 1.7. Most of it is code that is mapped, of which there
  is twice as much. The heap of PID 1 has 2.6 MB, that of C's 2.0. In other daemons it is 0.1 to 0.4 MB more.
- `sd-crypt` and `sd-luks`, the experiment in place of libcryptsetup, which is off unless one asks for it. Before anybody turns it on, somebody who knows the
  subject has to review it: first how a header is written (`header.rs`, `keyslot.rs` and `reencrypt.rs` in `sd-luks/src/luks2`), and the crates `xts-mode` and `ccm` with
  what is around them, which were never audited. Volumes with OPAL or with tags in the metadata of the disk are refused.

What is missing in a program is an entry in [DEVIATIONS.md](DEVIATIONS.md) with the mark "Gap" as well.

## 5. Keeping it right

- **Security.** Memory safety covers what is Rust. What was written anew instead of using a library that many eyes have seen deserves
  a review by a person who knows the subject: the seccomp compiler, the HTTP servers and clients, the PAM stacks and
  modules, the TPM command layer, the PKCS#7 writer, the boot loader, and the 2,900 `unsafe` blocks. An automated review on 2026-12-29 went
  through the boot loader and the stub, certificates, seccomp filters, the two C libraries and 100 of the `unsafe` blocks. It found six
  mistakes, all fixed: a changed copy of a trusted certificate was accepted, for example, and conditions on socket calls were missing in filters
  for 32-bit programs. A second one on 2026-12-30 went through `sd-compress`, the patterns of `--grep=`, and `sd-tpm2` above the command
  layer. What it found is fixed as well: patterns and log messages that kept the matcher busy without an end, memory for each block of an .xz
  file, secrets that stayed behind in memory that was given back, and loops that ended only if the TPM wanted it. Left from the two:
  - `pidref_safe_fork()` with `CLOSE_ALL_FDS` or `PACK_FDS` relies on its caller and is not `unsafe`: the child closes descriptors that its copies of
    values of the parent still own, so it has to execute something or to exit. About 50 places use it.
  - Secrets on the stack are not erased, only those on the heap. C erases some of its variables there, too.
- **Cryptography without OpenSSL** is there but off (`CRYPTO=rust`). Before anybody turns it on a person who knows the subject has to review the
  crates and what is ours, such as the X.509 code of `sd-tls`, in the order that [ARCHITECTURE.md](ARCHITECTURE.md#cryptography) has for that.
- **Fuzzing.** Each of upstream's targets is there and runs for a moment in the check of the unit tests. Somebody has to let `just fuzz` run for
  hours now and then. What has no target: the replies of netlink, QEMU's protocol, `/proc` and `/sys`.
- **Comparisons with C** for the daemons and what talks to them, for homed, cryptsetup, repart and images: `comparisons/` only has what works
  without a running system, and the boot loader, [TESTING.md](TESTING.md#comparing-with-c).
- **Tests that only run by hand**: 77 of the 87 that nixpkgs has for its systemd: [TESTING.md](TESTING.md#on-nixos).
- **New releases of systemd.** The version is pinned: a check fails when nixpkgs moves on. Then `tools/upstream-changes.nu OLD NEW` lists
  the files of upstream that differ, with their ports. Without tests, 262.3 has 337 of them with 8,300 new lines and 3,000 removed, and
  263 another 1,579 with 96,000 and 29,000. So a stable release is some work, and a new version about an eighth of this port again.
  Nobody has done either yet.
- **Upstream begins with Rust as well.** 263 can be built with programs in Rust (`-Drust=`): systemd-keyring-setup is the first, on
  bindings to C's libsystemd-shared. What becomes of that decides what this port is good for in the long run.
- **Upstream** should hear about the mistakes that were found: the entries marked "Fixed" in [DEVIATIONS.md](DEVIATIONS.md), and those
  at its end. Nothing has been sent.
