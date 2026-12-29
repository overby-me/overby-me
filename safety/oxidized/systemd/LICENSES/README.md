# Licenses

This is a work based on [systemd](https://github.com/systemd/systemd) 262.2: its C sources were rewritten in Rust in 2026, by Niclas Overby. So
it has the licenses of the sources that it comes from.

| What | License |
|-|-|
| Everything that nothing else is said about, `libsystemd.so.0` and `libudev.so.1` included | [LGPL-2.1-or-later](../LICENSE) |
| `crates/udev`: `systemd-udevd`, `udevadm` and the programs of udev | [GPL-2.0-or-later](GPL-2.0-or-later.txt) |
| `chid.rs`, computer hardware IDs | [BSD-3-Clause](BSD-3-Clause.txt) |
| `crates/sd-journal/src/compress/zstd`, from libzstd | [BSD-3-Clause](../crates/sd-journal/src/compress/zstd/LICENSE) |

The field `license` in the `Cargo.toml` of a crate is what counts for its files, unless a file has a line `SPDX-License-Identifier` of its own.
Some files in `crates/udev` do, since upstream has them under the LGPL as well. Their code may be used without the rest of the crate.

The crates that `Cargo.lock` names have their own licenses. One of them can be used with version 3 of the LGPL and the GPL, but not with
version 2: `ring` (Apache-2.0 AND ISC), in `systemd-journal-remote`, `systemd-journal-upload`, `systemd-journal-gatewayd` and `systemd-report`. These
four programs can only be passed on under version 3 or later when they are compiled. A crate like that must not get into
`libsystemd.so.0` or `libudev.so.1`: programs under version 2 of the GPL only could not use them any more.

The files of upstream's package that are installed next to the programs, such as units and the hardware database, come with
[upstream's licenses](https://github.com/systemd/systemd/blob/v262.2/LICENSES/README.md).

## Copyright

Upstream's sources carry these notices. Most of its files have none and belong to their many authors, who are in the history of its repository.
The checks for file systems and partition tables in `crates/sd-dissect` follow libblkid and libfdisk of util-linux (LGPL-2.1-or-later), and
`libmount_util.rs` and `mount_monitor.rs` follow its libmount.

- Copyright © 2000, 2005 Red Hat, Inc.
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
