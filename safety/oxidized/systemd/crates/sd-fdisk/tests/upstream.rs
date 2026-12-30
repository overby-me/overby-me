//! The tests of util-linux for libfdisk, fdisk and sfdisk, with ours for GUID partition tables. The rest of libfdisk is that of util-linux, as nothing of
//! ours takes its place: questions, scripts, messages, and the partition tables of DOS and others.

#[path = "../../sd-blkid/tests/util_linux/mod.rs"]
mod util_linux;

use util_linux::{Variant, assert_vm, check, interface, tests};

const OTHERS: &str =
    "other partition tables, of which systemd-repart only knows that they are there";

fn run(what: &str, scripts: &[&str], absent: &[(&str, &[&str])], expected: [usize; 2]) {
    let libraries = || {
        vec![
            ("libfdisk.so.1", tests().join("lib-fdisk/libfdisk.so.1")),
            ("libblkid.so.1", interface("blkid_interface")),
        ]
    };
    let ours = Variant {
        libraries: libraries(),
        environment: vec![("SD_FDISK_INTERFACE", interface("fdisk_interface").into())],
    };
    let without = Variant {
        libraries: libraries(),
        ..Variant::default()
    };
    check(what, scripts, &ours, &without, absent, expected);
}

#[test]
#[ignore = "needs $UTIL_LINUX_TESTS"]
fn images() {
    let scripts = [
        "fdisk/bsd",
        "fdisk/gpt",
        "fdisk/id",
        "fdisk/mbr-dos-mode",
        "fdisk/oddinput",
        "fdisk/resize",
        "fdisk/sunlabel",
        "libfdisk/gpt",
        "libfdisk/mkpart",
        "libfdisk/mkpart-full",
    ];
    let absent: &[(&str, &[&str])] = &[
        (
            OTHERS,
            &[
                "fdisk/bsd*",
                "fdisk/id*",
                "fdisk/mbr-dos-mode*",
                "fdisk/oddinput*",
                "fdisk/sunlabel*",
                "libfdisk/mkpart-mbr*",
                "libfdisk/mkpart-full-mbr*",
            ],
        ),
        (
            "compares nothing, but the next ones do",
            &["fdisk/gpt-create-partitions"],
        ),
    ];
    run("images", &scripts, absent, [52, 18]);
}

#[test]
#[ignore = "needs $UTIL_LINUX_TESTS, and wants root in a virtual machine"]
fn devices() {
    assert_vm();
    let scripts = [
        "fdisk/align-512-4K",
        "fdisk/align-512-4K-63",
        "fdisk/align-512-4K-md",
        "fdisk/align-512-512",
        "fdisk/align-512-512-topology",
        "fdisk/gpt-resize",
        "fdisk/mbr-logical-ebr-gap",
        "fdisk/mbr-nondos-mode",
        "fdisk/mbr-sort",
        "sfdisk/dos",
        "sfdisk/dump",
        "sfdisk/gpt",
        "sfdisk/movedata",
        "sfdisk/resize",
        "sfdisk/script",
        "sfdisk/wipe",
    ];
    let absent: &[(&str, &[&str])] = &[
        (
            OTHERS,
            &[
                "fdisk/align-*",
                "fdisk/mbr-*",
                "sfdisk/dos-*",
                "sfdisk/movedata-*",
                "sfdisk/resize-dos-*",
                "sfdisk/wipe-fs-to-dos",
            ],
        ),
        (
            "scripts that do not get as far as a table",
            &["sfdisk/script-broken-*"],
        ),
        (
            "sorts partitions, which systemd never does",
            &["sfdisk/gpt-reorder"],
        ),
    ];
    run("devices", &scripts, absent, [106, 40]);
}
