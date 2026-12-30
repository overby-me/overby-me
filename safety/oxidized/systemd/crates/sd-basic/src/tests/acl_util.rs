use super::*;
use std::os::fd::AsFd;

fn mode(f: &std::fs::File) -> u32 {
    fstat(f).unwrap().st_mode & 0o7777
}

fn file() -> (std::fs::File, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "test-acl-{}-{:x}",
        std::process::id(),
        crate::random_util::random_u64()
    ));
    (std::fs::File::create(&path).unwrap(), path)
}

#[test]
fn permissions_accumulate_and_get_a_mask() {
    let mut acl = Acl::from_mode(0o100640);
    assert!(!acl.calc_mask_if_needed());
    acl.entries.push(AclEntry {
        tag: AclTag::User,
        perm: AclPerm::READ | AclPerm::EXECUTE,
        id: 1,
    });
    assert!(acl.calc_mask_if_needed());
    assert!(!acl.calc_mask_if_needed());
    let mask = acl.entries.iter().find(|e| e.tag == AclTag::Mask).unwrap();
    assert_eq!(mask.perm, AclPerm::READ | AclPerm::EXECUTE);

    let value = acl.to_xattr();
    assert_eq!(value.len(), 4 + 5 * 8);
    assert_eq!(
        value[..12],
        [2, 0, 0, 0, 1, 0, 6, 0, 0xff, 0xff, 0xff, 0xff]
    );
    assert_eq!(value[12..20], [2, 0, 5, 0, 1, 0, 0, 0]);
    let mut sorted = acl;
    sorted.entries.sort_by_key(|e| (e.tag, e.id));
    assert_eq!(Acl::from_xattr(&value), Ok(sorted));
}

#[test]
fn add_uid_permission() {
    let (f, path) = file();
    nix::sys::stat::fchmod(&f, Mode::from_bits_truncate(0o600)).unwrap();
    match fd_add_uid_acl_permission(f.as_fd(), 1, AclPerm::READ) {
        Err(e) if errno_is_not_supported(e) => {}
        r => {
            r.unwrap();
            fd_add_uid_acl_permission(f.as_fd(), 1, AclPerm::WRITE).unwrap();
            let acl = Acl::get_fd(f.as_fd()).unwrap();
            let e = acl.entries.iter().find(|e| e.tag == AclTag::User).unwrap();
            assert_eq!((e.id, e.perm), (1, AclPerm::READ | AclPerm::WRITE));
            // The group bits show the mask, which stays as the first call computed it.
            assert_eq!(mode(&f), 0o640);
        }
    }
    std::fs::remove_file(path).unwrap();
}

