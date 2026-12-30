# Licenses

This is a work based on [systemd](https://github.com/systemd/systemd) 262.2: its C sources were rewritten in Rust in 2026, by Niclas Overby. So
it has the licenses of the sources that it comes from.

| What | License |
|-|-|
| Everything that nothing else is said about, `libsystemd.so.0` and `libudev.so.1` included | [LGPL-2.1-or-later](../LICENSE) |
| `crates/udev`: `systemd-udevd`, `udevadm` and the programs of udev | [GPL-2.0-or-later](GPL-2.0-or-later.txt) |
| `chid.rs`, computer hardware IDs | [BSD-3-Clause](BSD-3-Clause.txt) |
| `crates/sd-archive`, from libarchive, with a file of its tests | [BSD-2-Clause](../crates/sd-archive/LICENSE-libarchive) |
| `crates/sd-crypt-hash`, from libxcrypt | [BSD-2-Clause, 0BSD](../crates/sd-crypt-hash/LICENSE-libxcrypt), and LGPL-2.1-or-later |
| `crates/sd-pwquality`, from libpwquality | [BSD-3-Clause](../crates/sd-pwquality/LICENSE-libpwquality), but `cracklib.rs` and `dictionary.rs` LGPL-2.1-or-later |
| `crates/sd-xkb`, from libxkbcommon | [MIT, HPND](../crates/sd-xkb/LICENSE-libxkbcommon), and LGPL-2.1-or-later |
| `crates/sd-idn`, with data of Unicode | [Unicode-3.0](../crates/sd-idn/LICENSE-unicode) for `tables.rs`, LGPL-2.1-or-later for the rest |
| `crates/sd-basic/src/pcre2_util`: `unicode.rs` is in part from PCRE2, `tables.rs` has data of Unicode | [BSD-3-Clause](../crates/sd-basic/src/pcre2_util/LICENSE), [Unicode-3.0](../crates/sd-basic/src/pcre2_util/LICENSE-unicode), LGPL-2.1-or-later for the rest |
| `crates/sd-compress/src/zstd`, from libzstd | [BSD-3-Clause](../crates/sd-compress/src/zstd/LICENSE) |
| `crates/sd-compress/src/lz4_hc.rs`, from LZ4 | [BSD-2-Clause](../crates/sd-compress/src/LICENSE-lz4) |
| `crates/sd-luks`, from libcryptsetup | [GPL-2.0-or-later](GPL-2.0-or-later.txt), see [below](#cryptsetup) |
| `crates/sd-fido2/src/rust`, from libfido2, and `pcsc.rs` from pcsc-lite as well | [BSD-2-Clause](../crates/sd-fido2/LICENSE), [BSD-3-Clause](../crates/sd-fido2/LICENSE-pcsclite) |
| `crates/sd-http`: some functions are from curl | [LGPL-2.1-or-later](../LICENSE), and that of [curl](../crates/sd-http/src/LICENSE) |
| `crates/sd-pam`, from Linux-PAM | [LGPL-2.1-or-later](../LICENSE), and the first of the two of [Linux-PAM](../crates/sd-pam/src/LICENSE) |
| `crates/sd-pkcs11` and `crates/sd-driver-loader/src/pkcs11.rs`, from p11-kit | [BSD-3-Clause](../crates/sd-pkcs11/src/LICENSE) |
| `crates/ukify/src/pe`, from pefile, a module of Python | [MIT](../crates/ukify/src/pe/LICENSE) |

The field `license` in the `Cargo.toml` of a crate is what counts for its files, unless a file has a line `SPDX-License-Identifier` of its own.
Some files in `crates/udev` do, since upstream has them under the LGPL as well. Their code may be used without the rest of the crate.

The crates that `Cargo.lock` names have their own licenses. One of them can be used with version 3 of the LGPL and the GPL, but not with
version 2: `ring` (Apache-2.0 AND ISC), in `systemd-journal-remote`, `systemd-journal-upload`, `systemd-journal-gatewayd`, `systemd-report`,
`systemd-pull` and `systemd-imdsd`. These six programs can only be passed on under version 3 or later when they are compiled. With the build
option `CRYPTO=rust` it is not there. A crate like that must not get into `libsystemd.so.0` or `libudev.so.1`: programs under version 2 of the
GPL only could not use them any more.

The files of upstream's package that are installed next to the programs, such as units and the hardware database, come with
[upstream's licenses](https://github.com/systemd/systemd/blob/v262.2/LICENSES/README.md).

## cryptsetup

`crates/sd-luks` is a translation of libcryptsetup 2.8.8, whose code for LUKS is under version 2 or later of the GPL. Nothing has it unless
systemd is built with `$SYSTEMD_OPTION_CRYPTSETUP=rust`, and cargo does not even compile it. With that option **libsystemd-shared and all
programs, since they use that, are under version 2 or later of the GPL as a whole**. These are not, and must never have it in them, as programs
of others load them: `libsystemd.so.0`, `libudev.so.1`, and the modules for PAM and NSS. The package builds them without the option,
`package/install.nu` looks for symbols of that crate in them, and `tools/check-pure.nu` does in an installation.

`crates/sd-crypt` has the parts of libcryptsetup's work that are not about LUKS. It is LGPL-2.1-or-later and was first written without looking at the
files under the GPL. That does not hold for all of it any more: whoever wrote `sd-luks` had read them and changed this crate afterwards. These
changes, of 2026-12-30, are names of hashes, tags without dm-integrity, the option `allow_discards_keyed`, what a comparison with the library had
shown to be different, and functions that `sd-luks` calls. They were read again and none looks like a translation, but nobody has compared them with
the files under the GPL, so a review of the licenses should begin there. From now on, if you have read one of those files, your code belongs in `sd-luks`.

The files that `sd-luks` comes from carry these notices:

- Copyright (C) 2004 Jana Saout \<jana@saout.de\>
- Copyright (C) 2004-2007 Clemens Fruhwirth \<clemens@endorphin.org\>
- Copyright (C) 2009-2026 Red Hat, Inc. All rights reserved.
- Copyright (C) 2009-2026 Milan Broz
- Copyright (C) 2015-2026 Ondrej Kozina
- Copyright (C) 2016-2020 Ondrej Mosnacek

## Copyright

Upstream's sources carry these notices. Most of its files have none and belong to their many authors, who are in the history of its repository.
`crates/sd-blkid` and `crates/sd-fdisk` are translations from util-linux, whose notices are [below](#util-linux), and `libmount_util.rs`
and `mount_monitor.rs` follow its libmount. `crates/sd-basic/src/selinux` follows libselinux 3.11, which is in the public domain, and
`policy.rs` in there libsepol (LGPL-2.1-or-later).

- Copyright © 2000, 2005 Red Hat, Inc.
- Copyright © 2003-2005 Tresys Technology, LLC
- Copyright © 2004-2005 Trusted Computer Solutions, Inc.
- Copyright © 2003-2004 Greg Kroah-Hartman \<greg@kroah.com\>
- Copyright © 2003 Greg Kroah-Hartman \<greg@kroah.com\>
- Copyright © 2004 Chris Friesen \<chris_friesen@sympatico.ca\>
- Copyright © 2008 Alan Jenkins \<alan.christopher.jenkins@googlemail.com\>
- Copyright © 2009-2010 David Zeuthen \<zeuthen@gmail.com\>
- Copyright © 2009 Alan Jenkins \<alan-jenkins@tuffmail.co.uk\>
- Copyright © 2009 Canonical Ltd.
- Copyright © 2009 Scott James Remnant \<scott@netsplit.com\>
- Copyright © 2010-2017 Canonical
- Copyright © 2010 Maarten Lankhorst
- Copyright © 2010 - Maxim Levitsky
- Copyright © 2010 ProFUSION embedded systems
- Copyright © 2009-2025 Karel Zak \<kzak@redhat.com\>
- Copyright © 2011 ProFUSION embedded systems
- Copyright © 2012 B. Poettering
- Copyright © 2012 Holger Hans Peter Freyther
- Copyright © 2012 \<James.Bottomley@HansenPartnership.com\>
- Copyright © 2012 Roberto Sassu - Politecnico di Torino, Italy
- Copyright © 2013 Intel Corporation
- Copyright © 2013 Intel Corporation. All rights reserved.
- Copyright © 2013 Simon Peeters
- Copyright © 2014-2015 Intel Corporation. All rights reserved.
- Copyright © 2014 Axis Communications AB. All rights reserved.
- Copyright © 2014 Carlos Garnacho \<carlosg@gnome.org\>
- Copyright © 2014 Holger Hans Peter Freyther
- Copyright © 2014 Intel Corporation. All rights reserved.
- Copyright © 2014 Michael Marineau
- Copyright © 2014 Vinay Kulkarni \<kulkarniv@vmware.com\>
- Copyright © 2015-2017 Jason A. Donenfeld \<Jason@zx2c4.com\>. All Rights Reserved.
- Copyright © 2015 Werner Fink
- Copyright © 2016 BISDN GmbH. All rights reserved.
- Copyright © 2016 Canonical Ltd.
- Copyright © 2016 Djalal Harouni
- Copyright © 2016 Michael Karcher
- Copyright © 2016 Michal Soltys \<soltys@ziu.info\>
- Copyright © 2017 Felipe Sateler
- Copyright © 2017 Intel Corporation. All rights reserved.
- Copyright © 2017 Max Resch \<resch.max@gmail.com\>
- Copyright © 2018 Dell Inc.
- Copyright © 2019 Oracle and/or its affiliates.
- Copyright © 2019 VMware, Inc.
- Copyright © 2020 VMware, Inc.
- Copyright © 2026 The systemd Project
- Copyright (C) 1999, 2000 Tom Tromey
- Copyright (C) 1999 Tom Tromey
- Copyright (C) 2000-2002 Alan Cox \<alan@redhat.com\>
- Copyright (C) 2000 Red Hat, Inc.
- Copyright (C) 2002-2020 Jean Delvare \<jdelvare@suse.de\>
- Copyright (c) 2005 SUSE Linux Products GmbH, Germany
- Copyright (C) 2007-2022 Free Software Foundation, Inc.
- Copyright (c) 2009 Filippo Argiolas \<filippo.argiolas@gmail.com\>
- Copyright (c) 2012 Josh Triplett \<josh@joshtriplett.org\>
- Copyright (c) 2019, Linaro. All rights reserved.
- Copyright (C) 2020 Bastien Nocera \<hadess@hadess.net\>
- Copyright (c) 2024 Nikita Travkin \<nikita@trvn.ru\>
- Copyright (C) IBM Corp. 2003
- Copyright © IBM Corp. 2003
- Copyright © SUSE Linux Products GmbH, 2006
- Portions Copyright © 2004 David Zeuthen, \<david@fubar.dk\>

## util-linux

`crates/sd-blkid` is libblkid (LGPL-2.1-or-later) in Rust. The files of the C library carry these notices:

- Copyright © 1999, 2000, 2003 by Theodore Ts'o
- Copyright © 1999, 2001 by Andries Brouwer
- Copyright © 1999 by Andries Brouwer
- Copyright © 2000, 2001, 2003 Theodore Ts'o
- Copyright © 2001 Andreas Dilger
- Copyright © 2001 by Andreas Dilger
- Copyright © 2004-2008 Kay Sievers \<kay.sievers@vrfy.org\>
- Copyright © 2004 Kay Sievers \<kay.sievers@vrfy.org\>
- Copyright © 2005 Kay Sievers \<kay.sievers@vrfy.org\>
- Copyright © 2008-2009 Karel Zak \<kzak@redhat.com\>
- Copyright © 2008-2013 Karel Zak \<kzak@redhat.com\>
- Copyright © 2008 Karel Zak \<kzak@redhat.com\>
- Copyright © 2008 Kay Sievers \<kay.sievers@vrfy.org\>
- Copyright © 2009-2010 by Andreas Dilger \<adilger@sun.com\>
- Copyright © 2009 by Bastian Friedrich \<bastian.friedrich@collax.com\>
- Copyright © 2009 Corentin Chary \<corentincj@iksaif.net\>
- Copyright © 2009 Karel Zak \<kzak@redhat.com\>
- Copyright © 2009 Mike Hommey \<mh@glandium.org\>
- Copyright © 2009 Red Hat, Inc
- Copyright © 2009 Red Hat, Inc.
- Copyright © 2010 Andrew Nayenko \<resver@gmail.com\>
- Copyright © 2010 by Jiro SEKIBA \<jir@unicus.jp\>
- Copyright © 2010 Jeroen Oortwijn \<oortwijn@gmail.com\>
- Copyright © 2010 Karel Zak \<kzak@redhat.com\>
- Copyright © 2011 by Philipp Marek \<philipp.marek@linbit.com\>
- Copyright © 2012 Milan Broz \<gmazyland@gmail.com\>
- Copyright © 2013 Alejandro Martinez Ruiz \<alex@nowcomputing.com\>
- Copyright © 2013 Eric Sandeen \<sandeen@redhat.com\>
- Copyright © 2013 Karel Zak \<kzak@redhat.com\>
- Copyright © 2013 Rolf Fokkens \<rolf@fokkens.nl\>
- Copyright © 2014-2017 Pali Rohár \<pali.rohar@gmail.com\>
- Copyright © 2015 by Philipp Marek \<philipp.marek@linbit.com\>
- Copyright © 2016 Micron Technology, Inc
- Copyright © 2017 Hewlett Packard Enterprise Development LP
- Copyright © 2017 Rafał Miłecki \<rafal@milecki.pl\>
- Copyright © 2017 Red Hat, Inc
- Copyright © 2018-2024 Milan Broz \<gmazyland@gmail.com\>
- Copyright © 2018 by Kenneth Van Alstyne \<kvanals@kvanals.org\>
- Copyright © 2018 Harry Mallon \<hjmallon@gmail.com\>
- Copyright © 2018 Karel Zak \<kzak@redhat.com\>
- Copyright © 2018 Tony Asleson \<tasleson@redhat.com\>
- Copyright © 2018 Vaclav Dolezal \<vdolezal@redhat.com\>
- Copyright © 2020 Gao Xiang
- Copyright © 2020 Western Digital Corporation or its affiliates
- Copyright © 2022 Milan Broz \<gmazyland@gmail.com\>
- Copyright © 2025 Versity, Inc

`crates/sd-fdisk` is libfdisk (LGPL-2.1-or-later) in Rust, as far as systemd uses it. The files that it is from carry these notices:

- Copyright © 2007 Karel Zak \<kzak@redhat.com\>
- Copyright © 2012 Davidlohr Bueso \<dave@gnu.org\>
- Copyright © 2012 Karel Zak \<kzak@redhat.com\>

## acl

`crates/sd-basic/src/acl_util.rs` reads and writes lists as text like libacl 2.4.0 (LGPL-2.1-or-later). The files that this is from carry these notices:

- Copyright (C) 1999, 2000 Andreas Gruenbacher, \<andreas.gruenbacher@gmail.com\>
- Copyright (C) 1999, 2000, 2001 Andreas Gruenbacher, \<andreas.gruenbacher@gmail.com\>
- Copyright (C) 2003 Andreas Gruenbacher \<andreas.gruenbacher@gmail.com\>
- Copyright (C) 2023 Andreas Gruenbacher \<andreas.gruenbacher@gmail.com\>
