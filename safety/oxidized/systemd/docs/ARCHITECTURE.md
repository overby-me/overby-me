# Architecture

The design is upstream's. One Rust module stands for one C file, functions keep their names, and the steps inside them their
order. Whoever knows systemd's sources knows where to look here, and the diff of a new upstream release says what there is to port.

This file has what is not obvious from that: the crates, the design of PID 1, the C libraries, and the rules for contributors.
What behaves differently is in [DEVIATIONS.md](DEVIATIONS.md).

## Crates

### Libraries

Each line only depends on lines above it, and all depend on sd-basic.

| Crate | Upstream | Contents |
|-|-|-|
| `sd-basic` | `src/basic`, `src/fundamental`, the part of `src/shared` that needs no event loop, bus or Varlink | strings, files, processes, mounts, logging, unit files, parsers, namespaces, seccomp, credentials, JSON |
| `sd-compress` | `src/basic/compress.c`, and the libraries it needs | xz, LZ4, Zstandard, gzip, bzip2 |
| `sd-event` | `sd-event` | the event loop |
| `sd-bus` | `sd-bus` | D-Bus: connections, messages, objects, introspection |
| `sd-varlink` | `sd-varlink`, the dispatcher of `sd-json` | Varlink, its interface definitions, `sd_basic::json` with what takes objects apart |
| `sd-bpf` | libbpf's role | a BPF assembler, a loader, ring buffers, type information |
| `sd-netlink` | `sd-netlink`, `firewall-util` | rtnetlink, generic netlink, nftables, sock_diag |
| `sd-blkid` | libblkid | what is on a disk: file systems, RAID, encryption, partition tables |
| `sd-fdisk` | libfdisk | GUID partition tables: reading, changing, writing |
| `sd-shared` | `src/shared` for command line tools | options, verbs, tables, pager, generators, bindings of C libraries |
| `sd-device`, `sd-hwdb` | `sd-device`, `sd-hwdb` | devices, monitor, hardware database |
| `sd-journal` | `sd-journal`, `logs-show`, `catalog` | the journal's files, reading, writing, sealing, output formats |
| `sd-userdb` | `userdb`, `user-record*`, `group-record*` | user and group records |
| `sd-bus-shared` | `src/shared/bus-*` | what clients on the bus share |
| `sd-daemon-shared` | `src/shared` for daemons, `sd-resolve` | the bus and Varlink in an event loop, polkit, worker processes |
| `sd-cryptsetup` | `src/cryptsetup/cryptsetup-tokens`, FIDO2 and PKCS#11 | security tokens |
| `sd-crypt` | libcryptsetup's role, without LUKS | dm-verity, dm-integrity, dm-crypt, BitLocker, TrueCrypt. Only used with a [build option](#build-options) |
| `sd-dissect` | `dissect-image`, `loop-util`, `mstack`, `fdisk-util` ... | disk images, partitions, block devices |
| `sd-net-shared` | `src/shared/netif-*`, `ethtool-util` ... | what udevd and networkd share |
| `sd-tpm2` | `tpm2-util`, `pcrextend-util`, `swtpm-util`, and the TSS libraries | TPM 2.0 from the commands up |
| `sd-boot-shared` | `bootspec`, `find-esp`, `pe-binary` ... | boot entries, kernel images |
| `sd-home-shared` | `home-util`, `user-record-sign` ... | what homed, homework, homectl and the PAM module share |
| `libsystemd-network` | `src/libsystemd-network`, `sd-network` | DHCP, NDisc, RADV, LLDP, IPv4LL, IPv4ACD |
| `libsystemd`, `libudev` | `src/systemd/*.h`, `src/libudev` | the [C libraries](#the-c-libraries) for programs of others. Nothing else here uses them |
| `sd-machine-shared` | `discover-image`, `machine-util`, `qmp-client` ... | images and machines, the protocol of QEMU |
| `sd-dns` | `src/shared/dns-*`, `resolve-util` ... | DNS records and packets |
| `boot` | `src/boot`, and its part of `src/fundamental` | what runs on the firmware: `no_std`, without sd-basic, compiled for UEFI and, for its tests, for Linux |

### Programs

A program is in the crate named like upstream's directory or program: `crates/hostnamed`, `crates/udev`, `crates/import`. Several
programs of one directory share a crate: `crates/report` has six. `crates/core` is a library and PID 1.

Some programs use code of another program, as in upstream:

- `executor` and `analyze` use `core`: the types of the settings, and the loader and verifier of units.
- `journal-upload`, `journal-gatewayd` and `report` use the HTTP and TLS half of `journal-remote`.
- `pull` uses `import`, `resolvectl` uses `resolved`, `rfkill` uses `udev`.

### From a C file to a Rust one

- `src/core/job.c` is `crates/core/src/job.rs`. Where a C file is very long the module has parts: `service.c` is `service.rs` and
  `service/*.rs`, `manager.c` is `manager.rs` and `manager/*.rs`. Everything is exported again from the first.
- Tests of a C file are next to its module or in `src/tests/` under the same name.
- `return -EINVAL` is `Err(Errno::EINVAL)`. A function that returns 0 or 1 without an error returns `Result<bool>`. `sd_bus_error *`
  is `Result<T, sd_bus::Error>`.
- NULL is `None`, `usec_t` is `sd_basic::time::Usec`, `USEC_INFINITY` is itself. `DEFINE_STRING_TABLE_LOOKUP` is `string_table!`,
  masks are `bitflags!`, `UnitVTable` and the like are tables of function pointers here as well.
- A hash table whose order can be seen is an `IndexMap`. A list that C prepends to has the entry that was added last at index 0.

## The event loop

`sd-event` is a loop with one thread, sources with priorities, and one dispatch per iteration. The loop is part of the state that
its handlers change, so a handler is `Fn(&mut M, SourceId, Fired)` and is given all of the state `M`. It captures handles and
indices, never references. An error turns the source off, as in upstream.

`sd-bus` and `sd-varlink` know nothing of the loop, they have `process()`. Two layers put them into it: `bus_event` and
`varlink_event`, once in `sd-daemon-shared` for all daemons and once in `core`. A daemon is a struct with a field
`daemon: Daemon<Self>` and `application!(Manager, daemon)`.

Upstream 262 has coroutines as well (`sd-future.h`, "fibers"), and these are left out. No program uses them yet: `sd_fiber_new()`, the
flags for handlers in fibers and `qmp_client_call()` only occur in the code that provides them and in tests. systemd-vmspawn sends
commands to QEMU and goes on in a callback when the reply is there. So does ours: the callback is an `FnOnce(&mut M, ...)` that owns
what it needs, and replies are handled in the order in which they come. A program that waits in fibers would have to be cut at each
wait, or bring an executor for `async` functions into `sd-event`.

Threads exist where upstream has them: `getaddrinfo()` in timesyncd and networkd, the writeback of journal files, and modules-load.
PID 1 has one thread.

## PID 1

`crates/core` is `src/core`: about 95,000 lines. There is one `Manager`, and it owns everything.

**Arenas instead of pointers.** Upstream's units and jobs point to each other. Here they live in arenas of the manager, and
`UnitIdx` and `JobIdx` are handles that can be copied. `m[u]` is the unit. A handle has a generation, so one that outlived its
unit finds nothing, even if the slot was used again, and `m[u]` fails an assertion where C would use freed memory. A C function
`int foo(Unit *u)` is `fn foo(m: &mut Manager, u: UnitIdx) -> Result`.

**Types of units.** `m[u].service()` and its siblings are the part that belongs to the type. The contexts that C embeds in several
types (exec, kill, cgroup and their runtimes) are fields of `Unit`.

**The loop.** `manager_loop()` works on the queues in order of importance (load, garbage collection, cleanup, cgroups, "upheld",
"bound", "unneeded", D-Bus ...) and starts over whenever one had something to do. When all are empty it waits for one event. Starting
or stopping a unit returns at once: the outcome is an event, such as `SIGCHLD`, a message of `sd_notify()`, a timer, or a change of
the mount table.

**Priorities** are upstream's and matter: a notification (-5) comes before the death of its sender (-4), and that before the cgroup
running empty (-2). Requests over the bus and Varlink (0) come before the run queue (101), so clients are served while
hundreds of jobs start.

**Reload, reexecution, soft reboot.** A request sets `m.objective`. The loop ends, and only then is the state written to a memfd and
read again, by the same process or by the program that it executes. The format is upstream's, key by key, for the manager,
units, jobs, and what systemd-executor gets. That is what lets ours and C's take each other's place: our executor has run the
suite under C's PID 1, and C's under ours. Executing one PID 1 from the other has no test.

**Failure.** A panic calls `abort()` and ends in the crash handler, which logs, dumps core and does what `CrashAction=` says. The
program has no `fn main()`: Rust's runtime would abort if there is no `/dev/null` yet.

**Starting a service** is systemd-executor's work, as in upstream. PID 1 spawns that program and hands it the serialized context. It
only forks itself for short helpers, for example to change the owner of a scope's cgroup.

## Libraries loaded at run time

Every program is linked against libc and libgcc_s only. What else upstream links or loads is either Rust here or loaded when the
first function of it is needed, like upstream does with `dlopen()`. `sd_basic::dlfcn_util::dlsym_table!` declares a library and its
functions, and `block_dlopen()` forbids it before a namespace of others is entered.

A missing library is not an error at start: the feature fails, or is left out, with a message at debug level. **So a package has to
put the directories of these libraries into the RUNPATH**, and a test that needs one passes without testing anything if it is
not there.

| Library | Used by |
|-|-|
| `libcrypto.so.4` or `.3` | signatures, certificates and keys: bootctl, creds with a certificate, cryptenroll, dissection of signed images, homed, journalctl `--image=`, keyutil, measure, pcrlock, pull, repart, report, resolved, resolvectl, sbsign, tpm2-setup, and the journal's network programs for keys that ring does not know |
| `libssl.so.4` or `.3` | resolved (DNS over TLS) |
| `libcryptsetup.so.12` | cryptsetup, veritysetup, integritysetup, cryptenroll, growfs, homework, repart, and whatever opens an encrypted image |
| `libcurl.so.4` | pull, imdsd |
| `libarchive.so.13` | import, export, pull, `systemd-dissect --make-archive` |
| `libcrypt.so.2` or `.1` | sysusers, firstboot, homectl, homed, homework |
| `libpwquality.so.1` | firstboot, homectl, homed |
| `libpam.so.0` | systemd-executor (`PAMName=`) and the PAM modules |
| `libfido2.so.1`, `libp11-kit.so.0` | cryptsetup, cryptenroll, homectl, homework, the token plugins |
| `libidn2.so.0` | networkd, resolved, resolvectl |
| `libdw.so.1`, `libelf.so.1` | coredump, `systemd-analyze inspect-elf` |
| `libxkbcommon.so.0` | localed |
| `libselinux.so.1` | PID 1, systemd-executor and all that create files, if SELinux is compiled in |
| `libapparmor.so.1` | PID 1 and systemd-executor, if AppArmor is compiled in |
| `libtss2-tcti-NAME.so.0` | whatever uses a TPM, if `$SYSTEMD_TPM2_DEVICE` says `NAME:...` for a transport other than `device` and `swtpm` |

These have a counterpart in Rust, written for this port: libseccomp (`sd_basic::seccomp_bpf`), libbpf (`sd-bpf`), libkmod
(`sd_basic::module_util`), libacl (`acl_util`), libaudit (`libaudit_util`), libmount (`libmount_util`, and `mount_monitor` of PID 1),
libqrencode (`qrencode`), PCRE2 (`pcre2_util`), the TSS (`sd_tpm2::tss`), libmicrohttpd and libcurl for the journal (`journal-remote`),
liblzma, liblz4 and libzstd (`sd-compress`, where crates stand in for zlib and libbz2), libblkid (`sd-blkid`), libfdisk (`sd-fdisk`).
rustls stands in for GnuTLS and OpenSSL in the journal's network programs. What is security relevant and new here is worth a second
look: the seccomp compiler, the X.509 code of `journal-remote`, and `sd_tpm2::tss`.

The encoder for zstd is a translation of libzstd's, and parts of the decoder are, so the license, BSD-3-Clause, has to stay with the
source and to go along with the programs: `crates/sd-compress/src/zstd/LICENSE`.

## Cryptography

Nothing here is an algorithm of our own. What needs one loads libcrypto of OpenSSL, as in upstream, or uses the crates below: that is the
[build option](#build-options) `CRYPTO`. It is `library` by default, until people who know cryptography have reviewed the other way.
`sd_shared::crypto_util` is the interface to both, and programs do not see which one they have.

The table says what would take the place of each group of functions, and what has no good answer. *Library* in the second column means that
OpenSSL is used with either option, and `EOPNOTSUPP` is returned where it is missing.

| What systemd uses | With `CRYPTO=rust` | Audits known to us | Known problems | Constant time with secrets |
|-|-|-|-|-|
| SHA-1, SHA-2, SHA-3 | `sha1` 0.11, `sha2` 0.11, `sha3` 0.11 | none | an old `sha2` miscomputed with AVX2, before 0.9.8 | yes |
| MD5, SM3 and others, by name | library: no program asks for them | | | |
| HMAC, HKDF, PBKDF2 | `hmac` 0.13, `hkdf` 0.13, `pbkdf2` 0.13 | none | none | yes |
| Argon2id (cryptenroll with a TPM's PIN) | `argon2` 0.6 | none | none | the second half depends on the password, as the algorithm wants it |
| single step KDF, KBKDF | library: only tests use them. `one-step-kdf` and `kbkdf` are release candidates | | | |
| AES in CBC, CTR, CFB and XTS (TPM sessions, the records of homed) | `aes` 0.9, `cbc` 0.2, `ctr` 0.10, `cfb-mode` 0.9, `xts-mode` 0.6 | `aes`: NCC Group 2020, of an older version. The modes: none | none | yes, with AES-NI and in the portable version |
| AES-GCM (homed with fscrypt) | `aes-gcm` 0.11 | NCC Group 2020, of an older version | an older version handed out the plaintext of damaged data, before 0.10.3 | yes, if the processor multiplies in constant time |
| Camellia, ARIA (a home directory with such a cipher) | library | | | |
| ECDH and ECDSA with P-256, P-384 and P-521 | `p256` 0.14, `p384` 0.14, `p521` 0.14 with `ecdsa` 0.17 | none, says each of them | `ecdsa` before 0.17.1 repeated nonces for hashes longer than 65 bytes with P-521, hence the lower bound in our manifest | that is their design, but nobody has checked what the compiler makes of it |
| P-192, P-224, SM2, brainpool | library: a TPM may have such a key, hardly any does. What crates there are have few users | | | |
| Ed25519 | `ed25519-dalek` 3.0 with `curve25519-dalek` 5.1 | Quarkslab 2019, of an older version. The portable backend has machine-checked proofs | `curve25519-dalek` before 5.1 got points wrong with AVX-512, hence the lower bound | yes |
| Ed448 | library: `ed448-goldilocks` is a pre-release | | | |
| RSA with the public key: verifying PKCS#1 v1.5, encrypting with OAEP | `rsa` 0.10 | Include Security 2019, but it has changed a lot since | see below | the key that OAEP encrypts is a secret, the exponent is not |
| RSA with the private key: signing with PKCS#1 v1.5 | `rsa` 0.10 | as above | RUSTSEC-2023-0071, see below | yes since 0.10, with blinding |
| Decrypting with RSA | nowhere: tokens and TPMs do that themselves | | | |
| Private keys in files | `pkcs8` 0.11, `pkcs1` 0.8, `sec1` 0.8, `base64ct` 1.8 | none | none | yes |
| Encrypted private keys in files | library, which also asks for the passphrase on the terminal | | | |
| Private keys in tokens (`--private-key-source=engine:` or `provider:`) | library: that is what engines and providers are for | | | |
| Certificates | `der` 0.8 and `spki` 0.8, with the structures of RFC 5280 in `sd_crypto::x509` | none | `x509-cert` has the structures too, but needs `flagset`, whose license is Apache-2.0 only | |
| PKCS#7 signatures (dm-verity, Secure Boot) | `der` 0.8, with the structures of RFC 2315 in `sd_crypto::pkcs7`, and the signatures of the rows above | none | `cms` needs `x509-cert`, and its current version is a release candidate | |
| TLS (journal, DNS over TLS) | `rustls` 0.23 with `ring` 0.17. The journal's programs always use it | rustls: Cure53 2020 | none | yes |

- **RSA with a private key is the first thing to look at.** The attack in RUSTSEC-2023-0071 ("Marvin") measures how long it takes to use the key.
  `rsa` 0.10.0 of November 2026 is the answer to it: another library for large numbers, blinding, and a tool that looks for branches on
  secrets in the machine code. That is new and has not been audited. systemd only signs with such keys, never decrypts, and does so in tools
  that somebody starts by hand (`systemd-sbsign`, `systemd-measure`, `bootctl`, `systemd-repart`), where nobody can ask for a million signatures.
- **ring is not pure Rust**: its arithmetic is C and assembly from BoringSSL. No other provider for rustls would be better. `rustls-rustcrypto` is a
  pre-release that says "do not use this in production", `graviola` has assembly as well, and the rest wrap libraries in C. So ring stays, and
  nothing but TLS uses it.
- The versions and their known problems are those of 2026-12-29, from the documentation and the changelogs of the crates. Nobody has asked the
  database of RustSec: run `cargo audit` before you turn the option on.
- All crates are Apache-2.0 OR MIT, MIT or BSD-3-Clause.

## The shared library

In an installed system the library crates exist once, as `libsystemd-shared-262.so`, instead of in each of 200 programs. This is
as private as upstream's library of that name: its symbols carry a hash of the compiler and the sources, so it only fits the
programs that were built together with it.

- `cargo build` and `cargo test` link everything into each program, as usual. `just build-shared` builds the installed form, all
  programs in one call: a library and a program from two calls do not fit together.
- A program takes part with `sd_basic::link_shared_library!();` in its root and a dependency on `systemd-shared`, both of which
  `just link-shared --write` adds. A library crate that several programs use belongs into `crates/systemd-shared`.
- PAM modules, NSS modules and token plugins do not take part. They are loaded into programs of others and keep their own copy.
- A library that is loaded with `dlopen()` has an ELF note that tells packagers about it. `dlsym_table!` writes it, the texts are in
  `sd_basic::dlopen_note`.

## The C libraries

`crates/libsystemd` is `libsystemd.so.0`, and `crates/libudev` is `libudev.so.1`: 887 and 92 symbols for programs that were compiled
against upstream's headers, with the same versions. The names of the modules are those of the headers.

- **C's object model.** The library crates are made for programs in Rust: an event loop owns its sources, a bus has no slots. Programs in C
  count references, get pointers into objects, and free an object in its own callback. So `sd-event.h`, `sd-bus.h`, `sd-json.h` and
  `sd-varlink.h` are ports of upstream's code of their own, with raw pointers. The rest wraps the library crates.
- **Never keep a Rust reference to an object while a callback runs.** The callback may free the object.
- A mistake of the caller returns an error, in the order in which C checks the arguments. Where C fails an assertion the program aborts.
- What the caller frees comes from `malloc()`. What C returns as `const char *` stays valid as long as in C.
- They need glibc and nothing else, also not at run time. Variadic functions are written in Rust.
- `tools/build-c-libraries.nu` links them, since rustc accepts no other version script than its own. `tools/check-symbols.nu` compares the
  symbols with upstream's list, and [c-tests](TESTING.md#comparing-with-c) what the functions do.
- `oxidized-systemd-libs` of the flake has only these two, with upstream's headers.

## What is installed where

Programs have upstream's names and places. The exceptions:

| cargo builds | Installed as |
|-|-|
| `udevadm` | `/usr/bin/udevadm`, with a link `/usr/lib/systemd/systemd-udevd`: the name it is called by decides |
| `ata_id`, `cdrom_id`, `dmi_memory_id`, `fido_id`, `iocost`, `mtd_probe`, `scsi_id`, `v4l_id` | `/usr/lib/udev/` |
| `cryptsetup-token-systemd-{fido2,pkcs11,tpm2}` | `/usr/lib/cryptsetup/libcryptsetup-token-systemd-*.so`. They are shared libraries, but only a program can have the version script that they need |
| `libpam_systemd.so`, `libpam_systemd_home.so`, `libpam_systemd_loadkey.so` | `/usr/lib/security/pam_systemd*.so` |
| `libnss_{myhostname,mymachines,resolve,systemd}.so` | `/usr/lib/libnss_*.so.2` |
| `test-*` | `/usr/lib/systemd/tests/unit-tests/manual/`, some of upstream's tests call them |

Links that upstream has as well: `systemctl` as `halt`, `poweroff`, `reboot`, `shutdown`; `systemd-run` as `run0`; `systemd-mount` as
`systemd-umount`; `systemd-sysext` as `systemd-confext`; `resolvectl` as `resolvconf` and `systemd-resolve`; `homectl` as
`systemd-home-fallback-shell`; `systemd-dissect`, `storagectl` and `systemd-mstack` as `mount.ddi`, `mount.storage` and
`mount.mstack`; the fstab generator as `systemd-sysroot-fstab-check`.

`package/install.nu` does all this over a copy of upstream's installation, and fails if it finds a program of upstream there that is
neither ours nor listed with a reason in `package/upstream.nuon`. At the end of the build `package/verify.nu` compares every other file with
upstream's: only store paths in texts and the RUNPATH of upstream's tests may differ.

## Build options

What upstream's build puts into `config.h` is in `sd_basic::config`: the option `-Dmount-path=` of meson is `$SYSTEMD_OPTION_MOUNT_PATH` while
cargo builds. Without it a program has upstream's default. `package/nixos.nix` takes the values from the options of nixpkgs' systemd,
`upstream/fedora/default.nix` has those of Fedora's package.

`$SYSTEMD_OPTION_SELINUX=true` compiles SELinux in. It is off by default as in the reference build: then `--version` says `-SELINUX`, no
program looks for libselinux, and nothing gets a label. With it a system without a policy behaves as without the option.
`sd_basic::selinux_util` has the library, `label_util` and `mkdir` what labels files, `core/src/selinux_setup.rs` loads the policy and
`core/src/selinux_access.rs` asks it whether a client may do what it wants. `mac_label_context_new()` is for programs with `--root=`,
whose files get the labels of the policy in that directory.

`$SYSTEMD_OPTION_APPARMOR=true` does the same for AppArmor, and is off by default too. nixpkgs has it on. `sd_basic::apparmor_util` has the
library, and `core/src/apparmor_setup.rs` loads the profiles below `/etc/apparmor/earlypolicy` at boot.

`$SYSTEMD_OPTION_CRYPTSETUP=rust` has `sd-crypt` do the work of libcryptsetup, which nothing but the token plugins loads then. The default is
`library`. **It is an experiment**: `sd-crypt` has not been reviewed by anybody who knows this field, and it has no LUKS and no plain volumes, for
which the programs print an error. Both have the same interface in `sd_shared::cryptsetup_util`. Without the option nothing refers to the
crate, so that no program and no library has a copy of it.

`$SYSTEMD_OPTION_CRYPTO=rust` uses crates in place of libcrypto and libssl, see [Cryptography](#cryptography). The default is `library`, and
upstream has nothing like it. Experts have not looked at it yet, so do not turn it on for a system that matters. It is a cfg of the crates
that need it (`crypto_in_rust`), not a constant, so that with `library` the crates are compiled but not linked.

Some options are not upstream's. nixpkgs patches its systemd for them, and none of them is set in the programs that upstream's tests run:

| nixpkgs | Option |
|-|-|
| `0001`: do not unmount `/nix` and `/nix/store` | `OS_MOUNTS` |
| `0002`: `/etc/zoneinfo` instead of `/usr/share/zoneinfo` | `ZONEINFO_DIR` |
| `0003`: `$out/lib` in the search paths of units and the like | follows from `PREFIX`, if that is not `/usr` |
| `0004`: `$PATH` of services | `DEFAULT_PATH` |
| `0005`: a system without a merged `/usr` is not tainted | `TAINT_UNMERGED_USR` |
| compiler flags: PID 1 to execute again, scripts for shutdown and sleep | `SYSTEMD_BINARY_PATH`, `SYSTEM_SHUTDOWN_PATH`, `SYSTEM_SLEEP_PATH` |
| patches of libkmod: the modules of the system that was booted | `MODULES_DIRS`. The variable `$MODULE_DIR` of these patches is not there |

## Conventions

### Porting

- C is the specification. Same order of checks, same texts, same errno. If you have a better idea, port C first.
- Where ours is different on purpose, a comment says why in one line and [DEVIATIONS.md](DEVIATIONS.md) has an entry.
- No stub that pretends to succeed. What is missing returns `EOPNOTSUPP` and has an entry as well.
- Port upstream's unit tests with their vectors. A test of your own is for what they do not reach.
- Before you say that it works, compare it with C: [TESTING.md](TESTING.md#comparing-with-c).

### Comments

A comment has to pass one test: could a competent reader derive it from the code? Then it goes. What remains is why something is
done, what a caller has to keep to, and warnings, in one to three lines. Not where it comes from: the name of the module
says that. No em dashes.

### Messages

- `log_error_errno!(e, "Failed to open '{p}'")` appends ": " and the text of the error, sets `ERRNO=` and evaluates to the errno.
  It is for messages with `%m` in C.
- `log_error_errno_field!(e, "...")` is for messages without `%m` that have an errno in C: only `ERRNO=`, no text. It also takes a
  `Result` or an `Option<Errno>`, for calls that C logs the result of whether they failed or not.
- `log_error_synthetic!(Errno::EINVAL, "...")` is for `SYNTHETIC_ERRNO()`: it returns the errno and logs neither text nor field.
- PID 1 has `log_unit_*!(m, u, ...)`, sd-device `log_device_*!`, `conf_log*!` is for settings and `log_syntax*!` for lines of other files,
  all in these forms.
- `json_log!(v, flags, "...")` is for messages about a JSON value, and puts the place where the value came from in front.
- Upstream's tests search the journal for texts, so a changed word can fail one.

### Printing

`print!()` and its relatives in the standard library end the program if the output fails, on a full disk for example. `printf()` carries
on, and so do the macros of `sd_basic::stdio`. The root of a crate takes over those it uses, and nothing else changes:

```rust
#[macro_use(print, println)]
extern crate sd_basic;
```

They write to `sd_basic::stdio::stdout()`, which has the buffer of C's stdio: a terminal gets each line at once, a pipe or a file only
whole blocks, and the rest at exit. This matters to scripts in a shell: `systemctl | grep -q` with `pipefail` fails if the program is
still writing when grep has seen enough. (In services `SIGPIPE` is ignored, and `main_function()` keeps it like that.) So:

- Do not use `std::io::stdout()`. It has another buffer, and what goes through both comes out in the wrong order.
- Call `flush()` where C calls `fflush()`: before a message on standard error that belongs after the output, before exec, before something
  else writes to the descriptor, and in programs that wait for more.
- `flush()` reports whether everything so far was written, like `fflush_and_check()`. Where C checks that, so do we.

### Lint rules

The commit hook runs clippy with 47 rules beyond the default ones and refuses every warning. The ones that shape the code:

- `unsafe` is for system calls and libraries only: one operation per block, with a `// SAFETY:` line that says why it holds.
- No `unwrap()` or `expect()` on what can fail. No `map_err(|_| ...)` that loses a cause which C logs.
- No iteration over a `HashMap` or `HashSet`: sort, or use an `IndexMap`.
- Functions have at most 150 lines.
- Where the code has to stay as it is, because C has that assertion or that long function, the item gets
  `#[expect(clippy::rule, reason = "...")]` with the real reason. Never `#![allow]` for a crate or module, except for generated tables.
