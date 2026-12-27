//! test-journal.c

use std::os::unix::fs::FileExt;

use nix::unistd::truncate;
use sd_basic::id128::sd_id128_randomize;
use sd_basic::time::DualTimestamp;

use super::test_journal_interleaving::{TestDirectory, in_child};
use super::*;
use crate::compress::Compression;
use crate::journal_authenticate_internal::journal_file_auth_append_tag;
use crate::journal_file_util::*;

const RDWR: i32 = libc::O_RDWR | libc::O_CREAT;

fn open_with(
    t: &TestDirectory,
    name: &str,
    flags: i32,
    file_flags: JournalFileFlags,
    threshold: u64,
) -> Result<JournalFile> {
    journal_file_open(
        None,
        Some(&t.file(name)),
        flags,
        file_flags,
        0o666,
        threshold,
        None,
        &mmap_cache_new(),
        None,
    )
}

fn open(t: &TestDirectory, flags: i32) -> Result<JournalFile> {
    open_with(
        t,
        "test.journal",
        flags,
        JournalFileFlags::COMPRESS,
        u64::MAX,
    )
}

fn append(f: &mut JournalFile, ts: &DualTimestamp, data: &[u8]) -> Result<Object> {
    journal_file_append_entry(f, Some(ts), None, &[data], None, None)
}

fn for_all_modes(test: impl Fn()) {
    for compact in [false, true] {
        set_requested(true, compact, Compression::Zstd);
        test();
    }
}

#[test]
fn non_empty() {
    for_all_modes(|| {
        let mut t = TestDirectory::new("non-empty");
        let flags = JournalFileFlags::COMPRESS | JournalFileFlags::SEAL;
        let m = mmap_cache_new();
        let mut f = t.open_file("test.journal", RDWR, flags, &m).unwrap();
        let ts = t.now();
        let fake_boot_id = sd_id128_randomize();

        append(&mut f, &ts, b"TEST1=1").unwrap();
        append(&mut f, &ts, b"TEST2=2").unwrap();
        journal_file_append_entry(
            &mut f,
            Some(&ts),
            Some(fake_boot_id),
            &[b"TEST1=1"],
            None,
            None,
        )
        .unwrap();
        journal_file_auth_append_tag(&mut f).unwrap();
        journal_file_dump(&mut f);

        let mut p = 0;
        for i in 1..=3 {
            let o = journal_file_next_entry(&mut f, p, Direction::Down)
                .unwrap()
                .unwrap();
            assert_eq!(o.entry_seqnum(), i);
            assert_eq!(o.entry_boot_id() == fake_boot_id, i == 3);
            p = o.offset;
        }
        assert!(
            journal_file_next_entry(&mut f, p, Direction::Down)
                .unwrap()
                .is_none()
        );
        let o = journal_file_next_entry(&mut f, 0, Direction::Down)
            .unwrap()
            .unwrap();
        assert_eq!(o.entry_seqnum(), 1);

        for (data, first, last) in [(b"TEST1=1", 1, 3), (b"TEST2=2", 2, 2)] {
            let d = journal_file_find_data_object(&mut f, data)
                .unwrap()
                .unwrap();
            for (direction, seqnum) in [(Direction::Down, first), (Direction::Up, last)] {
                let o = journal_file_move_to_entry_for_data(&mut f, &d, direction)
                    .unwrap()
                    .unwrap();
                assert_eq!(o.entry_seqnum(), seqnum);
            }
        }
        assert!(
            journal_file_find_data_object(&mut f, b"quux")
                .unwrap()
                .is_none()
        );

        for seqnum in [1, 3, 2] {
            let p = journal_file_move_to_entry_by_seqnum(&mut f, seqnum, Direction::Down)
                .unwrap()
                .unwrap();
            let o = journal_file_move_to_object(&mut f, ObjectType::Entry, p).unwrap();
            assert_eq!(o.entry_seqnum(), seqnum);
        }
        assert_eq!(
            journal_file_move_to_entry_by_seqnum(&mut f, 10, Direction::Down),
            Ok(None)
        );

        let mut f = Some(f);
        for _ in 0..2 {
            f = Some(journal_file_rotate(&mut f, &m, flags, u64::MAX, None).unwrap());
        }
        journal_file_offline_close(f.unwrap());
    });
}

