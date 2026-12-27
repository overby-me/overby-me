use std::io::Write;

use sd_basic::time::DualTimestamp;

use super::*;
use crate::journal_authenticate_internal::*;
use crate::journal_file::*;
use crate::journal_file_util::journal_file_offline_close;
use crate::journal_verify::journal_file_verify;
use crate::mmap_cache::mmap_cache_new;

pub const INTERVAL: Usec = 1_000_000;
const START: Usec = 1000 * INTERVAL;
const SEED: [u8; FSPRG_RECOMMENDED_SEEDLEN] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
/// The verification key for the above.
const KEY: &str = "000102-030405-060708-090a0b/3e8-f4240";

/// A sealing key in a directory of its own, used by this thread.
pub struct TestKey {
    pub dir: String,
}

impl TestKey {
    pub fn new() -> Self {
        let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
        let key = Self { dir };
        key.write(&key.header(), &key.state(0));
        TEST_FSS_PATH.set(Some(key.path()));
        key
    }

    fn path(&self) -> String {
        format!("{}/fss", self.dir)
    }

    fn header(&self) -> FssHeader {
        FssHeader {
            signature: FSS_HEADER_SIGNATURE,
            compatible_flags: 0,
            incompatible_flags: 0,
            machine_id: sd_id128_get_machine().unwrap(),
            boot_id: Id128::NULL,
            header_size: FSS_HEADER_SIZE as u64,
            start_usec: START,
            interval_usec: INTERVAL,
            fsprg_secpar: FSPRG_RECOMMENDED_SECPAR,
            fsprg_state_size: fsprg_state_size(FSPRG_RECOMMENDED_SECPAR) as u64,
        }
    }

    fn state(&self, epoch: u64) -> Vec<u8> {
        let mut state = vec![0; fsprg_state_size(FSPRG_RECOMMENDED_SECPAR)];
        fsprg_generate_state(FSPRG_RECOMMENDED_SECPAR, epoch, &SEED, &mut state).unwrap();
        state
    }

    fn write(&self, header: &FssHeader, state: &[u8]) {
        let mut f = std::fs::File::create(self.path()).unwrap();
        f.write_all(&header.to_bytes()).unwrap();
        f.write_all(state).unwrap();
    }

    fn epoch(&self) -> u64 {
        fsprg_get_epoch(&std::fs::read(self.path()).unwrap()[FSS_HEADER_SIZE..]).unwrap()
    }
}

