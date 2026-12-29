//! test-journal-init.c, test-journal-match.c, test-journal-enum.c, test-journal-stream.c and test-journal-flush.c

use std::os::unix::fs::FileExt;

use sd_basic::time::DualTimestamp;

use super::test_journal_interleaving::{TestDirectory, append, in_child, setup_interleaved};
use super::*;
use crate::compress::Compression;
use crate::journal_file_util::*;

fn text(d: &Data) -> &str {
    std::str::from_utf8(d).unwrap()
}

#[test]
fn journal_in_a_child() {
    let mut t = TestDirectory::new("init");
    setup_interleaved(&mut t);

    drop(sd_journal_open(JournalFlags::LOCAL_ONLY | JournalFlags::ASSUME_IMMUTABLE).unwrap());

    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(j.current_location.type_, LocationType::Head);
    in_child(std::panic::AssertUnwindSafe(|| {
        assert_eq!(sd_journal_get_realtime_usec(&mut j), Err(Errno::ECHILD));
        assert_eq!(sd_journal_seek_tail(&mut j), Err(Errno::ECHILD));
        assert_eq!(j.current_location.type_, LocationType::Head);
    }));
    assert_eq!(sd_journal_next(&mut j), Ok(true));

    assert_eq!(
        sd_journal_open_directory(&t.path, JournalFlags::LOCAL_ONLY).err(),
        Some(Errno::EINVAL)
    );
}

#[test]
fn match_expressions() {
    let j = &mut journal_new(JournalFlags::ASSUME_IMMUTABLE, None, None);
    assert_eq!(journal_make_match_string(j), "none");

    for bad in ["foobar", "foobar=waldo", "", "=", "=xxxxx", "__CURSOR=x"] {
        assert_eq!(
            sd_journal_add_match(j, bad.as_bytes()),
            Err(Errno::EINVAL),
            "{bad}"
        );
    }
    let mut add = |matches: &[&[u8]]| {
        matches
            .iter()
            .for_each(|m| sd_journal_add_match(j, m).unwrap())
    };
    add(&[
        b"A=\x01\x02",
        b"B=C\0D",
        b"HALLO=WALDO",
        b"QUUX=mmmm",
        b"QUUX=xxxxx",
        b"HALLO=",
        b"QUUX=xxxxx",
        b"QUUX=yyyyy",
        b"PIFF=paff",
    ]);
    sd_journal_add_disjunction(j).unwrap();
    let mut add = |matches: &[&[u8]]| {
        matches
            .iter()
            .for_each(|m| sd_journal_add_match(j, m).unwrap())
    };
    add(&[b"ONE=one", b"ONE=two", b"TWO=two"]);
    sd_journal_add_conjunction(j).unwrap();
    let mut add = |matches: &[&[u8]]| {
        matches
            .iter()
            .for_each(|m| sd_journal_add_match(j, m).unwrap())
    };
    add(&[b"L4_1=yes", b"L4_1=ok", b"L4_2=yes", b"L4_2=ok"]);
    sd_journal_add_disjunction(j).unwrap();
    let mut add = |matches: &[&[u8]]| {
        matches
            .iter()
            .for_each(|m| sd_journal_add_match(j, m).unwrap())
    };
    add(&[b"L3=yes", b"L3=ok"]);

    assert_eq!(
        journal_make_match_string(j),
        "(((L3=ok OR L3=yes) OR ((L4_2=ok OR L4_2=yes) AND (L4_1=ok OR L4_1=yes))) AND ((TWO=two AND (ONE=two OR ONE=one)) OR (PIFF=paff AND (QUUX=yyyyy OR QUUX=xxxxx OR QUUX=mmmm) AND (HALLO= OR HALLO=WALDO) AND B=C\\000D AND A=\\001\\002)))"
    );

    sd_journal_flush_matches(j);
    assert_eq!(journal_make_match_string(j), "none");
}

/// Reads the journal of the system that the test runs on.
#[test]
fn enumerate_backwards() {
    let j =
        &mut sd_journal_open(JournalFlags::LOCAL_ONLY | JournalFlags::ASSUME_IMMUTABLE).unwrap();
    sd_journal_add_match(j, b"_TRANSPORT=syslog").unwrap();
    sd_journal_add_match(j, b"_UID=0").unwrap();

    sd_journal_seek_tail(j).unwrap();
    for _ in 0..10 {
        if !sd_journal_previous(j).unwrap() {
            break;
        }
        assert!(
            sd_journal_get_data(j, "MESSAGE")
                .unwrap()
                .starts_with(b"MESSAGE=")
        );
    }
}

