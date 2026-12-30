use std::env;

use super::*;

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let name = format!("apparmor-{:x}", crate::random_util::random_u64());
        let path = env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn cache(&self, features: &Features) -> Result<PolicyCache> {
        features.policy_cache(self.0.to_str().unwrap())
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// What apparmor_parser 5.0.2 has written into `.features` for the same directory
#[test]
fn features_as_recorded() {
    let d = Directory::new();
    for name in ["B", "a", "_x", ".hid", "10", "9", "a-b", "a.b", "ab", "Z"] {
        d.write(name, format!("v{name}\n"));
    }
    d.write("empty", "");
    d.write("braces", "a {b} c\n");
    d.write("sub/deep/leaf", "x");
    d.write("sub/lines", "l1\nl2\n");
    d.write("sub/lead", "  lead");
    fs::create_dir(d.0.join("zeta")).unwrap();
    let features = Features::from_directory(&d.0).unwrap();
    assert_eq!(
        String::from_utf8(features.0).unwrap(),
        "10 {v10\n}\n9 {v9\n}\nB {vB\n}\nZ {vZ\n}\n_x {v_x\n}\na {va\n}\na-b {va-b\n}\na.b {va.b\n}\nab {vab\n}\n\
         braces {a {b} c\n}\nempty {}\n\
         sub {deep {leaf {x}\n}\nlead {  lead}\nlines {l1\nl2\n}\n}\nzeta {}\n"
    );
}

#[test]
fn caches_are_found_by_their_features() {
    let d = Directory::new();
    let features = Features(b"a {b\n}\n".to_vec());
    assert_eq!(d.cache(&features).err(), Some(Errno::ENOENT));
    d.write("97fb70f0.0/.features", "a {c\n}\n");
    d.write("97fb70f0.2/.features", "a {b\n}\n");
    d.write("0000000g.0/.features", "a {b\n}\n");
    d.write("00000000.x/.features", "a {b\n}\n");
    d.write("00000000/.features", "a {b\n}\n");
    d.write("00000001.1/policy", "");
    let cache = d.cache(&features).unwrap();
    assert!(cache.path().ends_with("/97fb70f0.2"));
    let missing = features.policy_cache("/there/is/no/such/directory");
    assert_eq!(missing.err(), Some(Errno::ENOENT));
}

/// A file keeps the last write only, and a pipe cannot be opened with nobody at the other end.
#[test]
fn what_is_loaded() {
    let (cache, interface) = (Directory::new(), Directory::new());
    cache.write(".features", "");
    cache.write("b", "second");
    cache.write("a", "the first is longer");
    cache.write("c", "");
    cache.write("d/x", "in a directory");
    std::os::unix::fs::symlink("a", cache.0.join("e")).unwrap();
    let cache = PolicyCache {
        path: cache.0.clone(),
        whole_files: true,
    };
    assert_eq!(cache.replace_all_in(&interface.0), Err(Errno::ENOENT));
    interface.write(".replace", "");
    assert_eq!(cache.replace_all_in(&interface.0), Ok(()));
    let written = fs::read(interface.0.join(".replace")).unwrap();
    assert_eq!(written, b"secondrst is longer");
}

#[test]
fn features_have_names() {
    let f = Features(b"a {\n}\npolicy {set_load {yes\n}\nversions {v5 {yes\n}\n}\n}\nset {policy {x {1\n}\n}\n}\n".to_vec());
    for (path, there) in [
        (&["policy", "set_load"][..], true),
        (&["policy"], true),
        (&["policy", "versions", "v5"], true),
        (&["set_load"], false),
        (&["policy", "x"], false),
        (&["policy", "set_load", "yes"], false),
        (&["policy", "set"], false),
    ] {
        assert_eq!(f.has(path), there, "{path:?}");
    }
}

#[test]
fn files_are_divided_into_profiles() {
    let h = "\x04\x08\0version\0";
    let divided = |s: &str| -> Vec<String> {
        let parts = profiles(s.as_bytes());
        parts
            .map(|p| String::from_utf8(p.to_vec()).unwrap())
            .collect()
    };
    assert_eq!(
        divided(&format!("{h}\x02a{h}\x02{h}\x01b")),
        [format!("{h}\x02a"), format!("{h}\x02"), format!("{h}\x01b")]
    );
    assert_eq!(
        divided(&format!("xy{h}{h}")),
        [format!("xy{h}"), h.to_owned()]
    );
    assert_eq!(
        divided(&format!("{h}version\x04\x08\0vers")),
        [format!("{h}version\x04\x08\0vers")]
    );
    assert_eq!(divided("no profile"), ["no profile"]);
    assert_eq!(divided(""), [""; 0]);
}

/// A system without AppArmor refuses, one that has it does not know the profile.
#[test]
fn a_profile_that_is_not_there() {
    for r in [
        change_onexec("no such profile"),
        change_profile("no such profile"),
    ] {
        assert!(r.is_err(), "{r:?}");
    }
}

mod oracle {
    //! The same directories for libapparmor and for ours. `$LIBAPPARMOR` is the path of libapparmor.so.1.

    use std::ffi::{CString, c_char, c_int, c_void};
    use std::os::fd::AsRawFd;
    use std::ptr::null_mut;

    use super::*;
    use crate::dlfcn_util::{Library, take_string};
    use crate::dlsym_table;
    use crate::log::LOG_ERR;

    dlsym_table! {
        struct LibApparmor("libapparmor.so.1", without note) {
            aa_features_new: fn(*mut *mut c_void, c_int, *const c_char) -> c_int,
            aa_features_unref: fn(*mut c_void),
            aa_features_write_to_fd: fn(*mut c_void, c_int) -> c_int,
            aa_kernel_interface_new: fn(*mut *mut c_void, *mut c_void, *const c_char) -> c_int,
            aa_kernel_interface_unref: fn(*mut c_void),
            aa_policy_cache_dir_path: fn(*mut c_void, c_int) -> *mut c_char,
            aa_policy_cache_dir_path_preview: fn(*mut c_void, c_int, *const c_char) -> *mut c_char,
            aa_policy_cache_new: fn(*mut *mut c_void, *mut c_void, c_int, *const c_char, u16) -> c_int,
            aa_policy_cache_replace_all: fn(*mut c_void, *mut c_void) -> c_int,
            aa_policy_cache_unref: fn(*mut c_void),
        }
    }

    fn c(path: &Path) -> CString {
        CString::new(path.as_os_str().as_encoded_bytes()).unwrap()
    }

    /// How often this process has written something, `syscw` in proc_pid_io(5).
    fn writes() -> usize {
        let io = fs::read_to_string("/proc/self/io").unwrap();
        let line = io.lines().find_map(|l| l.strip_prefix("syscw: ")).unwrap();
        line.parse().unwrap()
    }

    /// The text of the features, where the cache would be, where it is, whether it could be loaded, and with how many writes
    fn theirs(
        lib: &LibApparmor,
        features: &Path,
        caches: &Path,
        interface: &Path,
        make: impl FnOnce(&Path),
    ) -> (Vec<u8>, Result<String>, Result<usize>) {
        let mut f = null_mut();
        // SAFETY: a pointer that is valid for the call, and a string.
        let r = unsafe { (lib.aa_features_new)(&raw mut f, libc::AT_FDCWD, c(features).as_ptr()) };
        assert_eq!(r, 0);
        let copy = features.with_extension("text");
        let file = File::create(&copy).unwrap();
        // SAFETY: the features are there until the end.
        assert_eq!(
            unsafe { (lib.aa_features_write_to_fd)(f, file.as_raw_fd()) },
            0
        );
        // SAFETY: likewise, and a string.
        let p = unsafe {
            (lib.aa_policy_cache_dir_path_preview)(f, libc::AT_FDCWD, c(caches).as_ptr())
        };
        // SAFETY: from malloc(), and ours.
        let preview = unsafe { take_string(p) }.unwrap();
        make(Path::new(&preview));

        let mut cache = null_mut();
        // SAFETY: a pointer that is valid for the call, the features, and a string.
        let r = Errno::result(unsafe {
            (lib.aa_policy_cache_new)(&raw mut cache, f, libc::AT_FDCWD, c(caches).as_ptr(), 0)
        });
        let mut loaded = Ok(0);
        let path = r.map(|_| {
            // SAFETY: the cache is there.
            let p = unsafe { (lib.aa_policy_cache_dir_path)(cache, 0) };
            // SAFETY: from malloc(), and ours.
            let path = unsafe { take_string(p) }.unwrap();
            let mut kernel = null_mut();
            // SAFETY: a pointer that is valid for the call, the features, and a string.
            let r =
                unsafe { (lib.aa_kernel_interface_new)(&raw mut kernel, f, c(interface).as_ptr()) };
            assert_eq!(r, 0);
            let before = writes();
            // SAFETY: both are there.
            let r = unsafe { (lib.aa_policy_cache_replace_all)(cache, kernel) };
            loaded = Errno::result(r).map(|_| writes() - before);
            // SAFETY: nobody has it after this.
            unsafe { (lib.aa_kernel_interface_unref)(kernel) };
            // SAFETY: likewise.
            unsafe { (lib.aa_policy_cache_unref)(cache) };
            path
        });
        // SAFETY: likewise.
        unsafe { (lib.aa_features_unref)(f) };
        (fs::read(copy).unwrap(), path, loaded)
    }

    fn random_tree(random: &mut impl FnMut(usize) -> usize, at: &Path, depth: usize) {
        for _ in 0..random(5) {
            let name = [
                "a", "b", "B", "caps", "x-y", "x.y", "x_y", "policy", "set_load", "10", ".h",
            ][random(11)];
            let path = at.join(name);
            if path.exists() {
                continue;
            }
            if depth < 3 && (random(3) == 0 || (name == "policy" && random(3) > 0)) {
                fs::create_dir(&path).unwrap();
                random_tree(random, &path, depth + 1);
            } else {
                let value = [
                    "yes\n",
                    "no\n",
                    "0x0000000f\n",
                    "a b c\n",
                    "",
                    "x",
                    "\n",
                    "1\n2\n",
                ][random(8)];
                fs::write(path, value).unwrap();
            }
        }
    }

    #[test]
    #[ignore = "needs $LIBAPPARMOR"]
    fn same_caches_as_libapparmor() {
        Library::open(&env::var("LIBAPPARMOR").expect("LIBAPPARMOR is not set")).unwrap();
        let lib = LibApparmor::get(LOG_ERR).unwrap();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };

        let (mut n_found, mut n_loaded) = (0, 0);
        const N: usize = 3000;
        for _ in 0..N {
            let d = Directory::new();
            for dir in ["features", "caches", "theirs/features", "ours"] {
                fs::create_dir_all(d.0.join(dir)).unwrap();
            }
            d.write("theirs/.replace", "");
            d.write("ours/.replace", "");
            random_tree(&mut random, &d.0.join("features"), 0);
            let ours = Features::from_directory(&d.0.join("features")).unwrap();

            let caches = d.0.join("caches");
            let text = ours.0.clone();
            let right_one = |preview: &Path| {
                // "HASH.0", since there is no other yet
                let base = preview.with_extension("");
                let wrong = random(3);
                for n in 0..wrong {
                    let other = base.with_extension(n.to_string());
                    fs::create_dir(&other).unwrap();
                    fs::write(other.join(FEATURES), "other {}\n").unwrap();
                }
                let dir = base.with_extension(wrong.to_string());
                fs::create_dir(&dir).unwrap();
                if random(4) > 0 {
                    fs::write(dir.join(FEATURES), &text).unwrap();
                }
                for name in ["zz", "a", ".h", "B", "empty", "d"] {
                    match random(3) {
                        0 => {}
                        1 if name == "d" => fs::create_dir(dir.join(name)).unwrap(),
                        _ if name == "empty" => fs::write(dir.join(name), "").unwrap(),
                        _ => {
                            let profiles: Vec<u8> = (0..=random(4))
                                .flat_map(|_| [PROFILE_START, &vec![b'x'; random(9)]].concat())
                                .collect();
                            fs::write(dir.join(name), profiles).unwrap();
                        }
                    }
                }
            };
            let (text, path, loaded) = theirs(
                lib,
                &d.0.join("features"),
                &caches,
                &d.0.join("theirs"),
                right_one,
            );
            assert_eq!(
                String::from_utf8_lossy(&ours.0),
                String::from_utf8_lossy(&text)
            );
            let cache = d.cache_in(&caches, &ours);
            assert_eq!(cache.as_ref().map(PolicyCache::path).map_err(|e| *e), path);
            if let Ok(cache) = cache {
                n_found += 1;
                let before = writes();
                let r = cache.replace_all_in(&d.0.join("ours"));
                assert_eq!(r.map(|()| writes() - before), loaded);
                let read = |of: &str| fs::read(d.0.join(of).join(".replace")).unwrap();
                assert_eq!(read("ours"), read("theirs"));
                n_loaded += usize::from(!read("theirs").is_empty());
            }
        }
        println!("{N} sets of features, {n_found} with a cache, {n_loaded} with something in it");
    }

    impl Directory {
        fn cache_in(&self, caches: &Path, features: &Features) -> Result<PolicyCache> {
            features.policy_cache(caches.to_str().unwrap())
        }
    }
}