impl Drop for TestKey {
    fn drop(&mut self) {
        TEST_FSS_PATH.set(None);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open(path: &str, flags: i32) -> Result<JournalFile> {
    let metrics = &mut JournalMetrics::default();
    let file_flags = JournalFileFlags::COMPRESS | JournalFileFlags::SEAL;
    journal_file_open(
        None,
        Some(path),
        flags,
        file_flags,
        0o644,
        u64::MAX,
        Some(metrics),
        &mmap_cache_new(),
        None,
    )
}

/// Appends an entry in the middle of the epoch.
fn append(f: &mut JournalFile, epoch: u64) {
    let ts = DualTimestamp {
        realtime: START + epoch * INTERVAL + INTERVAL / 2,
        monotonic: epoch + 1,
    };
    let message = format!("MESSAGE=epoch {epoch}");
    journal_file_append_entry(
        f,
        Some(&ts),
        None,
        &[message.as_bytes(), b"A=B"],
        None,
        None,
    )
    .unwrap();
}

#[test]
fn header_layout() {
    let key = TestKey::new();
    let h = FssHeader {
        compatible_flags: 1,
        incompatible_flags: 2,
        boot_id: Id128::from_bytes([7; 16]),
        ..key.header()
    };
    let b = h.to_bytes();
    assert_eq!(FssHeader::from_bytes(&b), h);
    assert_eq!(
        (b[8], b[12], b[32], b[47], b[48], &b[72..74], b[80]),
        (1, 2, 7, 7, 88, &[0, 6][..], 138)
    );
}

#[test]
fn load_checks() {
    let key = TestKey::new();
    let state = key.state(0);
    let good = key.header();
    assert!(journal_file_auth_load().is_ok());

    let check = |change: fn(&mut FssHeader), e: Errno| {
        let mut h = good;
        change(&mut h);
        key.write(&h, &state);
        assert_eq!(journal_file_auth_load().unwrap_err(), e);
    };
    check(|h| h.signature[0] = b'L', Errno::EBADMSG);
    check(|h| h.incompatible_flags = 1, Errno::EPROTONOSUPPORT);
    check(|h| h.header_size = 87, Errno::EBADMSG);
    check(|h| h.header_size = u64::MAX, Errno::EBADMSG);
    check(|h| h.header_size = 89, Errno::ENODATA);
    check(|h| h.fsprg_secpar = 1537, Errno::EBADMSG);
    check(|h| h.fsprg_secpar = 1520, Errno::EBADMSG);
    check(|h| h.fsprg_state_size += 1, Errno::EBADMSG);
    check(
        |h| h.machine_id = Id128::from_bytes([1; 16]),
        Errno::EHOSTDOWN,
    );
    check(|h| h.start_usec = 0, Errno::EBADMSG);
    check(|h| h.interval_usec = 0, Errno::EBADMSG);

    std::fs::write(key.path(), &good.to_bytes()[..87]).unwrap();
    assert_eq!(journal_file_auth_load().unwrap_err(), Errno::ENODATA);
    std::fs::remove_file(key.path()).unwrap();
    assert_eq!(journal_file_auth_load().unwrap_err(), Errno::ENOENT);
}

#[test]
fn verification_keys() {
    let c = journal_auth_load_key(KEY).unwrap();
    assert_eq!((c.fss_start_usec, c.fss_interval_usec), (START, INTERVAL));
    assert_eq!(c.fsprg_seed.as_ref().unwrap().0, SEED);
    for good in [
        "000102030405060708090a0b/3e8-f4240",
        "--00-01-02030405060708090a0b/0x3e8-+f4240 ",
    ] {
        let c = journal_auth_load_key(good).unwrap();
        assert_eq!(
            (c.fss_start_usec, c.fss_interval_usec),
            (START, INTERVAL),
            "{good}"
        );
    }
    let bad = [
        "",
        "000102",
        "0-00102-030405-060708-090a0b/3e8-f4240",
        "000102-030405-060708-090a0b",
        "000102-030405-060708-090a0b-/3e8-f4240",
        "000102-030405-060708-090a0b/3e8",
        "000102-030405-060708-090a0b/3e8-",
        "000102-030405-060708-090a0b/0-f4240",
        "000102-030405-060708-090a0b/3e8-0",
        "000102-030405-060708-090a0b/ffffffffffffffff-2",
        "00010g-030405-060708-090a0b/3e8-f4240",
    ];
    for bad in bad {
        assert_eq!(
            journal_auth_load_key(bad).unwrap_err(),
            Errno::EKEYREJECTED,
            "{bad}"
        );
    }
}

#[test]
fn epochs() {
    let mut c = journal_auth_load_key(KEY).unwrap();
    assert_eq!(
        journal_auth_epoch_to_realtime_usec(&c, 0),
        Ok((START, START + INTERVAL))
    );
    assert_eq!(
        journal_auth_epoch_to_realtime_usec(&c, 3),
        Ok((START + 3 * INTERVAL, START + 4 * INTERVAL))
    );
    assert_eq!(
        journal_auth_epoch_to_realtime_usec(&c, u64::MAX / 2),
        Err(Errno::ERANGE)
    );

    let key = TestKey::new();
    for goal in [2, 3, 3, 0, 7] {
        journal_auth_seek(&mut c, goal).unwrap();
        assert!(c.fsprg_state.get() == key.state(goal));
        assert_eq!(
            journal_auth_next_evolve_usec(&c),
            Ok(START + (goal + 1) * INTERVAL)
        );
    }
    assert_eq!(journal_auth_end(&mut c), Err(Errno::EINVAL));
}

#[test]
fn seal_and_verify() {
    let key = TestKey::new();
    let path = format!("{}/test.journal", key.dir);

    let mut f = open(&path, libc::O_RDWR | libc::O_CREAT).unwrap();
    assert!(f.header.sealed() && f.header.sealed_continuous());
    assert_eq!(f.header.n_tags(), 1);
    for epoch in [0, 0, 1, 4, 4, 5] {
        append(&mut f, epoch);
        assert_eq!(key.epoch(), epoch);
        assert_eq!(f.header.n_tags(), 1 + epoch);
    }
    assert_eq!(
        journal_file_auth_next_evolve_usec(&f),
        Ok(START + 6 * INTERVAL)
    );
    journal_file_offline_close(f);

    let verify = |key: Option<&str>| {
        journal_file_verify(&mut open(&path, libc::O_RDONLY).unwrap(), key, false)
    };
    assert_eq!(verify(None), Err(Errno::ENOKEY));
    assert_eq!(verify(Some("nonsense")), Err(Errno::EKEYREJECTED));
    let v = verify(Some(KEY)).unwrap();
    assert_eq!(v.first_contained, START + INTERVAL / 2);
    assert_eq!(v.last_validated, START + 6 * INTERVAL);
    assert_eq!(v.last_contained, START + 5 * INTERVAL + INTERVAL / 2);

    // Of another machine, or another time
    assert_eq!(verify(Some(&KEY.replace("0a", "0b"))), Err(Errno::EBADMSG));
    assert_eq!(
        verify(Some(&KEY.replace("3e8", "3e7"))),
        Err(Errno::EBADMSG)
    );

    // Closing appended a tag. The one that ends the epoch after the file was opened again is a second one
    // for the same epoch, which upstream's verification does not accept either.
    let mut f = open(&path, libc::O_RDWR).unwrap();
    assert_eq!(f.header.n_tags(), 7);
    append(&mut f, 6);
    assert_eq!(f.header.n_tags(), 8);
    journal_file_offline_close(f);
    assert_eq!(verify(Some(KEY)), Err(Errno::EBADMSG));

    std::fs::remove_file(key.path()).unwrap();
    assert_eq!(open(&path, libc::O_RDWR).unwrap_err(), Errno::ENOENT);
}

/// What is not covered by hashes is covered by the seal.
#[test]
fn forgery_is_detected() {
    let key = TestKey::new();
    let path = format!("{}/test.journal", key.dir);
    let mut f = open(&path, libc::O_RDWR | libc::O_CREAT).unwrap();
    let mut entry = 0;
    for epoch in 0..3 {
        append(&mut f, epoch);
        if epoch == 1 {
            entry = f.header.tail_entry_offset();
        }
    }
    let monotonic = entry + 32;
    journal_file_offline_close(f);

    let verify =
        || journal_file_verify(&mut open(&path, libc::O_RDONLY).unwrap(), Some(KEY), false);
    assert!(verify().is_ok());
    let original = std::fs::read(&path).unwrap();
    assert_eq!(original[entry as usize], ObjectType::Entry as u8);

    // The monotonic timestamp of the second entry, 2 before: still in order.
    let mut forged = original.clone();
    assert_eq!(forged[monotonic as usize], 2);
    forged[monotonic as usize] = 3;
    std::fs::write(&path, &forged).unwrap();
    assert_eq!(verify(), Err(Errno::EBADMSG));
}