/// `TEST(fd_acl_make_read_only)` of upstream's test-acl-util.c
#[test]
fn make_read_only_and_writable() {
    let (f, path) = file();
    let chmod = |m| nix::sys::stat::fchmod(&f, Mode::from_bits_truncate(m)).unwrap();

    chmod(0o777);
    assert_eq!(fd_acl_make_read_only(f.as_fd()), Ok(true));
    // The group is only limited by a mask, which there is not.
    assert_eq!(mode(&f) & 0o202, 0);
    assert_eq!(fd_acl_make_read_only(f.as_fd()), Ok(false));

    assert_eq!(fd_acl_make_writable(f.as_fd()), Ok(true));
    assert_eq!(mode(&f) & 0o202, 0o200);
    assert_eq!(fd_acl_make_writable(f.as_fd()), Ok(false));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn acl_text_both_ways() {
    let acl = Acl::from_text("user::rwx,group::r-x,u:1000001:rw,mask::r,other:x").unwrap();
    assert_eq!(acl.to_text(), "u::rwx,u:1000001:rw-,g::r-x,m::r--,o::--x");
    assert_eq!(Acl::from_text("").unwrap().entries, []);
    for bad in [
        "u::",
        "u:rwx",
        "x::r",
        "u::rr",
        "u::rwxr",
        "u::q",
        "u:doesnotexist-at-all:r",
    ] {
        assert!(Acl::from_text(bad).is_err(), "{bad}");
    }
}

/// All that libacl reads, `acl_oracle.rs` compares many more with it.
#[test]
fn acl_text_as_in_libacl() {
    let text = |s: &str| Acl::from_text(s).map(|a| a.to_text());
    // Numbers are octal and hexadecimal as well, and small negative ones have 16 bits.
    for (id, number) in [
        ("010", 8),
        ("0x1f", 31),
        ("-2", 65534),
        (" 5", 5),
        ("+7", 7),
    ] {
        let acl = Acl::from_text(&format!("u:{id}:r")).unwrap();
        assert_eq!(acl.entries[0].id, number, "{id}");
    }
    for id in [
        "4294967295",
        "4294967296",
        "-32768",
        "0x",
        "09",
        "1e3",
        "\\061\\000x:\\0",
    ] {
        assert_eq!(text(&format!("u:{id}:r")), Err(Errno::EINVAL), "{id}");
    }
    assert_eq!(text("u:\\061\\062:r"), Ok("u:12:r--".to_owned()));
    assert_eq!(
        text("user::rwx # the owner\ng::-,\to:r-"),
        Ok("u::rwx,g::---,o::r--".to_owned())
    );
    assert_eq!(text("u::rwx,"), Ok("u::rwx".to_owned()));
    assert_eq!(text("u:: rwx"), Err(Errno::EINVAL));
}

#[test]
fn acl_attributes_as_in_libacl() {
    // The version, then for each entry its kind, its permissions and an ID
    let entry = |tag: u8, perm: u8, id: u32| [&[tag, 0, perm, 0][..], &id.to_le_bytes()].concat();
    let attribute = |entries: &[Vec<u8>]| [&[2, 0, 0, 0][..], &entries.concat()].concat();
    let read = |b: &[u8]| Acl::from_xattr(b).map(|a| a.to_xattr());

    assert_eq!(read(&attribute(&[])), Ok(attribute(&[])));
    // An entry without an ID may have a number there, which means nothing.
    assert_eq!(
        read(&attribute(&[entry(1, 7, 0)])),
        Ok(attribute(&[entry(1, 7, u32::MAX)]))
    );
    // Permissions that nobody knows are kept, and what is not in order is put into it.
    let sorted = attribute(&[
        entry(1, 0x47, u32::MAX),
        entry(2, 4, 1000),
        entry(2, 0x80, 1001),
    ]);
    let mixed = attribute(&[
        entry(2, 0x80, 1001),
        entry(1, 0x47, u32::MAX),
        entry(2, 4, 1000),
    ]);
    assert_eq!(read(&mixed), Ok(sorted));
}

#[test]
fn names_are_quoted() {
    for (name, quoted) in [
        ("a b", "a\\040b"),
        ("domain\\user", "domain\\\\user"),
        ("x:,", "x\\072\\054"),
    ] {
        assert_eq!(quote(name), quoted);
        assert_eq!(unquote(quoted.as_bytes()), name.as_bytes());
    }
    // Not three digits, and nothing after a NUL
    assert_eq!(unquote(b"\\07\\8\\"), b"\\07\\8\\");
    assert_eq!(unquote(b"a\\000b"), b"a");
}

#[test]
fn parse_acl_sorts_by_kind() {
    let p = parse_acl("u:7:rwX,g:8:rw,d:u:9:r,default:g::rX,", true).unwrap();
    let text = |a: Option<Acl>| a.unwrap().to_text();
    assert_eq!(text(p.access), "g:8:rw-,m::rw-");
    assert_eq!(text(p.access_exec), "u:7:rwx");
    assert_eq!(text(p.default), "u:9:r--,g::r-x,m::r-x");

    assert_eq!(
        parse_acl("g:8:rw", false)
            .unwrap()
            .access
            .unwrap()
            .entries
            .len(),
        1
    );
    for bad in ["u::r:x:y", "x:u::r", "u"] {
        assert_eq!(parse_acl(bad, true), Err(Errno::EINVAL), "{bad}");
    }
}

#[test]
fn access_to_a_device_node_changes_hands() {
    let path = crate::fs_util::var_tmp_dir().unwrap()
        + &format!("/devnode-acl-test-{}", std::process::id());
    std::fs::write(&path, "").unwrap();
    let flags = nix::fcntl::OFlag::O_PATH | nix::fcntl::OFlag::O_CLOEXEC;
    let fd = nix::fcntl::open(path.as_str(), flags, Mode::empty()).unwrap();
    std::fs::remove_file(&path).unwrap();
    let users = || {
        let acl = Acl::get_at(fd.as_fd(), AclType::Access).unwrap();
        acl.entries
            .iter()
            .filter(|e| e.tag == AclTag::User)
            .map(|e| (e.id, e.perm.bits()))
            .collect::<Vec<_>>()
    };

    match devnode_acl(fd.as_fd(), &[1000]) {
        Err(e) if errno_is_not_supported(e) => return,
        r => r.unwrap(),
    }
    assert_eq!(users(), [(1000, 6)]);
    devnode_acl(fd.as_fd(), &[0, 1001]).unwrap();
    assert_eq!(users(), [(1001, 6)]);
    devnode_acl(fd.as_fd(), &[]).unwrap();
    assert_eq!(users(), []);
}
