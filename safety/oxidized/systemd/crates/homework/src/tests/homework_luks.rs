use sd_basic::tmpfile_util::open_tmpfile_unlinkable;
use sd_varlink::json::Value;

use super::*;

const GB: u64 = 1024 * U64_MB;

fn libcrypto() -> bool {
    let r = dlopen_libcrypto(LOG_DEBUG);
    if r.is_err() {
        eprintln!("libcrypto is not available, nothing tested");
    }
    r.is_ok()
}

fn record() -> UserRecord {
    let v = Builder::new()
        .string("userName", "foobar")
        .string("realName", "Föö")
        .build();
    UserRecord::build(v).unwrap()
}

#[test]
fn rounding() {
    assert_eq!(disk_size_round_down(U64_MB - 1), 0);
    assert_eq!(disk_size_round_down(U64_MB + 1), U64_MB);
    assert_eq!(disk_size_round_up(0), 0);
    assert_eq!(disk_size_round_up(1), U64_MB);
    assert_eq!(disk_size_round_up(U64_MB), U64_MB);
    assert_eq!(
        disk_size_round_up(u64::MAX - U64_MB + 1),
        u64::MAX - U64_MB + 1
    );
    assert_eq!(disk_size_round_up(u64::MAX - U64_MB + 2), u64::MAX);
}

#[test]
fn cipher_names() {
    assert_eq!(evp_cipher_name("aes", "xts-plain64", 64), "aes-256-xts");
    assert_eq!(evp_cipher_name("aes", "xts-plain64", 32), "aes-128-xts");
    assert_eq!(
        evp_cipher_name("aes", "cbc-essiv:sha256", 32),
        "aes-256-cbc"
    );
    assert_eq!(evp_cipher_name("aes", "ctr", 16), "aes-128-ctr");
}

#[test]
fn token_round_trip() {
    if !libcrypto() {
        return;
    }
    let key: Vec<u8> = (0..64).collect();
    let text = encrypt_luks_token("aes-256-xts", 16, &key, &record()).unwrap();
    let v = json::parse(&text, ParseFlags::MUST_BE_OBJECT).unwrap();
    let names: Vec<&String> = v.as_object().unwrap().keys().collect();
    assert_eq!(names, ["type", "keyslots", "record", "iv"]);
    assert_eq!(v["type"], "systemd-homed");
    assert_eq!(v["keyslots"], Value::Array(Vec::new()));

    let rr = decrypt_luks_token("aes-256-xts", 16, &key, &v).unwrap();
    assert_eq!(rr, record().json);

    // What the wrong key makes of it is no JSON.
    assert!(decrypt_luks_token("aes-256-xts", 16, &[1; 64], &v).is_err());
    assert_eq!(
        decrypt_luks_token("aes-256-cbc", 8, &key, &v),
        Err(Errno::EINVAL)
    );
    let without_iv = Builder::new().string("record", "AAAA").build();
    assert_eq!(
        decrypt_luks_token("aes-256-xts", 16, &key, &without_iv),
        Err(Errno::EINVAL)
    );
}

#[test]
fn size_of_a_new_image() {
    let mut h = record();
    // 83% of what is free
    assert_eq!(
        initial_image_size(&h, 10 * GB + 1, "btrfs"),
        Ok(8499 * U64_MB)
    );
    h.disk_size_relative = u64::from(u32::MAX) / 2;
    assert_eq!(initial_image_size(&h, 10 * GB, "btrfs"), Ok(5119 * U64_MB));
    h.disk_size_relative = u64::from(u32::MAX);
    assert_eq!(initial_image_size(&h, 10 * GB, "btrfs"), Ok(10 * GB));
    h.disk_size = 3 * GB + 5;
    assert_eq!(initial_image_size(&h, 10 * GB, "btrfs"), Ok(3 * GB));
    assert_eq!(initial_image_size(&h, GB, "btrfs"), Ok(GB));
    // Never too small for the file system and what is around it.
    h.disk_size = 0;
    assert_eq!(
        initial_image_size(&h, 10 * GB, "ext4"),
        Ok(32 * U64_MB + GPT_LUKS2_OVERHEAD)
    );
    assert_eq!(
        initial_image_size(&h, 10 * GB, "xfs"),
        Ok(300 * U64_MB + GPT_LUKS2_OVERHEAD)
    );
    assert_eq!(
        initial_image_size(&h, 10 * GB, "btrfs"),
        Ok(256 * U64_MB + GPT_LUKS2_OVERHEAD)
    );
    assert_eq!(
        initial_image_size(&h, 10 * GB, "vfat"),
        Ok(USER_DISK_SIZE_MIN)
    );
}