#[test]
fn duplicate_entry_storage() {
    let mut t = TestDirectory::new("duplicate");
    let mut f = t
        .open_file(
            "test.journal",
            RDWR,
            JournalFileFlags::empty(),
            &mmap_cache_new(),
        )
        .unwrap();

    let iovec: [&[u8]; 6] = [
        b"BINARY=a\0b",
        b"DUPLICATE=value",
        b"REPEATED=one",
        b"DUPLICATE=value",
        b"EMPTY=",
        b"REPEATED=two",
    ];
    let expected_xor = iovec.iter().fold(0, |x, i| x ^ jenkins_hash64(i));

    let o = journal_file_append_entry(&mut f, Some(&t.now()), None, &iovec, None, None).unwrap();
    assert_eq!(o.entry_xor_hash(), expected_xor);
    assert_eq!(o.entry_n_items(), 5);

    let mut stored: Vec<_> = (0..o.entry_n_items())
        .map(|i| {
            journal_file_data_payload(&mut f, None, o.entry_item_object_offset(i), None, 0)
                .unwrap()
                .unwrap()
                .to_vec()
        })
        .collect();
    let mut expected: Vec<_> = iovec.iter().map(|i| i.to_vec()).collect();
    stored.sort();
    expected.sort();
    expected.dedup();
    assert_eq!(stored, expected);
    journal_file_offline_close(f);
}

#[test]
fn empty() {
    for_all_modes(|| {
        let t = TestDirectory::new("empty");
        let (compress, seal) = (JournalFileFlags::COMPRESS, JournalFileFlags::SEAL);
        for (name, flags) in [
            ("test.journal", JournalFileFlags::empty()),
            ("test-compress.journal", compress),
            ("test-seal.journal", seal),
            ("test-seal-compress.journal", compress | seal),
        ] {
            let mut f = t.open_file(name, RDWR, flags, &mmap_cache_new()).unwrap();
            assert_eq!(f.header.n_entries(), 0);
            journal_file_print_header(&mut f);
            assert!(
                journal_file_next_entry(&mut f, 0, Direction::Down)
                    .unwrap()
                    .is_none()
            );
            journal_file_offline_close(f);
        }
        // Without entries there is nothing to read, and that is no error.
        let mut j = t.journal();
        assert_eq!(sd_journal_next(&mut j), Ok(false));
        assert_eq!(j.files.len(), 4);
    });
}

fn is_compressed(threshold: u64, data_size: usize) -> bool {
    let mut t = TestDirectory::new("compress");
    let flags = JournalFileFlags::COMPRESS | JournalFileFlags::SEAL;
    let mut f = open_with(&t, "test.journal", RDWR, flags, threshold).unwrap();

    let mut data = b"FIELD=".to_vec();
    data.resize(data_size, 0);
    append(&mut f, &t.now(), &data).unwrap();
    journal_file_auth_append_tag(&mut f).unwrap();
    journal_file_dump(&mut f);

    // Read the object itself, as everything else decompresses it.
    let mut p = f.header.header_size();
    let o = loop {
        let o = journal_file_move_to_object(&mut f, ObjectType::Unused, p).unwrap();
        if o.type_() == ObjectType::Data {
            break o;
        }
        assert!(p < f.header.tail_object_offset());
        p += align64(o.size());
    };
    let compressed = compression_from_object(&o) != Some(Compression::None);
    drop(o);
    journal_file_offline_close(f);
    compressed
}

#[test]
fn min_compress_size() {
    for_all_modes(|| {
        for (threshold, data_size, compressed) in [
            // The default is 512.
            (u64::MAX, 255, false),
            (u64::MAX, 513, true),
            // Everything, but never less than 8 bytes
            (0, 96, true),
            (8, 96, true),
            (0, 7, false),
            // The boundary
            (256, 256, true),
            (256, 255, false),
        ] {
            assert_eq!(
                is_compressed(threshold, data_size),
                compressed,
                "{data_size} bytes, threshold {threshold}"
            );
        }
    });
}

/// Where the last array of a chain is, and the last entry that is in an array before it.
fn find_entry_array_cut(f: &mut JournalFile, first: u64) -> (u64, u64) {
    let (mut a, mut last_surviving_seqnum) = (first, 0);
    loop {
        let o = journal_file_move_to_object(f, ObjectType::EntryArray, a).unwrap();
        let next = o.entry_array_next_entry_array_offset();
        if next == 0 {
            // There have to be at least two arrays, so that losing one leaves a readable prefix.
            assert!(last_surviving_seqnum > 0);
            return (a, last_surviving_seqnum);
        }
        let last = o.entry_array_item(o.entry_array_n_items() - 1);
        last_surviving_seqnum = journal_file_move_to_object(f, ObjectType::Entry, last)
            .unwrap()
            .entry_seqnum();
        a = next;
    }
}

