//! The same lists for libacl and ours, and the same files for upstream's acl-util.c and ours. `$LIBACL_TESTS` is what
//! `unit-tests/acl.nix` builds, `$LIBSYSTEMD_SHARED` upstream's libsystemd-shared, and `$NSS_WRAPPER` the library of
//! that name, which makes up users. `$N` is how many of each kind, `$SEED` is for others.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::ptr::{null, null_mut};

use super::*;
use crate::dlfcn_util::Library;
use crate::dlsym_table;
use crate::log::LOG_ERR;

type CAcl = *mut c_void;

dlsym_table! {
    struct LibAcl("libacl.so.1", without note) {
        __acl_from_xattr: fn(*const u8, usize) -> CAcl,
        __acl_to_xattr: fn(*const c_void, *mut usize) -> *mut u8,
        acl_free: fn(*mut c_void) -> c_int,
        acl_from_text: fn(*const c_char) -> CAcl,
        acl_set_file: fn(*const c_char, c_int, CAcl) -> c_int,
        acl_to_any_text: fn(CAcl, *const c_char, c_char, c_int) -> *mut c_char,
    }
}

dlsym_table! {
    struct Shared("libsystemd-shared-262.so", without note) {
        acl_search_groups: fn(*const c_char, *mut *mut *mut c_char) -> c_int,
        acls_for_file: fn(*const c_char, c_int, CAcl, *mut CAcl) -> c_int,
        add_base_acls_if_needed: fn(*mut CAcl, *const c_char) -> c_int,
        devnode_acl: fn(c_int, *const c_void) -> c_int,
        dlopen_libacl: fn(c_int) -> c_int,
        fd_acl_make_read_only: fn(c_int) -> c_int,
        fd_acl_make_writable: fn(c_int) -> c_int,
        fd_add_uid_acl_permission: fn(c_int, u32, u32) -> c_int,
        parse_acl: fn(*const c_char, *mut CAcl, *mut CAcl, *mut CAcl, bool) -> c_int,
        set_new: fn(*const c_void) -> *mut c_void,
        set_put: fn(*mut c_void, *const c_void) -> c_int,
    }
}

const TYPE_ACCESS: c_int = 0x8000;
const TYPE_DEFAULT: c_int = 0x4000;
const TEXT_ABBREVIATE: c_int = 0x10;

/// Names that have to be quoted, or look like numbers
const NAMES: &[(&str, u32)] = &[
    ("root", 0),
    ("two words", 1001),
    ("a,b", 1002),
    ("domain\\user", 1003),
    ("domain\\12345", 1004),
    ("tab\there", 1005),
    ("1000", 7),
    ("0x10", 8),
    ("-5", 9),
    ("#x", 10),
    ("user", 11),
    ("\\", 12),
    ("nobody", 65534),
    ("x", 4_294_967_294),
];

struct Random(u64);

impl Random {
    fn new() -> Self {
        let seed = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        Self(0x9e37_79b9_7f4a_7c15 ^ (seed << 17))
    }

    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn of<'a, T: ?Sized>(&mut self, choices: &[&'a T]) -> &'a T {
        choices[self.below(choices.len())]
    }
}