const N_ENTRIES: u32 = 200;

fn check_cursor(j: &mut Journal) {
    let cursor = sd_journal_get_cursor(j).unwrap();
    assert_eq!(sd_journal_test_cursor(j, &cursor), Ok(true));
}

/// Returns the numbers of the entries.
fn read_numbers(j: &mut Journal) -> Vec<u32> {
    let mut numbers = Vec::new();
    sd_journal_seek_head(j).unwrap();
    while sd_journal_next(j).unwrap() {
        sd_journal_get_data(j, "MAGIC").unwrap();
        numbers.push(
            text(&sd_journal_get_data(j, "NUMBER").unwrap())["NUMBER=".len()..]
                .parse()
                .unwrap(),
        );
        check_cursor(j);
    }
    numbers
}

fn check_stream(keyed_hash: bool, compact: bool) {
    set_requested(keyed_hash, compact, Compression::Zstd);
    let mut t = TestDirectory::new("stream");
    let m = mmap_cache_new();
    let open = |name| {
        t.open_file(
            name,
            libc::O_RDWR | libc::O_CREAT,
            JournalFileFlags::COMPRESS,
            &m,
        )
        .unwrap()
    };
    let (mut one, mut two, mut three) = (
        open("one.journal"),
        open("two.journal"),
        open("three.journal"),
    );
    for i in 0..N_ENTRIES {
        let ts = t.now();
        let fields = [
            format!("NUMBER={i}"),
            format!("MAGIC={}", if i % 5 == 0 { "quux" } else { "waldo" }),
        ];
        if i % 10 == 0 {
            append(&mut three, &ts, None, &fields, None, None).unwrap();
        } else {
            // Some entries are in two files, and are to be read once.
            if i % 3 == 0 {
                append(&mut two, &ts, None, &fields, None, None).unwrap();
            }
            append(&mut one, &ts, None, &fields, None, None).unwrap();
        }
    }
    [one, two, three]
        .into_iter()
        .for_each(journal_file_offline_close);

    let j = &mut t.journal();
    sd_journal_add_match(j, b"MAGIC=quux").unwrap();
    let mut backwards = Vec::new();
    sd_journal_seek_tail(j).unwrap();
    while sd_journal_previous(j).unwrap() {
        backwards.push(text(&sd_journal_get_data(j, "NUMBER").unwrap()).to_string());
        check_cursor(j);
    }
    let every_fifth: Vec<_> = (0..N_ENTRIES).step_by(5).collect();
    assert_eq!(
        backwards,
        every_fifth
            .iter()
            .rev()
            .map(|i| format!("NUMBER={i}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(read_numbers(j), every_fifth);

    sd_journal_flush_matches(j);
    assert_eq!(read_numbers(j), (0..N_ENTRIES).collect::<Vec<_>>());

    sd_journal_add_match(j, b"MAGIC=quux").unwrap();
    assert_eq!(journal_make_match_string(j), "MAGIC=quux");
    assert_eq!(read_numbers(j), every_fifth);

    sd_journal_flush_matches(j);
    for m in ["MAGIC=waldo", "NUMBER=10", "NUMBER=11", "NUMBER=12"] {
        sd_journal_add_match(j, m.as_bytes()).unwrap();
    }
    assert_eq!(
        journal_make_match_string(j),
        "((NUMBER=12 OR NUMBER=11 OR NUMBER=10) AND MAGIC=waldo)"
    );
    assert_eq!(read_numbers(j), [11, 12]);

    // Values that are in more than one file are returned once.
    sd_journal_query_unique(j, "NUMBER").unwrap();
    let mut values = Vec::new();
    while let Some(d) = sd_journal_enumerate_unique(j).unwrap() {
        values.push(text(&d)["NUMBER=".len()..].parse::<u32>().unwrap());
    }
    values.sort_unstable();
    assert_eq!(values, (0..N_ENTRIES).collect::<Vec<_>>());
}

#[test]
fn stream() {
    for (keyed_hash, compact) in [(false, true), (true, true), (true, false), (false, false)] {
        check_stream(keyed_hash, compact);
    }
}

/// Copies entries of the journal of the system that the test runs on.
fn check_flush(compact: bool) {
    set_requested(true, compact, Compression::Zstd);
    let t = TestDirectory::new("flush");
    let flags = libc::O_RDWR | libc::O_CREAT;
    let mut new_journal = t
        .open_file(
            "test.journal",
            flags,
            JournalFileFlags::empty(),
            &mmap_cache_new(),
        )
        .unwrap();

    let mut j = sd_journal_open(JournalFlags::ASSUME_IMMUTABLE).unwrap();
    sd_journal_set_data_threshold(&mut j, 0);
    sd_journal_seek_head(&mut j).unwrap();
    let mut n = 0;
    while n < 1000 && sd_journal_next(&mut j).unwrap() {
        let f = j.current_file_mut().unwrap();
        assert!(f.current_offset > 0);
        let o = journal_file_move_to_object(f, ObjectType::Entry, f.current_offset).unwrap();
        let r = journal_file_copy_entry(f, &mut new_journal, &o, None, None);
        // Corrupted, unsupported compression, rotated, or the clock went backwards.
        let fine = [
            Errno::EBADMSG,
            Errno::EPROTONOSUPPORT,
            Errno::EIO,
            Errno::EREMCHG,
        ];
        assert!(r.is_ok() || fine.contains(&r.unwrap_err()));
        n += 1;
    }
    if n == 0 {
        eprintln!("No journal entry found, skipping.");
        return;
    }

    // Open the new journal before the file is archived and taken offline.
    let mut j = t.journal();
    sd_journal_seek_tail(&mut j).unwrap();
    assert_eq!(sd_journal_step_one(&mut j, false), Ok(true));
    let f = j.current_file_mut().unwrap();
    assert_eq!(f.path, t.file("test.journal"));
    let p = journal_file_tail_end_by_mmap(f).unwrap();
    let mut check_empty_part = |gone: bool| {
        let mut q = align64(p + 1);
        while q < f.last_stat.st_size as u64 {
            let e = journal_file_move_to_object(f, ObjectType::Unused, q).err();
            let expected = [Some(Errno::EBADMSG), Some(Errno::EADDRNOTAVAIL)];
            assert!(
                expected.contains(&e) || gone && e == Some(Errno::EIDRM),
                "{e:?} at {q}"
            );
            q = align64(q + 1);
        }
    };
    check_empty_part(false);
    journal_file_archive(&mut new_journal).unwrap();
    journal_file_set_offline(&mut new_journal, true).unwrap();
    check_empty_part(true);
}

#[test]
fn flush() {
    check_flush(false);
    check_flush(true);
}

/// What test-journal-dump.c prints.
#[test]
fn headers_of_several_files() {
    let mut t = TestDirectory::new("dump");
    setup_interleaved(&mut t);
    let mut j = t.journal();
    journal_print_header(&mut j);
    assert_eq!(journal_get_directories(&j), [t.path.as_str()]);
    assert!(sd_journal_get_usage(&mut j).unwrap() > 0);
    // /var/tmp
    assert!(sd_journal_has_persistent_files(&j) && !sd_journal_has_runtime_files(&j));
}

#[test]
fn cutoffs() {
    let mut t = TestDirectory::new("cutoff");
    let mut j = t.journal();
    assert_eq!(sd_journal_get_cutoff_realtime_usec(&mut j), Ok(None));
    drop(j);

    setup_interleaved(&mut t);
    let j = &mut t.journal();
    sd_journal_seek_head(j).unwrap();
    assert_eq!(sd_journal_next(j), Ok(true));
    let (first, (first_mono, boot)) = (
        sd_journal_get_realtime_usec(j).unwrap(),
        sd_journal_get_monotonic_usec(j).unwrap(),
    );
    sd_journal_seek_tail(j).unwrap();
    assert_eq!(sd_journal_previous(j), Ok(true));
    let (last, (last_mono, _)) = (
        sd_journal_get_realtime_usec(j).unwrap(),
        sd_journal_get_monotonic_usec(j).unwrap(),
    );
    assert_eq!(
        sd_journal_get_cutoff_realtime_usec(j),
        Ok(Some((first, last)))
    );
    assert_eq!(
        sd_journal_get_cutoff_monotonic_usec(j, boot),
        Ok(Some((first_mono, last_mono)))
    );
    assert_eq!(
        sd_journal_get_cutoff_monotonic_usec(j, Id128::ALLF),
        Ok(None)
    );
}

#[test]
fn follows_files_that_appear_and_go() {
    let mut t = TestDirectory::new("follow");
    let mut j = sd_journal_open_directory(&t.path, JournalFlags::empty()).unwrap();
    // The first call only starts to watch.
    sd_journal_wait(&mut j, 0).unwrap();
    assert_eq!(sd_journal_wait(&mut j, 0), Ok(JournalEvent::Nop));

    setup_interleaved(&mut t);
    assert_eq!(
        sd_journal_wait(&mut j, USEC_INFINITY),
        Ok(JournalEvent::Invalidate)
    );
    assert_eq!(j.files.len(), 3);

    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    sd_journal_query_unique(&mut j, "NUMBER").unwrap();
    assert!(sd_journal_enumerate_unique(&mut j).unwrap().is_some());
    let read = j.current_file().unwrap().path.clone();
    let iterated = j.files[0].path.clone();

    for path in [&read, &iterated] {
        let _ = std::fs::remove_file(path);
    }
    assert_eq!(
        sd_journal_wait(&mut j, USEC_INFINITY),
        Ok(JournalEvent::Invalidate)
    );
    assert!(j.file_by_path(&read).is_none());
    assert!(j.current_file().is_none());
    assert!(sd_journal_enumerate_unique(&mut j).unwrap().is_none());

    // The entries of the files that are left are still read in order.
    sd_journal_seek_head(&mut j).unwrap();
    let mut last = 0;
    while sd_journal_next(&mut j).unwrap() {
        let t = sd_journal_get_realtime_usec(&mut j).unwrap();
        assert!(t > last);
        last = t;
    }
    assert!(last > 0);
}

#[test]
fn file_types() {
    let (system, user) = (JournalFlags::SYSTEM, JournalFlags::CURRENT_USER);
    let own = format!("user-{}", getuid());
    for (flags, name, wanted) in [
        (JournalFlags::empty(), "x.journal", true),
        (JournalFlags::empty(), "x.journal~", true),
        (JournalFlags::empty(), "x.journalx", false),
        (system, "system.journal", true),
        (system, "system@0-1-2.journal", true),
        (system, "system-x.journal", false),
        (system, "user-1.journal", false),
        (user, &format!("{own}.journal"), true),
        (user, &format!("{own}@1-2-3.journal"), true),
        (user, &format!("{own}0.journal"), false),
        (user, "remote-x.journal", false),
    ] {
        assert_eq!(file_type_wanted(flags, name), wanted, "{flags:?} {name}");
    }
}

#[test]
fn namespaces() {
    const ID: &str = "0123456789abcdef0123456789abcdef";
    let with = format!("{ID}.foo");
    for (name, namespace, matches) in [
        (ID, None, true),
        (ID, Some("foo"), false),
        (with.as_str(), None, false),
        (with.as_str(), Some("foo"), true),
        (with.as_str(), Some("bar"), false),
        ("remote", None, false),
        ("x.foo", Some("foo"), false),
    ] {
        assert_eq!(
            dirname_has_namespace(name, namespace),
            matches,
            "{name} {namespace:?}"
        );
    }
}

#[test]
fn numbers_in_cursors() {
    for (s, n) in [
        ("0", Ok(0)),
        ("1F", Ok(0x1f)),
        (" 0x1f", Ok(0x1f)),
        ("+a rest", Ok(10)),
        ("-1", Ok(u64::MAX)),
        ("ffffffffffffffff", Ok(u64::MAX)),
        ("1ffffffffffffffff", Ok(u64::MAX)),
        ("", Err(Errno::EINVAL)),
        ("x", Err(Errno::EINVAL)),
    ] {
        assert_eq!(scan_hex(s), n, "{s}");
    }
}

/// test-replace-var.c
#[test]
fn replaces_variables() {
    let lookup = |v: &str| format!("<<<{v}>>>").into_bytes();
    assert_eq!(
        replace_var(
            b"@@@foobar@xyz@HALLO@foobar@test@@testtest@TEST@...@@@",
            lookup
        ),
        b"@@@foobar@xyz<<<HALLO>>>foobar@test@@testtest<<<TEST>>>...@@@"
    );
    assert_eq!(
        replace_var("\u{fc}@A@\u{df}".as_bytes(), lookup),
        "\u{fc}<<<A>>>\u{df}".as_bytes()
    );
    // Neither the value of a field nor the catalog has to be text.
    assert_eq!(replace_var(b"\xfe@A@.", |_| vec![0xff]), b"\xfe\xff.");
}

/// With "+" for a disjunction, as on the command line of journalctl
fn read_matching(path: &str, matches: &[&str], forwards: bool) -> Vec<u32> {
    let mut j = sd_journal_open_files(&[path], JournalFlags::ASSUME_IMMUTABLE).unwrap();
    for m in matches {
        if *m == "+" {
            sd_journal_add_disjunction(&mut j).unwrap();
        } else {
            sd_journal_add_match(&mut j, m.as_bytes()).unwrap();
        }
    }
    if forwards {
        sd_journal_seek_head(&mut j).unwrap()
    } else {
        sd_journal_seek_tail(&mut j).unwrap()
    }
    let mut messages = Vec::new();
    while if forwards {
        sd_journal_next(&mut j)
    } else {
        sd_journal_previous(&mut j)
    }
    .unwrap()
    {
        messages.push(
            text(&sd_journal_get_data(&mut j, "MESSAGE").unwrap())["MESSAGE=".len()..]
                .parse()
                .unwrap(),
        );
    }
    messages
}

/// Upstream takes the offsets of the candidates of all terms, and only loads the entry that wins. So a broken entry
/// ends the iteration only when its turn comes, and not at all if another term rules it out.
#[test]
fn broken_entries_that_lose_against_others() {
    for compact in [false, true] {
        set_requested(true, compact, Compression::Zstd);
        let t = TestDirectory::new("broken");
        let path = t.file("test.journal");
        let flags = libc::O_RDWR | libc::O_CREAT;
        let mut f = t
            .open_file(
                "test.journal",
                flags,
                JournalFileFlags::COMPRESS,
                &mmap_cache_new(),
            )
            .unwrap();
        let boot_id = Id128::make("0123456789abcdef0123456789abcdef");
        let mut offsets = Vec::new();
        for i in 0..100u64 {
            let ts = DualTimestamp {
                realtime: 1000 * USEC_PER_SEC + i,
                monotonic: 1000 + i,
            };
            let mut fields = vec![
                format!("MESSAGE={i}"),
                format!("PRIORITY={}", if i % 10 == 0 { 6 } else { 5 }),
                format!("_BOOT_ID={boot_id}"),
            ];
            fields.extend((i % 4 == 0).then(|| "UNIT=a".into()));
            fields.extend((i % 6 == 0).then(|| "KIND=b".into()));
            offsets.push(append(&mut f, &ts, Some(boot_id), &fields, None, None).unwrap());
        }
        journal_file_offline_close(f);

        let file = std::fs::File::options().write(true).open(&path).unwrap();
        for i in [64, 70] {
            file.write_all_at(&[0; OBJECT_HEADER_SIZE as usize], offsets[i])
                .unwrap();
        }

        // How many entries C's journalctl prints for these files, forwards and backwards.
        for (matches, down, up) in [
            (&["PRIORITY=5", "PRIORITY=6"][..], 64, 29),
            (&["PRIORITY=6"], 7, 2),
            (&["UNIT=a", "KIND=b"], 9, 9),
            (&["UNIT=a", "KIND=b", "+", "PRIORITY=6"], 11, 5),
            (&["UNIT=a", "+", "KIND=b"], 21, 11),
            (&["UNIT=a", "PRIORITY=5", "PRIORITY=6"], 16, 8),
            (&["KIND=b"], 17, 17),
            (&[], 98, 98),
        ] {
            assert_eq!(
                read_matching(&path, matches, true).len(),
                down,
                "{matches:?} compact={compact}"
            );
            assert_eq!(
                read_matching(&path, matches, false).len(),
                up,
                "{matches:?} --reverse compact={compact}"
            );
        }
    }
}
