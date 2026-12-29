//! The same tables for libmount and for our parsers. `$LIBMOUNT` is the path of libmount.so.1.

use std::ffi::{CStr, CString, c_char, c_int, c_ulong, c_void};
use std::ptr::null_mut;

use super::*;
use crate::dlfcn_util::Library;
use crate::dlsym_table;
use crate::log::LOG_ERR;

dlsym_table! {
    struct LibMount("libmount.so.1", without note) {
        mnt_free_iter: fn(*mut c_void),
        mnt_fs_get_devno: fn(*mut c_void) -> libc::dev_t,
        mnt_fs_get_freq: fn(*mut c_void) -> c_int,
        mnt_fs_get_fstype: fn(*mut c_void) -> *const c_char,
        mnt_fs_get_id: fn(*mut c_void) -> c_int,
        mnt_fs_get_optional_fields: fn(*mut c_void) -> *const c_char,
        mnt_fs_get_options: fn(*mut c_void) -> *const c_char,
        mnt_fs_get_parent_id: fn(*mut c_void) -> c_int,
        mnt_fs_get_passno: fn(*mut c_void) -> c_int,
        mnt_fs_get_root: fn(*mut c_void) -> *const c_char,
        mnt_fs_get_source: fn(*mut c_void) -> *const c_char,
        mnt_fs_get_target: fn(*mut c_void) -> *const c_char,
        mnt_get_builtin_optmap: fn(c_int) -> *const c_void,
        mnt_new_iter: fn(c_int) -> *mut c_void,
        mnt_new_table: fn() -> *mut c_void,
        mnt_optstr_get_flags: fn(*const c_char, *mut c_ulong, *const c_void) -> c_int,
        mnt_table_next_fs: fn(*mut c_void, *mut c_void, *mut *mut c_void) -> c_int,
        mnt_table_parse_fstab: fn(*mut c_void, *const c_char) -> c_int,
        mnt_table_parse_mtab: fn(*mut c_void, *const c_char) -> c_int,
        mnt_unref_table: fn(*mut c_void),
    }
}

const MNT_ITER_FORWARD: c_int = 0;
const MNT_LINUX_MAP: c_int = 1;

/// The numbers of a table, and its strings.
type Row = ([i64; 5], [String; 6]);

fn row(fs: &MountFs) -> Row {
    (
        [
            fs.id.into(),
            fs.parent.into(),
            fs.devno as i64,
            fs.freq.into(),
            fs.passno.into(),
        ],
        [
            fs.source.clone(),
            fs.target.clone(),
            fs.root.clone(),
            fs.fstype.clone(),
            fs.optional_fields.clone(),
            fs.options(),
        ],
    )
}

fn theirs(
    lib: &LibMount,
    parse: unsafe extern "C" fn(*mut c_void, *const c_char) -> c_int,
    path: &CStr,
) -> Vec<Row> {
    let string = |get: unsafe extern "C" fn(*mut c_void) -> *const c_char, fs| {
        // SAFETY: an entry of the table below.
        let s = unsafe { get(fs) };
        if s.is_null() {
            return String::new();
        }
        // SAFETY: a string that belongs to the entry.
        unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
    };
    // SAFETY: it takes nothing.
    let table = unsafe { (lib.mnt_new_table)() };
    // SAFETY: a valid direction.
    let iter = unsafe { (lib.mnt_new_iter)(MNT_ITER_FORWARD) };
    // SAFETY: a new table, and a string.
    assert_eq!(unsafe { parse(table, path.as_ptr()) }, 0);
    let mut rows = Vec::new();
    let mut fs = null_mut();
    // SAFETY: the table and its iterator are valid.
    while unsafe { (lib.mnt_table_next_fs)(table, iter, &raw mut fs) } == 0 {
        // SAFETY: all of these read a field of an entry.
        let numbers = unsafe {
            [
                (lib.mnt_fs_get_id)(fs).into(),
                (lib.mnt_fs_get_parent_id)(fs).into(),
                (lib.mnt_fs_get_devno)(fs) as i64,
                (lib.mnt_fs_get_freq)(fs).into(),
                (lib.mnt_fs_get_passno)(fs).into(),
            ]
        };
        let strings = [
            lib.mnt_fs_get_source,
            lib.mnt_fs_get_target,
            lib.mnt_fs_get_root,
            lib.mnt_fs_get_fstype,
            lib.mnt_fs_get_optional_fields,
            lib.mnt_fs_get_options,
        ];
        rows.push((numbers, strings.map(|get| string(get, fs))));
    }
    // SAFETY: nobody else has the iterator.
    unsafe { (lib.mnt_free_iter)(iter) };
    // SAFETY: nor the table.
    unsafe { (lib.mnt_unref_table)(table) };
    rows
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    fn options(&mut self, from: &[&str]) -> String {
        let n = 1 + self.below(4);
        let l: Vec<_> = (0..n).map(|_| self.pick(from)).collect();
        l.join(",")
    }
}

