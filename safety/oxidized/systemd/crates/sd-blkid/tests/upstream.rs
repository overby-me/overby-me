//! The tests of util-linux for libblkid, and for the programs that show most of what it finds, with ours in its place.

mod util_linux;

use util_linux::{Variant, assert_vm, check, interface};

const CACHE: &str = "the cache of the values of all devices, which systemd does not use";

fn run(what: &str, scripts: &[&str], absent: &[(&str, &[&str])], expected: [usize; 2]) {
    let libraries = || vec![("libblkid.so.1", interface("blkid_interface"))];
    let ours = Variant {
        libraries: libraries(),
        ..Variant::default()
    };
    let without = Variant {
        libraries: libraries(),
        environment: vec![("SD_BLKID_BROKEN", "1".into())],
    };
    check(what, scripts, &ours, &without, absent, expected);
}

#[test]
#[ignore = "needs $UTIL_LINUX_TESTS"]
fn images() {
    let scripts = [
        "blkid/low-probe",
        "blkid/lowprobe-pt",
        "blkid/output",
        "partx/partx-image",
        "wipefs/signatures",
        "wipefs/wipefs",
    ];
    let cached = [
        "blkid/output-value-cache",
        "blkid/output-udev-cache",
        "blkid/output-export-cache",
        "blkid/output-full-cache",
        "blkid/output-device-cache",
        "blkid/output-json-cache",
    ];
    run("images", &scripts, &[(CACHE, &cached)], [163, 157]);
}

#[test]
#[ignore = "needs $UTIL_LINUX_TESTS, and wants root in a virtual machine"]
fn devices() {
    assert_vm();
    let scripts = [
        "blkid/cache",
        "blkid/dm-err",
        "blkid/md-raid0-whole",
        "blkid/md-raid1-part",
        "blkid/md-raid1-whole",
        "blkid/offset",
        "blkid/options",
        "blkid/topology",
        "partx/partx",
    ];
    let absent: &[(&str, &[&str])] = &[
        (
            CACHE,
            &[
                "blkid/cache",
                "blkid/options-label",
                "blkid/options-list-one",
                "blkid/options-match-tag",
                "blkid/options-match-token",
            ],
        ),
        (
            "a list of all names, where systemd asks for one",
            &["blkid/options-list-filesystems"],
        ),
        (
            "fails with the library of util-linux as well, which knows that",
            &["blkid/md-raid1-part", "blkid/md-raid1-whole"],
        ),
        (
            "about ioctls, not about what is on the disk",
            &[
                "partx/partx-addpart",
                "partx/partx-delpart",
                "partx/partx-delete-non-existent",
                "partx/partx-add-existing",
            ],
        ),
    ];
    run("devices", &scripts, absent, [24, 12]);
}
