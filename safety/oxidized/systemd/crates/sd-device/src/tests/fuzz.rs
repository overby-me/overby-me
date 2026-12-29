//! Upstream's `fuzz-udev-database.c`, see `fuzz-harness`, and the messages of the kernel and udevd.

use crate::Device;
use fuzz_harness::{MemFile, Target};
use sd_basic::log::fuzz_setup_logging;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_udev_database() {
    fuzz_setup_logging();
    Target::new("fuzz-udev-database").run(|data| {
        let device = Device::new_aux();
        let _ = device.read_db_internal_filename(&MemFile::new(data).path());
    });
}

#[test]
#[ignore = "takes long"]
fn fuzz_uevent() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-uevent")
        .seeds([
            "ACTION=add\0DEVPATH=/devices/virtual/block/loop0\0SUBSYSTEM=block\0MAJOR=7\0MINOR=0\0DEVNAME=loop0\0\
             DEVTYPE=disk\0DISKSEQ=9\0SEQNUM=4242\0DEVMODE=0660\0DEVUID=0\0DEVGID=6\0",
            "ACTION=change\0DEVPATH=/devices/virtual/net/lo\0SUBSYSTEM=net\0INTERFACE=lo\0IFINDEX=1\0SEQNUM=1\0\
             USEC_INITIALIZED=12345678\0ID_BUS=pci\0TAGS=:systemd:seat:\0CURRENT_TAGS=:systemd:\0DEVLINKS=/dev/a /dev/b\0\
             UDEV_DATABASE_VERSION=1\0DRIVER=foo\0DEVPATH_OLD=/devices/virtual/net/old\0SYNTH_UUID=0\0",
        ])
        .run(|data| {
            let Ok(device) = Device::new_from_nulstr(data) else {
                return;
            };
            let _ = device.syspath();
            let _ = device.devname();
            let _ = device.devnum();
            let _ = device.action();
            let _ = device.seqnum();
        });
}