/// Loses the end of the file, or, if `zeroed_tail`, only what is written there.
fn cut(t: &TestDirectory, offset: u64, file_size: u64, zeroed_tail: bool) {
    let path = t.file("test.journal");
    assert!(file_size > offset);
    truncate(path.as_str(), offset as i64).unwrap();
    if zeroed_tail {
        truncate(path.as_str(), file_size as i64).unwrap();
    }
}

/// If the header says that there is more than there is on disk, what is there can be read.
#[test]
fn recover_truncated_linear() {
    for_all_modes(|| {
        for zeroed_tail in [false, true] {
            let mut t = TestDirectory::new("linear");
            let mut f = open(&t, RDWR).unwrap();
            let mut ts = t.now();
            for i in 0..200 {
                ts.realtime = i + 1;
                append(&mut f, &ts, b"LINE=x").unwrap();
            }
            let first = f.header.entry_array_offset();
            let (offset, last_surviving_seqnum) = find_entry_array_cut(&mut f, first);
            let file_size = f.last_stat.st_size as u64;
            journal_file_offline_close(f);
            cut(&t, offset, file_size, zeroed_tail);

            let mut f = open(&t, libc::O_RDONLY).unwrap();
            let (mut p, mut c, mut last_realtime) = (0, 0, 0);
            while let Ok(Some(o)) = journal_file_next_entry(&mut f, p, Direction::Down) {
                c += 1;
                assert_eq!(o.entry_seqnum(), c);
                (p, last_realtime) = (o.offset, o.entry_realtime());
            }
            assert_eq!(c, last_surviving_seqnum);
            assert!(c < 200);
            assert_eq!(
                journal_file_get_cutoff_realtime_usec(&mut f),
                Ok((1, last_realtime))
            );
            if zeroed_tail {
                let r = journal_file_move_to_object(&mut f, ObjectType::Unused, offset);
                assert_eq!(r.err(), Some(Errno::EBADMSG));
            }
            drop(f);

            // Nothing can be written if a part is missing. If the end was allocated, but is zero, the header is
            // consistent, so that is only found out when writing.
            let r = open(&t, libc::O_RDWR);
            if zeroed_tail {
                let mut f = r.unwrap();
                assert_eq!(append(&mut f, &ts, b"LINE=new").err(), Some(Errno::EBADMSG));
                journal_file_offline_close(f);
            } else {
                assert_eq!(r.err(), Some(Errno::ENODATA));
            }
        }
    });
}

/// The same for the entry arrays of a data object, where the entries are found by bisection.
#[test]
fn recover_truncated_indexed() {
    const FIELD: &[u8] = b"FOO=bar";

    for_all_modes(|| {
        for zeroed_tail in [false, true] {
            let mut t = TestDirectory::new("indexed");
            let mut f = open(&t, RDWR).unwrap();
            let ts = t.now();
            for _ in 0..200 {
                append(&mut f, &ts, FIELD).unwrap();
            }
            let d = journal_file_find_data_object(&mut f, FIELD)
                .unwrap()
                .unwrap();
            let (offset, last_surviving_seqnum) =
                find_entry_array_cut(&mut f, d.data_entry_array_offset());
            assert!(last_surviving_seqnum < 200);
            let file_size = f.last_stat.st_size as u64;
            drop(d);
            journal_file_offline_close(f);
            cut(&t, offset, file_size, zeroed_tail);

            let mut f = open(&t, libc::O_RDONLY).unwrap();
            let d = journal_file_find_data_object(&mut f, FIELD)
                .unwrap()
                .unwrap();
            for (seqnum, direction, found) in [
                // Falls back to the last entry that survived.
                (u64::MAX, Direction::Up, Some(last_surviving_seqnum)),
                // Nothing is found in the missing array, which is no error.
                (u64::MAX, Direction::Down, None),
                (last_surviving_seqnum + 1, Direction::Down, None),
                // The begin of the chain is intact.
                (0, Direction::Down, Some(1)),
            ] {
                let p =
                    journal_file_move_to_entry_by_seqnum_for_data(&mut f, &d, seqnum, direction)
                        .unwrap();
                let p = p.map(|p| {
                    journal_file_move_to_object(&mut f, ObjectType::Entry, p)
                        .unwrap()
                        .entry_seqnum()
                });
                assert_eq!(p, found, "{seqnum} {direction:?}");
            }
        }
    });
}

