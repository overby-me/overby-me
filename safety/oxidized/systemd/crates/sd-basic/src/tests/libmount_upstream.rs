//! util-linux' tests of libmount, as far as they are about what we read: its files, and what it says that is in them. Its test programs are linked with
//! the static library, so ours cannot take its place. `$UTIL_LINUX_TESTS` is what `unit-tests/util-linux.nix` builds.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use super::*;

/// The fields of each file system by their names, as `mnt_fs_print_debug()` prints them
type Printed = Vec<BTreeMap<String, String>>;

fn tests() -> PathBuf {
    std::env::var_os("UTIL_LINUX_TESTS")
        .expect("$UTIL_LINUX_TESTS is not set")
        .into()
}

fn file(name: &str) -> PathBuf {
    tests().join("src/tests/ts/libmount/files").join(name)
}

fn expected(case: &str) -> String {
    let path = tests().join("src/tests/expected/libmount").join(case);
    std::fs::read_to_string(path).unwrap()
}

/// `ignored` are the fields that ours has not.
fn printed(text: &str, ignored: &[&str]) -> Printed {
    let mut l = Printed::new();
    for line in text.lines() {
        if line.starts_with("------ fs:") {
            l.push(BTreeMap::new());
        } else if let (Some(fs), Some((name, value))) = (l.last_mut(), line.split_once(':'))
            // A comment can have several lines.
            && name.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
            && !ignored.contains(&name)
        {
            fs.insert(name.to_owned(), value.trim_start().to_owned());
        }
    }
    l
}

fn ours(l: &[MountFs], is_mountinfo: bool) -> Printed {
    let row = |fs: &MountFs| {
        let number = |n: i32| if n == 0 { String::new() } else { n.to_string() };
        let mut fields = vec![
            ("source", fs.source.clone()),
            ("target", fs.target.clone()),
            ("fstype", fs.fstype.clone()),
            ("optstr", fs.options()),
            ("freq", number(fs.freq)),
            ("pass", number(fs.passno)),
        ];
        if is_mountinfo {
            let (major, minor) = (libc::major(fs.devno), libc::minor(fs.devno));
            let optional = Some(&fs.optional_fields).filter(|s| !s.is_empty());
            fields.extend([
                (
                    "optional-fields",
                    optional.map_or(String::new(), |s| format!("'{s}'")),
                ),
                ("VFS-optstr", fs.vfs_options.clone()),
                ("FS-opstr", fs.fs_options.clone()),
                ("root", fs.root.clone()),
                ("id", number(fs.id)),
                ("parent", number(fs.parent)),
                ("devno", format!("{major}:{minor}")),
            ]);
        }
        let fields = fields.into_iter();
        // A source can be there and empty.
        let fields = fields.filter(|(name, value)| *name == "source" || !value.is_empty());
        fields
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    };
    l.iter().map(row).collect()
}

/// 5 of the 15 cases of `tests/ts/libmount/tabfiles`. The one for /proc/swaps is in crates/shutdown.
#[test]
#[ignore = "needs $UTIL_LINUX_TESTS"]
fn files() {
    // Which option belongs to what is only asked of mounts, and nobody wants comments.
    const OF_FSTAB: &[&str] = &["VFS-optstr", "FS-opstr", "user-optstr", "comment"];
    for (case, name) in [
        ("tabfiles-parse-fstab-full", "fstab.comment"),
        ("tabfiles-parse-fstab-broken", "fstab.broken"),
        ("tabfiles-parse-mtab", "mtab"),
        ("tabfiles-parse-mountinfo", "mountinfo"),
        ("tabfiles-parse-mountinfo-nosrc", "mountinfo_nosrc"),
    ] {
        let is_mountinfo = name.starts_with("mountinfo");
        // What the propagation is follows from the optional fields.
        let ignored = if is_mountinfo {
            &["propagation"]
        } else {
            OF_FSTAB
        };
        let expected = printed(&expected(case), ignored);
        assert!(!expected.is_empty(), "{case}");

        let mut command = Command::new(tests().join("bin/test_mount_tab"));
        let output = command.arg("--parse").arg(file(name)).output().unwrap();
        let theirs = printed(&String::from_utf8(output.stdout).unwrap(), ignored);
        assert_eq!(theirs, expected, "{case} with libmount");

        let data = std::fs::read(file(name)).unwrap();
        let l = if is_mountinfo {
            parse_mountinfo_data(&data)
        } else {
            parse_fstab_data(&data)
        };
        let ours = ours(&l, is_mountinfo);
        for (ours, expected) in ours.iter().zip(&expected) {
            assert_eq!(ours, expected, "{case}");
        }
        assert_eq!(ours.len(), expected.len(), "{case}");
    }
}