/// None are equal but for slashes: libmount ignores those, except for a list of file systems without a device.
const SOURCES: &[&str] = &[
    "/dev/sda1",
    "/dev/mapper/a-b",
    "tmpfs",
    "none",
    "a\\040b",
    "UUID=1234",
    "PARTLABEL=x",
    "foo=bar",
    "//host/share",
    "x\\134y\\012z\\011",
    "\u{e9}",
];
const TARGETS: &[&str] = &[
    "/", "/a", "/a/", "//a//b", "/a/b", "/a/./b", "/a\\040b", "/a\\04", "/a\\999",
];
const ROOTS: &[&str] = &["/", "/a", "/sub/vol"];
const TYPES: &[&str] = &["ext4", "tmpfs", "nfs4", "fuse.sshfs", "proc"];
const KERNEL_OPTIONS: &[&str] = &[
    "rw",
    "ro",
    "relatime",
    "nosuid",
    "size=4m",
    "a\\054b",
    "errors=remount-ro",
];
const USER_OPTIONS: &[&str] = &[
    "_netdev",
    "x-foo=a\\040b",
    "user",
    "loop=/dev/loop0",
    "ro",
    "nofail",
    "x-systemd.requires=/a\\040b",
    "comment=x",
    "uhelper=udisks2",
    "nosuid",
];

fn mountinfo(random: &mut Random) -> String {
    let mut table = String::new();
    for id in 1..2 + random.below(8) {
        let source = random.pick(SOURCES);
        table += &format!(
            "{id} {} {}:{} {} {} {} {}- {} {} {}\n",
            random.below(9),
            random.below(3),
            random.below(300),
            random.pick(ROOTS),
            random.pick(TARGETS),
            random.options(KERNEL_OPTIONS),
            random.pick(&["", "shared:1 ", "master:2 shared:4 "]),
            random.pick(TYPES),
            if random.one_in(8) { "" } else { source },
            random.options(KERNEL_OPTIONS),
        );
        if random.one_in(20) {
            table += random.pick(&[
                "\n",
                "garbage\n",
                "# comment\n",
                "1 2 3\n",
                "99 1 x:y / / rw - a b rw\n",
            ]);
        }
    }
    table
}

/// Lines about mounts that are there, more or less.
fn utab(random: &mut Random, mounts: &[MountFs]) -> String {
    let mangle = |s: &str| {
        s.replace('\\', "\\134")
            .replace(' ', "\\040")
            .replace('\n', "\\012")
            .replace('\t', "\\011")
    };
    let mut table = String::new();
    for _ in 0..random.below(8) {
        let fs = &mounts[random.below(mounts.len())];
        let mut words = vec![
            format!("SRC={}", mangle(&fs.source)),
            format!("TARGET={}", mangle(&fs.target)),
            format!("ROOT={}", mangle(&fs.root)),
        ];
        if random.one_in(4) {
            words[0] = format!("SRC={}", random.pick(SOURCES));
        }
        if random.one_in(4) {
            words[1] = format!("TARGET={}", random.pick(TARGETS));
        }
        if !random.one_in(4) {
            words.push(format!("OPTS={}", random.options(USER_OPTIONS)));
        }
        if random.one_in(4) {
            words.push("ATTRS=x=y".into());
        }
        if random.one_in(2) {
            words.push(format!("ID={}", random.below(10)));
        }
        if random.one_in(3) {
            words.push(format!("UNIQID={}", 0x8000_0000 + random.below(10)));
        }
        if random.one_in(8) {
            words.push(
                random
                    .pick(&[
                        "BINDSRC=/x",
                        "NEW=value",
                        "OPTS=twice",
                        "=",
                        "SRC=",
                        "ID=x",
                        "ID=3x",
                        "ID=-1",
                        "x\ty",
                    ])
                    .into(),
            );
        }
        if random.one_in(12) {
            words.remove(random.below(words.len()));
        }
        for i in 1..words.len() {
            words.swap(i, random.below(i + 1));
        }
        table += &words.join(random.pick(&[" ", " ", "  "]));
        table += random.pick(&[
            "\n", "\n", "\n", "\n", "\n", " \n", "\r\n", "\n\n", "\n#x\n",
        ]);
    }
    if random.one_in(10) {
        table.pop();
    }
    table
}

fn fstab(random: &mut Random) -> String {
    let mut table = String::new();
    for _ in 0..random.below(8) {
        let words = [
            random.pick(SOURCES),
            random.pick(TARGETS),
            random.pick(TYPES),
            &random.options(USER_OPTIONS),
            random.pick(&[
                "0",
                "1",
                "+1",
                "-1",
                "x",
                "1x",
                "4294967297",
                "99999999999999999999",
                "0x1",
                "01",
            ]),
            random.pick(&["0", "1", "2", "-2", "2 rest", "2x", "99999999999", "#x"]),
        ];
        let n = if random.one_in(3) { random.below(6) } else { 6 };
        table += random.pick(&["", "", " ", "\t"]);
        table += &words[..n].join(random.pick(&[" ", "\t", "  ", " \t "]));
        table += random.pick(&[
            "\n",
            "\n",
            "\n",
            "\n",
            " \n",
            "\r\n",
            "\n\n",
            "\n#x\n",
            "\n  # x y z\n",
            "\0\n",
            "\0x\n",
        ]);
    }
    if random.one_in(10) {
        table.pop();
    }
    table
}

