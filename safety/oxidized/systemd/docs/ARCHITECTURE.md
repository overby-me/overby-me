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
| `sd-crypto` | libcrypto's role, with one of the [build options](#build-options) | digests, ciphers, keys, certificates and PKCS#7, from [crates](#cryptography) |
| `sd-archive` | the part of libarchive that `tar-util.c` uses | reads tar and cpio, writes tar, zip, 7z and ISO 9660 |
| `sd-crypt-hash` | libxcrypt, and `libcrypt-util.c` | hashes of passwords: yescrypt, scrypt, bcrypt, SHA-2, SM3, MD5 |
| `sd-pwquality` | libpwquality, cracklib and `password-quality-util.c` | checks new passwords and suggests some |
| `sd-xkb` | the part of libxkbcommon that compiles keymaps | says whether there is a keyboard layout |
| `sd-idn` | libidn2's role | domain names with characters outside of ASCII, with tables from the data of Unicode |
| `sd-elf` | elfutils' role | stack traces of core files, and notes of ELF files |
| `sd-event` | `sd-event` | the event loop |
| `sd-bus` | `sd-bus` | D-Bus: connections, messages, objects, introspection |
| `sd-varlink` | `sd-varlink`, the dispatcher of `sd-json` | Varlink, its interface definitions, `sd_basic::json` with what takes objects apart |
| `sd-bpf` | libbpf's role | a BPF assembler, a loader, ring buffers, type information |
| `sd-netlink` | `sd-netlink`, `firewall-util` | rtnetlink, generic netlink, nftables, sock_diag |
| `sd-blkid` | libblkid | what is on a disk: file systems, RAID, encryption, partition tables |
| `sd-fdisk` | libfdisk | GUID partition tables: reading, changing, writing |
| `sd-shared` | `src/shared` for command line tools | options, verbs, tables, pager, generators, bindings of C libraries |
| `sd-tls` | the role of GnuTLS and OpenSSL where there is HTTP, and with one of the [build options](#build-options) that of libssl in `src/resolve` | rustls, chains of certificates |
| `sd-http` | libcurl's role, `curl-util` | HTTP/1.1 and HTTP/2, proxies, transfers in an event loop |
| `sd-device`, `sd-hwdb` | `sd-device`, `sd-hwdb` | devices, monitor, hardware database |
| `sd-journal` | `sd-journal`, `logs-show`, `catalog` | the journal's files, reading, writing, sealing, output formats |
| `sd-fido2` | what `libfido2-util.c` calls | FIDO2 tokens: by means of libfido2, or with one of the [build options](#build-options) a translation of it |
| `sd-userdb` | `userdb`, `user-record*`, `group-record*` | user and group records |
| `sd-bus-shared` | `src/shared/bus-*` | what clients on the bus share |
| `sd-daemon-shared` | `src/shared` for daemons, `sd-resolve` | the bus and Varlink in an event loop, polkit, worker processes |
| `sd-cryptsetup` | `src/cryptsetup/cryptsetup-tokens`, FIDO2 and PKCS#11 | what is enrolled on security tokens |
| `sd-pkcs11` | libp11-kit's role | modules for security tokens and their URIs, see [PKCS#11](#pkcs11) |
| `sd-driver`, `sd-driver-loader` | | drivers in C: [in a process of their own](#drivers-in-a-process-of-their-own), and what loads one |
| `sd-crypt` | libcryptsetup's role, without LUKS | dm-verity, dm-integrity, dm-crypt, BitLocker, TrueCrypt. Only used with a [build option](#build-options) |
| `sd-luks` | the rest of libcryptsetup's role | LUKS2, LUKS1, plain volumes. **GPL**, and only compiled with the same option |
| `sd-dissect` | `dissect-image`, `loop-util`, `mstack`, `fdisk-util` ... | disk images, partitions, block devices |
| `sd-net-shared` | `src/shared/netif-*`, `ethtool-util` ... | what udevd and networkd share |
| `sd-tpm2` | `tpm2-util`, `pcrextend-util`, `swtpm-util`, and the TSS libraries | TPM 2.0 from the commands up |
| `sd-boot-shared` | `bootspec`, `find-esp`, `pe-binary` ... | boot entries, kernel images |
| `sd-home-shared` | `home-util`, `user-record-sign` ... | what homed, homework, homectl and the PAM module share |
| `sd-pam-modules` | `pam_systemd.c`, `pam_systemd_home.c`, `pam_systemd_loadkey.c` | what our PAM modules do, for them and for `sd-pam` |
| `sd-pam` | libpam's role | stacks of PAM modules, see [PAM](#pam) |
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
- `journal-upload` and `journal-gatewayd` use the library half of `journal-remote`, which has the HTTP server.
- `pull` uses `import`, `resolvectl` uses `resolved`, `rfkill` uses `udev`.

`crates/ukify` is the one that upstream has in Python. It accepts what Python's argparse and configparser accept, reads PE files as the module
pefile does, and reports errors as the last line of a traceback, so that images and messages are the same as upstream's.

It calls programs that are not systemd's as upstream does, and works without any of them:

- `readelf` is asked for the version of a kernel only if the header for x86 has none and nobody gave `--uname=`. Without it the version comes
  from the text `Linux version` in the kernel, as it does for every kernel that is no ELF file.
- `sbsign` with `sbverify`, or `pesign`, sign for Secure Boot. With `--signtool=systemd-sbsign`, or `SecureBootSigningTool=systemd-sbsign` in
  uki.conf, neither is called. That has to be said: without it a key means `sbsign`, as upstream has it, and it is an error if that is not there.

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

`sd-http` does have `async` functions, of its own: a transfer is one that speaks to a server as if it could wait, and `curl_util` lets it go on
whenever the event loop says that its socket is ready. `sd_http::wait` is all of the executor. What has come is handed to the callbacks between two
steps, with the state `M` of the loop.

Threads exist where upstream has them: `getaddrinfo()` in timesyncd, networkd and `sd-http`, the writeback of journal files, and modules-load.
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

Every program is linked against libc and libgcc_s only, or against [nothing](#without-a-c-library). What else upstream links or loads is either Rust here or loaded when the
first function of it is needed, like upstream does with `dlopen()`. `sd_basic::dlfcn_util::dlsym_table!` declares a library and its
functions, and `block_dlopen()` forbids it before a namespace of others is entered.

A missing library is not an error at start: the feature fails, or is left out, with a message at debug level. **So a package has to
put the directories of these libraries into the RUNPATH**, and a test that needs one passes without testing anything if it is
not there. TLS is the exception: without libcrypto [nobody can judge a certificate](#who-judges-certificates), so every connection fails and says why, and
so do the tests.

| Library | Used by |
|-|-|
| `libcrypto.so.4` or `.3`, unless `CRYPTO=rust` | signatures, certificates and keys: bootctl, creds with a certificate, cryptenroll, dissection of signed images, homed, journalctl `--image=`, keyutil, measure, pcrlock, pull, repart, report, resolved, resolvectl, sbsign, tpm2-setup. For TLS, that is for [certificates](#who-judges-certificates) and for keys that ring does not know: imdsd, pull, report, journal-remote, journal-upload, journal-gatewayd |
| `libssl.so.4` or `.3`, unless `CRYPTO=rust` | resolved (DNS over TLS) |
| `libcryptsetup.so.12`, unless `CRYPTSETUP=rust` | cryptsetup, veritysetup, integritysetup, cryptenroll, growfs, homework, repart, and whatever opens an encrypted image |
| `libfido2.so.1`, unless `CRYPTO=rust` | cryptsetup, cryptenroll, homectl, homework, the token plugin |
| modules for PKCS#11, by the makers of tokens | cryptsetup, cryptenroll, homectl, homework, the token plugin for PKCS#11: those that are configured, see [below](#pkcs11) |
| `libtss2-tcti-NAME.so.0` | whatever uses a TPM, if `$SYSTEMD_TPM2_DEVICE` says `NAME:...` for a transport other than `device` and `swtpm` |

The last two are drivers that others write. With `DRIVERS=process` only [systemd-driver-host](#drivers-in-a-process-of-their-own) loads them.

These have a counterpart in Rust, written for this port: libseccomp (`sd_basic::seccomp_bpf`), libbpf (`sd-bpf`), libkmod
(`sd_basic::module_util`), libacl (`acl_util`), libaudit (`libaudit_util`), libmount (`libmount_util`, and `mount_monitor` of PID
1), libqrencode (`qrencode`), PCRE2 (`pcre2_util`), libselinux (`selinux`), libapparmor (`apparmor_util`), the TSS (`sd_tpm2::tss`),
libmicrohttpd (`journal-remote`), libcurl (`sd-http`), libpam (`sd-pam`), libp11-kit (`sd-pkcs11`), liblzma, liblz4 and libzstd
(`sd-compress`, where crates stand in for zlib and libbz2), libblkid (`sd-blkid`), libfdisk (`sd-fdisk`), libarchive (`sd-archive`),
libxcrypt (`sd-crypt-hash`), libpwquality and cracklib (`sd-pwquality`), libxkbcommon (`sd-xkb`), libidn2 (`sd-idn`), elfutils
(`sd-elf`, where the crate `gimli` reads DWARF). rustls stands in for GnuTLS and OpenSSL where there is HTTP, `sd-tls`, but for the
certificates. What is security relevant and new here is worth a second look: the seccomp compiler, `sd_basic::selinux`, `sd-http`,
`sd-pam`, `sd-crypt-hash`, and `sd_tpm2::tss`.

Some are translations, whose license has to stay with the source and to go along with the programs: the encoder for zstd and parts
of the decoder of libzstd (`src/zstd/LICENSE` of `sd-compress`), the levels of LZ4 (`src/LICENSE-lz4` there), `sd-fido2` of libfido2 (`LICENSE`) and pcsc-lite (`LICENSE-pcsclite`), `sd-archive` of libarchive
(`LICENSE-libarchive`), `sd-crypt-hash` of libxcrypt (`LICENSE-libxcrypt`), `sd-pwquality` of libpwquality (`LICENSE-libpwquality`),
`sd-xkb` of libxkbcommon (`LICENSE-libxkbcommon`). The tables of `sd-idn` come from files with the license of Unicode
(`LICENSE-unicode`).

### In use by default

Most counterparts are the only way. These have to do with who may do what, so here is which of them a package uses, and why:

| Instead of | Used | Reason |
|-|-|-|
| libcurl: `sd-http`, `sd-tls` | always | Compared with libcurl in transfers, dates, damaged answers and timeouts, and what stayed different is in [DEVIATIONS.md](DEVIATIONS.md). systemd-pull checks signatures and checksums besides, unless it is told not to |
| certificates in libssl and GnuTLS: `sd_tls::x509::rust` | **no**, only with `$SYSTEMD_OPTION_CRYPTO=rust` | It decides whom a connection trusts, and nobody with experience has reviewed it yet. libcrypto [judges](#who-judges-certificates) them |
| libselinux: `sd_basic::selinux` | if SELinux is compiled in, `$SYSTEMD_OPTION_SELINUX=true` | It is in Fedora, and not in nixpkgs or upstream's reference build. The kernel enforces the policy, ours loads it and looks up labels |
| libapparmor: `sd_basic::apparmor_util` | if AppArmor is compiled in, `$SYSTEMD_OPTION_APPARMOR=true` | It is in nixpkgs, and not in upstream's reference build. The kernel enforces the profiles |
| libpam: `sd-pam` | always, with the modules in C that the system has | Modules get its handle, so there cannot be a second libpam in the process. 1,000,000 random stacks had the same result as with libpam |
| libxcrypt: `sd-crypt-hash` | always | Whether a password is right, and what is stored of a new one. Compared with libxcrypt on its known answers and on random passwords, settings and salts. Methods that it does not have refuse every password |
| modules of PAM: `sd_pam::modules`, `sd-pam-modules` | **no**, only with `$SYSTEMD_OPTION_PAM_MODULES=rust` | They decide, and a mistake lets somebody in. Nobody with experience has reviewed them yet |
| libp11-kit: `sd-pkcs11` | always, with the modules in C that the system has | The token does what is secret. Ours finds the modules and passes on what they say, checked for sizes. Compared with libp11-kit on 23,000 random configurations, 5,000,000 URIs, and a token of SoftHSM |

For disk encryption the default is libcryptsetup, and for [cryptography](#cryptography) OpenSSL: see [Build options](#build-options).

## Cryptography

Nothing here is an algorithm of our own, but for the hashes of passwords in `sd-crypt-hash`, which are translated from libxcrypt.
What needs one loads libcrypto of OpenSSL, as in upstream, or uses the crates below: that is the [build option](#build-options)
`CRYPTO`. It is `library` by default, where OpenSSL, and `ring` for TLS over HTTP, stay as they are. With `rust` nothing needs
OpenSSL, `ring` is not even compiled, and there is no C and no assembly from anybody else. `sd_shared::crypto_util` is the interface
to both, and programs do not see which one they have.

**Four things use crates by default**, whatever the option says: credentials (`aes-gcm`), sessions with a TPM and measurements
(`aes`, `sha2`), hashes of passwords (`sha2`), and sealing the journal (`crypto-bigint`, `crypto-primes`). SHA-1, SHA-256,
HMAC-SHA-256 and SipHash of `sd-basic` and `boot` are upstream's own, ported with the rest.

**`rust` is not ready for a system that matters.** For some of this there is no crate that has been audited, or none that has been released. We
take the best there is, so that everything can be tried and reviewed, and say here what is wrong with it. The versions are pinned exactly in
`Cargo.toml` of each crate, and there is one version of each, since a review is one of a version.

| What systemd uses | Crate | What is wrong with it | What an attacker would need |
|-|-|-|-|
| SHA-1, SHA-2, SHA-3, MD5, SM3 | `sha1` 0.11.0, `sha2` 0.11.3, `sha3` 0.11.0, `md-5` 0.11.0, `sm3` 0.5.0 | no audit known to us. An old `sha2` miscomputed with AVX2, before 0.9.8 | a digest that comes out wrong, which the comparisons would have to miss. MD5 and SHA-1 are broken themselves, and only used where somebody asks for them |
| HMAC, HKDF, PBKDF2 | `hmac` 0.13.0, `hkdf` 0.13.0, `pbkdf2` 0.13.0 | no audit known to us | as above |
| Argon2id: the PIN of a TPM | `argon2` 0.6.0 | no audit known to us. The second half depends on the password in time, as the algorithm wants it | a program on the same machine that watches the cache while somebody enters the PIN |
| AES in CBC, CTR, CFB and XTS: sessions with a TPM (**by default**), the records of homed | `aes` 0.9.4, `cbc` 0.2.1, `ctr` 0.10.1, `cfb-mode` 0.9.1, `xts-mode` 0.6.0 | `aes`: audited by NCC Group in 2020, in another version. The modes: never | with AES-NI or the portable version, which has no tables: a mistake that the comparisons miss |
| AES-GCM: credentials (**by default**), homed with fscrypt | `aes-gcm` 0.11.1 | audited as above. An old version handed out the plaintext of damaged data, before 0.10.3 | a processor whose multiplication takes longer for some numbers, and a program that measures it |
| Camellia, ARIA: a home directory with such a cipher | `camellia` 0.2.1, `aria` 0.2.0 | never audited. They have tables, so their time depends on the key | a program on the same machine that watches the cache while the home directory is opened |
| ECDH and ECDSA with P-256, P-384, P-521 | `p256` 0.14.0, `p384` 0.14.0, `p521` 0.14.1, `ecdsa` 0.17.1 | never audited. Meant to take constant time, but nobody has checked what the compiler makes of it. Before 0.17.1 `ecdsa` repeated nonces for hashes longer than 65 bytes with P-521, which we never sign | many signatures with the same key, and their exact times. A server with a key on such a curve gives that to anybody, see below |
| P-192, P-224, brainpool P256 and P384: the keys of rare TPMs and tokens | `p192` and `p224` 0.14.0-rc.15, `bp256` and `bp384` 0.14.0 | as above, with fewer users, and two are release candidates | control of the TPM or the token: we only use them for ECDH with a new key each time |
| Ed25519: homed, systemd-report, DNSSEC | `ed25519-dalek` 3.0.0, `curve25519-dalek` 5.1.1 | audited by Quarkslab in 2019, in another version. Before 5.1 points were wrong with AVX-512 | a mistake that the comparisons miss |
| Ed448 | `ed448-goldilocks` 0.14.0-pre.15 | "This code has not been audited or reviewed", and it is a pre-release. It ignores seven bits of a signature, which `sd_crypto::eddsa` checks itself | somebody who chooses such a key. Nothing makes one |
| RSA with the public key: verifying PKCS#1 v1.5 and PSS, encrypting with OAEP | `rsa` 0.10.0 | audited by Include Security in 2019, but it has changed a lot since | a forged signature that it accepts: for DNSSEC and for the signatures of disk images that is what everything rests on |
| RSA with the private key: signing with PKCS#1 v1.5 and PSS | `rsa` 0.10.0 | RUSTSEC-2023-0071 ("Marvin"): how long it took told something about the key. 0.10.0 of November 2026 answers that with another library for large numbers, blinding, and a tool that looks for branches on secrets in the machine code. That is new and not audited | many signatures and their exact times. `systemd-sbsign`, `systemd-measure`, `bootctl` and `systemd-repart` are started by hand and give nobody that. A server of the journal does, see below |
| Private keys in files, also encrypted | `pkcs8` 0.11.0, `pkcs1` 0.8.0, `sec1` 0.8.1, `pkcs5` 0.8.1, `base64ct` 1.8.3 | no audit known to us | write access to the file |
| Certificates and public keys | `der` 0.8.3, `spki` 0.8.1, and the structures of RFC 5280 in `sd_crypto::x509` | the structures are ours. `x509-cert` has them too, but needs `flagset`, whose license is Apache-2.0 only | a certificate that we understand in another way than whoever signed it |
| PKCS#7 signatures: dm-verity, Secure Boot | the structures of RFC 2315 in `sd_crypto::pkcs7`, and the signatures of the rows above | ours as well, since `cms` needs `x509-cert` | a disk image whose signature we take for good |
| Sealing the journal: powers modulo a product of two primes, and finding these (**by default**) | `crypto-bigint` 0.7.12, `crypto-primes` 0.7.2 | never audited. They erase what they return, but not what they had in between | to break in, and to find an old state of the seal in the memory of `journalctl` or systemd-journald. Then older entries can be forged |
| FIDO2 tokens: what passes between us and one at the USB port, an NFC reader or one for smart cards | `p256` 0.14.0, `aes` 0.9.4, `cbc` 0.2.1, `hmac` 0.13.0, `hkdf` 0.13.0, `sha2` 0.11.3 | as above. The protocol is libfido2's, translated in `sd_fido2::rust` | to listen at the USB port, or near the reader, while somebody enters a PIN. Our key is another one each time, so there is only one try to measure anything |
| TLS: the journal's programs, systemd-pull, systemd-imdsd, DNS over TLS | `rustls` 0.23.49, `rustls-rustcrypto` 0.1.0-pre.0 | rustls was audited by Cure53 in 2020. The provider says "do not use this in production", is a pre-release and was never audited. It is 1700 lines between rustls and the crates above, `x25519-dalek` 3.0.0 and `chacha20poly1305` 0.11.0. What it leaves out is in `sd_tls`: a limit to what one key encrypts with AES-GCM, refusing an X25519 key that gives 0 and compressed points on the other curves, and whether a certificate belongs to its key. All but the last also know P-521, Ed448, keys for PSS only and short RSA keys, as OpenSSL and GnuTLS do. That goes through `sd_crypto` | to sit in the network, or just to connect |

`sd-crypt` and `sd-luks`, with an option of their own, take `argon2`, `blake2`, `ccm`, `md4`, `ripemd`, `streebog`, `whirlpool` and `xts-mode` in addition. What is known
about these, and with which of them a review should begin, is in the heads of both crates' `src/lib.rs`. `sd-luks` has one crate more that is not about
cryptography: `serde_json` 1.0.157, and with it `itoa`, `zmij`, `memchr` and `foldhash`. It writes the metadata of a header as they were read, whatever others have
put there, which `sd_basic::json` does not. None of the crates for `sd-luks` is in the default build, in `libsystemd.so.0`, `libudev.so.1` or the modules
for PAM and NSS (`cargo tree`, 2026-12-30).

What `rust` does not have, and says `EOPNOTSUPP` to:

- Private keys behind an engine or provider of OpenSSL (`--private-key-source=`, `--certificate-source=`), because these are libraries for OpenSSL.
- Keys on other curves, or on a curve that is described by its parameters and not by its name. DSA, ML-DSA, and RSA keys that
  have more than 8192 bits, or whose two primes differ a lot in size.
- PSS with one digest for the data and another one for the mask, and keys that are restricted to that.
- Private keys in the old PEM encryption (`Proc-Type: 4,ENCRYPTED`). That of PKCS#8 works with AES in CBC and a key from scrypt, or from PBKDF2 with SHA-1 or
  SHA-2, but not with DES or SM4.
- The two key derivation functions that upstream only has tests for: `kdf_ss_derive()` and `kdf_kb_hmac_derive()`. They are not even there.
- Ciphers that OpenSSL has beyond those above: other modes, SM4, DES.

A review should go through this in the following order, the most dangerous first. Until somebody turns the option on, only what is marked can do any
harm: whoever cares for the default build begins with 5, 7 and 9.

1. `rustls-rustcrypto`. Anybody in the network talks to it, and it is a pre-release.
2. `sd_tls::x509::rust`: it finds the path from a certificate to one that is trusted, and has the rules for names, constraints and purposes. Other
   rules than those of OpenSSL and GnuTLS are in `src/tests/limbo.rs` and `src/tests/recipes.rs`, each with a reason. Then
   `sd_crypto::x509` and `sd_crypto::pkcs7`, and how `sd_crypto::key` reads keys. They are ours, nobody else has looked at them, and they decide
   which disk image is trusted, and whether somebody has signed a certificate with an algorithm that `rustls-rustcrypto` does not have.
3. `rsa` with `crypto-bigint`. A server of the journal with an RSA key signs for everybody who connects, as often as they like, and they can
   measure how long it takes. That is the situation of RUSTSEC-2023-0071. Use a key on P-256 or Ed25519 until this is done.
4. `ecdsa`, `p256` and `p384` with `primeorder` and `elliptic-curve`, for the same reason: a nonce of which a few bits are known gives away the key.
   Then their ECDH.
5. `aes-gcm`, `ghash`, `polyval`: **by default** for credentials, and everything that TLS sends goes through them, or through `chacha20poly1305`.
6. `ed25519-dalek`, `x25519-dalek`, `curve25519-dalek`.
7. `crypto-bigint` and `crypto-primes` as `fsprg.rs` uses them, **by default**: whoever reads an old state of the seal can forge the journal.
8. `sd_fido2::rust`: whether a token that lies can do more than give us a wrong secret.
9. `aes` and `sha2`, **by default** for sessions with a TPM and measurements. Then `xts-mode`, `cbc`, `cfb-mode`, `ctr`, `argon2`, `hmac`, `hkdf`,
   `pbkdf2` and the other digests. A mistake in them would most likely show in the comparisons, and what is left are side channels on the
   same machine.
10. `p521`, `p192`, `p224`, `bp256`, `bp384`, `ed448-goldilocks`, `camellia`, `aria`. Hardly anybody uses them here. If nobody wants to look
    at them, take them out.

The versions and their known problems are those of 2026-12-29, from the documentation and the changelogs of the crates. Nobody has asked the
database of RustSec: run `cargo audit` first. All crates are Apache-2.0 OR MIT, MIT, ISC or BSD-3-Clause.

### Who judges certificates

`sd_tls::x509` has two sides with the same interface, and the option chooses one. **By default that is libcrypto** (`x509/library.rs`, on `sd_shared::crypto_util::chain`): it
reads the certificates and asks `X509_verify_cert()`. With `CRYPTO=rust` it is our own code, `x509/rust.rs`, which is not compiled otherwise. So there is nothing to fall
back to: without libcrypto a client does not connect, a server does not start, and both say that certificates cannot be checked.

| | Clients of `sd-http`, like libcurl with OpenSSL | Servers of the journal, like libmicrohttpd with GnuTLS |
|-|-|-|
| purpose | server | any |
| security level | 2: keys and signatures that are worth 112 bits | 1: 80 bits, for the profile LOW |
| end of a path | any certificate that is trusted | any certificate that is trusted |
| length of a path | 100 certificates between the first and the last | 14, since GnuTLS has 16 in all |
| common name | counts if there is no other name, also for constraints | counts for constraints, if there is no other name of a host |
| name of the host | curl's rules, and `X509_check_host()` or `X509_check_ip()` has to agree | is not checked |

rustls and ring check the signatures of the handshake, with the key that libcrypto has read. What is ours in the default build has no say in whom to trust: the name of a client
as GnuTLS writes it, which becomes the name of a file, and curl's rules for hosts, that can only refuse more. What differs from C is in [DEVIATIONS.md](DEVIATIONS.md). resolved
does not take part: it has libssl by default, and `sd_tls::client` with the option.

## PAM

`sd-pam` does what libpam does for a program that opens sessions. With us that is systemd-executor alone, for `PAMName=`: it asks whether the
account may be used, sets the credentials, opens the session, and leaves a child behind, `(sd-pam)`, that closes it when the service is gone. No
program of systemd checks a password with PAM, so there is no `pam_authenticate()` and no `pam_chauthtok()`.

**Where a module runs.** It changes the process that calls it: limits, umask, keyrings, the login ID of audit, namespaces, the label for the next
`execve()`. That has to be the process that becomes the service, so no helper can run modules for it.

**Modules in C** are linked against the C library and libpam. The C library is there as long as Rust's standard library stands on it. The place of
libpam is taken by systemd-executor itself: it has the name `libpam.so.0` (`DT_SONAME`) and exports libpam's functions (`sd_pam::capi`). So the dynamic linker gives ours to a module, no matter if it is linked against libpam or calls `dlopen()`, and does not load C's.
It must not: C's functions would take our handle for one of theirs.

**In a build [without a C library](#without-a-c-library)** the sources of the executor make two programs. `systemd-executor` only has modules in Rust, linked
in. `systemd-executor-c` is linked against the C library of the system and can load others. The first one reads the stacks for `PAMName=` before it does
anything else (`crates/executor/src/c_library.rs`). If they name a module that it does not have, it executes the second, which starts from the beginning with the
same arguments and descriptors, and PID 1 sees one process. Then a C library is in the processes of services that need such a module until they execute their
program, and in their `(sd-pam)`, but nowhere else. Where `systemd-executor-c` is not installed these services do not start.

- Not PID 1 decides, since that would bring the parser and the files of `/etc/pam.d` into it.
- Not a process of its own runs the module, see above.
- A service without `PAMName=` never gets there.

**Modules in Rust** are linked into systemd-executor and take the place of files if it is built with `$SYSTEMD_OPTION_PAM_MODULES=rust`: pam_deny, pam_env,
pam_keyinit, pam_limits, pam_loginuid, pam_mkhomedir, pam_nologin, pam_permit, pam_umask, pam_unix and our own three. That is [not the
default](#in-use-by-default). The sources of pam_loginuid and pam_keyinit are under the GPL, so these two are written from their manual
pages and compared with the modules in C.

A module in Rust stands for the one of the system: for a name without a path, or with the directory from which libpam takes these. Another path is
another module, whatever its name.

**An error means no.** Whatever cannot be read, parsed, loaded or found is an entry of the stack that fails, or the end of the whole stack, as in
libpam. Where libpam goes on after an error in reading, ours stops.

## PKCS#11

A smart card or a token has a module, a library with the C interface of PKCS#11 by whoever makes it. `sd-pkcs11` does what libp11-kit does with
them: it reads `/etc/pkcs11/pkcs11.conf`, the files `NAME.module` in `/etc/pkcs11/modules`, `~/.config/pkcs11/modules` and
`/usr/share/p11-kit/modules`, loads and starts the modules, calls them one after the other, and ends them. What a module or a token says is
checked in the crate: a size, a number of objects or a function that is not there is an error, and nobody outside of it calls C.

**Modules stay outside.** They are C by others, and need the C library in the process that loads them. That is the program that uses the token, or
[one for drivers](#drivers-in-a-process-of-their-own).

**An error means no.** Whoever asks for a token gets none from a module that fails, and the others are tried. If one is marked as `critical: yes`, or
the configuration cannot be read, no module is used.

## Drivers in a process of their own

Modules for PKCS#11 and transports to a TPM (`libtss2-tcti-*.so`) are libraries in C by others, that is by whoever makes a token or runs a service for the
TPM. They only answer requests, so another process can have them. `$SYSTEMD_OPTION_DRIVERS=process` does that, and is not the default:
[ROADMAP.md](ROADMAP.md#100--rust) says what is missing for it. A build without a C library has no other way.

`/usr/lib/systemd/systemd-driver-host` loads one driver, and talks to the program that needs it over a socket that it inherits. Nothing else of ours
loads a driver then: `sd-driver-loader` has the only code that does, and no other program refers to it. A program starts one for each module that is
configured, and ends it when it is done with the token.

**The protocol** for PKCS#11 is that of `p11-kit remote`, for the functions that systemd calls, so either end works with the other one of p11-kit. That is
how both are tested. `sd_pkcs11::serve()` is the end with the module. The one for the TPM is our own, in `sd_driver::tcti`: a command, a response with a
time limit, cancel, and the locality.

**What it is for:**

- A driver that crashes, exits or hangs is an error for the program, `CKR_DEVICE_ERROR` or `TSS2_TCTI_RC_IO_ERROR`, with a message, and what comes next is
  tried: another token, another key slot, a passphrase. It has 90 seconds for an answer, and five minutes where somebody may have to touch the token or
  to enter a PIN on it. `$SYSTEMD_DRIVER_TIMEOUT_SEC` stands in for both.
- A mistake of a driver does not reach the memory of the program, with the passphrase or the key of the disk in it. That is no protection against a
  driver that means harm: it runs as the same user, often as root.
- No end trusts the other. Lengths are checked before anything is read, and memory is only taken for what has arrived.
- PINs and keys are erased from the messages on both ends. The process is not dumpable: no core dumps, and nobody without privileges can attach to it.
  Its memory is locked if it may do that, so nothing gets into the swap.
- It dies with the program, or rather with the thread that has opened the driver, by `SIGKILL`.

**What is different for a driver** that is loaded there and not into the program:

| What | In systemd-driver-host |
|-|-|
| environment | that of the program, as nobody knows which variables a driver reads. Passwords (`$PASSWORD`, `$PIN`, `$NEWPASSWORD`, `$NEWPIN`) and what service managers say to a service are missing: `$SYSTEMD_*`, `$LISTEN_*`, `$NOTIFY_SOCKET`, `$CREDENTIALS_DIRECTORY` and the like |
| `getpid()`, `getppid()`, the name | it is a child of the program, named `systemd-driver-` in `ps`. Rules of pcscd or polkit, or a configuration, that ask for `systemd-cryptsetup` do not match |
| standard input and output | `/dev/null`, and the standard error of the program. `/dev/tty` is the same terminal, and a dialog finds the same display: a driver can ask for a PIN by itself, but not through standard input |
| other descriptors | none but the socket, which programs that it starts do not get. The program's are never there |
| `/proc/self` | belongs to root, since the process is not dumpable. Without privileges `/proc/self/fd` and `/proc/self/maps` cannot be read |
| `C_Initialize()` | the same arguments: functions for locks, `CKF_OS_LOCKING_OK`, and `x-init-reserved`. NULL with `managed: no` |
| threads | one calls the driver, one call after the other. The driver may have more, which live until the process ends |
| `fork()` | the program can do that without the driver noticing it, so its handlers for it do not run and it need not be initialized again. Programs that the driver starts are not ended with it, as before |
| state | it belongs to this process. Two parts of a program that use the same module have one each, and share no login and no session. What a driver only has in memory is gone at the end: `libtpms` needs its file |
| signals | `SIGHUP`, `SIGINT`, `SIGQUIT` and `SIGTERM` do nothing, since the program decides what they mean. If that is killed there is no `C_Finalize()`, as before |
| user, groups, capabilities, namespaces, cgroup, limits, working directory | the same. SELinux and AppArmor may put it into another domain, or refuse to start it |
| descriptors to wait for a TPM (`Tss2_Tcti_GetPollHandles()`) | not there, and systemd does not ask for them |

After `block_dlopen()`, that is in a namespace of others, it is not started, as drivers are not loaded then.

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

## Without a C library

A build option, off by default. The programs are linked with the C library in Rust of
[`safety/oxidized/libc`](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/libc), statically, and nothing in the file was ever C. **It is an
experiment**, for the reasons that the README of that library has.

```nix
# What loads nothing.
oxidized-systemd.override {cLibrary = oxidized-libc;}
# All that is there in Rust.
oxidized-systemd.override {
  cLibrary = oxidized-libc;
  crypto = "rust";
  cryptsetupLibrary = "rust";
  pamModules = "rust";
}
```

### What it takes

The programs and `libsystemd-shared-262.so` needed 447 functions of glibc and libgcc_s on 2026-12-30. 241 of them are called by name in 1,066 places, the others by Rust's standard
library and by crates. Since then `iconv()` and `eaccess()` were added.

| Group | Functions | Called by name in | Without glibc |
|-|-|-|-|
| system calls | 205 | 729 places | one line each. Arguments go to the kernel as they are |
| processes: `fork()`, `posix_spawn()`, `exec*()` | 29 | 33 | new. The stack for the child is the part in assembly |
| files: directories, patterns, `realpath()`, utmp | 27 | 20 | new |
| signals | 25 | 56 | new. 32 and 33 stay reserved, since `SIGRTMIN+3` is an interface of PID 1 |
| start, environment, `sysconf()` | 21 | 42 | new, with relocation and the auxiliary vector |
| memory and strings | 21 | 68 | new, with an allocator |
| threads | 20 | 3 | new. Mutexes and conditions of Rust only need `futex()` |
| time and time zones | 18 | 15 | new. The clock comes from the vDSO |
| users and groups | 16 | 17 | the files in `/etc`, then our own `nss-systemd`, linked in: see below |
| terminals | 14 | 12 | new |
| formats: `printf()`, `strtod()`, texts of errors | 14 | 13 | new, on top of Rust's `core` |
| unwinding | 12 | 0 | the crates `unwinding` and `gimli` |
| names of hosts and interfaces | 12 | 8 | `/etc/hosts`, then DNS with the servers in `/etc/resolv.conf`: that is resolved's stub, where resolved runs |
| locales | 6 | 24 | `C` and `C.UTF-8` only |
| loading libraries | 5 | 26 | **not possible** |
| math | 2 | 0 | the crate `libm` |

Formats, time and the like could also be taken from crates in our own code. They are in the library instead, because the standard library or a crate wants some of
them anyway, and so that the same sources run on glibc: every unit test, and every program, can be compared with itself.

### Which standard library

The one for `x86_64-unknown-linux-gnu` that the compiler brings along, on our `libc.a`. The alternatives:

- **A target of our own.** The standard library would have to be compiled for it with each compiler, and crates that ask for `target_env = "gnu"` would find something else.
  Nothing would be better for it.
- **The standard library without a C library**, as Mustang had it for a while: a patched copy that has to be brought to every new compiler, each six weeks. And the 1,066 places
  above would still have to be written anew.
- **Eyra**, which `safety/oxidized/libc` was to adopt: `sendmsg()` with descriptors, `setgroups()`, `setuid()`, and any option of `setsockopt()`, `prctl()` or `fcntl()` that it does not
  know end the program. See the [README there](https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/libc).
- **musl** as the C library works today, but it is C.

### One program or many

Without a dynamic linker there is no `libsystemd-shared-262.so`. `tools/build-static.nu` makes one program, `systemd-programs`, that all others are links to: it does what
the one would do by whose name it was executed. PID 1 is a file of its own, as it has no `main()` of Rust, and shares nothing with the others anyway.

Measured on 2026-12-30, when the four programs for security tokens were not static yet: the 169 that were with all options in Rust, and a NixOS in a virtual machine with journald, udevd, logind, networkd, resolved, timesyncd and
oomd running. Times are the better of two rounds, and vary by a tenth from run to run.

| | upstream | ours, glibc and `libsystemd-shared` | ours, `systemd-programs` |
|-|-|-|-|
| Size of the 169 programs | 27.7 MB | 58.9 MB, and 4.2 MB of glibc | 54.8 MB, with the crates for cryptography |
| The initrd of that NixOS, compressed | 28.9 MB | 33.7 MB | 48.1 MB |
| Starting a service that does nothing | 23.3 ms | 18.2 ms | 13.5 ms |
| `systemctl show` | 3.5 ms | 2.4 ms | 2.0 ms |
| `systemd-escape` | 1.4 ms | 1.4 ms | 1.2 ms |
| `daemon-reload` | 158 ms | 133 ms | 133 ms |
| Executing PID 1 again | 319 ms | 324 ms | 303 ms |
| 50,000 lines through journald | 11.8 s | 10.6 s | 11.3 s |
| Memory of the nine processes, proportional | 29.7 MB | 35.4 MB | 39.9 MB |
| of which nobody else can use | 9.5 MB | 12.0 MB | 15.8 MB |

So it starts programs faster, runs them as fast, and takes 4 MB more. That is the price of one large program that may be loaded anywhere: 1.6 MB of pointers are different in
each process, of which it needs a third. `libsystemd-shared` has 0.7 MB of them. The initrd has all programs in one file, though few are needed there, and besides that what
`systemd-executor-c` needs.

With a file for each program there are few such pointers: `systemd-escape` starts in 0.5 ms instead of 1.4 on the computer that compiles. But they took 313 MB, all 184 of them. That is
`--separate`. The first program of every service, systemd-executor, is a file of its own for this reason.

What speaks against it:

- **Labels.** SELinux and AppArmor tell programs apart by their file. All of ours would run in one domain, or in none. A system with SELinux has to take `--separate`,
  or copies that share their blocks (`cp --reflink`), which share no memory.
- `/proc/PID/exe` is the same for all, which matters to whatever goes by that. The name of the process, `comm`, stays right: the kernel takes it from the link.
- Whoever updates one program updates all. That is so with `libsystemd-shared` as well.

Upstream can put PID 1 and systemd-executor into one program since 262 (`-Dsystemd-multicall-binary=true`). Its static build has no `dlopen()` either, and looks up users in
the files only.

### What stays on a C library

| What | Why | How |
|-|-|-|
| `libsystemd.so.0`, `libudev.so.1` | programs of others load them, and have a C library | as they are |
| `pam_systemd*.so`, `libnss_*.so.2`, plugins for cryptsetup | the same | as they are |
| `systemd-executor-c` | modules of PAM change the process that calls them, so no helper can run them | systemd-executor looks at the stacks for `PAMName=` before it does anything else. If they name a module in C it executes this one, which starts from the beginning |
| `systemd-userwork` | asks the NSS modules of others for `io.systemd.NameServiceSwitch` | a worker of systemd-userdbd, which is a process of its own anyway |
| `systemd-driver-host` | modules for PKCS#11 and transports to a TPM, for all other programs | [a process of its own](#drivers-in-a-process-of-their-own). With `cLibrary` it is always there |
| programs that load libcrypto, libssl, libfido2 or libcryptsetup | [libraries that are loaded at run time](#libraries-loaded-at-run-time) | as they are, unless the options put crates in their place |

No program loses a feature by the option `cLibrary` alone. `package/stays.nu` goes by the notes that a program has about the libraries it loads, and by `package/c-library.nuon` for
modules. So it depends on the options which programs stay:

| Options besides `cLibrary` | Static | On glibc |
|-|-|-|
| none | 127 | 48: systemd-driver-host, and whatever can load libcrypto, libssl, libfido2 or libcryptsetup. PID 1 and systemd-executor are among them, for encrypted and signed disk images, and systemctl, journalctl and tmpfiles |
| `crypto = "rust"` | 146 | 29: those with libcryptsetup, which are all that open disk images (`--image=`, `RootImage=`), PID 1 among them, systemd-userwork and systemd-driver-host |
| and `cryptsetupLibrary = "rust"` | 173 | 3: `systemd-executor-c`, systemd-userwork and systemd-driver-host. The static programs are under the GPL then, for `sd-luks` |
| and `pamModules = "rust"` | 173 | the same 3, but systemd-executor only hands over to `systemd-executor-c` if a stack has a module that ours do not replace |

### Users and groups

The library reads `/etc/passwd`, `/etc/group`, `/etc/shadow` and `/etc/gshadow`, and then asks our own `nss-systemd`, which is linked in: that is what `files systemd` means in
`nsswitch.conf`. It knows the users of `DynamicUser=`, systemd-homed, systemd-machined and `/etc/userdb`, and by way of systemd-userdbd all that the C library
of the system finds: LDAP, sssd, winbind.

Where that is not enough:

- **Without systemd-userdbd** users of LDAP do not exist for a program without a C library. It must not be turned off on such a system.
- **PID 1** only asks the files, like upstream's static build. It looks for free numbers for `DynamicUser=` itself, and would not see that LDAP uses one of them already. Users of
  services are looked up by systemd-executor, which asks everybody.
- **Before `basic.target`** nobody but the files can be asked, but that is so with NSS as well: sssd is a service.
- **In a chroot** (`--root=`) only the files of that directory were ever looked at.
- **Passwords** are checked by PAM modules, which run elsewhere.

### Security

- Position independent, with `relro` and `now`. There is one random address for the program where there was one for each library, so an attacker who knows one address
  in it knows all.
- The allocator keeps what it knows about blocks away from them, and ends the program if one is given back twice.
- The stack protector only ever covered code in C. There is none left.
- A library that nobody else uses has mistakes that nobody else finds: signals, fork() with threads, time zones. The comparisons with glibc are broad, not deep.

## What is installed where

Programs have upstream's names and places. The exceptions:

| cargo builds | Installed as |
|-|-|
| `udevadm` | `/usr/bin/udevadm`, with a link `/usr/lib/systemd/systemd-udevd`: the name it is called by decides |
| `ata_id`, `cdrom_id`, `dmi_memory_id`, `fido_id`, `iocost`, `mtd_probe`, `scsi_id`, `v4l_id` | `/usr/lib/udev/` |
| `cryptsetup-token-systemd-{fido2,pkcs11,tpm2}` | `/usr/lib/cryptsetup/libcryptsetup-token-systemd-*.so`. They are shared libraries, but only a program can have the version script that they need |
| `libpam_systemd.so`, `libpam_systemd_home.so`, `libpam_systemd_loadkey.so` | `/usr/lib/security/pam_systemd*.so` |
| `libnss_{myhostname,mymachines,resolve,systemd}.so` | `/usr/lib/libnss_*.so.2` |
| `kernel-install-50-depmod`, `-60-ukify`, `-90-loaderentry`, `-90-uki-copy` | `/usr/lib/kernel/install.d/50-depmod.install` and so on. kernel-install runs all programs there, and one of the same name in `/etc/kernel/install.d` takes the place of ours |
| `systemd-driver-host` | `/usr/lib/systemd/systemd-driver-host`, with `DRIVERS=process` only. Upstream has nothing like it, see [above](#drivers-in-a-process-of-their-own) |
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
program looks for a policy, and nothing gets a label. With it a system without a policy behaves as without the option.
`sd_basic::selinux` stands in for libselinux, `selinux_util` is upstream's file of that name, `label_util` and `mkdir` what labels files,
`core/src/selinux_setup.rs` loads the policy and `core/src/selinux_access.rs` asks it whether a client may do what it wants.
`mac_label_context_new()` is for programs with `--root=`, whose files get the labels of the policy in that directory.

`$SYSTEMD_OPTION_APPARMOR=true` does the same for AppArmor, and is off by default too. nixpkgs has it on. `core/src/apparmor_setup.rs`
loads the profiles below `/etc/apparmor/earlypolicy` at boot. libapparmor is under version 2.1 of the LGPL only, so do not look at its sources:
`sd_basic::apparmor_util` says what it goes by.

`$SYSTEMD_OPTION_CRYPTSETUP=rust` has `sd-luks` and `sd-crypt` do the work of libcryptsetup, which nothing loads then. The default is `library`. **It is an
experiment**: nobody who knows this field has reviewed these crates yet, and a mistake in them can cost somebody their data. Both ways have the same interface
in `sd_shared::cryptsetup_util`. `sd-luks` is under the GPL, and so is what has it in it, see [LICENSES](../LICENSES/README.md#cryptsetup). So cargo has to
know the option as well: `RUSTFLAGS="--cfg cryptsetup_in_rust"` goes with it. `tools/build-shared.nu`, `tools/build-static.nu` and `package/` do that. On
NixOS it is `oxidized-systemd.override {cryptsetupLibrary = "rust";}`.

- The three token plugins are part of `systemd-cryptsetup` then: `register_token_plugins()` in `sd_cryptsetup::cryptsetup_token_util`. The files in
  `lib/cryptsetup/` are still there, for `cryptsetup(8)`.
- Both use the locks of cryptsetup, in `/run/cryptsetup`, so that they and `cryptsetup(8)` can be used at the same time.
- A header has two copies, which are written one after the other, with `fsync()` in between. After a power failure at any moment one of them is valid,
  see [TESTING.md](TESTING.md#luks).
- The data of a volume are never encrypted by a crate: that is dm-crypt's work, or that of the kernel's interface for programs (`AF_ALG`) when `systemd-repart`
  encrypts a partition in place. Crates are for the key slots.

`$SYSTEMD_OPTION_CRYPTO=rust` uses crates in place of libcrypto, libssl and libfido2, see [Cryptography](#cryptography). The default is `library`, and
upstream has nothing like it. Experts have not looked at it yet, so do not turn it on for a system that matters. cargo has to know it as
well, or it would compile the crates of both ways: `RUSTFLAGS="--cfg crypto_in_rust"` goes with it. `tools/build-shared.nu` and `package/` do that,
and without it nothing compiles. On NixOS it is `oxidized-systemd.override {crypto = "rust";}`. The programs take 5.4 MB more then, 67.6 instead
of 62.2, of which 3.3 are in libsystemd-shared. `--version` says `+OPENSSL` in either case, since scripts ask it whether there is cryptography at all.

`tools/build-static.nu --libc DIR` links programs statically with a C library in Rust: [Without a C library](#without-a-c-library). Code asks for `cfg(libc_in_rust)`.
On NixOS it is `oxidized-systemd.override {cLibrary = oxidized-libc;}`.

`$SYSTEMD_OPTION_PAM_MODULE_DIR` and `$SYSTEMD_OPTION_PAM_VENDORDIR` are what the libpam of the system was built with: where modules without a path are, and
where `pam.d` is apart from `/etc` and `/usr/lib`. `$SYSTEMD_OPTION_PAM_SCONFIGDIR` is the directory for the files of its modules, `/etc/security`.

`$SYSTEMD_OPTION_DRIVERS=process` has drivers in C for security tokens and TPMs run in
[systemd-driver-host](#drivers-in-a-process-of-their-own). The default is `library`: the program that needs one loads it, as in upstream, and
systemd-driver-host is not installed. On NixOS it is `oxidized-systemd.override {drivers = "process";}`.

`$SYSTEMD_OPTION_P11_MODULE_CONFIGS` and `$SYSTEMD_OPTION_P11_MODULE_PATH` are what p11-kit was built with, `pkg-config --variable=p11_module_configs
p11-kit-1` and `p11_module_path`: where packages describe their modules, and where modules without a path are. Without the second one they are
looked for in `/usr/lib64/pkcs11`, `/usr/lib/ARCHITECTURE-linux-gnu/pkcs11` and `/usr/lib/pkcs11`.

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
- A function that is only right if its caller does the right thing is `unsafe` too, also for descriptors: closing or owning one by its number, or
  borrowing it for longer than the call. Better is a type that leaves no choice: requests of `ioctl()` in `sd_basic::ioctl` know what
  goes with them, and only types that are `sd_basic::memory_util::Plain` are read from bytes.
- No `unwrap()` or `expect()` on what can fail. No `map_err(|_| ...)` that loses a cause which C logs.
- No iteration over a `HashMap` or `HashSet`: sort, or use an `IndexMap`.
- Functions have at most 150 lines.
- Where the code has to stay as it is, because C has that assertion or that long function, the item gets
  `#[expect(clippy::rule, reason = "...")]` with the real reason. Never `#![allow]` for a crate or module, except for generated tables.