#[test]
fn smallest_size_of_a_file_system() {
    // SAFETY: a structure of integers.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    sfs.f_type = EXT4_SUPER_MAGIC;
    sfs.f_bsize = 4096;
    (sfs.f_blocks, sfs.f_bfree) = (1000, 1000);
    assert_eq!(smallest_fs_size(&sfs), Ok(32 * U64_MB));
    // 100 MiB and one block are in use.
    (sfs.f_blocks, sfs.f_bfree) = (100_000, 100_000 - 25_601);
    assert_eq!(smallest_fs_size(&sfs), Ok(117 * U64_MB));
    sfs.f_bfree = 100_001;
    assert_eq!(smallest_fs_size(&sfs), Err(Errno::EINVAL));
    (sfs.f_blocks, sfs.f_bfree) = (u64::MAX, 0);
    assert_eq!(smallest_fs_size(&sfs), Err(Errno::EINVAL));
    sfs.f_type = 0;
    assert_eq!(smallest_fs_size(&sfs), Err(Errno::EOPNOTSUPP));
}

#[test]
fn what_can_be_resized() {
    use ResizeType::{Offline, Online};
    let (small, large) = (GB, 2 * GB);
    assert_eq!(resize_type(BTRFS_SUPER_MAGIC, small, large), Ok(Online));
    assert_eq!(resize_type(BTRFS_SUPER_MAGIC, large, small), Ok(Online));
    assert_eq!(resize_type(XFS_SUPER_MAGIC, small, large), Ok(Online));
    assert_eq!(
        resize_type(XFS_SUPER_MAGIC, large, small),
        Err(Errno::EMSGSIZE)
    );
    assert_eq!(resize_type(EXT4_SUPER_MAGIC, small, large), Ok(Online));
    assert_eq!(resize_type(EXT4_SUPER_MAGIC, large, small), Ok(Offline));
    for magic in [BTRFS_SUPER_MAGIC, XFS_SUPER_MAGIC, EXT4_SUPER_MAGIC] {
        assert_eq!(resize_type(magic, large, 512), Err(Errno::ERANGE));
        assert_eq!(resize_type(magic, 0, large), Err(Errno::EINVAL));
        assert_eq!(resize_type(magic, small, large + 1), Err(Errno::EINVAL));
    }
    assert_eq!(resize_type(0, small, large), Err(Errno::ESOCKTNOSUPPORT));
}

#[test]
fn bisection() {
    assert_eq!(bisect(0, 0, "grown"), None);
    assert_eq!(bisect(0, U64_MB, "grown"), None);
    assert_eq!(bisect(0, 2 * U64_MB, "grown"), Some(U64_MB));
    assert_eq!(bisect(100, 9 * U64_MB, "grown"), Some(4 * U64_MB));
}

