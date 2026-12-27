use std::os::unix::fs::FileExt;

use sd_basic::log::{LOG_CRIT, log_set_max_level};
use sd_basic::time::DualTimestamp;

use super::*;
use crate::journal_authenticate::tests::{INTERVAL, TestKey};
use crate::journal_file_util::journal_file_offline_close;

const N_ENTRIES: u64 = if cfg!(debug_assertions) { 300 } else { 6000 };
const RANDOM_RANGE: u64 = 77;

fn raw_verify(path: &str, key: Option<&str>) -> Result {
    let mut f = journal_file_open(
        None,
        Some(path),
        libc::O_RDONLY,
        JournalFileFlags::COMPRESS,
        0o666,
        u64::MAX,
        None,
        &mmap_cache_new(),
        None,
    )?;
    journal_file_verify(&mut f, key, false).map(|_| ())
}

fn create(path: &str, file_flags: JournalFileFlags) -> JournalFile {
    let flags = libc::O_RDWR | libc::O_CREAT;
    journal_file_open(
        None,
        Some(path),
        flags,
        file_flags,
        0o666,
        u64::MAX,
        None,
        &mmap_cache_new(),
        None,
    )
    .unwrap()
}

struct Toggle {
    file: File,
    p: u64,
}

impl Toggle {
    fn new(path: &str, p: u64) -> Self {
        let t = Self {
            file: File::options().read(true).write(true).open(path).unwrap(),
            p,
        };
        t.toggle();
        t
    }

    fn toggle(&self) {
        let mut b = [0];
        self.file.read_exact_at(&mut b, self.p / 8).unwrap();
        b[0] ^= 1 << (self.p % 8);
        self.file.write_all_at(&b, self.p / 8).unwrap();
    }
}

impl Drop for Toggle {
    fn drop(&mut self) {
        self.toggle();
    }
}

fn run_test(seal: bool, n_bits: u64) {
    log_set_max_level(LOG_CRIT);
    let test_key = TestKey::new();
    let path = format!("{}/test.journal", test_key.dir);
    let start = 1000 * INTERVAL;
    let key = seal.then_some("000102-030405-060708-090a0b/3e8-f4240");

    let seal_flag = if seal {
        JournalFileFlags::SEAL
    } else {
        JournalFileFlags::empty()
    };
    let mut f = create(&path, JournalFileFlags::COMPRESS | seal_flag);
    let mut random = 1u64;
    for n in 0..N_ENTRIES {
        random = random
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // Five epochs in all
        let ts = DualTimestamp {
            realtime: start + n * 5 * INTERVAL / N_ENTRIES,
            monotonic: 1 + n,
        };
        let field = format!("RANDOM={}", (random >> 33) % RANDOM_RANGE);
        journal_file_append_entry(&mut f, Some(&ts), None, &[field.as_bytes()], None, None)
            .unwrap();
    }
    assert_eq!(f.header.sealed(), seal);
    let end = f.header.tail_object_offset() + 64;
    journal_file_offline_close(f);

    raw_verify(&path, key).unwrap();

    // Bits of the first objects, where upstream does this, and of others all over the file. Whether that is
    // noticed depends on the bit, but it has to end one way or the other.
    let first = 38448 * 8;
    let step = (end * 8 - first) / n_bits;
    let mut undetected = 0;
    for p in (first..first + n_bits).chain((first..end * 8).step_by(step as usize | 1)) {
        let _toggle = Toggle::new(&path, p);
        undetected += u64::from(raw_verify(&path, key).is_ok());
    }
    assert!(
        undetected < n_bits,
        "{undetected} of {} not detected",
        2 * n_bits
    );
    raw_verify(&path, key).unwrap();
}

#[test]
fn toggled_bits() {
    run_test(false, 256);
}

#[test]
fn toggled_bits_sealed() {
    run_test(true, 48);
}

/// A chain of data objects that leads back to its beginning
#[test]
fn hash_chain_cycle() {
    log_set_max_level(LOG_CRIT);
    let test_key = TestKey::new();
    let path = format!("{}/test.journal", test_key.dir);
    let mut f = create(&path, JournalFileFlags::empty());

    // Data objects in the same hash chain. The hash is keyed, hence compute the value against this file.
    let buckets = f.header.data_hash_table_size() / HASH_ITEM_SIZE;
    let first = b"CYCLE=first".to_vec();
    let bucket = journal_file_hash_data(&f, &first) % buckets;
    let mut fields = vec![first];
    fields.extend(
        (0..1_000_000)
            .map(|i| format!("CYCLE={i}").into_bytes())
            .filter(|v| journal_file_hash_data(&f, v) % buckets == bucket)
            .take(2),
    );
    let mut offsets = Vec::new();
    for v in &fields {
        journal_file_append_entry(&mut f, None, None, &[v], None, None).unwrap();
        offsets.push(
            journal_file_find_data_object(&mut f, v)
                .unwrap()
                .unwrap()
                .offset,
        );
    }
    assert!(offsets.is_sorted());
    journal_file_offline_close(f);
    assert_eq!(raw_verify(&path, None), Ok(()));

    // Next to the last one, so that the entry with the last one makes verification look for it in vain.
    let file = File::options().write(true).open(&path).unwrap();
    file.write_all_at(&offsets[0].to_le_bytes(), offsets[1] + 24)
        .unwrap();
    assert_eq!(raw_verify(&path, None), Err(Errno::EBADMSG));
}

#[test]
fn messages_about_the_header() {
    log_set_max_level(LOG_CRIT);
    let test_key = TestKey::new();
    let path = format!("{}/test.journal", test_key.dir);
    let mut f = create(&path, JournalFileFlags::empty());
    for i in 0..3 {
        let field = format!("A={i}");
        journal_file_append_entry(&mut f, None, None, &[field.as_bytes()], None, None).unwrap();
    }
    journal_file_offline_close(f);
    // Reserved, tail object, and all counters and times that have to match
    for offset in [
        17, 23, 136, 144, 152, 160, 168, 184, 192, 208, 216, 224, 232,
    ] {
        let _toggle = Toggle::new(&path, offset * 8);
        assert!(raw_verify(&path, None).is_err(), "{offset}");
    }
    raw_verify(&path, None).unwrap();
}
