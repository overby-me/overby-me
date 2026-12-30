# Test ledger

Every test of upstream that is skipped, incomplete, not ported or ignored, with the reason and what it would take. Then what
became of the unit tests of the old programs, which the rewrite of December 2026 replaced. [PORTING.md](../../PORTING.md) asks
for this file: a test that is changed, weakened, skipped or removed without an entry here is a mistake.

Upstream is systemd 262.2. Numbers without another source were counted in the tree on 2026-12-27, those about unit tests on 2026-12-29.

| | Number | Override |
|-|-|-|
| Integration tests that upstream registers | 106 | 1 fails as it is and has one word changed, [below](#tests-that-are-changed). No other is patched, replaced or shortened |
| of these, skip themselves | 1 | as with C, [below](#tests-that-skip) |
| of these, leave parts out | 8 | as with C, [below](#parts-that-skip-inside-passing-tests) |
| Unit test programs in upstream's sources (`test-*.c`) | 414 | 62 have no counterpart here, [below](#upstreams-unit-tests) |
| Our unit tests that are ignored by default | 405 | [below](#ignored-unit-tests) |
| Unit tests of the old programs that are gone | 9,712 | [below](#unit-tests-of-the-old-programs) |

## Upstream's integration tests

`upstream/` runs them as upstream ships them: the 1,282 files of upstream's `test/` that get installed are the same in the image, byte
for byte (compared on 2026-12-28). The guest's own exit status is the verdict, and a test that skips never counts as a pass:
[TESTING.md](TESTING.md#upstreams-integration-suite). 17 of the 105 tests that do not skip consist of subtests, 246 together,
which makes 334 units that boot on their own.

### Tests that are changed

| Test | What is changed | Why | What it would take |
|-|-|-|-|
| TEST-65-ANALYZE | one word, `true` to `false`, in the check whether libsystemd-shared declares that it loads `libmount.so.1` | "libmount is unconditionally pulled into libsystemd-shared, so its note must be present", says the script. Ours reads and watches the mounts itself and loads no libmount, so a note about it would be wrong, and packages would get a dependency that nothing uses | to use libmount again, or upstream's test asking for another library |

As upstream ships it the test **fails** with ours, at this line, since 2026-12-29. With the word changed it wants the contrary, that no such note is there, and all of the script
runs: `ours.check` in `upstream/default.nix` does that, `upstream.check` runs the script as it is. The numbers of the suite in README.md count it as failed.

### Tests that skip

| Test | Why | What it would take |
|-|-|-|
| TEST-94-COCO | wants a host with SEV-SNP or TDX | the hardware |

### Parts that skip inside passing tests

The table is in [TESTING.md](TESTING.md#upstreams-integration-suite), since it holds for upstream's programs too. The parts that say
something about this port, and are not covered by it: `locale-gen`. NetLabel is in `nixos/network.nix`. These ran by hand on 2026-12-29,
with the same result as C:

- Signed PCR policies: `TEST-70-TPM2.measure` alone, with a TPM that has SHA-1.
- `test_rps_cpu_multi`, on 4 CPUs.
- `irq-affinity` with a `vmxnet3` card that was brought up before, with 2 CPUs, and with 4 CPUs in two NUMA nodes.
- The token plugins of cryptsetup, with the two mistakes in the script corrected in a private copy.
- The SELinux options of nspawn.

### Passes that say little

- **TEST-02-UNITTESTS** takes a unit test that cannot be started, exit status 127, for one that skips itself, and passed once with 367 of
  them because their library was missing. The runner calls that a failure. In the run of 2026-12-28 376 were run and 6 skipped, as with C.
- **TEST-02-UNITTESTS** runs upstream's compiled unit tests. They test the C code that is linked into them. Ours is reached by the few
  that start programs: `test-execute` (systemd-executor), `test-udev.py` (if our `test-udev-rule-runner` is in the image), and shell
  scripts for systemd-analyze, sysusers and the fstab and network generators.
- **TEST-13-NSPAWN.nss-mymachines** tests nothing: the script looks for a module `mymachine`, without the "s", and ends with success if
  there is none. With the name corrected in a private copy it passes with C and with ours.
- **TEST-70-TPM2.cryptsetup** looks for the token plugins under a name with a stray `)` and leaves that part out.
- **TEST-74-AUX-UTILS.introspect-cli** compares nothing, it wants valid JSON. The contents were compared with C separately.

### Flaky with C as well

Repeat these before you look for a fault. Everything else that fails now and then is ours until C is seen to fail the same way.

| Test | Why | Seen |
|-|-|-|
| TEST-85-NETWORK-NetworkdRATests, `test_ndisc_route_limit`, only with C since 2026-12-29 | sends 528 router advertisements at once, the kernel drops what does not fit into the socket's buffer. Ours asks for a larger one | ten rounds on a busy machine: C failed 5, ours 3 and 4. With networkd stopped while they arrive C failed 6 of 6, ours as well before the change and 0 of 6 after it |
| TEST-58-REPART, `testcase_varlink_subscribe_devices` | udevd opens `/dev/loop0` while it is removed, and the kernel makes it anew | 5 s after `systemd-dissect --detach` the device was back in 6 of 2000 cases with C and 10 of 2000 with ours |
| TEST-07-PID1, `issue-43700`, only with C since 2026-12-28 | PID 1 holds mount jobs back for up to a second when the mount table changes often. If the next reload of the test comes before that is over, the job of the unit that has vanished meets the new unit and mounts without waiting for the device: "No such device" instead of "Host is down". Ours ends such a job at once, see [DEVIATIONS.md](DEVIATIONS.md#pid-1-and-systemd-executor) | with `SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_BURST=1` and intervals of 400 to 760 ms, so that the limit ends at the wrong moment, C failed 10 of 20, ours 5 of 20 before the change and 0 of 20 after it |
| TEST-03-JOBS, "Next restart interval calculated as" | journald is behind and the queue of its socket full: after 10 ms PID 1 logs to `/dev/kmsg` instead, without `UNIT=`, and `journalctl -u` finds nothing | once with ours, on a runner that held up journald. With journald stopped on purpose 5 of 5 times with C and with ours |

## Upstream's unit tests

352 of the 414 files have a counterpart: a Rust test module of the same name, or one that says which C file it is from. The
authors report all `TEST()` functions as ported for the DNS, DHCP, network, user record, netlink, hwdb and udev files that their entries
name. For the others nobody has compared vector by vector. Fewer functions often means that several were put into one, but where there
are far fewer something may be missing. Of `test-options.c` what follows `option_parsing_stops_at_second_nonoption` is not ported.

| File | `TEST()` functions | Tests here |
|-|-|-|
| `test-strv.c` | 55 | 21 |
| `test-string-util.c` | 58 | 35 |
| `test-pe-binary.c` | 20 | 5, `uki_hash()` is not among them |
| `test-hexdecoct.c` | 20 | 8 |
| `test-pidref.c` | 18 | 7 |
| `test-utf8.c` | 17 | 8 |
| `test-event.c` | 21 | 12, of our own |
| `test-ellipsize.c` | 7 | 1 |
| `test-oomd-util.c` | 9 | 5, the others create cgroups |

The 62 without a counterpart:

| Files | Why | What it would take |
|-|-|-|
| **35**, there is nothing to test: `alloc-util`, `bitfield`, `bus-queue-ref-cycle`, `bus-vtable`, `dlopen`, `dlopen-so`, `hash-funcs`, `hashmap`, `hashmap-plain`, `iovec-util`, `iovec-wrapper`, `label`, `logarithm`, `macro`, `math-util`, `memory-util`, `mempool`, `memstream-util`, `ordered-set`, `printf`, `prioq`, `raw-clone`, `sd-device-thread`, `set`, `set-disable-mempool`, `sizeof`, `static-destruct`, `strxcpyx`, `unaligned`; `fiber`, `fiber-io`, `fiber-ops`, `event-future`, `bus-fiber`, `main-func-fiber` | data structures, macros and memory management of C. Rust's standard library or `indexmap` stands in for them. The last six are about upstream's coroutines, which no program uses: [ARCHITECTURE.md](ARCHITECTURE.md#the-event-loop) | nothing |
| **1**, `sbat` (boot loader) | prints a section and checks nothing. Ours was compared with that of upstream's programs, byte by byte | nothing |
| **1**, `udev-device-thread` | upstream's own program runs with our library, see [below](#upstreams-tests-with-the-c-libraries) | nothing |
| **20**, programs to be run by hand, and benchmarks: `acd`, `bus-benchmark`, `chase-manual`, `compress-benchmark`, `coredump-stacktrace`, `dbus-name-holder`, `display-quota`, `dnssec-complex`, `execve`, `fdstore`, `hostname-pick-word`, `inhibit`, `ipcrm`, `ipv4ll-manual`, `netlink-manual`, `nft-set`, `ns`, `reread-partition-table-manual`, `resolved-dummy-server`, `session-properties` | they have no verdict of their own. The suite uses upstream's builds of those that it needs, against our daemons | nothing |
| **5**, not worth a port: `bus-chat`, `console-stdio`, `main-func`, `udev-builtin`, `utmp` | `bus-chat` runs as upstream compiled it with our library, see [below](#upstreams-tests-with-the-c-libraries). `console-stdio` wants a virtual console that nobody uses and skips itself in upstream's suite. `main-func` is about coroutines, `udev-builtin` about numbers that are stored in pointers. `utmp` only prints what is in `/run/utmp` | for `console-stdio` a free console in the VM of the unit tests |

Two of upstream's tests do not say what they mean, so ours differ from them. `test-sched-prio.c` looks at the unit before `sched_idle_bad.service`
instead of at that one, whose priority is kept. The part of `test-engine.c` about a table from atoms to dependencies is missing, as we have no
such table. `test-console-stdio.c` and `test-utmp.c` could not fail here.

Of `test-efi-string.c` the cases for `strcpy()`, `memcpy()` and its siblings and for the formats of `printf()` are missing, since
`core` stands in for them. `test-udev-spawn.c` is there without its runs that have no pidfds. Of `test-resolved-etc-hosts.c`
`parse_file()` is missing (it wants files as arguments), of `test-dnssec-crypto.c` the two functions that only make vectors, and of
`test-vmspawn-util.c` that for `escape_qemu_value()`, which upstream does not call any more. `test-qmp-client.c` waits for replies in
coroutines, ours runs the event loop until the callback was there.

### Upstream's tests with the C libraries

Compiled without a change and linked to our `libsystemd.so.0` and `libudev.so.1`. The helpers of the tests come from upstream's static
libraries. If the linker takes something of the interface from there as well, the test is about C and says nothing. Run on 2026-12-29 once with each
library, in a virtual machine except for `test-libudev-sym`, which only compares names.

| Test | With ours |
|-|-|
| `test-libudev-sym`, `test-udev-device-thread`, `test-sd-device-thread` | pass |
| `test-libudev` | passes up to `test_list()`, the last function. It is about functions that no library exports, and is in `crates/libudev/src/list.rs` |
| `test-journal-send` | passes, 3 of 3 functions. `close_journal_fd()`, which is not exported and only does something in valgrind, is an empty function |
| `test-journal-enum` | passes |
| `test-journal-interleaving` | 9 of 14 functions pass. Four look into C's `struct sd_journal`, one (`generic_array_bisect`) is only about private functions. Three private functions of `sd-journal.c` that the helpers call are written with public ones |
| `test-libsystemd-sym` | passes, 887 of 887 symbols |
| `test-bus-track`, `test-bus-queue-ref-cycle`, `test-bus-chat`, `test-bus-peersockaddr`, `test-bus-creds` | pass, with a `dbus-daemon` of their own, on the host. `test_ctrunc()` of `test-bus-chat` skips itself with a `dbus-daemon`. Fibers are private to upstream, so a stand-in starts threads, and the function that prints credentials does nothing |
| `test-bus-server` | 6 of 7 cases pass. The last one expects `EACCES`, which comes from upstream's fibers. With the stand-in it gets `EPERM`, also from upstream's library |
| `test-bus-objects` | passes after two changes: it reads the path from C's `struct sd_bus_message`, now with `sd_bus_message_get_path()` |
| `test-bus-watch-bind` | prints the same as with upstream's library, and hangs at the end with both, because of the stand-in for fibers |
| `test-bus-vtable` | stops with both libraries where it calls a private function for the introspection |
| `test-bus-introspect`, `test-bus-marshal`, `test-bus-match`, `test-bus-signature`, `test-bus-address`, `test-bus-fiber` | not possible: private functions, or C's structs. `c-tests/bus-*.c` has what the public functions show of it |
| `test-journal-init`, `test-sd-device`, `test-sd-device-monitor`, `test-device-util`, `test-journal`, `test-journal-match`, `test-journal-stream`, `test-journal-flush`, `test-journal-verify` | not possible: they look into C's structs or call private functions for them. All have a counterpart in the crates below |

`test-json`, `test-varlink-idl` and `test-varlink` do not test ours if they are linked like this. Upstream's own programs ran with our
functions in front of upstream's (`LD_PRELOAD`): 36 of 36, 15 of 15 and 22 of 22 functions pass. 9 of the 22 use fibers, which are
private to upstream, and ran with a stand-in that starts threads. `sd_json_build()` and the four other variadic functions of
`sd-json.h` were upstream's, since its programs pass commands that are not in the header. For these there is only `c-tests/sd-json.c`.

### Upstream's tests of ukify and kernel-install

`src/ukify/test/test_ukify.py` runs unchanged, but the module that it imports is one of ours, `crates/ukify/tests/upstream/ukify.py`, whose functions
run our program and give back or raise what it says. 64 of the 67 tests pass like that. `test_shell_join`, `test_round_up` and
`test_apply_config` are about what no command line shows, and skip themselves. Their vectors are in unit tests of the crate.

`src/kernel-install/test-kernel-install.sh` passes unchanged with our kernel-install, plugins and ukify. It calls a second script,
`test-ukify-install.py`, which loads the plugin 60-ukify.install as a module of Python, so it is given `true` instead. The four cases of that one
are a unit test in `crates/ukify/src/kernel_install.rs`.

### Tests of the C libraries

Where a crate stands in for a C library it also has to pass what the library's own tests say, as far as they are about functions that systemd calls. "Run"
means that their programs run unchanged with a library around ours, which only exists for that: an example of the crate that is never installed. "Data" are
files of theirs that a test of ours reads. "Written anew" is a test of ours for each of theirs, with its name. The C library runs the same way first, so
that we know that we understand its tests. Each of our tests ends with an error if one of these numbers changes.

The library that can take the place of the C library itself has a table of its own, in [its README](../../libc/README.md#tests): the tests of Rust for its standard library, of musl, and
three more.

| Library | How | Cases | Apply | Pass | The others |
|-|-|-|-|-|-|
| libseccomp 2.6.2, system calls in a simulator | run | 7,838 | 7,359 | 7,359 | 288 filters for processors with the other byte order, of which systemd makes none, 120 for m68k and sh, which it does not know, 71 for functions that it does not call: merging, transactions, compiling in advance, a rule for system call -1 |
| libseccomp 2.6.2, filters in the kernel | run | 11 | 8 | 8 | 2 for filters for all threads, 1 for the notifications of a supervisor |
| libseccomp 2.6.2, functions | run | 10 | 1 | 1 | versions, levels of the interface, reading attributes, filters as text, all of which systemd does not use |
| kmod 31 | data | 93 | 26 | 26 | 31 for data structures of C, 18 for `depmod` and `modinfo`, 7 for options of `modprobe` that systemd does not use, such as `--force`, 6 for its other programs and for functions that systemd does not call, 5 for the testsuite itself |
| curl 8.23.0, `tests/data` | run, with a small program in the place of `curl` | 2,138 | 372 | 370 | 625 for other protocols, 605 for options of the program that ask for what systemd does not do with the library, such as `PUT`, forms, cookies, ranges and logins other than Basic, 360 for features that ours does not have either, for example NTLM, HSTS and compressed answers, among them 122 for a curl compiled for debugging, 163 programs in C, unit tests and checks of curl's sources, 13 that curl does not run itself here. The 2 that apply and do not pass (728 and 2119) end with the right status, but the text of the error is that of the status |
| curl 8.23.0, `tests/unit` and `tests/libtest` | data of 9 test programs | 884 | 724 | 724 | flags of `curl_url()` that no transfer has, URLs of other protocols, paths without `/`, a speed that changes. Of the other 74 programs in `tests/unit` most are about data structures of C, cookies, passwords, DoH and HSTS |
| Linux-PAM 1.7.3, with its own modules | run | 82 | 67 | 67 | 4 that depend on `pam_authenticate()` throughout and 2 for it and `pam_chauthtok()`, which no program of systemd calls and ours does not have, 3 that look into libpam, 2 for pam_loginuid and pam_keyinit, whose sources are under the GPL and that we leave alone, 3 for modules that want libselinux, 1 without a module. 13 of those that pass compare what the six functions of a stack return: the calls of the two are left out there, with C's library too |
| Linux-PAM 1.7.3, our modules, and the two tests that write into its handle | written anew | 7 | 7 | 7 | of our modules, pam_limits, pam_umask and pam_unix have no test |
| libselinux 3.11 | written anew | 2 | 2 | 2 | its release has no tests, only two fuzzers, which are `fuzz_selabel_file_text` and `fuzz_selabel_file_compiled` with us |
| libsepol 3.11 | data | 19 | 1 | 1 | 18 for the compiler of policies. `test-downgrade.c` writes a policy for versions 15 to 34 of the format. Ours only knows 33 and 34, since all kernels that systemd supports know 33. The result is compared with that of libsepol |
| x509-limbo 2f39cd26, with the 9,572 cases of BetterTLS | data | 9,810 | 9,783 | 9,660. With `CRYPTO=rust` 9,742, and 9,665 by curl's rules | 22 for lists of revoked certificates, 5 for a limit of the length of a chain. 10 are for servers, 9,773 for clients. **By default** libcrypto judges, here 4.1.1, and 9,698 pass if a program in C asks it. Ours has 38 less since the common name of a server counts if there is no other, as for curl. All other verdicts are the same, with the same error. With 3.5.9 9,570 pass, 9,538 in C. **With `CRYPTO=rust`** there are two clients: that of resolved, and one like curl. 41 do not pass with the first. It accepts 34 of them: 20 only break rules for the web, 12 are certificates that nobody should make, 2 have names that are common. It refuses 7: 3 with keys of ML-DSA, 2 servers with the key of an authority, 2 trusted certificates that have not signed themselves. With the second 74 more are accepted for the common name, 5 since every trusted certificate ends a chain, and the last 2 pass. GnuTLS passes 9 of the 10. `src/tests/limbo.rs` has the names |
| BoringSSL 0.20261105.0, `ssl/test/runner` | run, with a small program in the place of `bssl_shim` | 8,108 | 1,430 | 1,399 | 2,759 for DTLS and QUIC, which are not even started, 3,324 that call something that our programs do not use, such as other credentials, renegotiation and ECH, 475 for TLS 1.0 and 1.1, 120 for old ciphers, for what BoringSSL has as a default, or for extensions that rustls does not read. Of the 31 that do not pass 23 end with another alert, and in 8 rustls goes on where BoringSSL ends: `tests/boringssl.rs` has each with its reason |
| tlsfuzzer 51aad6e9, against the HTTP server of the journal's programs | run | 168 scripts | 71 | 28 | 74 begin with a cipher of TLS 1.2 that ours does not have, 9 with such a group or key, 10 are for heartbeats, early data, shared keys, compressed certificates and the like, 2 want P-256 where rustls prefers P-384, 1 is for a server without TLS 1.3, 1 for requests that are no HTTP. The 71 have about 4,300 conversations, in some scripts a choice of all that there are. In the other 43 some 540 conversations do not end as the script expects, which the test knows by their message: mostly another alert, or a group or cipher that is not there. With `openssl s_server` 4.1.1 35 of the 71 scripts say that all is as expected |
| OpenSSL 4.1.1, `25-test_verify.t` | data | 205 | 170 | 170. With `CRYPTO=rust` 27 of 28 | 35 with other options, such as policies and lists of revoked certificates, for a purpose that no program of systemd asks for, or with certificates that the recipe makes itself. With 3.5.9 164 pass, and `openssl verify` of that version fails in the same 6. Our own code only knows the purpose of a server, and not OpenSSL's notes in a certificate of whom to trust for what: 28 cases. 92 more are judged as if they were for a server, by OpenSSL as well, and 2 of them differ. All three have a reason in `src/tests/recipes.rs` of sd-tls |
| OpenSSL 4.1.1, `30-test_evp_data` | data | 14,267 | 1,015 | 1,004 | what systemd does not use or tokens do: 1,759 for ML-DSA, SLH-DSA and LMS, 1,458 for ML-KEM, 3,673 and 83 for other ciphers and digests, 1,765 for other ways to derive a key, 1,703 for other kinds of keys, 961 for random numbers, 1,850 others. With `CRYPTO=rust` 10 signatures with P-192 are not made, and one key is refused that OpenSSL reads but does not use. OpenSSL itself passes all 1,015 |
| OpenSSL 4.1.1, `25-test_pkcs8.t` and `test/pkcs7_test.c` | written anew and data | 28 | 7 | 7 | how long the salt is in files that its program writes, DES and SM4, and functions for messages that are encrypted or come in pieces. The 375 files in `test/certs` are among `$CERTIFICATES`: OpenSSL and the crates read each one, whole and damaged |
| libfido2 1.17.0, `regress` | written anew | 73 | 11 | 11 | 42 make or read a proof that a token has made a credential or has it, which systemd never looks at, 14 are for keys of other kinds and compression, 6 for setting a PIN, resetting a token and waiting less than we do. With the data in its files the same test has libfido2 answer the same questions, but for the 6 cases with keys |
| libfido2 1.17.0, `fuzz/wiredata_*.h` | data | 20 | 20 | 20 | its release has these recorded answers of tokens, but not the corpora of the fuzzers. Each one is the answer to 6 questions, as it is and damaged, and ours comes to the same as libfido2 |
| Project Wycheproof, as in BoringSSL 0.20261105.0 | data | 144,395 | 32,469 | 32,463 | 66,895 for other ciphers, 21,869 for other curves, 23,162 for other algorithms and formats, among them ML-DSA and JSON. The 6 are keys whose two primes differ a lot in size, which `CRYPTO=rust` refuses. OpenSSL 4.1.1 accepts 20 keys that it should not: their curve is given by numbers |
| acl 2.4.0, `test/*.run` and `test/root/*.run` | run, by `getfacl` and `setfacl` with ours | 414 | 414 | 414 | 14 scripts, 133 of whose commands run one of the two. Ours reads and writes the attributes, makes a list of a mode, calculates masks, and writes short texts. What else the tools call comes from libacl, such as `acl_check()` and `acl_equiv_mode()`, since no program of systemd asks whether a list is the same as a mode. `test/nfs` wants a server for NFS |
| libapparmor 5.0.2 | not run | 6 | 0 | 0 | none of the 6 programs asks a library for one of the 8 functions that we have, as their tables of symbols show. 4 are for messages in the log. `tst_features` and `tst_kernel` have files of the library itself compiled in, with 4 of the 8 functions among all others, so ours cannot take their place. The license does not let us read them. The tests of the whole system in AppArmor's `tests/regression` were not run either |
| p11-kit 0.26.5, the 22 programs in `p11-kit/` | run | 682 | 121 | 121 | [below](#tests-of-p11-kit) |
| tpm2-tss 4.2.2, ESYS on a TPM in software | run | 103 | 26 | 26 | 70 that also call a function that systemd does not, such as `Esys_Sign()`, 2 for XOR instead of AES for the parameters, 2 for a session in `Esys_GetCapability()`, 1 each for `TPM2_CAP_ACT`, attached components, and `NULL` instead of a structure |
| tpm2-tss 4.2.2, ESYS with a TPM that is lost, busy, or says no | run | 351 | 108 | 108 | 240 for functions that systemd does not call, 3 for the creation data of a primary key |
| tpm2-tss 4.2.2, the other tests of ESYS | not run | 251 | 0 | 0 | 118 for `NULL` as the context, 118 for calling only the second half of a function, 15 for its own cryptography, functions for poll(), attached components and one vendor |
| tpm2-tss 4.2.2, structures and texts of return codes | run | 154 | 135 | 135 | 16 for functions to add texts, or to take a code apart, 3 for writing capabilities, which only a TPM does, those of one vendor, and an empty structure |
| tpm2-tss 4.2.2, transports to a device and to swtpm | written anew | 43 | 21 | 21 | its own replace `read()`, `write()` and `poll()` while they are linked, and set private variables. 22 are for `NULL`, the size of C's structures, `/dev/tpm0` of the machine, and functions that systemd does not call |
| tpm2-tss 4.2.2, other transports, and what loads them | not run | 158 | 0 | 0 | they stay drivers in C, and `tpm2_util` loads them in another way. FAPI and SAPI, which systemd does not use, are not counted |
| libbpf 1.8.0, `ringbuf`, `ringbuf_multi` and `cgroup_link` of the selftests in Linux 7.4 | run | 7 | 6 | 6 | `ringbuf_overwrite_mode` does not read from the ring buffer. The other selftests are not counted: they are for the kernel, or for loading programs that clang has compiled, relocations, and skeletons. `crates/sd-bpf` puts the instructions together, and has no such file |
| util-linux 2.42.4, `blkid`, `partx` and `wipefs` | run | 187 | 169 | 169 | 11 for a cache of all devices, which systemd does not use, 4 for ioctls about partitions that never look at a disk, 2 for RAID that fail with its own library as well, which the tests know, 1 for a list of all names |
| util-linux 2.42.4, `fdisk`, `sfdisk` and `libfdisk` | run | 158 | 58 | 58 | [below](#tests-of-util-linux). There are no tests of `cfdisk` |
| util-linux 2.42.4, `libmount` | data | 117 | 12 | 12 | 42 for changing strings with options, 25 for mounting, 15 for finding and copying entries of a table, 4 for the difference of two tables, 1 for changing fstab, 18 for its private functions. Of `optstr-flags` only the line about the flags of the kernel. The same with Python is not counted |
| util-linux 2.42.4, findings of its fuzzers for libblkid and libmount | data | 9 | 9 | 9 | |
| libarchive 3.8.10, `libarchive/test` | run, with ours beside the library | 936 | 176 | 176 | ours does the same as the library in the same process, and every result, text, entry and byte is compared: about 20,000 archives are read, 14,000 are refused by both, 1,800 are written. 483 are for other formats, 77 for options, passwords and character sets that one can choose, 62 for compression, 51 call in other ways, for example with callbacks, 47 are for functions that systemd does not use, 40 for files on a disk. Two apply because the machine has `lz4`. Of all 936 the library passes 831, the others say that something is missing, such as Windows. Archives whose entries have names of owners or the like are not compared, since ours does not write these |
| libxkbcommon 1.13.2 | run, with answers of ours | 26 | 14 | 14 | 8 for keysyms, Compose and parts that ours does not have, 4 for X11, the registry and symbols of the library, which were not built. Its scripts for `xkbcli` are not counted. Ours says whether a keymap comes out of 282 texts and names, which components belong to 217, and lists directories 9 times. 1,350 more are in a format that systemd does not use: there both are asked what the second format makes of them. The keymap itself always is the library's, since ours has none |
| libpwquality 1.4.5 | not run | 0 | 0 | 0 | its release has no tests |
| cracklib 2.10.4, `make check` | run, with answers of ours | 2 | 2 | 2 | both scripts, the first one with all 54,763 words instead of one. Ours also says the same as the library about its 10 bad passwords, and finds all words in its dictionaries. Nobody reads the sources |
| libxcrypt 4.5.2 | run | 57 | 33 | 33 | 13 for methods that ours does not have, 5 for `crypt_checksalt()`, random bytes, and with a method of the library in them, 3 that call nothing of it, 3 for its symbols. Of the 33 three apply in part: digests of 512 bits, more than one round of PBKDF2, and a ROM for yescrypt are missing. yescrypt is compared for 29 results and 20 hashes |
| libidn2 2.3.8 | run, with answers of ours | 11 | 8 | 7 | 2 for Punycode with functions that its manual does not have, 1 for its version. Ours gives 4,461,179 answers, among them those for the 12,132 tests in its `IdnaTest.txt` of 2017. `test-lookup` says that one of its 754 names is wrong: UTS #46 of Unicode 17 ignores U+206A, and the tables of libidn2 are older. Nobody reads the sources |
| elfutils 0.195 | data | 360 files | 345 | 343 | 15 are core files of other processors. `parse_elf()` says the same about all others with libdw and with ours, but for 2: the memory of a kernel, and a core file without a list of files, as Linux made them before 3.7. How many tests there are nobody knows, since nobody reads the sources. Two files of 4 GB are left out |
| util-linux 2.42.4, `libsmartcols` | not run | 90 | 0 | 0 | nothing of ours stands in for it: systemd has its own tables, `format-table.c` |
| broken file systems from the tests of e2fsprogs 1.47.4, btrfs-progs 7.3 and exfatprogs 1.4.4 | data | 425 | 425 | 425 | they are for programs that repair them. Here libblkid and ours have to say the same about each, to up to 23 questions, and something is found on 337. What crashes or never ends fails |
| pcre2 10.49, `testdata/testinput*`: 1, 2, 4, 5, 9, 10, 15, 21, 22, 26 and 27 | data | 11,124 | 8,702 | 8,701 | they set options of the library that no pattern can set (extended classes 543, partial matches 586, callouts, anchors), or are about its functions to replace text (667) and to copy groups. The one that fails wants an error for less memory than ours needs |
| pcre2 10.49, the same for its other matcher, `pcre2_dfa_match()`: 6 and 7 | data | 3,500 | 3,079 | 3,076 | the same reasons, and 10 patterns that this matcher refuses. It tells all matches at a place, so ours has to be one of them. The three that fail do so with `pcre2_match()` as well |
| pcre2 10.49, the others: 3, 8, 11 to 14, 16 to 20, 23 to 25, 28 and 29 | not run | | 0 | 0 | about a locale, the size of compiled patterns, 16 and 32 bits, JIT, the POSIX functions, compiled patterns in files, a build without `\C`, conversion of globs, EBCDIC |
| libarchive 3.8.10, `test_write_format_{7zip,iso9660}*.c`, 35 of the 936 | run, with ours in place of the library | 35 | 16 | 16 | they want another compression than LZMA (12), options for ISO 9660 such as a boot image (5), a birth time and the number of links, neither of which systemd says (1), or a private function (1) |
| xz 5.8.4, `tests/files` | data | 97 | 79 | 79 | 18 files of lzip, which systemd does not read. The programs in `tests` are about functions that it does not call, or compress with other settings |
| zstd 1.6.0, `tests/golden-*` | data | 12 | 11 | 11 | 1 for a dictionary |
| lz4 1.10.0, `tests/goldenSamples` | data | 1 | 1 | 1 | |
| bzip2 1.0.8, `make test` | data | 6 | 6 | 6 | |
| zlib 1.4, streams in `test/infcover.c` | data | 47 | 43 | 43 | 4 for sizes of the window that systemd does not ask for. The rest of the program needs the inner state of the library. gzip and bzip2 are crates of others with us, the other three are our own |
| cryptsetup 2.8.8, `api-test` | run | 21 | 2 | 2 | 11 make volumes with LUKS1, which systemd only opens, and 3 a device for dm-integrity. The others are about a plain volume that is smaller than its disk, messages in a function of the caller, verity with other parameters than those of systemd-repart, the speed of ciphers, and wiping with random data |
| cryptsetup 2.8.8, `api-test-2` | run | 26 | 13 | 13 | 5 make volumes with LUKS1 or convert them. The others are about other ways to use a volume key (3), a key that is not for the volume by a token, a slot for a token, giving up a link to a keyring, other flags for an active volume, and reencryption |
| cryptsetup 2.8.8, 12 scripts about LUKS and plain volumes | run | 3,922 programs | 3,209 | 3,209 | make or change LUKS1, print what is known of it, or want one of the functions above |
| cryptsetup 2.8.8, 3 scripts about reencryption | run | 3,703 programs | 2,535 | 2,535 | reencrypt, or repair that. Ours open what is there before, in the middle and afterwards, and encrypt if there has to be room for a header in front |
| cryptsetup 2.8.8, `bitlk-compat-test` and `tcrypt-compat-test` | run | 445 programs | 383 | 383 | print what is known of a header |
| cryptsetup 2.8.8, `verity-compat-test` | run | 1,144 programs | 433 | 433 | make hashes with other parameters than systemd-repart, compare them without the kernel, or print |
| cryptsetup 2.8.8, `integrity-compat-test` | run | 547 programs | 244 | 244 | format, print, give another size, or have keys for the journal |
| cryptsetup 2.8.8, the other 14 of its 35 tests | not run, or without ours | 14 | 0 | 0 | 3 are about options, a function that is not in the library, and the kernel. 11 are for OPAL, loop-AES, FileVault, trusted keys, SSH, functions that nobody but the library can call (3), the names of its symbols, the modules of the kernel, and a script that fetches and compiles systemd |

libarchive's programs get the functions that write from `examples/libarchive_interface.rs`, a small library over ours that is never installed,
and those that read from libarchive.

### Tests of cryptsetup

`crates/sd-luks/examples/libcryptsetup` has the functions of its library. Its scripts are counted in the programs that they start: `cryptsetup`, `veritysetup` and
`integritysetup`. One that wants a function that is not there starts again with libcryptsetup, and is among "the others". A script counts as passed if it ends well,
since the first mistake ends it, and only if it leaves out no more than it does with libcryptsetup. Where it breaks off a
reencryption depends on chance, so its number of programs differs by a few. [TESTING.md](TESTING.md#luks) has the command.

What these tests have found in ours, each with a unit test or a comparison now:

- sd-luks took a volume key for right that had lost zeros at its end.
- It left keys in the keyring after a volume was suspended or closed, and a volume without a cipher could not be resumed.
- A suspended volume could get another size, and any volume one that its disk cannot have.
- A volume that was encrypted in part could not be closed by `systemd-cryptsetup detach`, and not be opened if it had `cipher_null` before.
- A volume that is being reencrypted could be opened with a passphrase, but not with a token.
- A volume on somebody else's dm-integrity was not found by its name.
- sd-crypt told the kernel a wrong size for the error correction of dm-verity if data, hashes and parity are in one file.
- A device for dm-integrity that was opened with `--allow-discards-keyed` could not be opened with `discard` afterwards.

### Tests of p11-kit

| Program | Cases | Apply | With |
|-|-|-|-|
| `test-uri` | 55 | 48 | our functions for URIs |
| `test-modules` | 12 | 6 | our configuration and modules |
| `test-transport`, `test-transport3` | 107 | 35 | p11-kit's client and `systemd-driver-host`. 27 of them also with our client, and `p11-kit remote` or `systemd-driver-host` |
| `test-rpc`, `test-rpc-message` | 149 | 32 | our server gets the messages of p11-kit's client. 41 more never call a server |
| the other 16 | 359 | 0 | |

Of the last two rows with numbers, 148 cases do not apply: 108 are about functions of PKCS#11 that no part of systemd calls, such as signing and
`C_Logout()`, 18 about mechanisms that only the mock module has, 12 about version 3, and 10 about something else. The others are about matching of
URIs with modules and objects, trusted modules, asking for options and flags, `NULL` in the arguments, several users of a module, threads and forks.
The 16 programs are about a proxy, logs, filters, a server on a socket, PINs, iterators, or private functions of C. Eight of the 682 fail by
themselves with p11-kit's library as well: two want what an earlier case leaves behind, and six look for a message in a variable of which there are
two when the library is not part of the program.

`crates/sd-pkcs11/src/tests` also has those cases that call private functions, written anew in Rust: 50 of the 55 in `test-uri.c`, 14 of 16 in
`test-conf.c`, 3 of 3 in `test-argv.c`, 3 of 6 in `test-url.c`, 3 of 6 in `test-lexer.c`, 7 of 12 in `test-modules.c`, 2 of 5 in `test-managed.c`, 4
of 7 in `test-init.c`. The others are about functions that are not there: matching of URIs with modules and objects, trusted modules, asking for
options and flags, several users of a module, threads, forks, certificates in files.

### Tests of tpm2-tss

The handles of ESYS are numbers in C, and values in ours, so the library in between keeps them, with their reference counts. It also keeps a session
that is saved to a context and loaded again: systemd only does that with keys. libtss2-mu converts between C's structures and ours for the tests of
ESYS, and reads and writes the structures of C once more in those of the structures. With the library of the TSS, 97 of the 103 programs for a TPM pass,
and 6 skip themselves, as libtpms and swtpm do not have what they are about.

### Tests of util-linux

Its scripts and programs run unchanged, but with other libraries beside the programs. `libblkid.so.1` is an example of sd-blkid. `libfdisk.so.1` is that
of util-linux with another driver for GUID partition tables, `unit-tests/libfdisk.c`: programs like `sfdisk` need a hundred functions for questions,
scripts and output that have no counterpart here. What `gpt.c` does is done in memory first, for its messages, and to choose what the user leaves
open, which systemd-repart never does. But what the programs see, whether something is an error, and what is written comes from sd-fdisk. Some of the
tests compare the bytes on the disk.

Each script runs a third time without ours: then a program ends as soon as it needs it. Only cases that fail this way count. Of the 158 about
partition tables 93 are about those of DOS, BSD and Sun, of which systemd-repart only knows that they are there, 5 are scripts that `sfdisk` refuses
before there is a table, 1 sorts partitions, and 1 compares nothing. The five that are named after alignment are about DOS, so ours has no part in them.
Those of `sfdisk` for GPT use a disk with physical sectors of 4096 bytes.

What they found: attributes were refused if they had `RequiredPartition` without its second `i`, as `sfdisk` wrote it until 2.28 and still reads it, or numbers
in hexadecimal. A number with a zero in front was taken for a decimal one. systemd-repart writes neither.

### Answers of a TPM that somebody changes

`crates/sd-tpm2/tests/forged_answers.rs` sits between a TPM in software and `systemd-creds` or `systemd-cryptenroll`, upstream's with tpm2-tss 4.2.2 and
ours, and changes one answer. It does so for each answer and each of 56 changes while they encrypt a credential, with and without a storage root key in the
TPM, decrypt it, do both with a signed policy, give a disk a key with a PIN, and unlock it. Undisturbed they send the same commands, with the same
sessions, and neither sends or gets the secret, the PIN, or what is made of it in the clear. On 2026-12-30:

| What changes | Times | Both refuse | Both go on, with the right result | Both go on, with another | Only ours refuses | Upstream's crashes |
|-|-|-|-|-|-|-|
| the HMAC of a session: a bit, zeros, shorter, none | 64 | 64 | 0 | 0 | 0 | 0 |
| an HMAC where the TPM sent none | 6 | 0 | 6 | 0 | 0 | 0 |
| its nonce: a bit, none, longer, an earlier one | 59 | 59 | 0 | 0 | 0 | 0 |
| its attributes | 62 | 44 | 18 | 0 | 0 | 0 |
| an encrypted parameter | 24 | 24 | 0 | 0 | 0 | 0 |
| a parameter that is not encrypted | 326 | 111 | 188 | 11 | 2 | 14 |
| the public part of a key and its name, those of another one | 9 | 5 | 4 | 0 | 0 | 0 |
| the handle | 36 | 36 | 0 | 0 | 0 | 0 |
| the response code and the tag | 1,050 | 796 | 254 | 0 | 0 | 0 |
| the size, of all and of the parameters | 913 | 703 | 210 | 0 | 0 | 0 |
| all of it, for an earlier answer | 205 | 147 | 27 | 0 | 29 | 2 |
| no sessions where some were asked for | 54 | 54 | 0 | 0 | 0 | 0 |
| sessions that nobody asked for | 132 | 0 | 22 | 0 | 110 | 0 |
| a bit somewhere | 420 | 241 | 162 | 12 | 1 | 4 |
| together | 3,360 | 2,284 | 891 | 23 | 142 | 20 |

What both take is not protected in either: capabilities, sessions that are only a password, and whether a key was removed. The values of PCRs are not
signed when something is sealed: then it can never be read again. Upstream's program ends with an assertion if a list of capabilities says that there is
more and there is not, or if the values of PCRs are of other PCRs. Ours alone refuses sessions that nobody asked for, a public area that does not belong
to its name, and the values of other PCRs than those that it asked for, where upstream's asks again.

What was wrong in ours: after an answer that no TPM would give the TSS sends nothing more, but ours did, and went on where a failure does not count, as
in `TPM2_FlushContext()`. It did not notice that a persistent key is another one than the key that it had just made persistent. And it did not look at
the tag of an answer without sessions.

### BPF programs, compared with upstream's

`crates/bpf-oracle` takes upstream's compiled programs out of the files of its package, and libbpf loads them. Then both decide about the same random
cases, on the same kernel, 7.4: each has a cgroup or a user namespace of its own, or they take turns where a program concerns the whole system. All
answers of the kernel were the same, on 2026-12-30:

| Settings | What is tried | Tries |
|-|-|-|
| `SocketBindAllow=`, `SocketBindDeny=` | sockets for TCP, UDP, MPTCP and IP, IPv4, IPv6 and one inside of the other, bound to ports at the ends of ranges. Up to 128 rules, or none | 384,000 sockets, 52,769 denied |
| `RestrictNetworkInterfaces=` | what the program says about a packet of each of 65 interfaces, and packets over four of them and back. Full maps | 390,000 answers and 24,000 packets |
| `RestrictFileSystems=` | 61 files on 15 and more kinds of file systems, pipes and namespaces among them. All names there are, and names of nothing | 2,440,000 opened, 1,119,512 denied |
| `RestrictFileSystemAccess=` | execve(), scripts, interpreters, mmap(), mprotect(), shared memory, on tmpfs, btrfs and two overlayfs, where the devices are signed, not signed or the initramfs. ptrace() and the files of PID 1, and the maps, programs and links of the policy by their IDs | 684,560 with 400 policies, 245,208 denied |
| user namespaces of nsresourced | 60 operations in each of 3,000 pairs, whose users are of people, services and containers, in up to 40 pieces: on file systems with and without an ID mapping, overlayfs, cgroups, subvolumes, sockets, `setgroups()`, and in one more namespace. Whether nsresourced is told that one is gone | 180,000 |
| what networkd says about sysctls | writes by itself and by others, of values that are too long, or the same but for white space | 200,000, 118,829 reported |
| `BindNetworkInterface=` | to which interface a new socket belongs | 10 |

The lists change while sockets and connections are open. In `nixos/bpf.nix` they are those of units, and change with `systemctl set-property`, in a slice
around the unit too, and after `daemon-reload` and `daemon-reexec`: 12 units, 50 settings, and 2,024 answers
about ports, interfaces and files, 431 of them no.

Not compared: what PID 1 itself may do under `RestrictFileSystemAccess=`, since the policy was in effect without it, and how the programs learn that a
device is signed. TEST-90-RESTRICT-FSACCESS has signed devices, and wants the same of both.

### Ignored unit tests

They are `#[ignore]`d since they need something that a plain `cargo test` must not or cannot use. The check `oxidized-systemd-unit-tests`
has all of it and runs them, see [TESTING.md](TESTING.md#unit-tests).

| Number | Where | Needs |
|-|-|-|
| 92 | 38 crates, all named `fuzz_*`: [random input](TESTING.md#random-input) | time, and `$FUZZ_CORPUS` for 50 of them |
| 8 | boot: random input against upstream's boot loader | `$BOOT_LOADER` |
| 36 | sd-compress, sd-basic and core: comparisons with the C libraries that they replace, and [their own tests](#tests-of-the-c-libraries) | `$COMPRESSION_LIBRARIES`, `$COMPRESSION_TESTS`, `$LIBMOUNT`, `$LIBACL_TESTS` with `$NSS_WRAPPER` and `$LIBSYSTEMD_SHARED`, `$LIBPCRE2`, `$PCRE2_TESTS`, `$UNICODE_DATA`, `$LIBSELINUX`, `$LIBSEPOL`, `$LIBAPPARMOR`, `$LIBSECCOMP_TESTS`, `$KMOD_TESTSUITE`, and root in a VM for one |
| 14 | sd-http, sd-tls and journal-remote: compared with libcurl, [curl's own tests, x509-limbo, those of BoringSSL and OpenSSL, and tlsfuzzer](#tests-of-the-c-libraries) | `$LIBCURL`, and some minutes for one, `$CURL_TESTS`, and perl, stunnel, nghttpx and openssl for one, `$LIMBO`, `$LIBCRYPTO` and `$LIBGNUTLS`, `$BORINGSSL_TESTS`, `$OPENSSL_TESTS`, `$TLSFUZZER` |
| 4 | sd-pam: compared with libpam, with upstream's pam_systemd.so, and [Linux-PAM's own tests](#tests-of-the-c-libraries) | `$LIBPAM`, `$PAM_SYSTEMD`, `$LINUX_PAM_TESTS` |
| 25 | sd-shared and resolved: OpenSSL and the crates of `CRYPTO=rust` compared, with random input, [the vectors of OpenSSL and Wycheproof](#tests-of-the-c-libraries) and certificates of others | libcrypto, libssl, `openssl`, `$OPENSSL_TESTS`, `$WYCHEPROOF`, `$CERTIFICATES` |
| 7 | sd-fido2: comparisons with libfido2, and [its own tests](#tests-of-the-c-libraries) | libfido2, `$LIBFIDO2_TESTS` for two, one of them root in a VM and `/dev/virtual_nci`, and one pcscd with the virtual reader of vsmartcard |
| 8 | ukify: comparisons with upstream's program, and [upstream's own tests](#upstreams-tests-of-ukify-and-kernel-install) | `$UKIFY_REFERENCE`, `$UKIFY_TESTS` |
| 5 | kernel-install, its plugins, and systemd-update-helper: comparisons with upstream's scripts, and upstream's test | `$KERNEL_INSTALL_PLUGINS_REFERENCE`, `$KERNEL_INSTALL_TEST`, `$UPDATE_HELPER_REFERENCE` |
| 1 | sd-bpf, sizes of what is in a map | root in a VM |
| 11 | sd-pkcs11, sd-tpm2 and sd-bpf: [the tests of the C libraries](#tests-of-the-c-libraries) | `$P11KIT_TESTS`, `$SYSTEMD_DRIVER_HOST_PATH`, `$TPM2TSS_TESTS`, `$LIBBPF_TESTS`, and root in a VM for the last ones |
| 5 | sd-pkcs11: comparisons with libp11-kit, and with p11-kit and SoftHSM | `$P11KIT_LIBRARY`, `$P11KIT_PROGRAM`, `$SOFTHSM_MODULE`, `$SOFTHSM_TOKENS`, `$SYSTEMD_DRIVER_HOST_PATH` |
| 3 | sd-cryptsetup: modules for PKCS#11 that break the rules, and a token with a PIN pad | the module in the examples of sd-pkcs11, which `cargo test --workspace` builds |
| 24 | sd-tpm2 | a software TPM |
| 13 | sd-dissect | root in a VM, mountfsd and nsresourced |
| 9 | core, BPF programs | root in a VM |
| 7 | core, nsresourced and networkd: [BPF programs compared with upstream's](#bpf-programs-compared-with-upstreams) | root in a VM, `/var/tmp` on Btrfs, `$PRISTINE`, `$LIBBPF` |
| 7 | sd-tpm2: [answers of a TPM that somebody changes](#answers-of-a-tpm-that-somebody-changes) | `$SWTPM`, `$PRISTINE`, openssl and cryptsetup, and our programs |
| 7 | nsresourced (`test-userns-restrict.c`, which no upstream suite runs either) | root in a VM, `/var/tmp` on Btrfs |
| 7 | networkd: traffic control, bridges, a route | root in a VM |
| 4 | networkd | `$NETDEV_DIR`, `$NETWORK_GPERF_DIR` |
| 7 | sd-varlink | upstream's `test-varlink-idl` and `varlinkctl` |
| 2 | core, D-Bus | `$DUMP_BUS_INTERFACES`, dbus-daemon |
| 11 | sd-idn, one of them [libidn2's own tests](#tests-of-the-c-libraries) | `$LIBIDN2`, `$LIBIDN2_TESTS`, or the data of Unicode in `$UNICODE_DATA`, `$UNICODE_IDNA` and `$IDNA_TEST` |
| 10 | sd-archive: comparisons with libarchive, [its own tests](#tests-of-the-c-libraries), and what others make of our archives | `$LIBARCHIVE`, `$LIBARCHIVE_PROGRAMS`, `$LIBARCHIVE_WRITER_TESTS`, `$ARCHIVE_READERS`, and one of them root |
| 6 | sd-crypt-hash, two of them [libxcrypt's own tests](#tests-of-the-c-libraries) | `$LIBCRYPT`, `$LIBXCRYPT_TESTS`, `$LIBXCRYPT_PROGRAMS` |
| 6 | sd-pwquality, two of them [cracklib's own tests](#tests-of-the-c-libraries) | `$LIBPWQUALITY`, `$LIBCRACK`, `$CRACKLIB_DICT`, `$CRACKLIB_TESTS` |
| 5 | sd-xkb, one of them [libxkbcommon's own tests](#tests-of-the-c-libraries) | `$LIBXKBCOMMON`, `$XKB_CONFIG_ROOT`, `$LIBXKBCOMMON_TESTS` |
| 3 | sd-shared, core files, one of them with [those of elfutils](#tests-of-the-c-libraries) | `$ELFUTILS`, `$CORE_DUMPS`, `$ELFUTILS_TESTS` |
| 4 | sd-device, those that go over all devices | a VM: they read files of every device, which wakes hardware such as graphics cards |
| 3 | nss-systemd, compared with upstream's module | a sandbox with services to ask, and `$NSS_NAMES` |
| 1 | sd-dns | upstream's unit tests |
| 1 | sd-basic, btrfs | root and a loop device |
| 1 | sd-machine-shared | root in a VM |
| 1 | nss-resolve | a sandbox with a fake resolved |
| 9 | sd-blkid, compared with libblkid | `$LIBBLKID`, `$BLKID_IMAGES`, one `$STEP`, and one `$DAMAGED_IMAGES` |
| 9 | sd-blkid, sd-fdisk, sd-basic and systemd-shutdown: [the tests of util-linux](#tests-of-util-linux) | `$UTIL_LINUX_TESTS`, and root in a VM for 2 of them |
| 4 | sd-fdisk, compared with libfdisk | `$LIBFDISK`, and one `$FDISK_DEVICES` |
| 6 | sd-crypt, compared with libcryptsetup | root in a VM, `$CRYPTSETUP_IMAGES` for 3 of them, and one is started by the others |
| 3 | sd-crypt: NIST's vectors, and the comparison with OpenSSL | `$CAVP_CCM`, `$LIBCRYPTO` |
| 13 | sd-luks, compared with libcryptsetup | root in a VM for 11 of them, `$CRYPTSETUP_IMAGES`, `$CRYPTSETUP_TOKEN_PLUGINS`, and one is started by the others |
| 2 | sd-luks: NIST's vectors for XTS, and the comparison with OpenSSL | `$CAVP_XTS`, `$LIBCRYPTO` |
| 1 | nspawn | `/run/systemd` |

Tests that need a C library, or root in a VM, and are not ignored print that they skip and count as passed. Plain `cargo test` therefore
says less than its number: [TESTING.md](TESTING.md#unit-tests).

### Unit tests of one build only

With the build option `CRYPTO=rust` the tests of `kdf_ss_derive()` and `kdf_kb_hmac_derive()` from `test-crypto-util.c` are not there, and neither are the
functions: only these tests use them. So are the comparisons with OpenSSL, and what sd-tls has for the [judgement](ARCHITECTURE.md#who-judges-certificates)
of libcrypto. The tests of our own judgement run in both builds. All others of `test-crypto-util.c` and `test-dnssec-crypto.c` run in both builds, and
in the default one on both.

On the [C library in Rust](ARCHITECTURE.md#without-a-c-library) these are left out: `symbols` of `dlfcn_util` and `modules_that_are_not_there` of sd-pam, since a static program loads
nothing, `messages_are_translated` of sd-basic, `nss_users` of nss-systemd, nine tests that load the module like glibc, and the ten of sd-pkcs11 in `modules`, with its comparisons. To
have them there the library would need a dynamic linker, and `gettext()`. The crates that are no programs are left out too: libsystemd, libudev, the modules for NSS and PAM
and the token plugins, and systemd-driver-host, which is a program on glibc there. On 2026-12-30 all other 3,978 tests passed there, with `CRYPTO`, `CRYPTSETUP` and `PAM_MODULES` set to `rust`.

### Unit tests that are gone

- `big_numbers` of sd-journal tested arithmetic of ours for sealing the journal, which `crypto-bigint` does now. Upstream's vectors
  (`test-fsprg.c`) and `seek_is_repeated_evolution` are still there. 12,150 states of 16 to 2048 bits were the same before and after.

## Unit tests of the old programs

Before the rewrite the tree had 9,899 unit tests (commit `997be74b5`, counted by `#[test]`). **None was upstream's.** They tested
functions of the old programs that do not exist any more, and expected what those did, whether C does the same or not. They went with
the code:

| Where | Tests | |
|-|-|-|
| programs | 5,911 | gone, see the next table |
| `libsystemd` | 3,801 | gone, see the table after it |
| `tests/differential_vs_c.rs` of 9 crates, `fstab-generator/tests/initrd_sysroot.rs` | 29 | kept, unchanged but for one variable of the latter: the fstab of the host is `$SYSTEMD_SYSROOT_FSTAB`, the old program mixed it up with that of the initrd |
| `difftest`, `difftest-macros`, `vpick-core` | 158 | gone. difftest was a framework that no test used. `sd_basic::vpick` and its `tests/vpick.rs` have replaced vpick-core |

The 35 command line tools were gone through test by test (849 tests, 17 of them brought back against the new code). For the others the
authors compared subjects, not single tests.

### What covers the programs now

"New" are unit tests in the crate, those of the libraries come on top. "Same as C" counts comparisons with upstream's 262.2 build, of
which as many as given were identical: command lines on one machine unless it says otherwise. What the rest was is in
[DEVIATIONS.md](DEVIATIONS.md), or differs from run to run in C as well. These comparisons are not in the tree and do not run by
themselves. TEST names are subtests that passed in a VM with our program in upstream's system.

| Program | Old | New | Same as C | Upstream's tests |
|-|-|-|-|-|
| analyze | 121 | 13 | 465 of 472, 13 of 13 for units | TEST-65 and 18 more |
| ask-password, tty-ask-password-agent | 53 | | 12, 10 | TEST-74 ask-password |
| backlight, rfkill, pstore | 54 | 1 | 64, 6, 19 of 21; rfkill 6 with radios in a VM | TEST-87 pstore |
| battery-check, ac-power | 17 | | 8, 9; made-up supplies 53 of 64; 6 and 10 with a battery in a VM | TEST-74 battery-check |
| binfmt, modules-load | 27 | 2 | 34, 22 of 24 | TEST-87 modules-load |
| bootctl | 74 | 2 | 101, and 78 steps on an ESP | TEST-87 bootctl, sysinstall, TEST-86 |
| cgls, cgtop | 58 | 3 | 31, 26 | TEST-74 cgls, cgtop |
| coredump, coredumpctl | 124 | 1 | 2, 83 | TEST-87 coredump |
| creds | 143 | 2 | 118 of 123, 52 credentials in both directions | TEST-54, TEST-70 creds, measure |
| cryptenroll, cryptsetup's token plugin and homework, with tokens for PKCS#11 | | 8 | 105 of 127 calls of cryptenroll with SoftHSM and with 24 modules, most of which break the rules, where the others differ; 16 of 16 volumes open with either plugin | TEST-24, and `pkcs11` of our own |
| cryptsetup, veritysetup, integritysetup | 412 | 11 | 352, 117, 62; generators 53, 30, 17; 141 volumes in a VM | TEST-24, TEST-67, TEST-70, TEST-86, TEST-90 |
| delta, detect-virt | 20 | 2 | 42, 22 | TEST-74, TEST-87 |
| dissect | 100 | 5 | 144 of 146, 103 of 104 in a VM | TEST-50, TEST-29, TEST-13 |
| escape, id128, path, cat, notify | 35 | 6 | 77, 62, 18, 12, 33 | TEST-74, TEST-04 cat, TEST-80 |
| firstboot, machine-id-setup | 152 | | 95, 47, with the files | TEST-74 firstboot, machine-tags, machine-id-setup |
| fstab-generator | 20 | 5 | 373 of 377 | TEST-81 fstab-generator, upstream's script 44 of 44 |
| homed, homectl | 272 | 10 | 13, 581 of 592, 800 random ones; in a VM 1,258 lines and 142 commands | TEST-46, TEST-35 |
| hostnamed, hostnamectl | 95 | 4 | 15, 37 | TEST-71, TEST-74 varlinkctl |
| inhibit, mute-console, socket-activate, mount, run | 86 | 2 | 20, 8, 29, 40, 71 | 82 subtests that use systemd-run; TEST-35, TEST-74, TEST-87 mount |
| journald, journalctl | 110 | 23 | 6,265 command lines of journalctl; both journald side by side on the fuzz corpora | TEST-04, TEST-44 |
| kernel-install, its plugins | | 6 | 9,000 trees at random, of which 7,091 succeed, 48 calls for depmod | `test-kernel-install.sh`; TEST-74 introspect-cli |
| localed, localectl | 144 | 4 | 9, 34 | TEST-73 |
| logind, loginctl, pam-systemd | 201 | 14 | 73 of 82; in a VM 2,747 lines of six probes | TEST-35 and 25 more |
| machined, machinectl | 298 | 8 | 22, 49; in a VM 653 of 659 | TEST-13, TEST-25 |
| networkd | 771 | 230 | 710 generated `.network` files with 82,438 lines of messages; state in a VM | TEST-85 (all 21 units), TEST-74 networkctl |
| networkctl, networkd-wait-online | 99 | 8 | 88, 33, and 208 in a VM | TEST-85, TEST-74 networkctl |
| network-generator | 126 | 3 | 4,000 random command lines | TEST-74 network-generator |
| nspawn | 251 | 20 | 141, and 205 of 224 containers in a VM, the rest but one are random numbers and races | TEST-13, TEST-50 mountfsd, TEST-89, TEST-91 |
| oomd, oomctl | 40 | 5 | 10, 9 | TEST-55 |
| portabled, portablectl | 229 | 6 | 17, 78, 273 calls on a bus, 89 in a VM | TEST-29 |
| random-seed, update-done, user-sessions | 42 | | 43, 19, 17, with the files | TEST-01 runs them |
| repart | 274 | 10 | 84, 39 Varlink calls, 111 of 112 images | TEST-58 |
| report | 6 | | 55 of 57, helpers 6 each | TEST-74 report |
| resolved, resolvectl | 689 | 303 | 17, 340 calls in a VM; 2,410 with a fake resolved | TEST-75, TEST-89, seven units of TEST-85 |
| shutdown | 10 | 7 | 48 of 49, 72 messages with devices left over | 21 units, TEST-09, TEST-64, TEST-82 among them |
| sleep | 11 | 4 | 8, 24 lines of a probe that suspends | none sleeps |
| sysctl | 19 | 3 | 49 | TEST-87 sysctl |
| systemd-boot, systemd-stub | | 96 | [in QEMU](TESTING.md#the-boot-loader), of 415 cases 409: systemd-boot 216 of 218, the stub 193 of 197. With seed 1, 200 of 200 random disks and 199 of 200 random images. The other seven are entries in DEVIATIONS.md. Unlike the others here these comparisons are in the tree | nixpkgs' 21 of `systemd-boot-*`; TEST-09, 18, 50, 54, 70, 86, 87, 90, 91 and 92, which boot through UEFI |
| sysext | 81 | 5 | 124, 36 Varlink calls, 94 in a VM | TEST-50 sysext |
| systemctl | 6 | 10 | read-only verbs, and what enable and its siblings write; not counted | TEST-26 and most others |
| timedated, timedatectl, timesyncd | 205 | 10 | 11, 33, 9; 71 lines with a time server | TEST-45, TEST-30 |
| tmpfiles, sysusers | 110 | 8 | 77, 44, with the files | TEST-22, TEST-74 sysusers |
| udevd, udevadm | 313 | 72 | all 1,456 devices of one machine; `test-udev.py` 167 of 167 | TEST-17, TEST-64 |
| ukify, its plugin | | 22 | 13,400 command lines at random, of which 7,584 succeed: messages, status and images, byte by byte | `test_ukify.py` 64 of 67; TEST-86, TEST-70, TEST-87 bootctl, sysinstall |
| update-helper | | 1 | 4,320 calls, 1,516 of which succeed and call systemctl | TEST-88 |
| vconsole-setup | 13 | 4 | 6, and 29 on consoles in a VM, with fonts and keymaps | TEST-73 |
| vmspawn | | 14 | 662 of 678 with the arguments, files and QMP commands for a stand-in of QEMU, of which 357 succeed; 95 of 117 machines in a VM, the rest but one kind are races | TEST-87 vmspawn, vmspawn-drives, vmspawn-nvram, bind-volume, replace-storage |

### What covers the old `libsystemd` now

The service manager, the exec helper and all common code were in this crate, so these are also the tests of the old PID 1 and executor.

| Old tests | Number | Now |
|-|-|-|
| parsing of unit files | 2,783 | `load_fragment` 22 (`test-load-fragment.c`, `test-unit-file.c`), sd-basic's `conf_parser`, `parse_util`, `condition`, `calendarspec`; TEST-23 verify-unit-files, TEST-15; upstream's own test units |
| service manager: control socket, properties, jobs, order, notifications, timers, paths, signals, watchdog | 520 | core 157 besides `load_fragment`; TEST-01, 03, 07 (58 subtests), 15, 16, 19, 23, 26, 53, 59, 63, 80 |
| exec helper | 35 | executor 6; `test-execute` in TEST-02, which runs our executor; TEST-07 exec-context and its siblings |
| calendar expressions, specifiers, names of units, time spans | 180 | the ports of `test-calendarspec.c`, `test-specifier.c`, `test-unit-name.c`, `test-time-util.c` in sd-basic |
| link files, uevents | 99 | udev's `link_config` and sd-net-shared, TEST-17 |
| journal | 88 | sd-journal 91, sd-compress 26, and 14 for `pcre2_util` in sd-basic |
| hwdb | 56 | sd-hwdb 11; `hwdb.bin` of upstream's rules is the same, byte for byte |
| TPM2 | 40 | sd-tpm2 53 |

The control socket with its own protocol is gone, D-Bus and Varlink have replaced it.

### What is weaker than before

Things that had a unit test, and now have none that would notice a fault:

- ask-password: that a password is put into the kernel's keyring, and added to those that are there. TEST-74 ask-password only
  reads one. Needs a test in sd-basic's `ask_password_api.rs` with a session keyring of its own.
- tty-ask-password-agent: what Plymouth answers besides a password (NAK, a list of cached passwords). Needs the mock server back, in
  sd-basic.
- udevd: the table of keys (a sample of names is tested, not all), the event queue beyond conflicts of paths, settle's timeouts.
- journalctl: parsing of options. journald: its event loop. Both are only seen in VMs and comparisons.
