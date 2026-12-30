use std::ffi::{CStr, c_int};

use sd_basic::Errno;
use sd_basic::time::USEC_PER_DAY;
use sd_shared::nss_util::NssStatus;
use sd_userdb::{GroupRecord, UserRecord};

use super::*;

const LARGE: usize = 512;

/// Memory for a buffer that is `offset` bytes away from being aligned.
struct Memory([u64; LARGE / 8 + 1]);

impl Memory {
    fn buffer(&mut self, offset: usize, len: usize) -> Buffer<'_> {
        assert!(offset + len <= size_of_val(&self.0));
        // SAFETY: there is so much room, and it is borrowed as long as the buffer.
        unsafe {
            Buffer::new(
                self.0.as_mut_ptr().cast::<c_char>().wrapping_add(offset),
                len,
            )
        }
    }

    fn at<T>(&self, p: *const T) -> usize {
        p.addr() - self.0.as_ptr().addr()
    }
}

fn memory() -> Memory {
    Memory([0; LARGE / 8 + 1])
}

/// # Safety
/// A string of a record whose buffer still exists.
unsafe fn text<'a>(p: *const c_char) -> &'a str {
    // SAFETY: that is what the caller guarantees.
    unsafe { CStr::from_ptr(p) }.to_str().unwrap()
}

/// # Safety
/// A list of a record whose buffer still exists.
unsafe fn list<'a>(p: *const *mut c_char) -> Vec<&'a str> {
    // SAFETY: that is what the caller guarantees, and the list ends with a null pointer.
    (0..)
        .map(|i| unsafe { p.add(i).read_unaligned() })
        .take_while(|s| !s.is_null())
        .map(|s| unsafe { text(s) })
        .collect()
}

fn user() -> UserRecord {
    let mut u = UserRecord::default();
    u.user_name = Some("alice".to_owned());
    u.uid = 1001;
    u.gid = 1002;
    u.home_directory = Some("/home/a".to_owned());
    u.shell = Some("/bin/zsh".to_owned());
    u
}

#[test]
fn passwd() {
    let mut u = user();
    let size = "alice.x.alice./home/a./bin/zsh.".len();
    let mut m = memory();
    assert_eq!(
        nss_pack_user_record(&u, m.buffer(0, size - 1)).err(),
        Some(Errno::ERANGE)
    );
    let p = nss_pack_user_record(&u, m.buffer(0, size)).unwrap();
    let strings = [p.pw_name, p.pw_passwd, p.pw_gecos, p.pw_dir, p.pw_shell];
    assert_eq!(strings.map(|s| m.at(s)), [0, 6, 8, 14, 22]);
    // SAFETY: `m` still exists.
    assert_eq!(
        strings.map(|s| unsafe { text(s) }),
        ["alice", "x", "alice", "/home/a", "/bin/zsh"]
    );
    assert_eq!((p.pw_uid, p.pw_gid), (1001, 1002));

    u.real_name = Some("Älice".to_owned());
    let p = nss_pack_user_record(&u, m.buffer(3, LARGE)).unwrap();
    // SAFETY: as above.
    assert_eq!(unsafe { text(p.pw_gecos) }, "Älice");
}

