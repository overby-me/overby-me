//! Upstream's compiled BPF programs, as they are in the files of its package, for unit tests that let them and ours
//! decide about the same things. libbpf loads them, as it does for upstream.
//!
//! | Variable | |
//! |-|-|
//! | `PRISTINE` | upstream's package |
//! | `LIBBPF` | libbpf.so |
//! | `ROUNDS` | how much is tried, each test has a number of its own otherwise |
//! | `SEED` | which random cases, 1 by default |

#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "only tests use this, and a panic is how they fail"
)]

use std::ffi::{CString, c_char, c_int, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::ptr::{NonNull, null, null_mut};

use sd_basic::dlsym_table;
use sd_basic::log::LOG_ERR;

dlsym_table! {
    #[expect(non_snake_case, reason = "the names of the library")]
    struct LibBpf({variable("LIBBPF").leak()}, without note) {
        bpf_link__fd: fn(*const c_void) -> c_int,
        bpf_map__fd: fn(*const c_void) -> c_int,
        bpf_map__set_initial_value: fn(*mut c_void, *const c_void, usize) -> c_int,
        bpf_map__set_inner_map_fd: fn(*mut c_void, c_int) -> c_int,
        bpf_map__set_max_entries: fn(*mut c_void, u32) -> c_int,
        bpf_object__close: fn(*mut c_void) -> (),
        bpf_object__find_map_by_name: fn(*const c_void, *const c_char) -> *mut c_void,
        bpf_object__find_program_by_name: fn(*const c_void, *const c_char) -> *mut c_void,
        bpf_object__load: fn(*mut c_void) -> c_int,
        bpf_object__next_program: fn(*const c_void, *const c_void) -> *mut c_void,
        bpf_object__open_mem: fn(*const c_void, usize, *const c_void) -> *mut c_void,
        bpf_program__attach: fn(*const c_void) -> *mut c_void,
        bpf_program__fd: fn(*const c_void) -> c_int,
        bpf_program__set_autoload: fn(*mut c_void, bool) -> c_int,
    }
}

fn libbpf() -> &'static LibBpf {
    LibBpf::get(LOG_ERR).unwrap()
}

fn variable(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("${name} is not set"))
}

fn check(what: &str, r: c_int) {
    assert!(r >= 0, "{what}: {}", std::io::Error::from_raw_os_error(-r));
}

const EM_BPF: u16 = 247;

/// The object file inside of `file` that has all the names
fn find_object(file: &str, names: &[&str]) -> Vec<u8> {
    let path = PathBuf::from(variable("PRISTINE"))
        .join("usr/lib/systemd")
        .join(file);
    let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let number = |at: usize, size: usize| {
        let bytes = data[at..at + size].iter().rev();
        bytes.fold(0, |n, b| n << 8 | usize::from(*b))
    };
    let has = |object: &[u8], name: &str| {
        let name = [&[0], name.as_bytes(), &[0]].concat();
        object.windows(name.len()).any(|w| w == name)
    };
    let mut at = 1;
    while let Some(next) = data[at..].windows(6).position(|w| w == b"\x7fELF\x02\x01") {
        at += next;
        if number(at + 18, 2) == EM_BPF.into() {
            // The table of the sections is the last thing in there.
            let object =
                &data[at..at + number(at + 40, 8) + number(at + 58, 2) * number(at + 60, 2)];
            if names.iter().all(|n| has(object, n)) {
                return object.to_vec();
            }
        }
        at += 1;
    }
    panic!("{} has no BPF program with {names:?}", path.display());
}

/// `struct bpf_object`
pub struct Object {
    object: NonNull<c_void>,
    _data: Vec<u8>,
}

impl Object {
    /// That in `usr/lib/systemd/FILE` of the package which has programs and maps with these names. Not loaded yet.
    pub fn open(file: &str, names: &[&str]) -> Self {
        let data = find_object(file, names);
        // SAFETY: the data is there as long as the object.
        let object =
            unsafe { (libbpf().bpf_object__open_mem)(data.as_ptr().cast(), data.len(), null()) };
        let object = NonNull::new(object);
        Self {
            object: object
                .unwrap_or_else(|| panic!("{names:?}: {}", std::io::Error::last_os_error())),
            _data: data,
        }
    }

    fn map(&self, name: &str) -> *mut c_void {
        let c_name = CString::new(name).unwrap();
        // SAFETY: an open object and a string.
        let map = unsafe {
            (libbpf().bpf_object__find_map_by_name)(self.object.as_ptr(), c_name.as_ptr())
        };
        assert!(!map.is_null(), "no map {name}");
        map
    }