fn library() -> &'static LibMount {
    let path = std::env::var("LIBMOUNT").expect("LIBMOUNT is not set");
    // The table finds what is loaded already by its soname.
    Library::open(&path).unwrap();
    LibMount::get(LOG_ERR).unwrap()
}

/// Runs itself again with an environment that names another utab.
#[test]
#[ignore = "needs $LIBMOUNT"]
fn same_mounts_as_libmount() {
    const N: usize = 50_000;
    let lib = library();
    let Some(utab_path) = std::env::var_os("LIBMOUNT_UTAB") else {
        let dir = std::env::temp_dir().join(format!("libmount-oracle.{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let status = std::process::Command::new("/proc/self/exe")
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("libmount_util::oracle::same_mounts_as_libmount")
            .env("LIBMOUNT_UTAB", dir.join("utab"))
            .status()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(status.success());
        return;
    };

    let mountinfo_path = std::path::Path::new(&utab_path).with_file_name("mountinfo");
    let path = CString::new(mountinfo_path.to_str().unwrap()).unwrap();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut n_mounts, mut n_merged) = (0, 0);
    for _ in 0..N {
        let info = mountinfo(&mut random);
        let mut mounts = parse_mountinfo_data(info.as_bytes());
        let utab = utab(&mut random, &mounts);
        std::fs::write(&mountinfo_path, &info).unwrap();
        std::fs::write(&utab_path, &utab).unwrap();
        merge_utab(&mut mounts, utab.as_bytes());
        n_mounts += mounts.len();
        n_merged += mounts
            .iter()
            .filter(|fs| !fs.user_options.is_empty())
            .count();
        let ours: Vec<_> = mounts.iter().map(row).collect();
        let theirs = theirs(lib, lib.mnt_table_parse_mtab, &path);
        assert_eq!(ours, theirs, "\n{info}\n{utab}");
    }
    println!("{N} tables, {n_mounts} mounts, {n_merged} of them with options from utab");

    // And what is really mounted here.
    std::fs::write(&utab_path, "").unwrap();
    let ours: Vec<_> = libmount_parse_with_utab()
        .unwrap()
        .iter()
        .map(row)
        .collect();
    assert_eq!(
        ours,
        theirs(lib, lib.mnt_table_parse_mtab, c"/proc/self/mountinfo")
    );

    // The devices of this machine as the root file system, and one that does not exist: then the kernel's command line counts.
    let partitions = std::fs::read_to_string("/proc/partitions").unwrap();
    let devices = partitions.lines().skip(2).map(|l| {
        let mut words = l.split_ascii_whitespace();
        format!("{}:{}", words.next().unwrap(), words.next().unwrap())
    });
    for device in devices.chain(["0:77".into(), "4095:7".into()]) {
        let info = format!(
            "1 1 {device} / / rw - btrfs /dev/root rw\n2 1 0:9 / /a rw - tmpfs /dev/root rw\n"
        );
        std::fs::write(&mountinfo_path, &info).unwrap();
        let ours: Vec<_> = parse_mountinfo_data(info.as_bytes())
            .iter()
            .map(row)
            .collect();
        println!("{device} is {}", ours[0].1[0]);
        assert_eq!(ours, theirs(lib, lib.mnt_table_parse_mtab, &path));
    }
}

#[test]
#[ignore = "needs $LIBMOUNT"]
fn same_fstab_as_libmount() {
    const N: usize = 50_000;
    let lib = library();
    let file = std::env::temp_dir().join(format!("fstab-oracle.{}", std::process::id()));
    let path = CString::new(file.to_str().unwrap()).unwrap();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut n_lines = 0;
    for _ in 0..N {
        let table = fstab(&mut random);
        std::fs::write(&file, &table).unwrap();
        let ours: Vec<_> = parse_fstab_data(table.as_bytes()).iter().map(row).collect();
        n_lines += ours.len();
        assert_eq!(
            ours,
            theirs(lib, lib.mnt_table_parse_fstab, &path),
            "\n{table:?}"
        );
    }
    std::fs::remove_file(&file).unwrap();
    println!("{N} files, {n_lines} valid lines");
}

#[test]
#[ignore = "needs $LIBMOUNT"]
fn same_flags_as_libmount() {
    let lib = library();
    // SAFETY: a map that the library has.
    let map = unsafe { (lib.mnt_get_builtin_optmap)(MNT_LINUX_MAP) };
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let names: Vec<_> = LINUX_MAP
        .iter()
        .map(|(name, ..)| *name)
        .chain(["foo", "ro=x", "x-ro"])
        .collect();
    for _ in 0..100_000 {
        let options = random.options(&names);
        let text = CString::new(options.as_str()).unwrap();
        let mut theirs = 0;
        // SAFETY: a string, a variable of ours, and a map of the library.
        let r = unsafe { (lib.mnt_optstr_get_flags)(text.as_ptr(), &raw mut theirs, map) };
        assert_eq!(
            (r, theirs),
            (0, mount_options_to_flags(&options).bits()),
            "{options}"
        );
    }
}