#[test]
fn shadow() {
    let mut u = user();
    let mut m = memory();
    let mut numbers = |u: &UserRecord| {
        let s = nss_pack_user_record_shadow(u, m.buffer(0, LARGE)).unwrap();
        // SAFETY: `m` still exists.
        let password = unsafe { text(s.sp_pwdp) }.to_owned();
        (
            [
                s.sp_lstchg,
                s.sp_min,
                s.sp_max,
                s.sp_warn,
                s.sp_inact,
                s.sp_expire,
            ],
            password,
        )
    };
    assert_eq!(numbers(&u), ([-1; 6], "!*".to_owned()));

    u.last_password_change_usec = 19000 * USEC_PER_DAY + 1;
    u.password_change_min_usec = USEC_PER_DAY - 1;
    u.password_change_max_usec = 2 * USEC_PER_DAY;
    u.password_change_warn_usec = 3 * USEC_PER_DAY;
    u.password_change_inactive_usec = 4 * USEC_PER_DAY;
    u.not_after_usec = 5 * USEC_PER_DAY;
    u.hashed_password = vec!["$6$a".to_owned(), "$6$b".to_owned()];
    assert_eq!(numbers(&u), ([19000, 0, 2, 3, 4, 5], "$6$a".to_owned()));

    // 0 would ask for a new password, and mean that it expired in 1970 to some, and never to others.
    u.last_password_change_usec = 0;
    u.not_after_usec = 0;
    assert_eq!(numbers(&u).0, [1, 0, 2, 3, 4, 1]);
    u.not_after_usec = u64::MAX;
    u.locked = Some(true);
    assert_eq!(numbers(&u).0[5], 1);
}

