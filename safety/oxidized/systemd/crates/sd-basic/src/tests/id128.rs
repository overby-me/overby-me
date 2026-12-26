use super::*;
use crate::tmpfile_util::{mkdtemp_malloc, open_tmpfile_unlinkable};
use nix::unistd::{Whence, ftruncate, lseek};

const WALDI: Id128 = Id128::make("0102030405060708090a0b0c0d0e0f10");
const STR_WALDI: &str = "0102030405060708090a0b0c0d0e0f10";
const UUID_WALDI: &str = "01020304-0506-0708-090a-0b0c0d0e0f10";
const UUID_URN_WALDI: &str = "urn:uuid:01020304-0506-0708-090a-0b0c0d0e0f10";
const PLAIN: Id128Flags = Id128Flags::FORMAT_PLAIN;
const UUID: Id128Flags = Id128Flags::FORMAT_UUID;
const ANY: Id128Flags = Id128Flags::FORMAT_ANY;

#[test]
fn strings() {
    let id = sd_id128_randomize();
    assert_eq!(sd_id128_from_string(&id.to_string()), Ok(id));
    assert_eq!(WALDI.to_string(), STR_WALDI);
    assert_eq!(WALDI.to_uuid_string(), UUID_WALDI);
    for s in [
        STR_WALDI,
        UUID_WALDI,
        UUID_URN_WALDI,
        "URN:UUID:01020304-0506-0708-090a-0b0c0d0e0f10",
    ] {
        assert_eq!(sd_id128_from_string(s), Ok(WALDI), "{s}");
        assert_eq!(id128_from_string_nonzero(s), Ok(WALDI), "{s}");
        assert_eq!(sd_id128_string_equal(s, WALDI), Ok(true), "{s}");
    }
    for s in [
        "",
        "01020304-0506-0708-090a-0b0c0d0e0f101",
        "01020304-0506-0708-090a-0b0c0d0e0f10-",
        "01020304-0506-0708-090a0b0c0d0e0f10",
        "010203040506-0708-090a-0b0c0d0e0f10",
        "urn:uuid:0102030405060708090a0b0c0d0e0f10",
        "urn:uuid:01020304-0506-0708-090a0b0c0d0e0f10",
    ] {
        assert_eq!(sd_id128_from_string(s), Err(Errno::EINVAL), "{s}");
        assert_eq!(id128_from_string_nonzero(s), Err(Errno::EINVAL), "{s}");
        assert!(!id128_is_valid(s), "{s}");
    }
    assert_eq!(
        id128_from_string_nonzero(&Id128::NULL.to_string()),
        Err(Errno::ENXIO)
    );
    let null_urn = "urn:uuid:00000000-0000-0000-0000-000000000000";
    assert_eq!(id128_from_string_nonzero(null_urn), Err(Errno::ENXIO));
    assert!(id128_is_valid(STR_WALDI) && id128_is_valid(UUID_WALDI));
}

#[test]
fn files() {
    let file = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    let fd = file.as_fd();
    let rewind = || assert_eq!(lseek(fd, 0, Whence::SeekSet), Ok(0));
    let read = |f| {
        rewind();
        id128_read_fd(fd, f)
    };
    let truncate = || {
        rewind();
        ftruncate(fd, 0).unwrap();
    };

    let id = sd_id128_randomize();
    id128_write_fd(fd, UUID, id).unwrap();
    assert_eq!(
        (read(PLAIN), read(UUID), read(ANY)),
        (Err(Errno::EUCLEAN), Ok(id), Ok(id))
    );
    truncate();
    id128_write_fd(fd, PLAIN, id).unwrap();
    assert_eq!(
        (read(PLAIN), read(UUID), read(ANY)),
        (Ok(id), Err(Errno::EUCLEAN), Ok(id))
    );
    truncate();
    loop_write(fd, id.to_string()).unwrap();
    assert_eq!((read(PLAIN), read(UUID)), (Ok(id), Err(Errno::EUCLEAN)));
    truncate();
    loop_write(fd, id.to_uuid_string()).unwrap();
    assert_eq!((read(PLAIN), read(UUID)), (Err(Errno::EUCLEAN), Ok(id)));

    for (contents, error) in [
        ("", Errno::ENOMEDIUM),
        ("uninitialized", Errno::ENOPKG),
        ("uninitialized\n", Errno::ENOPKG),
        ("uninitialized\nfoo", Errno::EUCLEAN),
        ("uninit", Errno::EUCLEAN),
        ("0102030405060708090a0b0c0d0e0f1x", Errno::EUCLEAN),
        ("0102030405060708090a0b0c0d0e0f10x", Errno::EUCLEAN),
    ] {
        truncate();
        loop_write(fd, contents).unwrap();
        assert_eq!(read(ANY), Err(error), "{contents:?}");
    }
}