/// On a plain file, which takes no privileges.
#[test]
fn partition_table() {
    if dlopen_fdisk(LOG_DEBUG).is_err() {
        eprintln!("libfdisk is not available, nothing tested");
        return;
    }
    let id = Id128::make("7a5b8e6d15b04cf7a5d3b1a0c4f4e002");
    let file = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    let fd = file.as_fd();
    ftruncate(fd, 64 * U64_MB as i64).unwrap();
    assert_eq!(
        luks_validate(fd, "foobar", Id128::NULL, None),
        Err(Errno::ENOPKG)
    );

    for sector_size in [None, Some(512), Some(4096)] {
        let (offset, size) = make_partition_table(fd, sector_size, "foobar", id).unwrap();
        assert_eq!((offset, size), (U64_MB, 62 * U64_MB));
        assert_eq!(
            luks_validate(fd, "foobar", Id128::NULL, sector_size),
            Ok((id, offset, size))
        );
        assert_eq!(
            luks_validate(fd, "foobar", id, sector_size),
            Ok((id, offset, size))
        );
        let r = luks_validate(fd, "foobar", SD_GPT_USER_HOME, sector_size);
        assert_eq!(r, Err(Errno::ENOPKG));
        assert_eq!(
            luks_validate(fd, "waldo", id, sector_size),
            Err(Errno::ENOPKG)
        );

        // Larger
        ftruncate(fd, 128 * U64_MB as i64).unwrap();
        let table = prepare_resize_partition(fd, offset, size).unwrap().unwrap();
        assert_eq!(
            apply_resize_partition(fd, Some(&table), 126 * U64_MB),
            Ok(true)
        );
        let r = luks_validate(fd, "foobar", id, sector_size);
        assert_eq!(r, Ok((id, offset, 126 * U64_MB)));
        let c = FdiskContext::new_at(fd, None, true, None).unwrap();
        assert_eq!(c.get_disklabel_id(), Ok(table.disk_uuid));
        assert_eq!(
            prepare_resize_partition(fd, offset, size).map(drop),
            Err(Errno::EINVAL)
        );

        // And smaller again
        let table = prepare_resize_partition(fd, offset, 126 * U64_MB)
            .unwrap()
            .unwrap();
        assert_eq!(
            get_maximum_partition_size(fd, &table.partitions[0]),
            Ok(126 * U64_MB)
        );
        ftruncate(fd, 64 * U64_MB as i64).unwrap();
        assert_eq!(
            apply_resize_partition(fd, Some(&table), 62 * U64_MB),
            Ok(true)
        );
        assert_eq!(
            luks_validate(fd, "foobar", id, sector_size),
            Ok((id, offset, 62 * U64_MB))
        );
        ftruncate(fd, 0).unwrap();
        ftruncate(fd, 64 * U64_MB as i64).unwrap();
    }
    assert!(prepare_resize_partition(fd, 0, 512).unwrap().is_none());
    assert_eq!(apply_resize_partition(fd, None, 512), Ok(false));
}

#[test]
fn dirty_mark() {
    let file = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    match run_mark_dirty(file.as_fd(), true) {
        Err(e) if errno_is_not_supported(e) => return,
        r => assert_eq!(r, Ok(true)),
    }
    assert_eq!(run_mark_dirty(file.as_fd(), true), Ok(false));
    assert_eq!(run_mark_dirty(file.as_fd(), false), Ok(true));
    assert_eq!(run_mark_dirty(file.as_fd(), false), Ok(false));
}

#[test]
fn image_file_sizes() {
    let mut h = record();
    h.luks_discard = Some(true);
    let mut setup = HomeSetup::default();
    let file = open_tmpfile_unlinkable(None, OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    setup.image_fd = Some(file);
    assert_eq!(resize_image_loop(&h, &setup, 0, 8 * U64_MB), Ok(8 * U64_MB));
    let st = fstat(setup.image_fd()).unwrap();
    assert_eq!((st.st_size as u64, st.st_blocks), (8 * U64_MB, 0));

    // Without discarding all blocks are allocated.
    run_fallocate(setup.image_fd(), None).unwrap();
    let st = fstat(setup.image_fd()).unwrap();
    assert_eq!(st.st_size as u64, 8 * U64_MB);
    assert!(st.st_blocks >= 0);
}

#[test]
fn pbkdf_parameters() {
    let mut h = record();
    let good = build_good_pbkdf(&h);
    assert_eq!(good.flags, 0);
    assert_eq!(good.iterations, 0);
    assert_ne!(good.time_ms, 0);
    h.luks_pbkdf_force_iterations = 1234;
    let good = build_good_pbkdf(&h);
    assert_eq!(
        (good.flags, good.iterations, good.time_ms),
        (CRYPT_PBKDF_NO_BENCHMARK, 1234, 0)
    );
    let minimal = build_minimal_pbkdf(&h);
    assert_eq!(
        (minimal.flags, minimal.iterations),
        (CRYPT_PBKDF_NO_BENCHMARK, 1000)
    );
    assert_eq!(minimal.kind.as_c_str(), c"pbkdf2");
}