fn strings(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

fn group() -> GroupRecord {
    let mut g = GroupRecord::default();
    g.group_name = Some("proj".to_owned());
    g.gid = 1003;
    g.members = strings(&["bob", "alice"]);
    g
}

/// The members come first, without those that are there already.
#[test]
fn group_with_members() {
    let extra = strings(&["alice", "carol"]);
    let size = 4 * 8 + "bob.alice.carol.proj.x.".len();
    let mut m = memory();
    assert_eq!(
        nss_pack_group_record(&group(), &extra, m.buffer(0, size - 1)).err(),
        Some(Errno::ERANGE)
    );
    for offset in [0, 1] {
        let g = nss_pack_group_record(&group(), &extra, m.buffer(offset, size)).unwrap();
        assert_eq!(
            [m.at(g.gr_mem), m.at(g.gr_name), m.at(g.gr_passwd)],
            [offset, offset + 48, offset + 53]
        );
        // SAFETY: `m` still exists.
        unsafe {
            assert_eq!(list(g.gr_mem), ["bob", "alice", "carol"]);
            assert_eq!(
                (text(g.gr_name), text(g.gr_passwd), g.gr_gid),
                ("proj", "x", 1003)
            );
        }
    }
}

#[test]
fn gshadow() {
    let mut r = group();
    r.administrators = strings(&["root"]);
    let size = 5 * 8 + "bob.alice.root.proj.!*.".len();
    let mut m = memory();
    assert_eq!(
        nss_pack_group_record_shadow(&r, m.buffer(0, size - 1)).err(),
        Some(Errno::ERANGE)
    );
    let g = nss_pack_group_record_shadow(&r, m.buffer(0, size)).unwrap();
    assert_eq!([m.at(g.sg_mem), m.at(g.sg_adm)], [0, 24]);
    // SAFETY: `m` still exists.
    unsafe {
        assert_eq!(
            (list(g.sg_mem), list(g.sg_adm)),
            (vec!["bob", "alice"], vec!["root"])
        );
        assert_eq!((text(g.sg_namp), text(g.sg_passwd)), ("proj", "!*"));
    }
}

/// C writes over the end of a buffer that is not aligned.
#[test]
fn synthesized_group_in_unaligned_buffer() {
    let mut m = memory();
    assert_eq!(aligned_size(&["root", "x"], 1), 16);
    assert!(synthesized_group(Special::Root, m.buffer(0, 16)).is_ok());
    assert!(synthesized_group(Special::Root, m.buffer(1, 16)).is_ok());
    assert_eq!(
        synthesized_group(Special::Root, m.buffer(4, 16)).err(),
        Some(Failure::TryAgainUnseen(Errno::ERANGE))
    );
    let g = synthesized_group(Special::Root, m.buffer(4, 20)).unwrap();
    assert_eq!(m.at(g.gr_mem), 16);
}

#[test]
fn list_of_groups() {
    let add = |mut start: c_long, mut size: c_long, limit: c_long, n: u32| {
        // SAFETY: initialized memory for the elements, which is freed below, after the last use.
        let mut list = unsafe { libc::calloc(size as usize, 4) }.cast::<gid_t>();
        let mut groups = Groups {
            start: &mut start,
            size: &mut size,
            groups: &mut list,
            limit,
        };
        let pushed: Vec<bool> = (0..n).map(|i| groups.push(100 + i).unwrap()).collect();
        // SAFETY: there are as many.
        let gids = (0..start as usize)
            .map(|i| unsafe { list.add(i).read() })
            .collect::<Vec<_>>();
        // SAFETY: see above.
        unsafe { libc::free(list.cast()) };
        (pushed.iter().filter(|p| **p).count(), size, gids)
    };
    assert_eq!(add(1, 1, -1, 4), (4, 8, vec![0, 100, 101, 102, 103]));
    assert_eq!(add(1, 1, 3, 4), (2, 3, vec![0, 100, 101]));
    assert_eq!(add(2, 2, 2, 1), (0, 2, vec![0, 0]));
}

/// glibc always has one element. Doubling nothing would free the list.
#[test]
fn list_without_room() {
    let (mut start, mut size, mut list) = (0, 0, std::ptr::null_mut());
    let mut groups = Groups {
        start: &mut start,
        size: &mut size,
        groups: &mut list,
        limit: -1,
    };
    assert_eq!(groups.push(1), Err(Errno::ENOMEM));
}

#[test]
fn errors_and_panics() {
    // SAFETY: a variable of this thread.
    let thread = unsafe { libc::__errno_location() };
    let call = |errnop: *mut c_int, r: fn() -> Lookup<u32>| {
        let mut result = 7;
        // SAFETY: as above.
        unsafe { *thread = 77 };
        // SAFETY: both can be written to.
        let status = unsafe { entrypoint(errnop, &raw mut result, r) };
        // SAFETY: as above.
        (status, unsafe { *errnop }, unsafe { *thread }, result)
    };
    let mut e = 999;
    assert_eq!(call(&raw mut e, || Ok(1)), (NssStatus::Success, 999, 77, 1));
    assert_eq!(
        call(&raw mut e, || Err(Failure::NotFound)),
        (NssStatus::NotFound, 999, 77, 7)
    );
    assert_eq!(
        call(&raw mut e, || Err(Failure::Unavail(Errno::EPERM))),
        (NssStatus::Unavail, libc::EPERM, 77, 7)
    );
    assert_eq!(
        call(thread, || Err(Failure::TryAgain(Errno::ERANGE))),
        (NssStatus::TryAgain, libc::ERANGE, libc::ERANGE, 7)
    );
    assert_eq!(
        call(thread, || Err(Failure::TryAgainUnseen(Errno::ERANGE))),
        (NssStatus::TryAgain, 77, 77, 7)
    );
    // It does not get out of here.
    assert_eq!(
        call(&raw mut e, || panic!("of a test")),
        (NssStatus::Unavail, libc::EIO, 77, 7)
    );
}

/// A panic with the lock held must not make a list unusable, and must take back the block.
#[test]
fn panic_in_a_list() {
    static DATA: Getent = Getent::new();
    let get = || -> Lookup {
        DATA.get(|_| {
            let _blocked = Blocked::new().unwrap();
            assert!(is_blocked());
            panic!("of a test")
        })
    };
    assert!(nss_protected(get).is_none());
    assert!(!is_blocked());
    assert_eq!(DATA.end(), NssStatus::Success);
    assert_eq!(
        DATA.get(|data| started(&mut data.iterator).map(drop)),
        Err(Failure::Unavail(Errno::EHOSTDOWN))
    );
}

/// systemd-homed asks for users while it answers systemd-userdbd, of which only we know through `$SYSTEMD_BYPASS_USERDB`. If we asked the
/// multiplexer it would ask systemd-homed, and both would wait for each other.
#[test]
fn never_asks_the_multiplexer() {
    assert!(!nss_glue_userdb_flags().asks_multiplexer());
    assert!(UserDBFlags::default().asks_multiplexer());
}