#[test]
fn app_specific() {
    let (a, b) = (
        Id128::make("51df0b4bc3b04c9780e299b98ca373b8"),
        Id128::make("f03daaeb1c334b43a732172944bf772e"),
    );
    assert_eq!(
        sd_id128_get_app_specific(a, b),
        Ok(Id128::make("1dee5954e75c4d6fb96cc6c04ca18a86"))
    );
    assert_eq!(
        sd_id128_get_app_specific(Id128::ALLF, Id128::NULL),
        Err(Errno::ENXIO)
    );
    assert!(sd_id128_get_app_specific(Id128::NULL, Id128::ALLF).is_ok());
    if let Ok(id) = sd_id128_get_machine() {
        assert_ne!(sd_id128_get_machine_app_specific(a), Ok(id));
        assert_ne!(
            sd_id128_get_machine_app_specific(a),
            sd_id128_get_machine_app_specific(b)
        );
    }
    if let Ok(id) = sd_id128_get_invocation() {
        assert_ne!(sd_id128_get_invocation_app_specific(a), Ok(id));
    }
}

#[test]
fn boot_id() {
    let id = id128_get_boot().unwrap();
    assert_eq!(sd_id128_get_boot(), Ok(id));
    let contents = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    assert_eq!(contents.trim_end(), id.to_uuid_string());
}

#[test]
fn below_a_directory() {
    let t = mkdtemp_malloc(None).unwrap();
    let at = |p: &str| format!("{t}/{p}");
    std::fs::create_dir(at("etc")).unwrap();
    std::os::unix::fs::symlink("etc", at("etc2")).unwrap();
    std::os::unix::fs::symlink("machine-id", at("etc/hoge-id")).unwrap();
    let dir = std::fs::File::open(&t).unwrap();
    let tfd = dir.as_fd();
    let id = sd_id128_randomize();

    id128_write_at(tfd, "etc/machine-id", PLAIN, id).unwrap();
    // The file is read-only.
    let expected = if nix::unistd::geteuid().is_root() {
        Ok(())
    } else {
        Err(Errno::EACCES)
    };
    assert_eq!(id128_write_at(tfd, "etc/machine-id", PLAIN, id), expected);
    std::fs::remove_file(at("etc/machine-id")).unwrap();
    assert_eq!(
        id128_write_at(tfd, "etc/hoge-id", PLAIN, id),
        Err(Errno::EEXIST)
    );
    id128_write_at(tfd, "etc2/machine-id", PLAIN, id).unwrap();

    for path in [
        "etc/machine-id",
        "etc2/machine-id",
        "etc/hoge-id",
        "etc2/hoge-id",
    ] {
        assert_eq!(id128_read_at(tfd, path, PLAIN), Ok(id), "{path}");
        assert_eq!(id128_read(&at(path), PLAIN), Ok(id), "{path}");
    }
    assert_eq!(id128_get_machine_at(tfd), Ok(id));
    assert_eq!(id128_get_machine(Some(&t)), Ok(id));

    let refuse = PLAIN | Id128Flags::REFUSE_NULL;
    assert_eq!(
        id128_write_at(tfd, "zero-id", refuse, Id128::NULL),
        Err(Errno::ENOMEDIUM)
    );
    std::fs::remove_file(at("zero-id")).unwrap();
    id128_write_at(tfd, "zero-id", PLAIN, Id128::NULL).unwrap();
    assert_eq!(id128_read_at(tfd, "zero-id", PLAIN), Ok(Id128::NULL));
    assert_eq!(id128_read_at(tfd, "zero-id", refuse), Err(Errno::ENOMEDIUM));
    std::fs::remove_dir_all(t).unwrap();
}

#[test]
fn digest() {
    // The first half of the SHA-256 sum, with the bits of a version 4 UUID.
    assert_eq!(
        id128_digest("abc").to_string(),
        "ba7816bf8f014fea814140de5dae2223"
    );
}
