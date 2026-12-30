# Testing

There are three layers. Each one finds what the others do not:

| Layer | What it shows | Runs by itself |
|-|-|-|
| [Unit tests](#unit-tests) | functions behave like upstream's, with upstream's vectors | `cargo test`, and all of them in one Nix check |
| [Upstream's integration suite](#upstreams-integration-suite) | the programs work together in a system, as upstream wants it | one Nix check per test |
| [Comparisons with C](#comparing-with-c) | same output, status, files and messages, also where nobody has written a test | one Nix check for what works without a running system, one for the boot loader, one for the C libraries |

## Unit tests

```sh
cargo test --workspace
cargo test -p sd-basic -- calendarspec
nix build .#checks.x86_64-linux.oxidized-systemd-unit-tests -L   # all of them in a virtual machine, more than an hour
```

They are ports of upstream's `test-*.c` with their vectors, the replay of upstream's fuzz corpora, and tests of our own for what
those do not reach. Which of upstream's are missing is in [TEST-OVERRIDES.md](TEST-OVERRIDES.md#upstreams-unit-tests).

**Plain `cargo test` tests less than it says.** Three kinds of tests need something that is not there by default. The Nix check
(`unit-tests/`) has all of it: a TPM, the C libraries, upstream's programs and fuzz corpora, images of file systems, and a kernel that
may be changed. It runs every test program as an ordinary user, then as root, and then what is ignored. If it fails, its logs are gone
with it: build `.driver` of the check and start `nixos-test-driver -o DIRECTORY` to keep them.

To run such a test by hand:

| Needs | Without it | How to give it |
|-|-|-|
| a C library that the program loads at run time | passes and prints "nothing tested" or "skipping", seen with `--nocapture` only | `$LD_LIBRARY_PATH`, see below |
| a virtual machine, mostly as root | `#[ignore]`d, or passes and prints "not root in a virtual machine, skipping" | [in a VM](#privileged-unit-tests-in-a-virtual-machine) |
| a TPM, upstream's programs or its fuzz corpora | `#[ignore]`d | the variables below |

### With the C libraries

```sh
libs=$(nix build --no-link --print-out-paths \
  nixpkgs#{openssl,cryptsetup,libfido2}^out \
  nixpkgs#{util-linux}^lib | sed 's,$,/lib,' | paste -sd:)
LD_LIBRARY_PATH=$libs cargo test -p sd-shared -- --nocapture
```

In sd-shared about 40 messages of that kind go away with it. sd-basic, sd-cryptsetup, sd-dissect, sd-dns, resolved, sd-tpm2,
sd-home-shared, homework, repart, import and pull need libraries as well. resolved's tests also want `openssl` in `$PATH`.
**sd-tls, sd-http and journal-remote fail without libcrypto**, as [TLS does](ARCHITECTURE.md#who-judges-certificates). `without_libcrypto` of the first two proves that. It never loads the
library, and passes in any case.

### With other things

| Variable | What for |
|-|-|
| `LIBBLKID=.../lib/libblkid.so.1`, `BLKID_IMAGES=DIRECTORY` | the C library and images for sd-blkid, see [below](#file-systems-and-partition-tables) |
| `LIBFDISK=.../lib/libfdisk.so.1`, `FDISK_IMAGES=DIRECTORY`, `FDISK_DEVICES=/dev/X:/dev/Y` | the C library, images and block devices for sd-fdisk, which overwrites the devices |
| `BOOT_LOADER=.../lib/boot-loader.so` | upstream's boot loader as a library for Linux, for boot: compares random input. `nix build .#checks.x86_64-linux.oxidized-systemd-unit-tests.bootLoader` builds it |
| `LIBARCHIVE=.../lib/libarchive.so.13`, `LIBARCHIVE_TESTS=.../libarchive/test` | the original of sd-archive, and the archives in the tests of its sources: `cargo test --release -p sd-archive -- --ignored --nocapture` reads them with both, damages them and makes `$N` random ones, and writes entries with both, or in the format for `$FORMAT` only, such as `.iso`. `crates/sd-archive/tests/make-archives.nu` makes archives with other programs for `$ARCHIVE_CORPUS` |
| `LIBARCHIVE_WRITER_TESTS=DIRECTORY` | [libarchive's own tests](TEST-OVERRIDES.md#tests-of-the-c-libraries) of what writes 7z and ISO 9660, which `unit-tests/libarchive.nix` builds, for `crates/sd-archive/tests/upstream_writers.rs`. It also wants `LIBARCHIVE_TESTS`, and the example `libarchive_interface` |
| `ARCHIVE_READERS=.../bin:.../bin` | the directories of 7zz, bsdtar and xorriso, for `crates/sd-archive/tests/other_readers.rs`: they extract what we write. As root Linux mounts it as well |
| `LIBCRYPT=.../lib/libcrypt.so`, `LIBXCRYPT_TESTS=.../test` | a libxcrypt with all methods, such as `libxcrypt-legacy` of nixpkgs, and the tests in its sources, for sd-crypt-hash: `cargo test --release -p sd-crypt-hash -- --ignored --nocapture` compares the known answers and `$N` random passwords, settings and salts |
| `LIBPWQUALITY=.../lib/libpwquality.so.1`, `LIBCRACK=.../lib/libcrack.so.2`, `CRACKLIB_DICT=.../pw_dict` | the originals of sd-pwquality, and a dictionary with the list of its words, `cracklib-small`, next to it: `cargo test --release -p sd-pwquality -- --ignored --nocapture` compares `$N` random configurations with 20 passwords each, and `$N` passwords with the dictionary and the names of users |
| `UTIL_LINUX_TESTS=...` | what `unit-tests/util-linux.nix` makes of util-linux, a function of `{pkgs}`: after `cargo build -p sd-blkid -p sd-fdisk --examples`, `cargo test -p sd-blkid -p sd-fdisk --test upstream -- --ignored --nocapture images` runs [its tests](TEST-OVERRIDES.md#tests-of-util-linux) with its libraries and with ours. Without `images` also those that want devices, as root in a virtual machine. `-p sd-basic -p systemd-shutdown -- --ignored util_linux libmount_util::upstream` reads its tables of mounts and swaps |
| `DAMAGED_IMAGES=DIRECTORY:...` | sources of programs that check file systems, such as e2fsprogs, btrfs-progs and exfatprogs: `cargo test -p sd-blkid -- --ignored images_of_others` asks libblkid and ours about the broken ones in their tests, compressed or not |
| `LIBMOUNT=.../lib/libmount.so.1` | the original of our parsers and of the monitor, for sd-basic and systemd-core: `-- --ignored libmount` compares random tables, and what is noticed of random changes |
| `LIBACL_TESTS=...`, `NSS_WRAPPER=.../lib/libnss_wrapper.so`, `LIBSYSTEMD_SHARED=.../libsystemd-shared-262.so` | libacl with its tools and tests, as `unit-tests/acl.nix` builds them, a function of `{pkgs}`, a library that makes up users, and upstream's: `cargo test -p sd-basic --lib -- --ignored --nocapture acl_util` compares `$N` random texts, attributes, settings of tmpfiles.d, and files, `$SEED` for others. `cargo test -p sd-basic --test libacl -- --ignored`, after `cargo build -p sd-basic --examples`, runs [acl's tests](TEST-OVERRIDES.md#tests-of-the-c-libraries), those with `as_root` in their name in a virtual machine. Needs perl in `$PATH` |
| `LIBPCRE2=.../lib/libpcre2-8.so.0`, `UNICODE_DATA=.../share/unicode`, `PCRE2_TESTS=.../testdata` | the original of our matcher, the files of Unicode from `unicode-character-database` of nixpkgs, and that directory in the sources of PCRE2, for sd-basic: `cargo test --release -p sd-basic -- --ignored --nocapture pcre2` compares 200,000 random patterns of bytes and as many of characters, or as many as `$N` says, all properties, classes and cases for every character, and runs PCRE2's own tests. Without `--release`, as in the check, it is a tenth of the patterns, every 21st property and every 11th class. With `WRITE_TABLES=1` the test `tables_are` writes `crates/sd-basic/src/pcre2_util/tables.rs` from the files |
| `LIBSELINUX=.../lib/libselinux.so.1`, `SELINUX_POLICIES=/etc/selinux/targeted:...`, `SEFCONTEXT_COMPILE=.../bin/sefcontext_compile` | the original of `sd_basic::selinux`: `-- --ignored same_labels` looks up paths in these policies and in 20,000 random ones, or as many as `$N` says, and compiles some of them with that program |
| `LIBPAM=.../lib/libpam.so.0` | for sd-pam: `-- --ignored as_libpam` runs 2,000 random stacks with both, or as many as `$N` says, in a mount namespace with an `/etc` of its own. The modules are those of libpam's package. `same_modules` compares ours with them: what 1,000 processes look like after they had a session |
| `LIBCURL=.../lib/libcurl.so.4` | for sd-http: `-- --ignored as_libcurl` has both download from a server that says all kinds of things, 20,000 random ones or `$N` among them, compares dates, and takes three minutes to find out when they lose patience |
| `PAM_SYSTEMD=.../lib/security/pam_systemd.so` | for sd-pam: `-- --ignored our_module` loads this one, ours or upstream's, neither of which is linked against libpam |
| `LIBAPPARMOR=.../lib/libapparmor.so.1` | for sd-basic: `-- --ignored same_caches` makes up features and policies, and compares what libapparmor and ours find and load |
| `CURL_TESTS=...` | curl's build directory with its test servers, of `unit-tests/tests-of-libraries.nix`. `cargo test -p sd-http -p sd-tls -- --ignored of_curl`, after `cargo build -p sd-http --examples`, reads the tables in its unit tests, and has its own script run all of its tests with a program of ours, which takes a minute. That wants perl, stunnel, nghttpx and openssl in `$PATH`, and `ip6-localhost` in `/etc/hosts` for one of them |
| `LIMBO=.../limbo.json`, `LIBCRYPTO=.../libcrypto.so.4`, `LIBGNUTLS=.../libgnutls.so.30` | x509-limbo, of `unit-tests/tests-of-libraries.nix`, and who judges its certificates as well: `cargo test -p sd-tls --lib -- --ignored limbo --nocapture`. `limbo_with_libcrypto` is the judgement of the default build, whose library, in `$LD_LIBRARY_PATH`, has to be the same one. The other is ours |
| `BORINGSSL_TESTS=...` | BoringSSL's test runner and its own program for it, of the same file: `cargo test -p sd-tls --test boringssl -- --ignored --nocapture`, after `cargo build -p sd-tls --examples`. With `CRYPTO=rust` as well |
| `OPENSSL_TESTS=...` | the directory `test` of OpenSSL's sources, with the files that the same file names. `cargo test -p sd-tls --lib -- --ignored verify_of_openssl` wants `$LIBCRYPTO` as well, `-p sd-shared -- --ignored vectors_of_openssl` libcrypto in `$LD_LIBRARY_PATH` |
| `TLSFUZZER=...` | tlsfuzzer with its Python, of the same file: `cargo test -p systemd-journal-remote --lib -- --ignored tlsfuzzer --nocapture` lets its scripts talk to our server, which takes half a minute |
| `LIBSECCOMP_TESTS=...` | what `unit-tests/tests-of-libraries.nix` makes of the sources of libseccomp: `cargo test -p sd-basic --test libseccomp -- --ignored --nocapture --skip load_filters`, after `cargo build -p sd-basic --examples`, runs its tests with ours, and compares the numbers of all system calls and `$N` random filters. `load_filters` is for a virtual machine, since programs have to die there |
| `LINUX_PAM_TESTS=...` | what `unit-tests/tests-of-libraries.nix` makes of Linux-PAM: `cargo test -p sd-pam --test linux_pam -- --ignored --nocapture`, after `cargo build -p sd-pam --examples`, runs its tests with its library and with ours |
| `KMOD_TESTSUITE=.../testsuite` | the directory in the sources of kmod: `cargo test -p sd-basic --lib -- --ignored kmod` |
| `LIBSEPOL=.../lib/libsepol.so.2`, `SELINUX_POLICY_FILES=.../policy.35:...` | `-- --ignored same_downgrades` makes these policies older with libsepol and with ours |
| `ELFUTILS=.../lib`, `CORE_DUMPS=DIRECTORY` | the directory of libdw.so.1 and libelf.so.1, and core files that `crates/sd-elf/tests/make-core-dumps.nu DIRECTORY` makes with gdb and the compilers in `$PATH`, for sd-shared: `cargo test --release -p sd-shared elfutils -- --ignored --nocapture --test-threads=1` compares stack traces and metadata, also of `$N` damaged copies |
| `LIBIDN2=.../lib/libidn2.so.0` | libidn2, for sd-idn: `cargo test --release -p sd-idn -- --ignored --nocapture` compares names with every character, those of Unicode's test and `$N` random ones |
| `UNICODE_DATA=.../share/unicode`, `UNICODE_IDNA=.../share/unicode/idna`, `IDNA_TEST=.../IdnaTestV2.txt` | the files of Unicode, from `unicode-character-database` and `unicode-idna` of nixpkgs and from the sources of ICU, for sd-idn as well. With `WRITE_TABLES=1` the test `tables_are` writes `crates/sd-idn/src/tables.rs` from them, which is how to go to a new version of Unicode |
| `LIBXKBCOMMON=.../lib/libxkbcommon.so.0`, `XKB_CONFIG_ROOT=.../share/X11/xkb` | the original of sd-xkb, and the files of xkeyboard-config: `cargo test --release -p sd-xkb -- --ignored --nocapture` compares verdicts and errors for all models, layouts, variants and options, `$N` random names, and `$N` times files with a mistake |
| `COMPRESSION_LIBRARIES=.../lib:.../lib`, `COMPRESSION_TESTS=DIR` | the directories of liblzma, liblz4, libzstd, zlib and libbz2, and one with their sources as `xz`, `lz4`, `zstd`, `zlib` and `bzip2`, whose test files both have to read, for sd-compress: `cargo test --release -p sd-compress -- --ignored --nocapture` compresses and decompresses random data and the files in `$COMPRESSION_CORPUS` with them and with ours, and compares sizes and what becomes of damaged data. With `JOURNAL_EXPORT=FILE`, which `journalctl -o export` writes, the levels are compared with that as well. Without `--release` there is less random data |
| `WYCHEPROOF=.../third_party/wycheproof_testvectors` | the vectors of Project Wycheproof, for sd-shared, for example from `nix build nixpkgs#boringssl.src`. `LD_LIBRARY_PATH=$libs cargo test -p sd-shared -- --ignored comparison --nocapture` compares the two ways to do [cryptography](ARCHITECTURE.md#cryptography) with each other, on these and on random input: `$N` rounds, other ones for each `$SEED`. `cargo test -p systemd-resolved -- --ignored ssl_util` does it for TLS, with `openssl` in `$PATH` as the server. To test the programs with crates only, set `$SYSTEMD_OPTION_CRYPTO=rust` and `--cfg crypto_in_rust` in `$RUSTFLAGS` and `$RUSTDOCFLAGS` |
| `CERTIFICATES=DIRECTORY:...` | any files with certificates and keys, for the same comparison: each one is read whole and damaged. The sources of BoringSSL and `test/` of those of OpenSSL have thousands |
| libfido2 in `$LD_LIBRARY_PATH` | the original of `sd-fido2`: `cargo test -p sd-fido2 -- --ignored --nocapture comparison` lets both talk to the same software token, whose answers are right or damaged, and compares every question and result, for `$N` tokens and `$SEED`. `comparison_at_a_reader` puts it in front of an NFC reader that the kernel simulates: that one needs root in a VM, and the module `virtual_ncidev`. `regress` and `recorded_answers` want the sources of libfido2 in `$LIBFIDO2_TESTS`. `comparison_at_a_smart_card_reader` has a daemon of its own in place of pcscd, which makes mistakes as well, and `comparison_with_pcscd` wants the real one with the driver of `vsmartcard-vpcd`, in a VM |
| `P11KIT_LIBRARY=.../lib/libp11-kit.so.0` | the original of sd-pkcs11: after `cargo build --release -p sd-pkcs11 --examples`, `cargo test --release -p sd-pkcs11 --test compare -- --ignored --nocapture` compares `$N` random URIs, tokens and trees of configuration files, `$SEED` for others. Not as root, for whom the files of a user do not count |
| `LIBARCHIVE_PROGRAMS`, `LIBXKBCOMMON_TESTS`, `CRACKLIB_TESTS`, `LIBXCRYPT_PROGRAMS`, `LIBIDN2_TESTS`, `ELFUTILS_TESTS` | [the tests of these libraries](TEST-OVERRIDES.md#tests-of-the-c-libraries), as `unit-tests/small-libraries.nix` builds them, a function of `{pkgs}`: after `cargo build --release --examples -p CRATE`, `cargo test --release -p CRATE --test upstream -- --ignored --nocapture` for sd-archive, sd-xkb, sd-pwquality, sd-crypt-hash and sd-idn. The last one is for `cargo test --release -p sd-shared elfutils`, see above. Some of the input wants all the memory that there is, so every program has a limit |
| `P11KIT_TESTS`, `TPM2TSS_TESTS`, `LIBBPF_TESTS` | [the tests of these libraries](TEST-OVERRIDES.md#tests-of-the-c-libraries), as `unit-tests/{p11-kit,tpm2-tss,libbpf}.nix` build them, each a function of `{pkgs}`: `cargo test -p sd-pkcs11 --test upstream -- --ignored --nocapture`, and the same with sd-tpm2 and sd-bpf. The first also needs `$SYSTEMD_DRIVER_HOST_PATH`. The second has a TPM in the process, or starts `$SWTPM` for each program. The last one only as root in a virtual machine |
| `SOFTHSM_MODULE`, `SOFTHSM_TOKENS`, `P11KIT_PROGRAM`, `SYSTEMD_DRIVER_HOST_PATH` | libsofthsm2.so, the directory `tokens` of `upstream/fixtures.nix`, p11-kit, and what `cargo build -p systemd-driver-host` makes: the same command compares all functions on this token, in the process, with `p11-kit remote`, and with systemd-driver-host in its place. Needs openssl in `$PATH` |
| `FUZZ_CORPUS=.../test/fuzz` | upstream's corpora, for the tests in [Random input](#random-input): `-- --ignored fuzz` |
| `CAVP_CCM=.../AES/CCM`, `CAVP_XTS=.../AES/XTS` | NIST's vectors, for example those in Python's `cryptography_vectors`: `cargo test -p sd-crypt -p sd-luks -- --ignored nist` |
| `LIBCRYPTO=.../libcrypto.so.3` | OpenSSL, which our ciphers are compared with: `cargo test -p sd-crypt -- --ignored openssl` |
| `SYSTEMD_CRYPTSETUP_TEST_VM=1` | in a virtual machine and as root, `tests/compare.rs` of `crates/sd-crypt` and `crates/sd-luks` compare these with libcryptsetup: `--ignored --test-threads=1`. With `COMPARE_ONLY=REGEX` only the cases with such a name |
| `CRYPTSETUP_IMAGES=DIRECTORY` | the same, with the directories `bitlk-images` and `tcrypt-images` from cryptsetup's `tests/*.tar.xz`, and `luks-images` with all others |
| `CRYPTSETUP_TOKEN_PLUGINS=DIRECTORY` | the same for `luks2_tokens`, with `libcryptsetup-token-mock.so` and `-mocka.so`: how to compile them is in the head of `crates/sd-luks/tests/compare/token-plugin.c` |
| `SYSTEMD_TPM2_DEVICE_TEST=swtpm:path=SOCKET` | a software TPM for sd-tpm2: `-- --ignored --test-threads=1`. Never the TPM of your machine. `pcap:swtpm:path=SOCKET` is the same one behind a driver in C, `libtss2-tcti-pcap.so` in `$LD_LIBRARY_PATH` |
| `SYSTEMD_OPTION_DRIVERS=process`, `SYSTEMD_DRIVER_HOST_PATH` | the unit tests of sd-pkcs11 and sd-tpm2 with [drivers in a process of their own](ARCHITECTURE.md#drivers-in-a-process-of-their-own): build systemd-driver-host first, with the same option |
| `PRISTINE=...`, `LIBBPF=.../lib/libbpf.so.1` | upstream's package, of `upstream/systemd.nix`, and libbpf, which loads the BPF programs in it: in a virtual machine and as root, `cargo test -p systemd-core -p systemd-nsresourced -p systemd-networkd -- --ignored --test-threads=1 oracle` has them and ours [decide about the same things](TEST-OVERRIDES.md#bpf-programs-compared-with-upstreams), `$ROUNDS` random ones, `$SEED` for others. `/var/tmp` has to be on Btrfs. The harness is `crates/bpf-oracle` |
| `PRISTINE=...`, `SWTPM=.../bin/swtpm` | upstream's package, and a TPM in software. After `cargo build -p systemd-creds -p systemd-cryptenroll`, in a virtual machine: `cargo test -p sd-tpm2 --test forged_answers -- --ignored --nocapture` [changes the answers of the TPM](TEST-OVERRIDES.md#answers-of-a-tpm-that-somebody-changes) on their way to upstream's programs and to ours. That takes up to twenty minutes, or less with `$FORGED_ANSWERS_EVERY=20`, only each twentieth change. `$FORGED_ANSWERS_LOG` is a file for how each run ends |
| `TEST_VARLINK_IDL`, `TEST_VARLINKCTL` | upstream's `test-varlink-idl` and `varlinkctl`, for sd-varlink |
| `UNIT_TESTS` | the directory of upstream's compiled unit tests, for sd-dns: compares mutated records |
| `NETWORK_GPERF_DIR` | upstream's `src/network`, for networkd: are all settings of the gperf tables there? |
| `UKIFY_REFERENCE="python3 .../ukify"` | upstream's ukify, with pefile for Python: `cargo test -p ukify --test compare -- --ignored --nocapture` compares messages and images for `$N` command lines of six kinds, `$SEED` for others. sbsign, pesign and openssl are used if they are there |
| `UKIFY_TESTS=.../src/ukify/test` | upstream's own tests of ukify, which run our program instead: `cargo test -p ukify --test upstream -- --ignored`. What they need is in `tests/upstream.rs` |
| `KERNEL_INSTALL_PLUGINS_REFERENCE=.../lib/kernel/install.d` | upstream's scripts: `cargo test -p kernel-install --test plugins -- --ignored --nocapture` compares what our plugins do with `$N` trees, in a sandbox with a `/lib/modules` that can be written to |
| `KERNEL_INSTALL_TEST=.../test-kernel-install.sh` | upstream's test for kernel-install and its plugins, for the same |
| `UPDATE_HELPER_REFERENCE=.../systemd-update-helper` | upstream's script, for `cargo test -p systemd-update-helper --test compare -- --ignored`, in a sandbox with `/run/systemd/system` and in one without |
| `SYSTEMD_ANALYZE`, `SYSTEMD_CREDS`, `SYSTEMD_ESCAPE`, `SYSTEMD_FSTAB_GENERATOR`, `SYSTEMD_ID128`, `SYSTEMD_SYSCTL`, `SYSTEMD_SYSTEMCTL`, `SYSTEMD_SYSUSERS`, `SYSTEMD_TMPFILES` | upstream's program of that name, for `tests/differential_vs_c.rs` of the crate. Without it the tests pass and test nothing |

### Random input

Upstream has a `fuzz-*.c` for most parsers of data from outside, and for 43 of them a corpus in `test/fuzz`. Here each is a unit test with the
same function under test, named `fuzz_*`. There are more for what this port has in place of a library: journal files, file systems and
partition tables, certificates, HTTP, structures of a TPM and its event log, archives, core files, keyboard layouts, international
names, and the dictionary and the configuration for passwords. A target gets the files of the corpus, and then input that
`crates/fuzz-harness` makes from them. What counts as a failure: a panic, which includes arithmetic that overflows, a signal, an exit, a
round that does not end, one that takes too much memory, and rounds that together keep more than a megabyte. The input that did it is written
to a file. So is the slowest one, if it took longer than 0.2 seconds, but whether that is too long is for you to say.

```sh
just fuzz --corpus SYSTEMD/test/fuzz --seconds 600 unit_file json     # the targets with that in their name, ten minutes each
just fuzz --corpus SYSTEMD/test/fuzz --seed 2                         # all, a minute each, other input than before
```

`just fuzz` has the compiler count the branches that input takes, and goes on from input that has reached new ones. That needs no nightly
compiler and nothing from the network. Such input is kept in `target/fuzz-output/queue`, and the next run begins with it. `cargo test -- --ignored
fuzz` runs the same tests without that. The Nix check gives each target 1000 rounds, or as many as fit into 20 seconds, always the
same ones. The variables are in `crates/fuzz-harness/src/lib.rs`.

To add a target, write a test that calls `fuzz_harness::Target::new("fuzz-NAME").run(|data| ...)`, and name the program that it is in under
`[package.metadata.fuzz]` in the crate's `Cargo.toml`. Call `fuzz_setup_logging()` first: messages are put together, since that can fail
too, but not written. The function must not touch the system. Programs run as you, so give a parser that opens what it reads
about a sandbox.

The targets of `crates/libsystemd` are the C functions. A mistake there can be one with memory, which nothing notices by itself: build the
test program with `cargo test -p libsystemd --no-run` and run it in valgrind, with `$FUZZ_ROUNDS=0` and the queue as `$FUZZ_CORPUS`.

### File systems and partition tables

`crates/sd-blkid/tests/versus_libblkid.rs` asks libblkid and our prober the same about images, and compares all that they say. It
needs the version of util-linux that nixpkgs has, 2.42, since others know more or less file systems.

```sh
nu unit-tests/images.nu IMAGES UTIL-LINUX-SOURCE
LIBBLKID=.../lib/libblkid.so.1 BLKID_IMAGES=IMAGES cargo test -p sd-blkid -- --ignored --nocapture
```

`images.nu` makes an image with every `mkfs` that is in `$PATH`, and unpacks those of util-linux's own tests. The test program makes
what there is no program for. One test changes a few places of each at random (`$ROUNDS`, `$SEED`), one fills what is free with noise,
as on an encrypted volume, and one tries all values for every byte that matters: that one only runs with `$STEP`, which is 1 for all
of them, and takes hours (`$PART` of `$PARTS` for several processes).
After a change to a prober run that for its images, with `ONLY=NAME`: random damage seldom hits a limit.

`crates/sd-fdisk/tests/versus_libfdisk.rs` takes random steps with libfdisk and with ours, on new disks and on damaged ones, and compares
all results and the bytes of the disks afterwards. `$ROUNDS` and `$SEED` say how many there are, and which. Plain files have no
topology, so what depends on that is only tested on `$FDISK_DEVICES`, for example of `modprobe scsi_debug physblk_exp=3
lowest_aligned=7`, in a VM.

### LUKS

`crates/sd-luks` is new, and a mistake in it costs somebody their data. So its tests ask more than others:

- **After a power failure** at any moment there is a valid header, and with it the data. The unit tests record what is written, and look at a disk that has only
  the first part of it: after each sector of a header and each 64th of a key slot (`interrupted_anywhere()` in `src/tests/volume.rs`), and after each write of an
  encryption in place (the same in `src/tests/luks2_reencrypt.rs`).

- **What the library does.** `tests/compare.rs` gives both the same to do, in a virtual machine. They have to say the same, set up the same tables, keep the same keys
  in the keyring, and write the same header. `written_by_cryptsetup()` opens volumes that `cryptsetup` has made with each of its options.

- **Damage**, without a virtual machine: `random_damage()` compares `$N` headers, from number `$SEED` on, and `foreign_json()` what others can have put into a token.
  Those with a difference are left in `$KEEP`.

  ```sh
  LD_LIBRARY_PATH=.../lib N=100000 cargo test -p sd-luks --test compare -- --ignored --nocapture damage     # with cryptsetup in $PATH
  ```

- **cryptsetup's own tests**, as they are: `examples/libcryptsetup` in the crate has the functions of `libcryptsetup.so.12`, on top of ours. cryptsetup's programs
  and its scripts run with it, in a virtual machine, and with the library in turn. It takes about an hour and a half.

  ```sh
  nix build .#checks.x86_64-linux.oxidized-systemd-cryptsetup -L     # LOGS/results.tsv, and a log for each test
  ```

  Functions that systemd does not use are not there. A program that wants one starts again with the real library, `NAME.ours.programs` says so, and
  [TEST-OVERRIDES.md](TEST-OVERRIDES.md#tests-of-the-c-libraries) has the numbers. What is expected of each test is in `unit-tests/cryptsetup.nuon`.

### Privileged unit tests in a virtual machine

Tests of BPF programs, device-mapper, user namespaces, network interfaces and Btrfs want root and change the kernel. They
must not run on your machine, not even in a user namespace: looking up a generic netlink family, creating a link, or using a
rare file system or cipher makes the kernel load a module for the whole machine. `sd_netlink::testing::may_change_kernel()`
is the check that such a test begins with.

Tests that go over all devices belong there too, though they only read: reading a file in `/sys` can wake a device, and the answer of a
graphics driver to that may be to hang.

The Nix check runs them. While you work on one, the test image is quicker: build the test program, lay it out in a tree together with a
script that takes the place of `TEST-01-BASIC.sh`, and boot the tree with [`--patch`](#upstreams-integration-suite):

```sh
cargo test -p sd-dissect --test privileged --no-run     # prints the path of the program
# TREE/usr/lib/oxidized/unit-tests                                  the program, interpreter and RUNPATH set to /usr/lib
# TREE/usr/lib/systemd/tests/testdata/units/TEST-01-BASIC.sh        a script that ends with "touch /testok"
boot TEST-01-BASIC OUTPUT-DIRECTORY --timeout 300 --patch TREE
```

The line in the script is `/usr/lib/oxidized/unit-tests --ignored --test-threads=1 --nocapture`, and the result is in `console.txt`.
Mount a Btrfs over `/var/tmp` first for `nsresourced`, `nspawn` and `sd-machine-shared`.

### On the C library in Rust

```sh
libc=$(nix build --no-link --print-out-paths .#oxidized-libc)/lib
export SYSTEMD_OPTION_CRYPTO=rust SYSTEMD_OPTION_CRYPTSETUP=rust SYSTEMD_OPTION_PAM_MODULES=rust
nu tools/build-static.nu --libc $libc --test -p sd-basic     # instead of cargo test
nu tools/build-static.nu --libc $libc --test --lib --bins --tests --workspace --exclude libsystemd ...
```

Without `--lib --bins --tests` it would also want the examples, some of which are libraries for programs in C. What cannot run like that is in
[TEST-OVERRIDES.md](TEST-OVERRIDES.md#unit-tests-of-one-build-only). The virtual machine of the check still takes glibc.

For whole systems give the tests [on NixOS](#on-nixos) a package with `cLibrary`. Of nixpkgs' tests `systemd-homed` is the one to run first: there all services ask each other
for users, and one that waits for itself shows. The library has [tests of its own](../../libc/README.md#tests).

### Adding tests

- Port upstream's test with its vectors, under the name of its C file. If one does not make sense here, it goes into
  [TEST-OVERRIDES.md](TEST-OVERRIDES.md).
- A parser of data from outside gets a target for [random input](#random-input).
- A test that skips says so on standard output.
- A test is a thread among others. It gets no user namespace, and `/proc/self` is about the first thread. Use `in_namespaces()` and `forked()`
  of `crates/sd-basic/src/tests/fs_helpers.rs`. What belongs to the whole process, such as the handler of a signal, is for `in_child()` of
  `crates/sd-basic/src/tests/in_child.rs`.
- What a test needs in addition belongs in `unit-tests/default.nix`, or else nobody runs it.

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
| `esp.nix`, `uki.nix` | Its EFI system partition: systemd-boot and a unified kernel image, signed for Secure Boot and with expected PCR values by the `ukify` that is tested. |
| `fedora/` | [Another image](#the-fedora-image): Fedora, for the tests that want a distribution. |
| `kernel.nix` | nixpkgs' latest kernel, configured as the tests expect it. |
| `programs.nix` | Programs the tests use that nixpkgs does not have: dfuzzer and ISC's `dhcpd`. |
| `run.nix`, `run.nu` | Boot the image into one `TEST-*.service`. |
| `relay.rs` | Buffers the guest's journal and console, so that a busy disk does not hold it up. |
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
have to be built in, and the one for the clock, which would jump once udev loads that. The
kernel also creates loop devices on demand only and supports 6rd tunnels, as those of the
distributions do that upstream tests on. Drivers for hardware that QEMU does not have are
off, which keeps the image small. No binary cache has this kernel, so a new version of
nixpkgs costs a kernel build: half an hour on an idle machine, more than one on a busy one.
The QEMU in the image, for systemd-vmspawn, is built without a desktop and adds some minutes.

### The Fedora image

TEST-06-SELINUX wants the SELinux policy of a distribution and TEST-88-UPGRADE its packages. So these run in upstream's own test image,
which `fedora/` has built by mkosi from upstream's `mkosi/` directory as it is: Fedora 45 with its kernel and `selinux-policy-targeted`,
and files labelled by mkosi.

- mkosi runs as root in a VM without a network. Its mirror has the 719 packages of `fedora/packages.json`, which are pinned by hash and
  signed by Fedora. `fedora/pin.nu` writes that file anew from `fedora/packages.nuon`.
- systemd in it is built as upstream does it for its tests: with Fedora's `systemd.spec` in the revision that upstream names. That gives
  the packages for the oracle.
- Ours are packages as well. `package/` puts our programs into what upstream's build has installed, with the options of `systemd.spec`
  compiled in, SELinux among them. Then the same script makes packages of it with the same `systemd.spec`. What stays upstream's in
  addition is in `fedora/upstream.nuon`. The build fails if modes, owners or places of files differ from the packages of the oracle.
- The mirror has Fedora's own systemd 261.2 as well. From that upstream's `mkosi.prepare` fills `/usr/host-pkgs`, between whose two sets of
  packages TEST-88-UPGRADE goes back and forth in the running system. Fedora 45 itself has 262, which upstream takes for too new.
- Building all of it takes about half an hour, 5 GiB of memory and a `kvm` machine. `bootFedora` is the `boot` of this image, see below.

`boot` of `run.nix` is a script that runs a test outside of a Nix build:

```sh
boot TEST-07-PID1 OUTPUT-DIRECTORY --match-subtest '[.]exec-context[.]sh$' --timeout 120
```

`--patch TREE` tries out programs without a new image. The tree goes over the root file
system and, for tests that boot with one, over the initrd as well, whose unified kernel
image is rebuilt and signed for that. The initrd only gets files that replace one of its
own, and their libraries: the larger it is, the less memory is left for the kernel to
reserve in TEST-91-LIVEUPDATE. `--patch-root-only` and `--patch-initrd-only` tell the two
apart when something fails. Every system that boots, the initrd included, then compares
the checksums of the files, and of the running PID 1 if the tree has one. Unless all of them
confirm the tree, the result is `patch-missing`, whatever the test says, and the lines
starting with `patch:` tell why, and which files the initrd did not get. A system that hangs
before `basic.target` counts as well.

`--keep-journal` leaves the guest's journal in the output directory even if the test passes.
`serial.txt` has what the firmware and the kernel print before the console is up. It appears
at the end of the run only.

The result `host-too-slow` is a failure that may not be the guest's: a line starting with
`host:` says that the guest had to wait for this machine to take its output, or that the end
of the journal is missing. Repeat the run.

When a test fails, run it against the oracle first. A failure there is a gap in the image;
anything else is ours.

The whole suite is about three hours of VM time on a busy machine with 20 threads, so an
hour and a half with two VMs at a time. The longest tests are TEST-21-DFUZZER (30 minutes),
TEST-85-NETWORK-NetworkdDHCPClientTests (12) and TEST-07-PID1 (10). A boot through UEFI adds
10 to 20 seconds, and minutes if the host is busy and the test has a TPM, because the
firmware then measures the kernel image into it.

TEST-94-COCO skips itself (exit status 77, result `skipped`), as it does in upstream's own
runs on a machine like this one: it wants a host with confidential computing (SEV-SNP or
TDX). Its check does not build, so that a skip never counts as a pass. Any other test that
skips is a failure: the lines starting with `skipped:` are the last ones it printed.

Some tests pass but leave a part out, with upstream's systemd too:

| Test | Part | Why |
|------|------|-----|
| TEST-02-UNITTESTS (6 of 382 programs) | `test-btrfs` | Wants a root file system on btrfs. |
| | `test-tpm2`, `test-boot-timestamps` | Upstream registers the test without a TPM and UEFI. |
| | `test-barrier`, `test-copy`, `test-pe-binary` | Some of their cases are only for `SYSTEMD_SLOW_TESTS=1`. |
| TEST-13-NSPAWN, TEST-85-NETWORK | SELinux and NetLabel | Upstream boots all tests but TEST-06-SELINUX with `selinux=0`. |
| TEST-17-UDEV | `irq-affinity` | Wants a network card with interrupts of its own that is up already. Upstream's VMs have none either. |
| TEST-58-REPART | copy-on-write, compression | Wants `/var/tmp` on btrfs, and `compsize`, whose check fails with a current `mkfs.btrfs`. |
| TEST-70-TPM2 | signed PCR policies | Wants a TPM with SHA-1, which mkosi's does not have. With one the test fails in its `pcrlock` part, with C as well. |
| | cryptsetup's token plugins | A stray `)` in the script makes it look for a file that cannot exist, and it wants a sentence that cryptsetup does not print any more. |
| TEST-73-LOCALE | `locale-gen` | Only for distributions that have it, and set it at build time. |
| TEST-85-NETWORK | `test_rps_cpu_multi` | Wants 4 CPUs. With as many `test_rps_cpu` fails, with C as well: it expects that nothing is left of `0 3 8-invalid`. |

To find such parts, search `console.txt` for "skip" after a new release. A program that
nixpkgs has belongs in `image.nix`.

TEST-21-DFUZZER only does something with a sanitizer or with `TEST_RUN_DFUZZER=1`, which the
runner sets, and then takes half an hour.

Differences from upstream's own runs: every test runs in a VM, as upstream's do when they
are not started by root, and the image has a `/nix/store` for the paths that are compiled
into nixpkgs' programs. The programs and libraries themselves are in `/usr` and work
without it, because many tests copy parts of `/usr` into a container.

## Comparing with C

Upstream's suite leaves much of what the programs do untouched. During the port, upstream's program and ours were therefore run with
the same input, and standard output, standard error, exit status and the files, requests and signals that they leave behind were
compared. Many of the entries in [DEVIATIONS.md](DEVIATIONS.md) come from that. The numbers are in
[TEST-OVERRIDES.md](TEST-OVERRIDES.md#what-covers-the-programs-now).

Part of that is in the repository and runs by itself:

```sh
nix build .#checks.x86_64-linux.oxidized-systemd-comparisons -L     # in a virtual machine
```

| Groups | What |
|-|-|
| `calendar`, `timespan`, `timestamp`, `condition`, `analyze` | what `systemd-analyze` parses, and the tables that it prints |
| `verify`, `security`, `load` | upstream's unit files, and for each setting that PID 1 knows one with all of a list of values, and one with those only at which upstream does not refuse the file: what `systemd-analyze` says about them, and how PID 1 dumps the unit |
| `escape`, `id128` | `systemd-escape` and `systemd-id128` |
| `tmpfiles`, `sysusers`, `systemctl` | with `--root=`, and the files that they leave |
| `journalctl` | on journals of all formats, damaged ones among them |
| `networkd`, `resolved` | each of their settings with 84 values, and what resolved makes of them |

`comparisons/cases.nu` has the cases, `compare.nu` runs them, and `accepted.nuon` lists the differences that are meant to be there, with their
entry in [DEVIATIONS.md](DEVIATIONS.md). A difference that is not on it makes the check fail. So does an entry that is not needed any more, and a
group in which nothing succeeds with C, since then the case is wrong. A difference has to show three times in a row. After a change to the
cases look at the column "succeed with C" of the table: two programs that both refuse their input early are the same, and tell you nothing.

To look for more, let it make up cases of its own, and take other ones each time. As root in a sandbox or VM whose `/usr` is upstream's,
see `comparisons/default.nix`:

```sh
nu comparisons/compare.nu --reference PRISTINE --ours OURS --corpus SYSTEMD/test --random 5000 --seed 7 calendar load tmpfiles
```

The boot loader has a comparison [of its own](#the-boot-loader). The scripts for daemons, for what talks to them and for images are not in the repository, see [ROADMAP.md](ROADMAP.md#5-keeping-it-right).

What makes such a comparison worth something:

- Upstream's program comes from the same build that the suite uses: `(import ./upstream {...}).pristine`.
- Set `SYSTEMD_LOG_LEVEL=debug` for part of the cases. The messages show the path that a program takes, not only its result.
- Mask what differs from run to run (random names, IDs, time stamps, PIDs), and nothing else. Run C twice: what differs between its
  own two runs is no difference.
- Order: C prints hash tables in another order each time. Sort only what comes from one.
- Prove that your program ran, and that a wrong one would have been noticed: break something once and look.
- Count what succeeds in C. A hundred cases that both refuse say little.

The C libraries have such a comparison in the repository, `c-tests/`. Each program there calls all functions of a header, and
`compare.nu` runs it with upstream's library and with ours. With `$DBUS_DAEMON` there is also a real bus, which nobody else uses. The check
`oxidized-systemd-c-libraries` runs all of them as root in a VM, over all devices (`$ALL_DEVICES`), and `oxidized-systemd-c-libraries-programs`
boots a NixOS whose programs use our libraries. By hand:

```sh
nu tools/build-c-libraries.nu --out OURS
nu c-tests/journal-data.nu --upstream PRISTINE/usr DATA
JOURNAL_DATA=DATA nu c-tests/compare.nu --reference PRISTINE/usr/lib --ours OURS --headers INCLUDE
```

What not to do on your own machine:

- **Clients talk to the running daemons.** `hostnamectl`, `systemctl`, `busctl call` and the like reach the real ones, an invalid
  argument included. Give them an empty `/run` in a sandbox (`bwrap`), a private bus, or a VM. `systemctl --user mask` works without
  a daemon and writes to your home directory.
- **Tests of parsers may load kernel modules**, see above.
- **Upstream's programs dump core** when they run into one of their assertions. Put `ulimit -c 0` at the start of the script, or
  hundreds of dumps end up in your journal.
- A loop over images can fill the disk: a sparse file of 100 GiB is not sparse once something allocates it.

### Trying one program in a VM

`boot --patch TREE` puts your program into the image, whose other programs stay as they are: see above. To tell the fault of one
program from another's, start from the image with upstream's programs:

```nix
let u = import ./upstream {inherit pkgs;}; in {
  c = u.upstream.boot;     # all upstream's
  ours = u.ours.boot;      # all ours, from package/
  # and bootFedora of both for the Fedora image
}
```

A program that is linked against `/nix/store` has to find its interpreter and libraries in the image: set the interpreter to
`/lib64/ld-linux-x86-64.so.2` and the RUNPATH to `/usr/lib`. For a script of your own, give it the path of an upstream script in the
tree, such as `TREE/usr/lib/systemd/tests/testdata/units/TEST-74-AUX-UTILS.zz-mine.sh`, and name it with `--match-subtest`.

### The boot loader

What can be asked without a firmware is in the unit tests, with `$BOOT_LOADER`. The rest is `comparisons/boot/`: it starts upstream's
systemd-boot or systemd-stub in QEMU, and then ours with the same disk, variables, TPM and keys. Then it compares what they drew on the console,
the variables, the options and the initrd of the kernel, the TPM's event log, and the names of the files on the disks.

```sh
nix build .#checks.x86_64-linux.oxidized-systemd-comparisons-boot -L     # all cases, several machines at a time
```

By hand, for some of them or with more at random. `$tools` has QEMU, the firmware, keys and all else, and `$pristine` and `$ours` are upstream's
build and our package, `(import ./upstream {...}).pristine` and `.package`, or any directories with files in `usr/lib/systemd/boot/efi`:

```sh
tools=$(nix build .#checks.x86_64-linux.oxidized-systemd-comparisons-boot.tools --no-link --print-out-paths)
nu comparisons/boot/compare.nu --tools $tools --reference $pristine --ours $ours 'boot-enroll-.*' stub-basic
nu comparisons/boot/compare.nu --tools $tools --reference $pristine --ours $ours --random 200 --seed 7 '.*-random-.*'
```

It needs `/dev/kvm`. A machine has 1 GiB of memory, but some of the stub's have more, up to 6 GiB: `--largest 1024` leaves those out. `loader.nu` and `stub.nu` have the
cases, `accepted.nuon` the differences that are meant to be there. With `--verbose` it shows everything that ours has said. A case at random has
the same name and contents each time, `boot-random-SEED-NUMBER`.

Instead of a kernel most of them start `kernel.c`, which says what it was given, and `launch/` starts the programs and says what they leave behind.
What to know if you change something there:

- nixpkgs' OVMF with Secure Boot wants `smm=on` and what goes with it, see `machine.nu`. Without it it hangs now and then, with a TPM most of
  the time, and with upstream's programs as well.
- QEMU looks like a virtual machine in two places. For keys that are enrolled after a warning only, and for the `LoaderTime*USec` variables, it
  takes `-cpu host,-hypervisor` and a table of our own for SMBIOS type 0.
- PCR 4 has the hash of the programs themselves. Only that of their events is left out.
- If the headers of a kernel are changed until its code is not the same in memory anymore, only what the stub says before its start is compared. What
  such a kernel does depends on what is left in the registers.

## Debugging

- A failed run leaves the journal of the VM in `OUTPUT/journal.txt`. With `--keep-journal` its files are in `OUTPUT/journal/` as well, also
  after a pass: `journalctl --directory=OUTPUT/journal`.
- `SYSTEMD_LOG_LEVEL=debug SYSTEMD_LOG_TARGET=console PROGRAM` for a program, `systemd.log_level=debug` on the kernel command line for
  PID 1. The messages are upstream's, so upstream's source explains them.
- Use release builds where time matters: with debug builds TEST-04-JOURNAL runs into its limits.
- A panic of a program prints `panicked at FILE:LINE` and ends it with status 101, in a release build in `abort()`. One of PID 1 prints
  "Assertion ... failed" and ends in the crash handler. `RUST_BACKTRACE=1` helps in all cases.
- PID 1 in a debugger or without a VM: `target/release/systemd --test --system` loads the units and prints the transaction, and
  `target/release/systemd --user` runs as the manager of a user.

## On NixOS

```sh
nix build .#checks.x86_64-linux.oxidized-nixos-boot -L                       # a test of our own
nix build .#checks.x86_64-linux.oxidized-systemd-nixos-systemd-networkd -L   # one of nixpkgs' tests, our package
nix build .#oxidized-systemd.nixosTests.systemd-journal -L                   # another one, which is no check
nu safety/oxidized/systemd/nixos/run.nu                                      # all 87 of them, one after the other
nu safety/oxidized/systemd/nixos/run.nu --upstream systemd-journal           # with the systemd of nixpkgs
```

These are tests of our own in `nixos/`, for what upstream's suite does not reach. Each is a check of the flake, `oxidized-systemd-sleep` for
example, and takes the systemd as an argument: upstream's of nixpkgs passes all of them as well, which shows that they are right.

| Test | What is in it |
|-|-|
| `apparmor` | services with a profile, and a policy that PID 1 loads |
| `bpf` | units with random lists of ports, interfaces and file systems that change while they run, on a machine with ours, and then on one with upstream's: what their processes may do has to be the same |
| `pam` | services with `PAMName=`: limits, umask, keyring, login UID, environment, messages, audit, sessions of logind, and stacks that say no. With C's systemd in `package` its report should be the same |
| `sleep` | lid and power keys, inhibitors, hibernation into a partition and a file and back, suspend-then-hibernate with a battery |
| `graphics` | a graphics card, input and hidraw devices that logind hands from one session to the next, on seats with terminals and without |
| `radios` | wifi with networkd next to iwd and wpa_supplicant, rfkill, `systemd-battery-check`, the type of the chassis |
| `tokens` | a FIDO2 token (QEMU's CanoKey) with a PIN: cryptenroll, cryptsetup, homed and a login, and a token that is plugged in late |
| `pkcs11` | a token of SoftHSM with a PIN: cryptenroll, cryptsetup with and without its plugin, and homed, with the module in the process and behind `p11-kit remote`, and wrong PINs |
| `drivers` | credentials and a disk with a TPM behind a driver in C: `pcap` around another one, `tabrmd` with its service, and `libtpms`. `pkcs11-process` and `drivers-process` are this one and the one before with drivers in a process of their own |
| `terminal` | questions to somebody at a keyboard: cryptenroll and cryptsetup with the PIN of a TPM, firstboot, polkit, and the password agents on two consoles, with Plymouth and with `--wall` |
| `shutdown` | a disk that does not answer while the machine goes down, a swap in use, a hardware watchdog, a core dump of PID 1 |
| `disks` | the names of ATA, SCSI, SAS, NVMe, USB and SD disks, a disc that is taken out, raw flash, BitLocker, btrfs behind `/dev/root`, and what pcrlock says of a disk the firmware has measured |
| `network` | DNS over TLS with unbound and certificates that are good or bad, LLMNR over TCP, teql, NetLabel, SR-IOV with QEMU's igb |
| `machines` | `machinectl login` and `restart`, the names that systemd-ssh-proxy gives containers and virtual machines, one of them with files of the foreign UID range, `--host=`, `libsystemd.so.0` over ssh and into a container, systemd-stdio-bridge, credentials in SMBIOS data, socket-proxyd |
| `desktop` | two desktops with labwc on one graphics card, the programs that the autostart generator has units for, a virtual machine of vmspawn in a window. All programs take `libsystemd.so.0` and `libudev.so.1` from the package |
| `homes` | a home directory on a file server (Samba) |
| `directory` | users that only sssd's NSS module knows, from an LDAP server: services, tmpfiles, userdbctl, a login |
| `report` | services that systemd-report sends reports to, some of which refuse them or do not answer |
| `images` | trees that systemd-import and importd unpack and pack again, with owners, ACLs, capabilities, devices and sparse files, as root and for a user into the foreign UID range |

`machines` and `images` need nsresourced, which nixpkgs only builds with `vmlinux-btf`. On Linux 6.1, tried by hand with `images`, it
refuses to allocate a user namespace, with upstream's programs and with ours: `Operation not supported`.

`oxidized-nixos-boot` boots the configuration in `safety/oxidized/nixos` with systemd in the initrd, logs in, starts a container, switches to
another configuration and executes PID 1 again. `oxidized-nixos-rung1` keeps upstream's PID 1 and replaces five services.
`oxidized-nixos-rung2` starts ours from the boot menu, and changes from upstream's PID 1 to ours and back while a service runs on.

nixpkgs has 87 tests for its systemd package. All of them passed with ours on 2026-12-29, in about an hour, one after the other. They
are `nixosTests` of our package too. In those of the boot loader, `systemd-boot-*`, that one is ours too.

Two of them fail now and then, whichever systemd they get:

- `systemd-confinement`, with a `TypeError` in its `checkperms.py`. Its services try with files `can_i_write.PID` whether they may write into `/dev/shm`, `/dev/mqueue` and
  `/dev/hugepages`, which they share. If one goes away between looking at it and `open('ab')`, that makes a new file, where the test did not expect to succeed. 25 times all services at once,
  with nothing in the page cache as when a machine starts: 4 times with upstream's, 3 times with ours on the C library in Rust. With everything in the cache never in 60 with either. Two processes
  that call `checkperms.py` for one directory do it too, without any systemd.
- `systemd`, with "Detected first boot". It starts the machine again as soon as `first-boot-complete.target` is there, while systemd-machine-id-commit still waits for the disk. On one that writes
  150 kB in a second it fails with upstream's and with ours.

Checks of the flake are only those in `nixos/tests.txt`: 12 of the 87, `login`, `containers-imperative`, whose containers run
upstream's systemd under our nspawn, and `systemd-machinectl`, where vmspawn boots two NixOS systems and nspawn others. Each one more
costs everybody who checks the flake the evaluation of a whole NixOS. All 87 in one process take 15 GB, which is why `run.nu` starts a
process for each.