/// If the end of a hash chain is lost, what is before it is found.
#[test]
fn recover_truncated_hash_chain() {
    let find = |f: &mut JournalFile, field: bool, key: &str| {
        if field {
            journal_file_find_field_object(f, key.as_bytes())
        } else {
            journal_file_find_data_object(f, key.as_bytes())
        }
        .unwrap()
        .map(|o| o.offset)
    };

    for_all_modes(|| {
        for (field, zeroed_tail) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut t = TestDirectory::new("hash-chain");
            let mut f = open(&t, RDWR).unwrap();

            let (survives_value, survives_key, prefix, suffix) = if field {
                ("FIELD0=x", "FIELD0", "FIELD", "=x")
            } else {
                ("FOO=survives", "FOO=survives", "FOO=", "")
            };
            // The hash is different for every file, so look for a value that goes to the same bucket of this one.
            let size = if field {
                f.header.field_hash_table_size()
            } else {
                f.header.data_hash_table_size()
            };
            let bucket =
                |s: &str| journal_file_hash_data(&f, s.as_bytes()) % (size / HASH_ITEM_SIZE);
            let lost_key = (1..1_000_000)
                .map(|i| format!("{prefix}{i}"))
                .find(|k| bucket(k) == bucket(survives_key))
                .unwrap();

            let ts = t.now();
            append(&mut f, &ts, survives_value.as_bytes()).unwrap();
            append(&mut f, &ts, format!("{lost_key}{suffix}").as_bytes()).unwrap();
            let lost_offset = find(&mut f, field, &lost_key).unwrap();
            let file_size = f.last_stat.st_size as u64;
            journal_file_offline_close(f);
            cut(&t, lost_offset, file_size, zeroed_tail);

            let mut f = open(&t, libc::O_RDONLY).unwrap();
            assert!(find(&mut f, field, survives_key).is_some());
            assert_eq!(find(&mut f, field, &lost_key), None);
        }
    });
}

/// Writes an entry, and then makes the object that `find` returns its own successor, at `at` in the object.
fn make_cycle(
    t: &mut TestDirectory,
    find: fn(&mut JournalFile, &[u8]) -> Result<Option<Object>>,
    key: &[u8],
    at: u64,
) {
    let mut f = open(t, RDWR).unwrap();
    append(&mut f, &t.now(), b"CYCLE=x").unwrap();
    let p = find(&mut f, key).unwrap().unwrap().offset;
    journal_file_offline_close(f);

    let file = std::fs::File::options()
        .write(true)
        .open(t.file("test.journal"))
        .unwrap();
    file.write_all_at(&p.to_le_bytes(), p + at).unwrap();
}

/// Archiving punches holes into the entry arrays of all data objects, for which it follows all hash chains.
#[test]
fn punch_holes_hash_chain_cycle() {
    for_all_modes(|| {
        in_child(|| {
            let mut t = TestDirectory::new("punch");
            make_cycle(&mut t, journal_file_find_data_object, b"CYCLE=x", 24);
            let mut f = open(&t, libc::O_RDWR).unwrap();
            journal_file_archive(&mut f).unwrap();
            // If it follows the cycle this never returns.
            // SAFETY: plain integers, in a process of its own.
            unsafe { libc::alarm(10) };
            journal_file_offline_close(f);
        });
    });
}

/// A chain that loops back is refused, instead of returning the same field over and over again.
#[test]
fn enumerate_fields_hash_chain_cycle() {
    for_all_modes(|| {
        let mut t = TestDirectory::new("fields-cycle");
        make_cycle(&mut t, journal_file_find_field_object, b"CYCLE", 24);
        assert_eq!(
            sd_journal_enumerate_fields(&mut t.journal()),
            Err(Errno::EBADMSG)
        );
    });
}

#[test]
fn enumerate_unique_field_list_cycle() {
    for_all_modes(|| {
        let mut t = TestDirectory::new("unique-cycle");
        make_cycle(&mut t, journal_file_find_data_object, b"CYCLE=x", 32);
        let mut j = t.journal();
        sd_journal_query_unique(&mut j, "CYCLE").unwrap();
        assert_eq!(
            sd_journal_enumerate_unique(&mut j).err(),
            Some(Errno::EBADMSG)
        );
    });
}