fn rounds(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

/// Runs the test in a process whose users and groups are [`NAMES`]. `false` if this is that one.
fn elsewhere(test: &str) -> bool {
    if std::env::var_os("NSS_WRAPPER_PASSWD").is_some() {
        return false;
    }
    let wrapper = std::env::var_os("NSS_WRAPPER").expect("$NSS_WRAPPER is not set");
    let dir = std::env::temp_dir().join(format!("acl-oracle-{test}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lines =
        |f: fn(&str, u32) -> String| NAMES.iter().map(|(n, id)| f(n, *id)).collect::<String>();
    let users = lines(|n, id| format!("{n}:x:{id}:{id}::/:/\n"));
    std::fs::write(dir.join("passwd"), users).unwrap();
    std::fs::write(dir.join("group"), lines(|n, id| format!("{n}:x:{id}:\n"))).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("acl_util::oracle::{test}"),
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env("LD_PRELOAD", wrapper)
        .env("NSS_WRAPPER_PASSWD", dir.join("passwd"))
        .env("NSS_WRAPPER_GROUP", dir.join("group"))
        .status()
        .unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(status.success());
    true
}

fn libacl() -> &'static LibAcl {
    let tests = std::env::var("LIBACL_TESTS").expect("$LIBACL_TESTS is not set");
    Library::open(&format!("{tests}/lib/libacl.so.1")).unwrap();
    LibAcl::get(LOG_ERR).unwrap()
}

fn shared() -> &'static Shared {
    let path = std::env::var("LIBSYSTEMD_SHARED").expect("$LIBSYSTEMD_SHARED is not set");
    Library::open(&path).unwrap();
    let shared = Shared::get(LOG_ERR).unwrap();
    // SAFETY: it takes a level for messages.
    assert!(unsafe { (shared.dlopen_libacl)(LOG_ERR) } >= 0);
    shared
}

/// A list of C, or the error
struct Theirs(CAcl);

impl Theirs {
    fn new(acl: CAcl) -> Result<Self> {
        if acl.is_null() {
            Err(Errno::last())
        } else {
            Ok(Self(acl))
        }
    }

    /// In the form of the extended attribute
    fn bytes(&self) -> Vec<u8> {
        let mut size = 0;
        // SAFETY: behind the pointer that everybody has is one word in front, where the object begins.
        unsafe {
            let p = (libacl().__acl_to_xattr)(self.0.byte_sub(8), &raw mut size);
            let bytes = std::slice::from_raw_parts(p, size).to_vec();
            libc::free(p.cast());
            bytes
        }
    }

    fn text(&self) -> Vec<u8> {
        // SAFETY: a list, and the string that comes back is freed.
        unsafe {
            let p = (libacl().acl_to_any_text)(self.0, null(), b',' as c_char, TEXT_ABBREVIATE);
            let text = CStr::from_ptr(p).to_bytes().to_vec();
            (libacl().acl_free)(p.cast());
            text
        }
    }
}

impl Drop for Theirs {
    fn drop(&mut self) {
        // SAFETY: once.
        unsafe { (libacl().acl_free)(self.0) };
    }
}

/// Collects what differs, so that one difference does not hide the others.
#[derive(Default)]
struct Differences(Vec<String>);

impl Differences {
    fn check<T: PartialEq + std::fmt::Debug>(
        &mut self,
        what: impl std::fmt::Debug,
        theirs: &T,
        ours: &T,
    ) {
        if theirs != ours {
            self.0
                .push(format!("{what:?}\n  C    {theirs:?}\n  ours {ours:?}"));
        }
    }

    fn end(self, what: &str) {
        println!("{what}, {} differ", self.0.len());
        assert!(
            self.0.is_empty(),
            "{}",
            self.0[..self.0.len().min(40)].join("\n")
        );
    }
}

/// Without a user of the name the C library says nothing, but nss_wrapper says `ENOENT`. Ours does not ask for names
/// that are not UTF-8.
fn no_such_user<T>(r: Result<T>) -> Result<T> {
    r.map_err(|e| if e == Errno::ENOENT { Errno::EINVAL } else { e })
}

fn qualifier(r: &mut Random) -> String {
    match r.below(12) {
        0..=4 => {
            let name = NAMES[r.below(NAMES.len())].0;
            match r.below(3) {
                0 => name.to_owned(),
                1 => quote(name),
                _ => name.bytes().map(|c| format!("\\{c:03o}")).collect(),
            }
        }
        5..=7 => r.below(70_000).to_string(),
        8 => String::new(),
        9 => r
            .of(&[
                "-1", "-2", "-40000", "010", "0x1F", "+5", " 5", "- 5", "--5", "09", "0x", "5x",
            ])
            .to_owned(),
        10 => r
            .of(&[
                "4294967294",
                "4294967295",
                "4294967296",
                "18446744073709551616",
            ])
            .to_owned(),
        _ => r
            .of(&[
                "\\", "\\1", "\\07", "\\000", "a\\000b", "nosuch", " ", "\u{fc}",
            ])
            .to_owned(),
    }
}

fn permissions(r: &mut Random) -> String {
    let n = if r.one_in(8) { r.below(6) } else { 3 };
    if r.one_in(3) {
        return (0..n)
            .map(|_| r.of(&["r", "w", "x", "-", "X", "7", " "]))
            .collect();
    }
    let bits = r.below(8);
    [(4, 'r'), (2, 'w'), (1, 'x')]
        .iter()
        .map(|(b, c)| if bits & b != 0 { *c } else { '-' })
        .collect()
}

/// `strange` is how often a text is not as it should be.
fn entry(r: &mut Random, strange: bool) -> String {
    let tag = if strange && r.one_in(12) {
        r.of(&[
            "usr", "U", "", "x", "us", "useruser", "0", "default", "groups",
        ])
    } else {
        r.of(&[
            "u", "user", "u", "user", "g", "group", "g", "group", "m", "mask", "o", "other",
        ])
    };
    let id = if tag.starts_with(['m', 'o']) && !r.one_in(12) {
        String::new()
    } else {
        qualifier(r)
    };
    let mut s = format!("{tag}:{id}:{}", permissions(r));
    if strange && r.one_in(12) {
        s = s.replacen(':', "", 1);
    }
    if strange && r.one_in(6) {
        let places: Vec<_> = s.char_indices().map(|(i, _)| i).chain([s.len()]).collect();
        let at = places[r.below(places.len())];
        s.insert_str(
            at,
            r.of(&[
                " ", "\t", "\n", "\r", "#c", "#c\n", ":", "\\", ";", "r", "u",
            ]),
        );
    }
    s
}

/// `acl_from_text()`, and `acl_to_any_text()` of what comes out
#[test]
#[ignore = "needs $LIBACL_TESTS and $NSS_WRAPPER"]
fn texts() {
    if elsewhere("texts") {
        return;
    }
    let (mut r, mut d) = (Random::new(), Differences::default());
    let (n, mut good) = (rounds(300_000), 0);
    for _ in 0..n {
        let entries: Vec<_> = (0..r.below(6)).map(|_| entry(&mut r, true)).collect();
        let separator = if r.one_in(6) {
            r.of(&["\n", " ", ",,", " , ", "", ";", ",\n#c\n"])
        } else {
            ","
        };
        let text = entries.join(separator);
        let c = CString::new(text.as_str()).unwrap();
        // SAFETY: a string.
        let theirs = Theirs::new(unsafe { (libacl().acl_from_text)(c.as_ptr()) });
        let ours = Acl::from_text(&text);
        good += usize::from(theirs.is_ok());
        let theirs = theirs.map(|t| (t.bytes(), t.text()));
        let ours = ours.map(|a| (a.to_xattr(), a.to_text().into_bytes()));
        d.check(&text, &no_such_user(theirs), &no_such_user(ours));
    }
    d.end(&format!("{n} texts, {good} of them right"));
}

fn list(r: &mut Random) -> Vec<u8> {
    let mut v = 2u32.to_le_bytes().to_vec();
    for _ in 0..r.below(8) {
        let tag = *[1u16, 2, 2, 4, 8, 8, 0x10, 0x20, 0, 3, 0x40]
            .get(r.below(80))
            .unwrap_or(&[1, 2, 4, 8, 0x10, 0x20][r.below(6)]);
        let perm = if r.one_in(30) {
            r.below(65536)
        } else {
            r.below(8)
        } as u16;
        let id = match r.below(6) {
            0 => u32::MAX,
            1 => NAMES[r.below(NAMES.len())].1,
            _ => r.below(5) as u32,
        };
        v.extend(
            [
                &tag.to_le_bytes()[..],
                &perm.to_le_bytes(),
                &id.to_le_bytes(),
            ]
            .concat(),
        );
    }
    v
}

/// What is in an extended attribute
#[test]
#[ignore = "needs $LIBACL_TESTS and $NSS_WRAPPER"]
fn attributes() {
    if elsewhere("attributes") {
        return;
    }
    let (mut r, mut d) = (Random::new(), Differences::default());
    let (n, mut good) = (rounds(300_000), 0);
    for _ in 0..n {
        let mut v = list(&mut r);
        if r.one_in(10) {
            v.truncate(r.below(v.len() + 1));
        }
        if r.one_in(20) {
            v[0..].iter_mut().take(1).for_each(|b| *b = 1);
        }
        // SAFETY: the data with its size.
        let theirs = Theirs::new(unsafe { (libacl().__acl_from_xattr)(v.as_ptr(), v.len()) });
        good += usize::from(theirs.is_ok());
        let theirs = theirs.map(|t| (t.bytes(), t.text()));
        let ours = Acl::from_xattr(&v).map(|a| (a.to_xattr(), a.to_text().into_bytes()));
        d.check(&v, &theirs, &ours);
    }
    d.end(&format!("{n} attributes, {good} of them right"));
}

/// A list that the kernel takes
fn valid(r: &mut Random) -> Acl {
    let mut perm = || AclPerm::from_bits_truncate(r.below(8) as u16);
    let base = [
        (AclTag::UserObj, perm()),
        (AclTag::GroupObj, perm()),
        (AclTag::Other, perm()),
    ];
    let mask = perm();
    let mut entries: Vec<_> = base
        .map(|(tag, perm)| AclEntry {
            tag,
            perm,
            id: UNDEFINED_ID,
        })
        .into();
    for tag in [AclTag::User, AclTag::Group] {
        for id in 0..4 {
            if r.one_in(4) {
                let id = if r.one_in(3) {
                    NAMES[id].1
                } else {
                    id as u32 + 1000
                };
                let perm = AclPerm::from_bits_truncate(r.below(8) as u16);
                if !entries.iter().any(|e| e.tag == tag && e.id == id) {
                    entries.push(AclEntry { tag, perm, id });
                }
            }
        }
    }
    if entries.len() > 3 || r.one_in(4) {
        entries.push(AclEntry {
            tag: AclTag::Mask,
            perm: mask,
            id: UNDEFINED_ID,
        });
    }
    Acl { entries }
}

fn attribute(path: &Path, type_: AclType) -> Option<Vec<u8>> {
    getxattr_malloc(path.to_str().unwrap(), type_.xattr()).ok()
}

/// `r` of a function of upstream
fn result(r: c_int) -> Result<c_int> {
    if r < 0 {
        Err(Errno::from_raw(-r))
    } else {
        Ok(r)
    }
}

fn as_result(r: Result<bool>) -> Result<c_int> {
    r.map(c_int::from)
}

/// Everything in acl-util.c, on files and directories that begin with the same lists
#[test]
#[ignore = "needs $LIBACL_TESTS, $LIBSYSTEMD_SHARED and $NSS_WRAPPER"]
#[expect(clippy::too_many_lines, reason = "one step for each function")]
fn files() {
    if elsewhere("files") {
        return;
    }
    let (acl, shared) = (libacl(), shared());
    let (mut r, mut d) = (Random::new(), Differences::default());
    let dir = std::env::temp_dir().join(format!("acl-files-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let n = rounds(20_000);
    let types = |type_| {
        if type_ == AclType::Access {
            TYPE_ACCESS
        } else {
            TYPE_DEFAULT
        }
    };
    let mut steps = [0; 9];
    for _ in 0..n {
        let is_dir = r.one_in(2);
        let paths = ["c", "ours"].map(|name| dir.join(name));
        let names = paths
            .each_ref()
            .map(|p| CString::new(p.to_str().unwrap()).unwrap());
        for p in &paths {
            if is_dir {
                std::fs::create_dir(p).unwrap()
            } else {
                std::fs::write(p, "").unwrap()
            }
        }
        // Later nobody may be able to.
        let files = paths.each_ref().map(|p| File::open(p).unwrap());
        for type_ in [AclType::Access, AclType::Default] {
            if r.one_in(3) {
                continue;
            }
            // The first is written by C, and the second by ours.
            let list = valid(&mut r);
            let bytes = list.to_xattr();
            // SAFETY: the data with its size, a path, and a list.
            let set = unsafe {
                let theirs = Theirs((acl.__acl_from_xattr)(bytes.as_ptr(), bytes.len()));
                let r = (acl.acl_set_file)(names[0].as_ptr(), types(type_), theirs.0);
                Errno::result(r).map(drop)
            };
            let ours = list.set_at(files[1].as_fd(), type_);
            d.check((&list, type_), &set, &ours);
            d.check(
                (&list, type_),
                &attribute(&paths[0], type_),
                &attribute(&paths[1], type_),
            );
        }
        for _ in 0..3 {
            let (fd, ours) = (files[0].as_raw_fd(), files[1].as_fd());
            let before = attribute(&paths[1], AclType::Access);
            let uid = if r.one_in(3) {
                0
            } else {
                1000 + r.below(4) as u32
            };
            let step = r.below(steps.len());
            steps[step] += 1;
            match step {
                0 => {
                    let mask = r.below(8) as u16;
                    // SAFETY: a descriptor and numbers.
                    let theirs =
                        result(unsafe { (shared.fd_add_uid_acl_permission)(fd, uid, mask.into()) });
                    let o = fd_add_uid_acl_permission(ours, uid, AclPerm::from_bits_truncate(mask));
                    d.check(("add", uid, mask, before), &theirs, &o.map(|()| 0));
                }
                1 => {
                    // SAFETY: a descriptor.
                    let theirs = result(unsafe { (shared.fd_acl_make_read_only)(fd) });
                    d.check(
                        ("read-only", before),
                        &theirs,
                        &as_result(fd_acl_make_read_only(ours)),
                    );
                }
                2 => {
                    // SAFETY: a descriptor.
                    let theirs = result(unsafe { (shared.fd_acl_make_writable)(fd) });
                    d.check(
                        ("writable", before),
                        &theirs,
                        &as_result(fd_acl_make_writable(ours)),
                    );
                }
                3 => {
                    let uids: Vec<u32> = (0..5)
                        .map(|i| if i == 0 { 0 } else { 999 + i })
                        .filter(|_| r.one_in(2))
                        .collect();
                    // SAFETY: a set of numbers, as UID_TO_PTR() makes them, and a descriptor. Nobody frees it.
                    let theirs = result(unsafe {
                        let set = (shared.set_new)(null());
                        for u in &uids {
                            (shared.set_put)(set, (*u as usize + 1) as *const c_void);
                        }
                        (shared.devnode_acl)(fd, set)
                    });
                    d.check(
                        ("devnode", &uids, before),
                        &theirs,
                        &devnode_acl(ours, &uids).map(|()| 0),
                    );
                }
                4 => {
                    let mut groups = null_mut();
                    // SAFETY: a path, and a list of strings that the last one of ends.
                    let theirs = result(unsafe {
                        (shared.acl_search_groups)(names[0].as_ptr(), &raw mut groups)
                    })
                    .map(|r| {
                        let mut names = Vec::new();
                        // SAFETY: as above.
                        unsafe {
                            while !groups.is_null() && !(*groups).is_null() {
                                names.push(CStr::from_ptr(*groups).to_str().unwrap().to_owned());
                                groups = groups.add(1);
                            }
                        }
                        (r != 0, names)
                    });
                    d.check(
                        ("groups", attribute(&paths[1], AclType::Default)),
                        &theirs,
                        &acl_search_groups(paths[1].to_str().unwrap()),
                    );
                }
                5 => {
                    let mode = r.below(0o1000) as libc::mode_t;
                    let all = r.one_in(2);
                    let mut list = valid(&mut r);
                    list.entries.retain(|_| all || r.one_in(2));
                    nix::sys::stat::fchmod(&files[0], Mode::from_bits_truncate(mode)).unwrap();
                    nix::sys::stat::fchmod(&files[1], Mode::from_bits_truncate(mode)).unwrap();
                    let bytes = list.to_xattr();
                    // SAFETY: the data with its size, and a path.
                    let theirs = unsafe {
                        let mut l = (acl.__acl_from_xattr)(bytes.as_ptr(), bytes.len());
                        let r = (shared.add_base_acls_if_needed)(&raw mut l, names[0].as_ptr());
                        result(r).map(|_| Theirs(l).bytes())
                    };
                    let what = format!("base {list:?}");
                    list.add_base_if_needed(fstat(&files[1]).unwrap().st_mode);
                    d.check(what, &theirs, &Ok(list.to_xattr()));
                }
                _ => {
                    let type_ = if is_dir && r.one_in(2) {
                        AclType::Default
                    } else {
                        AclType::Access
                    };
                    let text = tmpfiles_text(&mut r, true);
                    let theirs = parse(&text, r.one_in(2));
                    let ours_parsed = parse_acl(&text, theirs.1);
                    let Ok(parsed) = theirs.0 else { continue };
                    let ours_parsed = ours_parsed.unwrap();
                    let lists = [
                        ours_parsed.access,
                        ours_parsed.access_exec,
                        ours_parsed.default,
                    ];
                    for (t, o) in parsed.into_iter().zip(lists) {
                        let (Some(t), Some(o)) = (t, o) else { continue };
                        let mut applied = null_mut();
                        // SAFETY: a path, a list, and a variable for another one.
                        let theirs = result(unsafe {
                            (shared.acls_for_file)(
                                names[0].as_ptr(),
                                types(type_),
                                t.0,
                                &raw mut applied,
                            )
                        });
                        let theirs = theirs.map(|_| Theirs(applied));
                        let o = acls_for_file(ours, type_, &o);
                        d.check(
                            ("apply", &text),
                            &theirs.as_ref().map(Theirs::bytes).map_err(|e| *e),
                            &o.as_ref().map(Acl::to_xattr).map_err(|e| *e),
                        );
                        let (Ok(theirs), Ok(o)) = (theirs, o) else {
                            continue;
                        };
                        // SAFETY: a path and a list.
                        let theirs = Errno::result(unsafe {
                            (acl.acl_set_file)(names[0].as_ptr(), types(type_), theirs.0)
                        });
                        d.check(("set", &text), &theirs.map(drop), &o.set_at(ours, type_));
                    }
                }
            }
            for type_ in [AclType::Access, AclType::Default] {
                d.check(
                    ("after", step, type_),
                    &attribute(&paths[0], type_),
                    &attribute(&paths[1], type_),
                );
            }
            let modes = files.each_ref().map(|f| fstat(f).unwrap().st_mode);
            d.check(("mode after", step), &modes[0], &modes[1]);
        }
        for p in &paths {
            if is_dir {
                std::fs::remove_dir(p).unwrap()
            } else {
                std::fs::remove_file(p).unwrap()
            }
        }
    }
    std::fs::remove_dir(&dir).unwrap();
    d.end(&format!("{n} files and directories, steps {steps:?}"));
}

/// As in tmpfiles.d
fn tmpfiles_text(r: &mut Random, right: bool) -> String {
    let entries = (0..1 + r.below(4)).map(|_| {
        let mut e = entry(r, !right);
        if r.one_in(4) {
            e = e.replace('x', "X");
        }
        let prefix = if r.one_in(3) {
            r.of(&["d:", "default:", "d:", "default:", "D:"])
        } else {
            ""
        };
        let backslash = if r.one_in(30) { "\\" } else { "" };
        format!("{prefix}{e}{backslash}")
    });
    entries
        .collect::<Vec<_>>()
        .join(if r.one_in(10) { ",," } else { "," })
}

type Parsed = [Option<Theirs>; 3];

fn parse(text: &str, want_mask: bool) -> (Result<Parsed>, bool) {
    let c = CString::new(text).unwrap();
    let mut lists = [null_mut(); 3];
    let [a, e, d] = &mut lists;
    // SAFETY: a string, and variables for three lists.
    let r = result(unsafe { (shared().parse_acl)(c.as_ptr(), a, e, d, want_mask) });
    let lists = r.map(|_| lists.map(|l| (!l.is_null()).then_some(Theirs(l))));
    (lists, want_mask)
}

/// `parse_acl()`
#[test]
#[ignore = "needs $LIBACL_TESTS, $LIBSYSTEMD_SHARED and $NSS_WRAPPER"]
fn lines_of_tmpfiles() {
    if elsewhere("lines_of_tmpfiles") {
        return;
    }
    libacl();
    let (mut r, mut d) = (Random::new(), Differences::default());
    let (n, mut good) = (rounds(200_000), 0);
    for _ in 0..n {
        let right = r.one_in(2);
        let text = tmpfiles_text(&mut r, right);
        let (theirs, want_mask) = parse(&text, r.one_in(2));
        good += usize::from(theirs.is_ok());
        let theirs = theirs.map(|l| l.map(|l| l.map(|l| l.bytes())));
        let ours = parse_acl(&text, want_mask)
            .map(|p| [p.access, p.access_exec, p.default].map(|l| l.map(|l| l.to_xattr())));
        d.check(&text, &no_such_user(theirs), &no_such_user(ours));
    }
    d.end(&format!("{n} settings, {good} of them right"));
}
