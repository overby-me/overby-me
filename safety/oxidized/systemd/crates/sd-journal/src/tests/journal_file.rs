use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use sd_basic::Errno;
use sd_basic::id128::Id128;
use sd_basic::log::LOG_DEBUG;
use sd_basic::time::DualTimestamp;

use crate::compress::Compression;

use crate::journal_file::*;
use crate::journal_file_util::*;
use crate::journal_vacuum::journal_directory_vacuum;
use crate::mmap_cache::{mmap_cache_fd_got_sigbus, mmap_cache_new};
use crate::sigbus::sigbus_install;

const BOOT: Id128 = Id128::make("0123456789abcdef0123456789abcdef");
const RDWR: i32 = libc::O_RDWR | libc::O_CREAT;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let p = std::env::temp_dir().join(format!("sd-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &str, flags: i32) -> sd_basic::Result<JournalFile> {
    let file_flags = JournalFileFlags::COMPRESS;
    journal_file_open(
        None,
        Some(path),
        flags,
        file_flags,
        0o644,
        u64::MAX,
        Some(&mut JournalMetrics {
            max_size: 1024 * 1024,
            ..Default::default()
        }),
        &mmap_cache_new(),
        None,
    )
}

fn append(f: &mut JournalFile, i: u64) -> Object {
    let ts = DualTimestamp {
        realtime: 1_000_000 + i,
        monotonic: 1000 + i,
    };
    let number = format!("NUMBER={i}");
    let parity = format!("PARITY={}", i % 2);
    let long = format!("LONG={}", "0123456789".repeat(100 + (i % 7) as usize));
    let boot = format!("_BOOT_ID={BOOT}");
    let iovec = [
        number.as_bytes(),
        parity.as_bytes(),
        long.as_bytes(),
        boot.as_bytes(),
    ];
    journal_file_append_entry(f, Some(&ts), Some(BOOT), &iovec, None, None).unwrap()
}

/// Everything a reader does, on a file that may be corrupted. Errors are fine, panics are not.
fn read_everything(path: &str) {
    let Ok(mut f) = open(path, libc::O_RDONLY) else {
        return;
    };
    for direction in [Direction::Down, Direction::Up] {
        let mut p = 0;
        for _ in 0..200 {
            let Ok(Some(o)) = journal_file_next_entry(&mut f, p, direction) else {
                break;
            };
            p = o.offset;
            for i in 0..o.entry_n_items() {
                let _ =
                    journal_file_data_payload(&mut f, None, o.entry_item_object_offset(i), None, 0);
            }
        }
        for n in [0, 3, 57, 1000] {
            let _ = journal_file_move_to_entry_by_seqnum(&mut f, n, direction);
            let _ = journal_file_move_to_entry_by_realtime(&mut f, 1_000_000 + n, direction);
            let _ = journal_file_move_to_entry_by_monotonic(&mut f, BOOT, 1000 + n, direction);
        }
        if let Ok(Some(d)) = journal_file_find_data_object(&mut f, b"PARITY=1") {
            let _ = journal_file_move_to_entry_for_data(&mut f, &d, direction);
            let _ =
                journal_file_move_to_entry_by_realtime_for_data(&mut f, &d, 1_000_030, direction);
            let _ =
                journal_file_move_to_entry_by_monotonic_for_data(&mut f, &d, BOOT, 1030, direction);
        }
    }
    let _ = journal_file_get_cutoff_realtime_usec(&mut f);
    let _ = journal_file_get_cutoff_monotonic_usec(&mut f, BOOT);
    let _ = journal_file_find_field_object(&mut f, b"PARITY");
}

#[test]
fn append_and_find_in_all_modes() {
    let t = TempDir::new("modes");
    for (keyed, compact) in [(false, false), (false, true), (true, false), (true, true)] {
        for c in [
            Compression::None,
            Compression::Xz,
            Compression::Lz4,
            Compression::Zstd,
        ] {
            set_requested(keyed, compact, c);
            let path = t.path(&format!("{keyed}-{compact}-{c:?}.journal"));
            let mut f = open(&path, RDWR).unwrap();
            assert_eq!(
                (f.header.keyed_hash(), f.header.compact()),
                (keyed, compact)
            );
            assert_eq!(journal_file_compression(&f), c);
            for i in 0..100 {
                assert_eq!(append(&mut f, i).entry_seqnum(), i + 1);
            }
            assert_eq!(f.header.n_entries(), 100);

            for (i, direction, found) in [
                (0, Direction::Down, Some(0)),
                (0, Direction::Up, Some(0)),
                (42, Direction::Down, Some(42)),
                (42, Direction::Up, Some(42)),
                (200, Direction::Up, Some(99)),
                (200, Direction::Down, None),
            ] {
                let number = |f: &mut JournalFile, p: Option<u64>| {
                    p.map(|p| {
                        journal_file_move_to_object(f, ObjectType::Entry, p)
                            .unwrap()
                            .entry_seqnum()
                            - 1
                    })
                };
                let p = journal_file_move_to_entry_by_seqnum(&mut f, i + 1, direction).unwrap();
                assert_eq!(number(&mut f, p), found);
                let p = journal_file_move_to_entry_by_realtime(&mut f, 1_000_000 + i, direction)
                    .unwrap();
                assert_eq!(number(&mut f, p), found);
                let p = journal_file_move_to_entry_by_monotonic(&mut f, BOOT, 1000 + i, direction)
                    .unwrap();
                assert_eq!(number(&mut f, p), found);

                let d = journal_file_find_data_object(&mut f, b"PARITY=1")
                    .unwrap()
                    .unwrap();
                assert_eq!(d.data_n_entries(), 50);
                let p = journal_file_move_to_entry_by_monotonic_for_data(
                    &mut f,
                    &d,
                    BOOT,
                    1000 + i,
                    direction,
                )
                .unwrap();
                let odd = match direction {
                    Direction::Down => found.map(|i| i | 1),
                    Direction::Up => found.and_then(|i| {
                        if i % 2 == 1 {
                            Some(i)
                        } else {
                            i.checked_sub(1)
                        }
                    }),
                };
                assert_eq!(number(&mut f, p), odd);
            }
            assert!(
                journal_file_move_to_entry_by_realtime(&mut f, 1, Direction::Up)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                journal_file_get_cutoff_realtime_usec(&mut f).unwrap(),
                (1_000_000, 1_000_099)
            );
            assert_eq!(
                journal_file_get_cutoff_monotonic_usec(&mut f, BOOT).unwrap(),
                Some((1000, 1099))
            );
            assert_eq!(
                journal_file_get_cutoff_monotonic_usec(&mut f, Id128::ALLF).unwrap(),
                None
            );

            let long = format!("LONG={}", "0123456789".repeat(103));
            let d = journal_file_find_data_object(&mut f, long.as_bytes())
                .unwrap()
                .unwrap();
            assert_eq!(compression_from_object(&d), Some(c));
            let offset = d.offset;
            assert_eq!(
                &*journal_file_data_payload(&mut f, None, offset, None, 0)
                    .unwrap()
                    .unwrap(),
                long.as_bytes()
            );
            assert!(journal_file_data_payload_has_field(&mut f, Some(&d), 0, b"LONG").unwrap());
            assert!(
                journal_file_data_payload(&mut f, Some(&d), 0, Some(b"LON"), 0)
                    .unwrap()
                    .is_none()
            );
            journal_file_offline_close(f);
        }
    }
}

#[test]
fn refuses_what_it_should() {
    set_requested(true, true, Compression::Zstd);
    let t = TempDir::new("refuse");
    let path = t.path("a.journal");
    assert_eq!(open(&t.path("a"), RDWR).err(), Some(Errno::EINVAL));
    assert_eq!(
        open(&path, libc::O_RDONLY | libc::O_CREAT).err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(open(&path, libc::O_RDWR).err(), Some(Errno::ENOENT));

    let mut f = open(&path, RDWR).unwrap();
    append(&mut f, 0);
    // Still online: writing is refused, reading is not.
    assert_eq!(open(&path, RDWR).err(), Some(Errno::EBUSY));
    assert!(open(&path, libc::O_RDONLY).is_ok());

    let bad = [&b"no equals sign"[..], b""];
    for data in bad {
        assert_eq!(
            journal_file_append_entry(&mut f, None, None, &[data], None, None).err(),
            Some(Errno::EUCLEAN)
        );
    }
    assert_eq!(
        journal_file_append_entry(&mut f, None, None, &[b"lower=1"], None, None).err(),
        Some(Errno::EBADMSG)
    );

    let mut id = Id128::ALLF;
    assert_eq!(
        journal_file_append_entry(&mut f, None, None, &[b"A=1"], None, Some(&mut id)).err(),
        Some(Errno::EILSEQ)
    );
    f.strict_order = true;
    let early = DualTimestamp {
        realtime: 1,
        monotonic: 1,
    };
    let r = journal_file_append_entry(&mut f, Some(&early), Some(BOOT), &[b"A=1"], None, None);
    assert_eq!(r.err(), Some(Errno::EREMCHG));
    let early = DualTimestamp {
        realtime: 2_000_000,
        monotonic: 1,
    };
    let r = journal_file_append_entry(&mut f, Some(&early), Some(BOOT), &[b"A=1"], None, None);
    assert_eq!(r.err(), Some(Errno::ENOTNAM));

    journal_file_offline_close(f);
    assert!(open(&path, RDWR).is_ok());
}

#[test]
fn rotate_and_offline() {
    set_requested(true, true, Compression::Zstd);
    let t = TempDir::new("rotate");
    let path = t.path("system.journal");
    let m = mmap_cache_new();
    let mut deferred = DeferredCloses::new();
    let mut f = Some(open(&path, RDWR).unwrap());
    let seqnum_id = f.as_ref().unwrap().header.seqnum_id();

    let mut n = 0;
    for _ in 0..5 {
        let file = f.as_mut().unwrap();
        for _ in 0..10 {
            append(file, n);
            n += 1;
            // The next write waits for the thread or cancels it.
            journal_file_set_offline(file, n % 2 == 0).unwrap();
        }
        let new = journal_file_rotate(
            &mut f,
            &m,
            JournalFileFlags::COMPRESS,
            u64::MAX,
            Some(&mut deferred),
        )
        .unwrap();
        assert!(f.is_none());
        assert_eq!(
            (new.path.as_str(), new.header.seqnum_id()),
            (path.as_str(), seqnum_id)
        );
        assert_eq!(new.header.tail_entry_seqnum(), n);
        f = Some(new);
    }
    deferred.drain(..).for_each(journal_file_offline_close);
    journal_file_offline_close(f.unwrap());

    let archived = || {
        let mut names: Vec<_> = std::fs::read_dir(&t.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains('@'))
            .collect();
        names.sort();
        names
    };
    let names = archived();
    assert_eq!(names.len(), 5);
    for (i, name) in names.iter().enumerate() {
        assert!(name.starts_with(&format!("system@{seqnum_id}-{:016x}-", i * 10 + 1)));
        let f = open(&t.path(name), libc::O_RDONLY).unwrap();
        assert_eq!(
            (f.header.state(), f.header.n_entries()),
            (STATE_ARCHIVED, 10)
        );
    }

    // The active file counts, but is not deleted.
    let dir = t.0.to_str().unwrap();
    let oldest = journal_directory_vacuum(dir, 0, 3, 0, false).unwrap();
    assert_eq!(archived(), names[3..]);
    assert_eq!(oldest, Some(1_000_030));
    assert_eq!(journal_directory_vacuum(dir, 1, 0, 0, false).unwrap(), None);
    assert!(archived().is_empty());
    assert!(Path::new(&path).exists());
}

#[test]
fn open_reliably_replaces_a_corrupted_file() {
    set_requested(true, true, Compression::Zstd);
    let t = TempDir::new("reliably");
    let path = t.path("system.journal");
    let mut f = open(&path, RDWR).unwrap();
    for i in 0..3 {
        append(&mut f, i);
    }
    let id = f.header.seqnum_id();
    // Not closed properly
    drop(f);

    let f = journal_file_open_reliably(
        &path,
        RDWR,
        JournalFileFlags::COMPRESS,
        0o644,
        u64::MAX,
        None,
        &mmap_cache_new(),
    )
    .unwrap();
    assert_eq!(
        (
            f.header.seqnum_id(),
            f.header.tail_entry_seqnum(),
            f.header.n_entries()
        ),
        (id, 3, 0)
    );
    assert!(!journal_file_rotate_suggested(&f, 0, LOG_DEBUG));
    let n = std::fs::read_dir(&t.0).unwrap().filter(|e| {
        e.as_ref()
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .ends_with(".journal~")
    });
    assert_eq!(n.count(), 1);
}

#[test]
fn copies_entries() {
    set_requested(true, true, Compression::Zstd);
    let t = TempDir::new("copy");
    let mut from = open(&t.path("from.journal"), RDWR).unwrap();
    for i in 0..10 {
        append(&mut from, i);
    }
    set_requested(false, false, Compression::Lz4);
    let mut to = open(&t.path("to.journal"), RDWR).unwrap();
    let (mut seqnum, mut seqnum_id, mut p) = (0, Id128::NULL, 0);
    while let Some(o) = journal_file_next_entry(&mut from, p, Direction::Down).unwrap() {
        p = o.offset;
        journal_file_copy_entry(
            &mut from,
            &mut to,
            &o,
            Some(&mut seqnum),
            Some(&mut seqnum_id),
        )
        .unwrap();
    }
    assert_eq!(
        (seqnum, seqnum_id, to.header.n_entries()),
        (10, to.header.seqnum_id(), 10)
    );
    let a = journal_file_next_entry(&mut from, 0, Direction::Up)
        .unwrap()
        .unwrap();
    let b = journal_file_next_entry(&mut to, 0, Direction::Up)
        .unwrap()
        .unwrap();
    // The same in both, though the hashes in the files differ
    assert_eq!(a.entry_xor_hash(), b.entry_xor_hash());
}

#[test]
fn corrupted_files_do_not_panic() {
    set_requested(true, true, Compression::Zstd);
    let t = TempDir::new("corrupt");
    let path = t.path("good.journal");
    let mut f = open(&path, RDWR).unwrap();
    for i in 0..25 {
        append(&mut f, i);
    }
    let end = journal_file_tail_end_by_mmap(&mut f).unwrap() as usize;
    journal_file_offline_close(f);
    let good = std::fs::read(&path).unwrap();
    let hash_tables = HEADER_SIZE as usize + 2 * 16 + 1023 * 16 + 2047 * 16;

    // The header and the objects, the mostly empty hash tables only sparsely
    let positions = (0..HEADER_SIZE as usize)
        .chain((HEADER_SIZE as usize..hash_tables).step_by(1021))
        .chain((hash_tables..end).step_by(7));
    let bad = t.path("bad.journal");
    std::fs::write(&bad, &good).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&bad).unwrap();
    for p in positions {
        nix::sys::uio::pwrite(&file, &[good[p] ^ 1 << (p % 8)], p as i64).unwrap();
        read_everything(&bad);
        nix::sys::uio::pwrite(&file, &good[p..=p], p as i64).unwrap();
    }
    for len in (0..end).step_by(4099) {
        std::fs::write(&bad, &good[..len]).unwrap();
        read_everything(&bad);
    }
}

/// In a process of its own: a cache aborts on a SIGBUS that hit another one, and tests run in parallel.
#[test]
fn survives_truncation_of_an_open_file() {
    // SAFETY: the child only runs the function below and exits.
    match unsafe { nix::unistd::fork() }.unwrap() {
        nix::unistd::ForkResult::Child => {
            let r = std::panic::catch_unwind(truncate_open_file);
            // SAFETY: ends the child without running exit handlers of the test program.
            unsafe { libc::_exit(r.is_err().into()) }
        }
        nix::unistd::ForkResult::Parent { child } => {
            let status = nix::sys::wait::waitpid(child, None).unwrap();
            assert_eq!(status, nix::sys::wait::WaitStatus::Exited(child, 0));
        }
    }
}

fn truncate_open_file() {
    sigbus_install();
    set_requested(true, true, Compression::Zstd);
    let t = TempDir::new("sigbus");
    let path = t.path("a.journal");
    let mut f = open(&path, RDWR).unwrap();
    append(&mut f, 0);
    nix::unistd::ftruncate(&*f.fd, 0).unwrap();
    let r = journal_file_append_entry(&mut f, None, Some(BOOT), &[b"A=1"], None, None);
    assert_eq!(r.err(), Some(Errno::EIO));
    assert!(mmap_cache_fd_got_sigbus(&f.cache_fd));
    let _ = f.fd.as_fd();
}

#[test]
fn field_names() {
    for (name, valid) in [
        (&b"FOO"[..], true),
        (b"FOO_BAR1", true),
        (b"_FOO", false),
        (b"1FOO", false),
        (b"foo", false),
        (b"FOO-BAR", false),
        (b"", false),
        (&[b'A'; 64], true),
        (&[b'A'; 65], false),
    ] {
        assert_eq!(journal_field_valid(name, false), valid);
    }
    assert!(journal_field_valid(b"_FOO", true));

    assert_eq!(
        journal_file_parse_uid_from_filename("/x/user-1000.journal"),
        Ok(1000)
    );
    assert_eq!(
        journal_file_parse_uid_from_filename("/x/user-foo.journal"),
        Err(Errno::EINVAL)
    );
    for name in ["user-65535.journal", "user-65534.journal"] {
        let _ = journal_file_parse_uid_from_filename(name);
    }
    for name in [
        "user-1000@abc.journal",
        "system.journal",
        "user-1000.journal~",
        "/x/y",
    ] {
        assert_eq!(
            journal_file_parse_uid_from_filename(name),
            Err(Errno::EREMOTE)
        );
    }
    assert_eq!(
        journal_file_parse_uid_from_filename("/x/"),
        Err(Errno::EISDIR)
    );
}