    fn program(&self, name: &str) -> *mut c_void {
        let c_name = CString::new(name).unwrap();
        // SAFETY: an open object and a string.
        let p = unsafe {
            (libbpf().bpf_object__find_program_by_name)(self.object.as_ptr(), c_name.as_ptr())
        };
        assert!(!p.is_null(), "no program {name}");
        p
    }

    pub fn set_max_entries(&self, map: &str, n: usize) {
        // SAFETY: a map of an object that is not loaded.
        check(map, unsafe {
            (libbpf().bpf_map__set_max_entries)(self.map(map), n.try_into().unwrap())
        });
    }

    /// What is in a section, `.rodata` for example
    pub fn set_initial_value(&self, section: &str, value: &[u8]) {
        let map = self.map(section);
        // SAFETY: a map of an object that is not loaded, and a value with its size.
        check(section, unsafe {
            (libbpf().bpf_map__set_initial_value)(map, value.as_ptr().cast(), value.len())
        });
    }

    pub fn set_inner_map(&self, map: &str, inner: BorrowedFd<'_>) {
        // SAFETY: a map of an object that is not loaded, and a descriptor.
        check(map, unsafe {
            (libbpf().bpf_map__set_inner_map_fd)(self.map(map), inner.as_raw_fd())
        });
    }

    pub fn leave_out(&self, program: &str) {
        // SAFETY: a program of an object that is not loaded.
        check(program, unsafe {
            (libbpf().bpf_program__set_autoload)(self.program(program), false)
        });
    }

    pub fn load(self) -> Loaded {
        // SAFETY: an open object.
        check("bpf_object__load()", unsafe {
            (libbpf().bpf_object__load)(self.object.as_ptr())
        });
        Loaded(self)
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: nobody else has it.
        unsafe { (libbpf().bpf_object__close)(self.object.as_ptr()) };
    }
}

/// One that is in the kernel
pub struct Loaded(Object);

impl Loaded {
    pub fn map_fd(&self, name: &str) -> BorrowedFd<'_> {
        // SAFETY: a map of a loaded object.
        let fd = unsafe { (libbpf().bpf_map__fd)(self.0.map(name)) };
        // SAFETY: it is open as long as the object is there.
        unsafe { BorrowedFd::borrow_raw(fd) }
    }

    pub fn program_fd(&self, name: &str) -> BorrowedFd<'_> {
        // SAFETY: a program of a loaded object.
        let fd = unsafe { (libbpf().bpf_program__fd)(self.0.program(name)) };
        // SAFETY: it is open as long as the object is there.
        unsafe { BorrowedFd::borrow_raw(fd) }
    }

    /// To what the section of the program says. It is attached as long as the descriptor is open.
    pub fn attach(&self, program: &str) -> OwnedFd {
        attach(self.0.program(program))
    }

    /// All programs, but for those that were left out
    pub fn attach_all(&self) -> Vec<OwnedFd> {
        let next = |last: *mut c_void| {
            // SAFETY: a loaded object and one of its programs, or NULL for the first.
            let p = unsafe { (libbpf().bpf_object__next_program)(self.0.object.as_ptr(), last) };
            (!p.is_null()).then_some(p)
        };
        let programs = std::iter::successors(next(null_mut()), |p| next(*p));
        // SAFETY: programs of a loaded object.
        let loaded = programs.filter(|p| unsafe { (libbpf().bpf_program__fd)(*p) } >= 0);
        loaded.map(attach).collect()
    }
}

/// `program` has to be one that is loaded.
fn attach(program: *mut c_void) -> OwnedFd {
    // SAFETY: as the caller says.
    let link = unsafe { (libbpf().bpf_program__attach)(program) };
    assert!(
        !link.is_null(),
        "bpf_program__attach(): {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: a link. The structure is left behind, so that the descriptor stays open.
    let fd = unsafe { (libbpf().bpf_link__fd)(link) };
    // SAFETY: nobody else closes it.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// How much is tried
pub fn rounds(default: usize) -> usize {
    std::env::var("ROUNDS").map_or(default, |n| n.parse().unwrap())
}

/// The same cases each time
pub struct Random(u64);

impl Default for Random {
    fn default() -> Self {
        Self(std::env::var("SEED").map_or(1, |n| n.parse().unwrap()))
    }
}

impl Random {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// Below `n`
    pub fn below(&mut self, n: usize) -> usize {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    pub fn one_of<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len())]
    }
}