/// What once broke libmount, from `tests/ts/fuzzers`
#[test]
#[ignore = "needs $UTIL_LINUX_TESTS"]
fn findings_of_its_fuzzer() {
    let dir = tests().join("src/tests/ts/fuzzers/test_mount_fuzz_files");
    let files = dir.read_dir().unwrap();
    let data = files.map(|f| std::fs::read(f.unwrap().path()).unwrap());
    let n = data.inspect(|d| drop(parse_mountinfo_data(d))).count();
    assert_eq!(n, 1);
}

/// `optstr --flags`, but for the options that are not for the kernel, and `optlist --get-flg` for the kernel
#[test]
#[ignore = "needs $UTIL_LINUX_TESTS"]
fn flags() {
    for (case, options) in [
        (
            "optstr-flags",
            "aaa,bbb=BBB,x-foo,ccc,user=kzak,nodev,noexec,nosuid,loop=/dev/loop0",
        ),
        ("optlist-get-flg-linux", "noexec,noauto,user,defaults"),
    ] {
        let expected = expected(case);
        let line = expected.lines().next().unwrap();
        let number = line.rsplit_once("0x").unwrap().1;
        let expected = u64::from_str_radix(number, 16).unwrap();
        let flags = mount_options_to_flags(options).bits();
        assert_eq!(flags, expected, "{case}");
    }
}

/// The four files that `tests/ts/libmount/update` gets from mounting, moving, mounting again with other options, and unmounting
#[test]
#[ignore = "needs $UTIL_LINUX_TESTS"]
fn utab() {
    const NAMES: [&str; 4] = ["foo", "bar", "xyz", "proc"];
    for (case, targets, options) in [
        (
            "update-utab-mount",
            ["/mnt/foo", "/mnt/bar", "/mnt/xyz", "/proc"],
            ["", "user", "loop=/dev/loop0,uhelper=hal", "user"],
        ),
        (
            "update-utab-move",
            ["/mnt/foo", "/mnt/newbar", "/mnt/newxyz", "/proc"],
            ["", "user", "loop=/dev/loop0,uhelper=hal", "user"],
        ),
        (
            "update-utab-remount",
            ["/mnt/foo", "/mnt/newbar", "/mnt/newxyz", "/proc"],
            ["", "user", "user", "user"],
        ),
        (
            "update-utab-umount",
            ["/mnt/foo", "/mnt/newbar", "/mnt/newxyz", "/proc"],
            ["", "", "user", ""],
        ),
    ] {
        let sources = ["/dev/sda1", "/dev/sdb1", "/dev/sda2", "none"];
        let table = sources.iter().zip(targets).enumerate();
        let table = table.map(|(i, (source, target))| {
            format!("{} 1 8:{i} / {target} rw - ext3 {source} rw\n", i + 10)
        });
        let mut l = parse_mountinfo_data(table.collect::<String>().as_bytes());
        merge_utab(&mut l, expected(case).as_bytes());
        for ((fs, options), name) in l.iter().zip(options).zip(NAMES) {
            assert_eq!(fs.user_options, options, "{case}: {name}");
        }
    }
}
