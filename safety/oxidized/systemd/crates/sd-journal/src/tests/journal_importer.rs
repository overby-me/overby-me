//! `test-journal-importer.c`, and what the importer does with data that is pushed to it.

use super::*;

const JOURNAL_1: &[u8] = include_bytes!("journal-data/journal-1.txt");

const COREDUMP_PROC_GROUP: &str = "COREDUMP_PROC_CGROUP=1:name=systemd:/\n\
    0::/user.slice/user-1002.slice/user@1002.service/gnome-terminal-server.service\n";

const EXPECTED: [&str; 6] = [
    "_BOOT_ID=1531fd22ec84429e85ae888b12fadb91",
    "_TRANSPORT=journal",
    COREDUMP_PROC_GROUP,
    "COREDUMP_RLIMIT=-1",
    COREDUMP_PROC_GROUP,
    "_SOURCE_REALTIME_TIMESTAMP=1478389147837945",
];

/// One that reads `data` from a pipe.
fn importer(data: &[u8]) -> JournalImporter {
    let (r, w) = nix::unistd::pipe().unwrap();
    assert_eq!(nix::unistd::write(&w, data), Ok(data.len()));
    JournalImporter::new(ImporterFd::Owned(r), None)
}

fn passive() -> JournalImporter {
    JournalImporter::new(ImporterFd::Passive(-1), None)
}

/// Processes until there is an entry, or nothing left.
fn process(imp: &mut JournalImporter) -> Result<bool> {
    while !imp.eof() {
        if imp.process_data()? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[test]
fn basic_parsing() {
    let mut imp = importer(JOURNAL_1);
    assert_eq!(process(&mut imp), Ok(true));

    // We read one entry, so we should get EOF on next read, but not yet
    assert!(!imp.eof());
    assert_eq!(imp.iovw(), EXPECTED.map(str::as_bytes));

    assert_eq!(imp.process_data(), Ok(false));
    assert!(imp.eof());
}

#[test]
fn bad_input() {
    let mut imp = importer(JOURNAL_1);
    let mut r = Ok(false);
    while !imp.eof() {
        r = imp.process_data();
    }
    // If we don't have enough input, false is returned
    assert_eq!(r, Ok(false));
}

#[test]
fn pushed_byte_by_byte() {
    let mut imp = passive();
    let mut entries = 0;
    for c in JOURNAL_1.iter().chain(JOURNAL_1) {
        imp.push_data(&[*c]).unwrap();
        loop {
            match imp.process_data() {
                Err(Errno::EAGAIN) => break,
                Ok(true) => {
                    assert_eq!(imp.iovw(), EXPECTED.map(str::as_bytes));
                    assert_eq!(imp.ts.realtime, 1478389147837970);
                    assert_eq!(imp.ts.monotonic, 643741389288);
                    assert_eq!(imp.boot_id.to_string(), "1531fd22ec84429e85ae888b12fadb91");
                    imp.drop_iovw();
                    entries += 1;
                }
                r => assert_eq!(r, Ok(false)),
            }
        }
    }
    assert_eq!(entries, 2);
    assert_eq!(imp.bytes_remaining(), 0);
}

fn push(data: &[u8]) -> (JournalImporter, Result<bool>) {
    let mut imp = passive();
    imp.push_data(data).unwrap();
    let r = process(&mut imp);
    (imp, r)
}

#[test]
fn special_and_invalid_fields() {
    let (imp, r) = push(b"__CURSOR=x\n__SEQNUM=1\n__SEQNUM_ID=2\n__WHAT=ever\ninva lid=1\nA=1\n0B=2\nLOWER\0=x\n_C=\n\n");
    assert_eq!(r, Ok(true));
    assert_eq!(imp.iovw(), [&b"A=1"[..], b"_C="]);

    assert_eq!(push(b"__REALTIME_TIMESTAMP=0\n").1, Err(Errno::ERANGE));
    assert_eq!(push(b"__REALTIME_TIMESTAMP=x\n").1, Err(Errno::EINVAL));
    assert_eq!(
        push(b"__MONOTONIC_TIMESTAMP=36028797018963968\n").1,
        Err(Errno::ERANGE)
    );
    assert_eq!(push(b"_BOOT_ID=x\n").1, Err(Errno::EINVAL));
    // What follows a NUL does not count.
    assert_eq!(
        push(b"__REALTIME_TIMESTAMP=17\0abc\nA=\n\n").0.ts.realtime,
        17
    );
}

#[test]
fn binary_fields() {
    let (imp, r) = push(b"A\n\x03\0\0\0\0\0\0\0x\ny\nB\n\0\0\0\0\0\0\0\0\nC=1\n\n");
    assert_eq!(r, Ok(true));
    // A binary field of no length at all is dropped, not stored as an empty one.
    assert_eq!(imp.iovw(), [&b"A=x\ny"[..], b"C=1"]);

    assert_eq!(push(b"A\n\x03\0\0\0\0\0\0\0x\nyz").1, Err(Errno::EINVAL));
    assert_eq!(push(b"A\n\xff\xff\xff\xff\0\0\0\0").1, Err(Errno::EINVAL));
    assert_eq!(push(b"A\n\x03\0\0\0\0\0\0\0x\n").1, Err(Errno::EAGAIN));
}

#[test]
fn too_many_fields() {
    let (imp, r) = push(&b"A=1\n".repeat(1025));
    assert_eq!(r, Err(Errno::E2BIG));
    assert_eq!(imp.iovw().len(), 1024);
}
