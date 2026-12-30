# Differences from upstream

What this port does differently from systemd 262.2 in C, as far as it is known. Compared was the build that
`upstream/systemd.nix` describes, "the reference build" below. A difference that is not listed here is a bug.

Each entry has one of three marks:

- **Fixed**: upstream has a mistake there, ours does what was meant. Deliberate.
- **Accepted**: follows from Rust, or from doing without a C library. Deliberate, meant to stay.
- **Gap**: missing, or worse than in C. Not deliberate, see [ROADMAP.md](ROADMAP.md).

What was never tested is not a known difference. It is listed in [ROADMAP.md](ROADMAP.md) as well. Mistakes of upstream that
ours has too are [at the end](#mistakes-of-upstream-that-ours-has-as-well).

## All programs

### Text, JSON and order

- **Accepted**: C passes on bytes that are not UTF-8, Rust's strings cannot hold them. Unit and configuration files are the same in
  both: such a line is ignored with a message. With an escape like `\xff`, C takes them in a few places where ours refuses the line:
  arguments of `ExecStart=`, values of `LogExtraFields=` and `RootImageOptions=`, paths of `tmpfiles.d`. Elsewhere invalid bytes become
  U+FFFD: in command line arguments (so a file with such a name cannot be named), in lines of other text files such as `/etc/clonetab`,
  in messages. `systemd-run` refuses such arguments. An environment variable with such a value counts as not set for the program itself,
  but is passed on. Fields of journal entries are bytes in both and unaffected.
- **Fixed**: a JSON value that should be a list of strings but is a number, a boolean or an object is always an error, and its message
  has the usual level. In C two arguments are the wrong way around, see the [last entry](#mistakes-of-upstream-that-ours-has-as-well)
  about libsystemd.
- **Accepted**: a JSON value has no mark "sensitive". Whoever logs or prints a record names the fields to leave out.
- **Accepted**: what C keeps in a hash table comes out in another order each time. Ours comes in the order it was added, or
  sorted. Seen in lists of units, machines, images, homes, inhibitors, sessions, links and tags of devices, features and
  targets of sysupdate, symbolic links in `--list-devices`, and in the order of messages.
- **Fixed**: a time of day with the name of another time zone, such as `12:00 Asia/Tokyo`, and `today` and its siblings with one, are on the
  day that it is there. C takes the day of the local zone, since it sets `$TZ` without `tzset()`.

### Output and errors

- **Accepted**: messages have any length. C cuts them off after 2047 bytes.
- **Accepted**: a program that is started with standard input, output or error closed finds `/dev/null` there, as Rust's runtime
  opens it. Only PID 1 does without that runtime.
- **Accepted**: a failed assertion prints a message of Rust on standard error before it calls `abort()`. Only that of PID 1 is logged.
- **Accepted**: `CODE_FILE=`, `CODE_LINE=` and `CODE_FUNC=` in the journal, and what `$SYSTEMD_LOG_LOCATION` prints, name the
  Rust sources.
- **Fixed**: `ERRNO=` in the journal is always an error. In some messages of C it is what the last call returned although it did not
  fail: 300 for `Protocol=300` in a `.netdev` file, 1 for an unknown controller in `Delegate=`.
- **Accepted**: debug messages differ where they are about the inside of a library: which ones were loaded, the names of the
  states of a Varlink connection, what a TSS library prints to standard error. The parameters of a Varlink service that is marked
  sensitive are left out of "Received message", C shows them.

### Libraries and features

- **Accepted**: these libraries are not used, ours does the work: libacl, libaudit, libbpf, libkmod, libseccomp, the TSS
  libraries, libqrencode, libpcre2, libselinux, libapparmor, libmount, liblzma, liblz4, libzstd, zlib, libbz2, libmicrohttpd, GnuTLS,
  libdevmapper, libblkid, libfdisk, libcurl, libpam.
- **Accepted**: what is compressed with gzip and LZ4 is not the same as with zlib and liblz4: for a system image it is 3% longer with gzip,
  which takes half the time, and 0.2% longer with LZ4. With gzip some tables of numbers can be 30% longer. xz and bzip2 give the same
  bytes, zstd as well up to some megabytes, and after that a little less.
- **Accepted**: damaged LZ4 and zstd data is refused in some cases in which the libraries make something of it: a distance of 0, and
  literals that do not end where their data does.
- **Fixed**: exporting an empty file to `.lz4` gives a valid file. C leaves out its header.
- **Accepted**: `--version` prints the features of the reference build, with `+GNUTLS`, `+KMOD` and so on, since other programs
  read that line. For the same reason `has-tpm2` says that the TSS libraries are there.
- **Accepted**: SELinux and AppArmor are options of the build as in upstream, and off unless asked for, as in the reference build: see
  [ARCHITECTURE.md](ARCHITECTURE.md#build-options).
- **Accepted**: with the build option `CRYPTO=rust`, which is off by default, crates take the place of OpenSSL. They refuse more:
  [ARCHITECTURE.md](ARCHITECTURE.md#cryptography) has the kinds of keys, files and ciphers that are missing. Of damaged certificates and keys OpenSSL still
  understands some that they do not. DNS over TLS has no key exchange with P-521 or X448, and in TLS 1.2 only ciphers with forward secrecy and
  authentication. It refuses a server with a certificate that is not for signing, even if nobody asks who the server is, and reads the certificates
  in `/etc/ssl/certs` once instead of each time. Our own code judges the certificates of TLS then. It refuses some things that RFC 5280 forbids and
  that OpenSSL or GnuTLS let pass: constraints for names that are empty or not in the certificate of an authority, an excluded name below a wildcard, an
  authority without a name, an extension that is there twice. It also finds a path where they stop at the first one that does not work.
  `crates/sd-tls/src/tests/limbo.rs` has all differences.
- **Accepted**: with the same option a FIDO2 token that says it has more than 256 answers to one question is refused, where libfido2 reserves memory
  for as many as the token likes. So is a pcscd that says it has more than 1024 smart card readers.
- **Accepted**: with SELinux, an invalid pattern in `file_contexts` only stops the labels of paths that begin like it, with libselinux those of
  every path that the pattern is tried for. A policy that is newer than the kernel is made older for it, as libsepol does it, but only down to version 33,
  which all kernels have that systemd supports.
- **Accepted**: the early policy of AppArmor is in a directory whose name has a hash in it that nobody describes. Ours finds the directory by the
  features that are written down in there. If there is none, the debug message names `/etc/apparmor/earlypolicy` and not the directory that is
  missing.
- **Accepted**: the trace points in udevd (`sys/sdt.h`), which the reference build does not have, are always there on x86-64 and AArch64. They
  have a semaphore, so a tracer has to know about these, as perf, bpftrace, SystemTap and gdb do.
- **Accepted**: no workarounds for kernels that upstream supports only just: live mounts and bind mounts into containers need
  the mount API of Linux 5.12, and `$SYSTEMD_PIDFD=0` has no effect.

## Not there at all

- **Accepted**: what is no program in upstream is used as it is: units, rules, configuration, hwdb, catalogs, manual pages.

## The C libraries

- **Fixed**: `sd_bus_track_new()` returns `ECHILD` after `fork()`, like the other functions. C returns an object that crashes the program when
  it is freed.
- **Fixed**: `udev_device_new_from_environment()` leaves the environment alone. In C it cuts off every variable that it reads, so that
  `getenv()` finds none of them afterwards, and a second call fails.
- **Fixed**: `sd_journal_open_files_fd()` with the same descriptor twice fails with `EEXIST`. C uses freed memory.
- **Accepted**: `dlclose()` does not unload `libudev.so.1` while a thread exists that has logged a debug message in it. Nothing logs one
  unless a program calls `udev_set_log_priority()`.
- **Accepted**: data of the journal that was compressed stays readable a little longer than in C, where the next look at any field
  overwrites it.
- **Fixed**: `sd_json_variant_equal()` compares objects with an empty key. C crashes, unless they were parsed: it marks the key that it
  has seen, and an empty string is a constant.
- **Fixed**: `sd_json_variant_by_key_full()` also returns the key of an object that is part of a parsed one. C leaves `ret_key` alone then.
- **Accepted**: `sd_json_build()` returns `EINVAL` for commands that are not in `sd-json.h`. C ignores those that it does not know, and has more
  of them for its own programs.
- **Fixed**: the connect callback of a Varlink server may close the connection and return an error. C uses it after it was freed, and
  crashes.
- **Fixed**: `sd_varlink_get_peer_uid()` and its siblings return `EBADF` for a connection that is closed. C fails an assertion.
- **Fixed**: `sd_bus_emit_properties_changed()` with a property that is only invalidated, of an interface that has two vtables at
  the same path. C fails an assertion.
- **Fixed**: a server that answers the authentication of an `sd_bus` client with more lines than it was asked for. C fails an
  assertion in the client, ours takes the rest for the begin of a message.
- **Fixed**: the descriptors that came with an invalid D-Bus message are closed. C leaks them.
- **Fixed**: `sd_bus_message_enter_container()` with NULL for the contents, where the next thing is no container, returns `EINVAL`. C
  crashes.
- **Accepted**: the `find` callback of `sd_bus_add_fallback_vtable()` is called once for a `PropertiesChanged` signal. In C it is asked
  again for the properties that are only invalidated.
- **Accepted**: `sd_bus_track_first()` and `sd_bus_track_next()` return the names in the order of the alphabet, C in one that is another
  in each process.
- **Accepted**: vtable flag 10, which is not in `sd-bus-vtable.h` and makes upstream's own programs run a method in a coroutine, is
  ignored. The method runs like any other.

## Without a C library

Only with the build option `cLibrary`, see [ARCHITECTURE.md](ARCHITECTURE.md#without-a-c-library). None of this concerns the ordinary build.

- **Accepted**: weekdays, months and the digits in groups of a number are English in every locale, as in `journalctl --output=short` and `busctl`. What is UTF-8
  is decided by the name of the locale, also if it is not installed.
- **Accepted**: `/etc/nsswitch.conf` is not read. Users come from `/etc` and from the services with `io.systemd.UserDatabase`, so those of LDAP or sssd need systemd-userdbd.
  Hosts come from `/etc/hosts` and `/etc/resolv.conf`.
- **Accepted**: PID 1 only knows the users in `/etc/passwd`, as in upstream's static build. For `SocketUser=` and the like of others it fails.
- **Accepted**: `/proc/PID/exe` leads to `systemd-programs` for most programs. SELinux and AppArmor cannot tell them apart by that.
- **Gap**: whoever needs a library in C has to be linked against the C library of the system. `package/c-library.nuon` has the list.

## PID 1 and systemd-executor

- **Fixed**: a scope that is stopped while its helper still looks up the user goes on to stop. C fails an assertion there, which
  ends PID 1. As in C the helper has `SIGTERM` blocked, so the stop takes `TimeoutStopSec=`.
- **Fixed**: the start job of a mount unit whose file is gone fails at once, also while mount jobs are held back because the mount
  table changes often. C keeps the job, and a new unit of the same name mounts without waiting for its device.
- **Fixed**: `io.systemd.Unit.List` works for units with `RestrictFileSystems=`. C frees memory twice.
- **Fixed**: the programs of `SocketBindAllow=` and `SocketBindDeny=` stay in force during a reload without a gap. C writes them
  under names that it does not look for.
- **Fixed**: `systemd-analyze dump` shows the options of `RootImageOptions=`, `MountImages=` and `ExtensionImages=`. C prints `%s:%s:` in front
  of the first.
- **Fixed**: PID 1 keeps the sockets of its Varlink services when it executes itself again. C does not recognize them among those it
  was given and binds each anew. With SELinux theirs has the label of the directory after that, where the policy has one of its own:
  `/run/systemd/io.systemd.ManagedOOM` is `init_var_run_t` with C and `systemd_oomd_var_run_t` with ours.
- **Accepted**: after a reexecution PID 1 does not ask the bus whether each name it remembers still exists while the
  connection is being set up. Names that are gone are removed afterwards. In C it waits, for minutes if the bus is slow.
- **Accepted**: the kernel is told about system call filters, BPF programs and nftables sets by code of ours, not by libseccomp
  and libbpf. The filters are compiled as libseccomp 2.6 does it.
- **Fixed**: with some combinations of rules that have conditions libseccomp forgets one of them, or refuses a rule because it shares half of a
  number with another one that has another action. Ours does neither. Only OCI bundles can have such rules. If several of theirs with
  different actions match, the same one counts as with libseccomp, but for conditions with a mask or on numbers of more than 32 bits.
- **Accepted**: systemd-executor runs the modules for `PAMName=` itself, without libpam. Whether `/etc/pam.conf` is read next to `/etc/pam.d` and
  whether a lock file stops everything are options of libpam's build, which are off. A module that wants a function that libpam 1.7.3 does not have
  cannot be loaded. The program has the name `libpam.so.0` for the dynamic linker, which is not to be taken for a library that the package provides.
- **Accepted**: with `$SYSTEMD_OPTION_PAM_MODULES=rust`, pam_unix reads `/etc/shadow` itself. libpam's starts `unix_chkpwd`, which is set-user-ID root and
  can do that for a manager of a user, too. pam_mkhomedir works without its helper as well. What the helpers log has the name of systemd-executor.
- **Fixed**: a file in `/etc/pam.d` that cannot be read is an error. libpam takes an error in reading for the end of the file, and goes on with what it
  has got. If a file that is included names a module `.`, `?` or `/`, the service is refused with another code than by libpam.

## Journal

- **Fixed**: opening a file that journald is appending to. C takes it for truncated now and then (`ENODATA`), ours reads the
  header in an order that cannot go wrong.
- **Fixed**: damaged files whose hash chains have a cycle, and truncated gzip and bzip2 data, give an error. C does not end.
- **Fixed**: `ForwardToSocket=` forwards entries with 1000 fields and more, C drops the connection.
- **Fixed**: a stream goes on if a reload lowers `LineMax=` below what is buffered, C fails an assertion.
- **Fixed**: journal-upload can compress over HTTPS, and data that does not get smaller. `--follow=no FILE` uploads the file, C
  does not end. journal-remote still reads a pipe whose writer is gone.
- **Fixed**: `journalctl --follow | grep -m1 ...` ends with status 0. C is often killed by `SIGPIPE` if entries keep coming.
- **Accepted**: the level in `Compression=` of journal-upload counts for zstd from 3 to 10, and for LZ4 from 3 to 8, with the same result as in C.
  Each other level is like the nearest one of these. For 64 KiB of a journal, which is as much as it sends at once, those of zstd that are higher save
  up to 7% more and take 2 to 100 times as long, those of LZ4 save nothing. zstd has 9 and 10 only for more than 16 KiB.
- **Accepted**: a pattern that takes too much time or memory gives up at another point than PCRE2 does, often sooner. journald ignores
  the patterns of a unit if they need more than 64 MiB. A pattern whose sets of characters have more than a million ranges together is
  refused as too large. What `\C` leads to in the middle of a character with `(*UTF)` is undefined according to PCRE2, and can be something
  else here.
- **Fixed**: `b*(?:a){0,2}+\w` matches `baa`. PCRE2 10.49 does not go back into a loop if what follows is atomic and can be empty.
  `^\R?.$` matches `\r`, and `.(ab|\1?)` matches `x`: optimizations of PCRE2 take that for impossible.
- **Accepted**: `--vacuum-size=` and its relatives, and journald, skip journal files whose names are not UTF-8. Whatever reads a journal
  opens them, but has other characters in place of these bytes in its messages. Wall messages that are not UTF-8 are converted.
- **Accepted**: `journalctl --header` always prints a decimal point, C follows the locale.
- **Accepted**: TLS is rustls instead of GnuTLS and OpenSSL. It has no TLS 1.0 and 1.1, of TLS 1.2 only the cipher suites with ECDHE and
  GCM or ChaCha20, and no key exchange with P-521, X448, finite fields or ML-KEM. Keys and signatures that ring does not have are left to
  libcrypto, if there is one: P-521, Ed448, and RSA below 2048 bits, which only the servers accept, as in C. Messages about handshakes
  that fail are others. `--gnutls-log=` is checked and has no effect.
- **Accepted**: libcrypto [judges certificates](ARCHITECTURE.md#who-judges-certificates) for the servers as well, where C has GnuTLS. Of the 9,783 chains of x509-limbo they
  see 21 in another way with OpenSSL 4.1.1, 23 with 3.5.9. OpenSSL accepts 13: 5 with ML-DSA, 5 where the first path does not work and another one does, and 3 with constraints
  that GnuTLS does not understand or counts in another way. It refuses the others: names in the certificates of authorities that a constraint forbids, two extensions that must not be critical, an address of the wrong size, more than a million
  comparisons of names, and with 3.5.9 a certificate in the last second in which it is valid. `crates/sd-tls/src/tests/limbo.rs` has their names. An authority that is only trusted for
  something (`BEGIN TRUSTED CERTIFICATE`) is not read, as with GnuTLS.
- **Accepted**: for the clients it is libcrypto as in C, with the settings of libcurl, but the security level is always 2. OpenSSL before 3.2 has 1, and any can have another one in
  `openssl.cnf`, which only libssl reads.
- **Fixed**: curl takes the common name of a server that has no other, while OpenSSL 4 does not. So C with OpenSSL 4 ignores it if an authority on the path may not sign for that
  name. Ours has OpenSSL look at it, as OpenSSL 3 always does.
- **Fixed**: whatever curl accepts as the name of a server, `X509_check_host()` or `X509_check_ip()` has to accept too. They refuse an address that is only the common name, and a name with a
  dot at its end.
- **Accepted**: journal-upload does not offer GSSAPI to a SOCKS5 proxy, and gives up on a server that has more than 300 KiB between two
  chunks of its answer. libcurl waits for the end.
- **Fixed**: an upload over HTTP/2 whose server wants HTTP/1.1 instead fails if some of the data was sent already. With C the server
  gets only the rest, and the upload counts as successful.
- **Accepted**: journal-gatewayd serves all connections in one thread.

## Devices

- **Fixed**: waiting for a device to be initialized (`udevadm info --wait-for-initialization`, systemd-rfkill) opens the
  device again for its second look. C asks the same object, which remembers what it read before, and waits forever if udevd
  finishes in between.
- **Fixed**: `iocost` warns about an unknown key in `iocost.conf`, C crashes.
- **Fixed**: names in the stack directory for symbolic links (`/run/udev/links`) that are cut short have no uninitialized
  bytes in them.
- **Accepted**: the builtin `tpm2_id` asks the TPM itself.
- **Accepted**: the builtin `kmod` finds out by time stamps whether its configuration has changed.
- **Accepted**: a rule with a value that is not UTF-8, such as `e"\xff"`, is refused.

## Network

networkd, networkctl, networkd-wait-online, network-generator:

- **Fixed**: routes with metrics, such as an MTU, are recognised after a restart. C stores the metrics cut short and then takes
  the routes for foreign ones.
- **Fixed**: setting a MAC address is tried again after `EBUSY`. C drops the second attempt as a duplicate of the first.
- **Fixed**: automatic local addresses of L2TP tunnels work with `ManageForeignRoutes=no`.
- **Fixed**: hundreds of router advertisements at once arrive all, since the socket has a buffer for them. With C the kernel drops some
  if networkd is busy for a moment.
- **Fixed**: a WireGuard interface keeps all peers if they do not fit into one message.
- **Fixed**: network-generator leaves a file alone whose contents do not change. C means to, but always replaces it.
- **Accepted**: addresses are removed last to first, so that the kernel does not promote the others each time.
- **Accepted**: the sysctl monitor compares values in networkd instead of in its BPF program.
- **Fixed**: the messages about a bad `RouteMetric=` of `[DHCPv6]` or `[IPv6AcceptRA]`, and about a `RouteTable=` there with too few parts, say
  what is wrong. C says "Success".
- **Accepted**: messages say `n/a` where C prints `(null)`, and the one about `IPv4LL=` names the setting that it needs.

resolved, resolvectl, nss-resolve, nss-myhostname:

- **Fixed**: LLMNR queries from port 0 are refused.
- **Fixed**: an ANY query for `_gateway` or `_outbound` gives NXDOMAIN if there is no gateway. A service lookup without an
  address query left, a reply of a hook that is gone, and a DNS-SD service whose name cannot be rendered are errors. C fails
  assertions or uses freed memory in these cases.
- **Fixed**: of several resolve hooks the best answer wins, whichever comes last: records before an empty answer before a failure, then
  the order of the hooks. In C a failure can replace a success that came before it (from reading, not reproduced).
- **Fixed**: `resolvectl --raw` says for NAPTR, SVCB, HTTPS and CAA that there is no payload, C prints something else.
- **Fixed**: packet IDs in debug messages are the same number everywhere.
- **Accepted**: the coordinates of LOC records have a decimal point in every locale.
- **Accepted**: international names are converted with the data of Unicode 17. libidn2 2.3.8 has those of 15.1 and refuses 10,059 characters
  that are newer, or whose mapping has changed since.

## Users, sessions and home directories

- **Fixed**: activating a home that lingers is answered at once. C does not answer, and fails an assertion later.
- **Fixed**: names of blobs that are not valid are refused, C lets them pass.
- **Fixed**: the message about a record that is no JSON says why, C appends "Success".
- **Fixed**: `userdbctl` ends the line if the members of a group cannot be acquired, C does not.
- **Fixed**: `homectl update --identity=FILE` without a name takes the name from the record, C fails an assertion.
- **Accepted**: passwords are always checked as libpwquality does it. In C that depends on whether it or libpasswdqc is installed, and
  without them every password will do.
- **Accepted**: of the methods for hashed passwords, DES, bigcrypt, BSDi, NT, SHA-1 and Sun's MD5 are missing. In C it depends on
  the libxcrypt that is installed: a password with a hash of these never matches, and with SHA-256, MD5 and SM3 it always can.
- **Accepted**: `ListInhibitors` and the lists of `io.systemd.Login` are in the order in which things were made.

## Containers, machines, portable services

- **Fixed**: `.v` as the name of an image is "not found", C fails an assertion.
- **Fixed**: images that are read-only btrfs subvolumes are listed as read-only. C looks at the wrong bit of their description.
- **Fixed**: a container or virtual machine starts although one of the same name ended only a moment ago. In C it fails with "Unit ...
  was already loaded" if its scope is not gone yet, since the kernel reports an empty cgroup at most once in 10 ms.
- **Accepted**: at the end of a container with a read-only console the terminal is reset once, in C twice. The same goes for
  `systemd-vmspawn --console=read-only` and `systemd-pty-forward --read-only`.
- **Accepted**: an error while a netlink message is put together gives one message, not one per attribute.
- **Fixed**: `systemd-vmspawn --directory= --image=` is an error, C fails an assertion.
- **Fixed**: systemd-vmspawn does not wake up without need between the end of the connection to QEMU and that of QEMU (read).
- **Accepted**: commands to QEMU that are left without a reply when it ends fail in the order in which they were sent. In C
  the order is that of a hash table, and with it that of the messages. The same goes for the clients that get an event. The
  message about `--extra-drive=` without a path names `''` instead of `(null)`.

## Disk images, partitions, encryption

- **Fixed**: `systemd-repart` leaves files alone that `--split=` found when something fails, C removes them. It removes the
  temporary LUKS2 header of offline encryption, which C leaves in `/var/tmp` with its key slots.
- **Fixed**: `systemd-repart` refuses sizes close to 2^64, and makes images with a supplement whose `Subvolumes=` do not match each
  `CopyFiles=`. C fails assertions.
- **Fixed**: an empty `--private-key=` or `--certificate=` of `systemd-repart` gives an error, C fails an assertion.
- **Fixed**: `systemd-dissect ''`, `--root-hash-sig=` without `--root-hash=`, and `systemd-mstack -u ''` give an error, C fails an
  assertion. The message "Failed to open source path" of `--copy-to` has the real error.
- **Fixed**: `noReload` of `io.systemd.sysext.Unmerge` works, and the working directory of a mutable hierarchy is removed
  whatever the current directory is.
- **Fixed**: `systemd-cryptenroll` refuses an empty PIN with `--tpm2-with-pin=direct`, C fails an assertion.
- **Fixed**: several file systems on one device are called ambiguous, as upstream means it. libblkid of util-linux 2.42 returns this as
  an unknown error, against its documentation, so that `systemd-dissect` says "Input/output error" with it. udevd says that here too.
- **Fixed**: nothing is found in an area that begins behind the end of a device. libblkid finds a RAID at the end of the device then, and
  would wipe it there.
- **Fixed**: logical partitions behind 2 TiB of an MBR for larger sectors are where the table says. libblkid cuts off their start.
- **Fixed**: if only the backup of a GPT is valid, the primary table is written first. libfdisk overwrites the backup first, so that for a
  moment there is no valid table at all.
- **Fixed**: what somebody can put into a GPT so that libfdisk reads behind its memory, aborts or does not end is refused, such as a
  partition at the end of the 64 bits. For a backup header with an array of another size a new one is made. If a backup alone says that
  its primary header is not in sector 1, that header still gets there and says so. libfdisk writes one that nobody accepts.
- **Fixed**: a table is not written if nobody could read it again: if the two copies overlap, or nothing is left between them, since the
  disk got smaller. libfdisk writes it.
- **Fixed**: numbers of partition attributes that need more than 32 bits are refused. libfdisk cuts them off, so that 4294967344 is 48 for it.
- **Accepted**: of the partition tables of DOS, BSD, SGI and Sun `systemd-repart` only knows that they are there. libfdisk corrects wrong
  checksums in those of SGI and Sun if repart makes the disk image larger, before it refuses them.
- **Accepted**: of an MBR no more than 4096 partitions are read. libblkid has no limit, and takes hours for a disk that is made for that.
- **Accepted**: verity devices for images are set up without libcryptsetup, so its messages about a wrong root hash are missing.
- **Accepted**: waiting for a token polls the device monitor without an event loop.
- **Accepted**: `systemd-storagetm` has one descriptor more open, so the numbers in its device paths are others.
- **Accepted**: "Decryption failed (incorrect key?)" does not add "No OpenSSL errors.", AES is not OpenSSL's here.

### PKCS#11

- **Accepted**: libp11-kit is not used. Its messages are there at debug level, where C has none of them, but errors of modules are never translated.
  `log-calls: yes` does nothing. If two names stand for the same module, the last one in the alphabet counts. In C it depends on a hash table.
- **Fixed**: a module that returns more slots, objects, attributes or data than there can be gives an error. C calls `malloc()` for whatever it says,
  crashes where a function is not there or an attribute is longer than its buffer, and can search for ever (read). A value has 16 MiB at
  most, and an answer of `remote:` 32 MiB.
- **Fixed**: if a module that is marked as critical cannot be started, the others are ended before they are unloaded.
- **Fixed**: a module without a path is found in a directory that p11-kit was not built with, see [ARCHITECTURE.md](ARCHITECTURE.md#build-options).

### Drivers in a process of their own

`$SYSTEMD_OPTION_DRIVERS=process` puts modules for PKCS#11 and transports to a TPM into systemd-driver-host.
[ARCHITECTURE.md](ARCHITECTURE.md#drivers-in-a-process-of-their-own) says what is different for a driver then. For the programs:

- **Fixed**: a driver that crashes, exits or hangs is an error, where it takes the program along in C.
- **Accepted**: a driver that takes longer than 90 seconds for an answer, or five minutes where somebody may have to do something, is ended.
- **Accepted**: what a module prints is on standard error.
- **Accepted**: each call takes 30 microseconds more. A module that finds objects without end is given up after a million of them, which takes half a minute
  here. In C it never ends.
- **Accepted**: the name of an error can be another one if a module breaks the rules, since p11-kit's protocol has no place for a number like `CKA_CLASS`
  with more than eight bytes.

### sd-crypt and sd-luks in place of libcryptsetup

`$SYSTEMD_OPTION_CRYPTSETUP=rust` puts them there, see [ARCHITECTURE.md](ARCHITECTURE.md#build-options). These are the differences from
libcryptsetup 2.8.8 then.

- **Accepted**: messages can have other words, and there are fewer at debug level. What an error means for the caller is the same, apart from what
  follows.
- **Accepted**: 18 of 266 changed headers of LUKS2 that libcryptsetup takes are refused. `cryptsetup` writes none of these, and
  `written_by_cryptsetup()` in `crates/sd-luks/tests/compare/volumes.rs` opens what it makes with all of its options. A header like that stays as it is,
  and its other copy does not take its place. They are:
  - A key slot with the number 32, and names of tokens that are empty or have a zero in front (3). libcryptsetup does not see these when it looks for room,
    or finds two for one number.
  - A key that is larger than the area of its slot (4). libcryptsetup reads what is behind that.
  - Another number of stripes than 4000 (2). libcryptsetup ignores it.
  - A digest whose salt, value, hash or number of iterations is missing or damaged (7). The key from a slot cannot be checked then, and libcryptsetup opens the volume without that.
  - A segment that is not encrypted, or of an unknown type (2). A disk must not become a volume that everybody can write to because somebody has changed a word
    in its header.
- **Accepted**: JSON with comments, single quotes or commas at the end counts as damage, and the other copy of the header is used. libcryptsetup reads that, but does
  not write it. It turns numbers beyond 64 bits in the tokens of others into the largest one that it knows, here they stay. `1e99` in such a token becomes `1e+99`
  as soon as the header is written again. Metadata with one of the last 128 characters of Unicode, U+10FF80 to U+10FFFF, are refused: nobody has given them a
  meaning, and ours stand for bytes that are not UTF-8.
- **Fixed**: a volume made with `--hash md5`, `md4` or `mdc2` is opened by libcryptsetup with any passphrase, and what one reads and writes then is encrypted with
  a key that is not there again: `PBKDF2_digest_verify()` says that all is well for a digest of less than 20 bytes. Here the key is checked.
- **Gap**: volumes made with `--hash mdc2`, `SHA256-192` or with the number of a hash in place of its name are not opened, with a message. Nobody but OpenSSL has
  these. All other hashes that it has are there.
- **Fixed**: whether a header will be valid is checked before a key slot is erased or data move, not after that.
- **Accepted**: Argon2 with more than 4 GiB of memory fails with `ENOMEM`.
- **Accepted**: LUKS1 volumes are only opened, not made or changed. systemd does neither.
- **Accepted**: volumes in the middle of a reencryption. One that was stopped in an orderly way is opened as it is, a part of it with
  the old key and one with the new one. One that was interrupted by a crash is refused, and the message says to run `cryptsetup repair`. libcryptsetup
  repairs it when it is opened.
- **Gap**: no OPAL, which takes hardware to be tried with. Such volumes are refused, and systemd does not make them.
- **Accepted**: the token plugins of others are not loaded, nor are those in `$SYSTEMD_CRYPTSETUP_TOKEN_PATH`. The three of systemd are part of the
  program.
- **Accepted**: key slots and headers are read through the cache of the kernel and written with `fsync()`. libcryptsetup goes around the cache.
- **Accepted**: BitLocker keys that are not the right ones always give `EPERM`, so that `systemd-cryptsetup` asks again. libcryptsetup
  returns `EINVAL` if the last way to open the volume is the one that was tried, and nobody is asked again.
- **Accepted**: BitLocker metadata with an entry that is too short for its own header, or whose parts lie on each other, are refused when
  they are read.
- **Fixed**: a damaged BitLocker header without any key that could open it. `crypt_volume_key_get()` succeeds there, with a key of
  zeros.
- **Accepted**: VeraCrypt volumes with Streebog can be opened. libcryptsetup only can if its cryptographic library has that hash, which
  OpenSSL has not.
- **Fixed**: if one of the ciphers of a TrueCrypt volume cannot be set up, the devices of the others are removed again.

## TPM2, signing, credentials

- **Fixed**: `systemd-pcrlock` gives an error for a policy that makes C crash. Its search for combinations skips states that it has
  seen already, so it does not take exponential time.
- **Fixed**: `systemd-sbsign` writes signing times after 2049 with the right ASN.1 tag.
- **Accepted**: the text for a file that is not ASN.1 is ours, not that of libcrypto.

## ukify

- **Accepted**: it is no module for programs in Python any more. The plugin 60-ukify.install loads upstream's as one. Ours runs the program that
  `$KERNEL_INSTALL_UKIFY` names, or the first `ukify` in `$PATH`, which may be upstream's.
- **Accepted**: of Python's traceback only the last line is there. It is the same as upstream's where the text is upstream's. If something is
  wrong with JSON or with compressed data, the exception has the same name, but other words.
- **Accepted**: `--help` goes through systemd's pager (`$SYSTEMD_PAGER`). Upstream takes `$MANPAGER`, and Python 3.14 has colors in it.
- **Accepted**: the splash image is checked as if Pillow were installed, without which upstream does not look at it.
- **Accepted**: in the default name of a new certificate the host has no domain if only an alias in `/etc/hosts` has one.
- **Fixed**: with `--signtool=systemd-sbsign` the kernel is signed if it has no signature yet, as with the other tools. Upstream fails unless
  `--sign-kernel` or `--no-sign-kernel` is given.
- **Fixed**: a kernel that begins with `MZ`, but neither is a PE file nor compressed, goes into the image as it is. Upstream forgets its first
  eight bytes.
- **Fixed**: a stub that wants its sections aligned to more than 64 KiB, which the specification does not allow, is refused. Upstream fills
  gigabytes with zeros.

## kernel-install and systemd-update-helper

- **Accepted**: the plugins `50-depmod.install`, `60-ukify.install`, `90-loaderentry.install` and `90-uki-copy.install` and
  `systemd-update-helper` are no scripts, so nobody can copy one and change a line in it. A copy of upstream's works in their place.
- **Accepted**: they need no shell and none of its tools, and know by themselves whether they run in a container. os-release is read, not
  executed. The rest of what a shell says about itself is missing: the line of the script, and `set -x` of `systemd-update-helper` with
  `$SYSTEMD_LOG_LEVEL=debug` shows its calls of systemctl only.
- **Fixed**: `90-loaderentry.install remove` removes the entries of that version, with or without a counter. Upstream removes all that begin with
  the name: those of 6.1.10 along with 6.1.1.

## Images from the network, updates, installation

- **Accepted**: systemd-pull and systemd-imdsd do without libcurl. For TLS the same goes as for the [journal](#journal). Two transfers from the same server at
  the same time have a connection each, so their messages can come in another order. What libcurl prints at debug level is missing.
- **Fixed**: an answer of a server that ends within its header is an error, for libcurl it is a good one without a body, unless the header has a
  length already. The callbacks get those lines as well. So is a first line that has
  `HTTP` but no version in it.
- **Fixed**: `updatectl list TARGET` prints an empty table if there are no versions, C does not end.
- **Fixed**: sysupdate takes both from a tool that sends `ERRNO=` and `X_IMPORT_PROGRESS=` in one message, and replies with an error
  where C asserts that a tool has printed something.
- **Fixed**: `systemd.pull=oci,...` on the kernel command line is refused with C's message for a missing type, C's generator
  crashes.
- **Fixed**: a client of `systemd-imdsd` gets a real errno if the data is larger than 4M.
- **Fixed**: an archive stays readable if a file with holes becomes empty while it is packed. C leaves out the list of its parts.
- **Accepted**: in archives an entry has at most 4 million parts with holes in between, 64 MiB of extended attributes and 65536 entries in
  its ACL, and a cpio archive 256 MiB of names of files that wait for further links. An attribute or a file counts at least 128 bytes there.
  C goes on until there is no memory left.
- **Accepted**: `systemd-dissect --make-archive` compresses with zlib-rs for `.tar.gz` and `.zip`. The contents are the same, the bytes are not.
- **Fixed**: `systemd-dissect --make-archive` with an `.iso`: a symbolic link whose target is so long that it needs several fields of Rock Ridge
  points where it should, libarchive loses a slash if the second one starts with it. Directories can be so deep that they are too deep once
  more after they moved to `rr_moved`, where C gives up, and there can be other files in front of a directory of that name, where C crashes.
  Two files whose names only differ in a dot at the end have different short names.
- **Fixed**: `systemd-dissect --make-archive` with a `.7z` refuses every name that is not in the character set of the locale. C does not notice it
  for the first file that has contents, and writes other characters.
- **Gap**: Network Time Security, which the old timesyncd of this port had, is gone. Upstream has no such thing.

## Small programs

- **Fixed**: an open quote in the lists of `sleep.conf` and in `SleepOperation=` of `logind.conf` is an "Invalid argument", C says "Out of
  memory".
- **Fixed**: `30-systemd-environment-d-generator` ignores an assignment whose value is not UTF-8, C crashes.
- **Fixed**: `systemd-ssh-generator` ignores a line of the credential `ssh.listen` that is not UTF-8, C writes a unit with it.
- **Fixed**: `systemd-pstore` names the real error if `dmesg.txt` cannot be opened, C always says "Operation not permitted".
- **Accepted**: `systemd-xdg-autostart-generator` ignores files whose name is not UTF-8. Its message about an unknown escape sequence
  names the whole character, C the first byte.
- **Accepted**: `systemd-modules-load` loads modules by itself. At debug level it says that `modules.softdep` is missing and does not
  say that libkmod was loaded.
- **Accepted**: `systemd-socket-activate` reaps its children from the main loop, C from a signal handler.
- **Accepted**: `systemd-reply-password` with standard input closed says "Got EOF" instead of "Bad file descriptor".
- **Accepted**: `systemd-analyze unit-files` is sorted. `srk` and `identify-tpm2` lack the line that the TSS library prints if there
  is no device.
- **Accepted**: `systemd-timedated` and `systemd-localed` are those of the reference build: nobody runs `locale-gen`.
- **Gap**: stack traces of core files are only there for x86-64, AArch64 and Intel386, which is all that C was compared for. A
  core file of another processor is an error, as in C if elfutils does not know it.
- **Fixed**: `systemd-coredump` and `systemd-analyze inspect-elf` find the debug information next to a program (`.gnu_debuglink`) also
  if nobody says where the program is.
- **Accepted**: a module without a file and without a build ID is named once, C repeats the line. Nobody asks debuginfod.
- **Fixed**: a library that a static program has loaded, and whose path in the core file does not exist, has names from its memory. That is
  so with overlayfs, for example. C has them only if nobody says where the program is.
- **Accepted**: a core file is parsed until 200 million entries of its tables, or 2 GiB of decompressed sections. What comes after that has
  no names.
- **Accepted**: `systemd-localed` compiles keymaps by itself. Without xkeyboard-config it accepts every keyboard layout, as C does without
  libxkbcommon, and says so with other words. With the library and without the files C refuses all of them. Errors of syntax do not say
  what was expected.

## Boot loader

- **Accepted**: the place in front of a message is a file and a line of ours. The message of a failed assertion lacks the name of the
  function.
- **Fixed**: too little memory for a file, an initrd or a program, and more than 32,767 entries, are errors with a message. In C they
  are failed assertions, which stop the computer. The entries that are too many are left out.
- **Fixed**: the cursor of the editor stays within the line. In C it is one too far to the right after Backspace in the first
  column of a line that was scrolled.
- **Fixed**: a structure of SMBIOS that is shorter than its header ends the table. C takes the end of the header for strings.
- **Fixed**: if the program of an entry with `linux` returns `EFI_UNSUPPORTED`, there is a message, and the boot loader ends. C looks
  for another entry point in the image, which the firmware has unloaded by then, and crashes.
- **Fixed**: an entry whose initrd is a directory fails with a message, in C with an assertion, which stops the computer.
- **Fixed**: the size of an initrd is asked once. C asks twice, and writes behind its buffer if the file has grown in between.
- **Fixed**: `LoaderTimeInitUSec` and its relatives are right after a few hours in the firmware, too, C multiplies with too few bits.
- **Fixed**: bytes beyond ASCII in messages about a bad value are taken for Latin-1. In C they become characters from U+FF80 on, since
  `char` has a sign.
- **Accepted**: half of a surrogate pair is U+FFFD in messages, C prints it as it is. A newline within a name begins at the left
  edge of the screen.
- **Accepted**: there is no stack protector, and nothing of what upstream has in debug builds only (`EFI_DEBUG`): waiting for a
  debugger, checking SHA-256 at each start, and the undefined behavior sanitizer.

## systemd-stub

- **Fixed**: options that the stub refuses do not reach the kernel. Those are options with control characters, and any in a
  confidential virtual machine with Secure Boot. In C the kernel gets them nevertheless, without a measurement, if the image has no
  `.cmdline` and there is no addon, SMBIOS string or console to add to the command line.
- **Fixed**: a kernel that is started through the handover protocol gets as much memory as its header asks for, with zeros behind the
  file. In C the size is lost on the way, so a computer with memory above 4 GiB can start such a kernel with a broken initrd, or not at all.
- **Fixed**: too little memory for the kernel is an error, and the firmware goes on with the next boot entry. In C it is a failed
  assertion, which stops the computer.
- **Fixed**: when the kernel returns, the device tree of the firmware is there again, also if an addon had one. In C that of the image
  stays then.
- **Fixed**: the entry point for the handover protocol has to be in the kernel. C jumps to wherever the header says.
- **Fixed**: sections with code become read-only after all sections have been copied. In C it is one by one, which crashes with a
  kernel whose sections overlap.
- **Accepted**: the headers have room for 188 more sections, in C for 125.

## Mistakes of upstream that ours has as well

They look wrong, but scripts and other programs may rely on them, or a client would see a difference. All but those marked
"read" were seen with both programs.

- PID 1: `KillSubgroup` on the bus lacks an argument and is of no use (read). `NUMAPolicy=` that is set over the bus is not written
  to the unit file (read). `systemd-analyze dump` shows "Clean Result" and "LiveMount Result" of a service the wrong way around, and
  the message that a swap process exited does not name the command (read).
- PID 1: `daemon-reload` and `daemon-reexec` start the time of `OnActiveSec=` again.
- logind: on a seat without terminals the session that goes to the background gets `force`, not the `pause` that it could answer, since logind
  asks the session that is to come. Nobody is told that a hidraw device was unplugged. If logind crashes, PID 1 does not have the input
  devices that were opened anew after a change of sessions, and their session gets `ResumeDevice` once more.
- udevd: a new partition can become known up to two seconds late. When the program that has the lock of a disk closes it, udevd has a child
  read the partition table again. That takes the same lock, so events that waited for it are refused once more, and tried again with the
  next event of the disk or after 0.2 seconds, for which the timer may take a second more. Who needs the partition at once fails: after
  a factory reset by `systemd-repart` in the initrd, `systemd-cryptsetup@.service` says that the device "isn't active", and does not
  start. nixpkgs' test `systemd-repart.factory-reset` failed with that in 1 of 19 runs with C, and in 3 of 56 with ours, compiled without
  most optimizations. If the child has the lock 5 to 150 milliseconds longer it failed in 8 of 16 runs with C, and in 4 of 16 with ours.
- systemd-sleep: suspend-then-hibernate can take its own alarm for a key that somebody pressed, and then stays awake. The clock that wakes
  the machine knows whole seconds only, so it can be early, and a machine that resumes in less than a second notices (seen with C only).
- With SELinux: `SELinuxContextFromNet=` together with `SELinuxContext=` fails with "Invalid argument" (read). A context that cannot be
  set is always reported as "Operation not permitted" (read).
- journald: an entry with `MESSAGE=` ends the processing of its native datagram, further entries in it are lost. A sealed file that is
  closed and opened again within an epoch does not verify.
- networkd: `Pacing=` of `[FairQueueing]` is always off. Routes whose nexthop has `OnLink=yes` are removed and added again by a
  restart. `GenericRIO=` is sent as 255 if it is not set. Values of `VirtualQueues=`, `DefaultVirtualQueue=` and `Id=` that are too
  large are used in spite of the message. `Protocol=` of a `[Route]` is overridden by DHCPv4 and NDisc. An unknown type in
  `SendOption=` and its relatives, or a domain given twice in `[IPv6SendRA]`, discards the whole file. `IPv4LL=` has no effect
  without a `LinkLocalAddressing=` before it.
- resolved: on a CNAME loop the stub sends its reply twice (read).
- machinectl: `start` reports a failed job only with `--quiet`.
- systemd-ssh-proxy: without `$XDG_RUNTIME_DIR`, as in a system service, `ssh machine/NAME` fails and does not say why. The proxy asks the
  machined of the user first.
- vmspawn: with a console, `--console=headless` and `gui` excepted, the exit status is 0 even if QEMU is killed or a helper dies, and
  often there is no message either. `--ephemeral` with `--image-disk-type=virtio-scsi` fails, since nobody adds the SCSI controller.
  Storage that is added to a running machine as `virtio-blk`, the default, or `nvme` fails, as it gets no port that can be plugged.
  At the end the scope is not terminated, since the calls name the machine instead of the scope. It goes away with its last process.
- pcrlock: `lock-kernel-cmdline` measures a byte that is not UTF-8, such as 0xff, as 0xffff on x86 and as 0x00ff on AArch64.
- repart: `Flags=` with one of the lower 48 bits loses all flags without a message.
- homework: updating an active home of storage `subvolume` leaves `.identity` with the wrong owner, and later updates fail with
  `EOVERFLOW`. Homes on block devices cannot be resized.
- ukify: a kernel in the first format of LZ4, `lz4 -l`, is recognized, and then the library does not know it. The flag that a stub without symbols
  should have after they were removed (`IMAGE_FILE_LOCAL_SYMS_STRIPPED`) is never set.
- homectl: empty `--pkcs11-token-uri=` and `--fido2-device=` fail if the record has no `perMachine` section. At debug level it prints
  the whole record with its password hashes.
- importd: `io.systemd.Import.Pull` called without `more` returns the ID and then ends the transfer.
- updatectl: `--reboot update` reboots after a failure without an errno (read). A pending version that is not the newest ends `list`
  with a failed assertion.
- systemd-boot: `LoaderEntrySysFail` has no effect, since it is read after the default entry was chosen. One of the reasons it
  writes to `LoaderSysFailReason` is spelled `firmware-updare-failure`. `uki-url` with a relative name keeps the colon: `:foo.efi`
  becomes `http://host/dir//:foo.efi`. If the first header of a GPT is damaged the second one is not tried. With
  `reboot-for-bitlocker`, choosing Windows ends the boot loader if there is no TPM or no BitLocker, and also if the number of
  Windows' boot entry has a letter, since `Boot%04x` writes those in lower case. Nothing happens if the size of `BootOrder` is odd
  (read).
- systemd-stub: `StubPcrKernelParameters`, `StubPcrInitRDSysExts` and `StubPcrInitRDConfExts` are missing although something was
  measured, unless there are files of every kind that goes into this PCR: credentials for the image and for all images, for example.
- libsystemd: `sd_bus_open_with_description()` forgets the description if `$DBUS_STARTER_ADDRESS` is set. A D-Bus message with a header
  field that is not in the specification is dropped if the field has a struct in it, or an array of more than one element.
- libsystemd: `sd_json_dispatch_strv()` takes its flags for the errno if the field is neither an array nor a string. So without flags it
  returns 0 and leaves the list as it was, and it logs a warning in any case. `sd_json_variant_normalize()` also sorts arrays that contain
  something to normalize, two elements at a time, by the first of them if these are strings.
  Each comment counts as one line too many in the line numbers of `sd_varlink_idl_parse()`.
