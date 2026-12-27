//! test-journal-interleaving.c: skipping around in a journal of several files.

use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, fork, ftruncate};
use sd_basic::chattr_util::chattr_path;
use sd_basic::id128::sd_id128_randomize;
use sd_basic::random_util::random_u64_range;
use sd_basic::time::{DualTimestamp, USEC_PER_MSEC};
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;
use crate::compress::Compression;
use crate::journal_file_util::*;
use crate::journal_vacuum::journal_directory_vacuum;
use crate::logs_show::{journal_find_boot, journal_get_boots};
use crate::mmap_cache::mmap_cache_fd_got_sigbus;
use crate::sigbus::{sigbus_install, sigbus_reset};

const FS_NOCOW_FL: u32 = 0x0080_0000;

/// A directory for journal files, and the clock that makes the entries in it have distinct timestamps.
pub(super) struct TestDirectory {
    pub path: String,
    previous_ts: DualTimestamp,
}

impl TestDirectory {
    pub fn new(name: &str) -> Self {
        let path = mkdtemp_malloc(Some(&format!("/var/tmp/journal-{name}-XXXXXX"))).unwrap();
        // Faster on btrfs.
        let _ = chattr_path(&path, FS_NOCOW_FL, FS_NOCOW_FL);
        Self {
            path,
            previous_ts: DualTimestamp {
                realtime: 0,
                monotonic: 0,
            },
        }
    }

    pub fn file(&self, name: &str) -> String {
        path_join(&[&self.path, name])
    }

    pub fn open_file(
        &self,
        name: &str,
        flags: i32,
        file_flags: JournalFileFlags,
        m: &MMapCache,
    ) -> Result<JournalFile> {
        journal_file_open(
            None,
            Some(&self.file(name)),
            flags,
            file_flags,
            0o644,
            u64::MAX,
            None,
            m,
            None,
        )
    }

    fn open(&self, name: &str) -> JournalFile {
        self.open_file(
            name,
            libc::O_RDWR | libc::O_CREAT,
            JournalFileFlags::COMPRESS,
            &mmap_cache_new(),
        )
        .unwrap()
    }

    fn open_strict(&self, name: &str) -> JournalFile {
        let flags = JournalFileFlags::COMPRESS | JournalFileFlags::STRICT_ORDER;
        self.open_file(name, libc::O_RDWR | libc::O_CREAT, flags, &mmap_cache_new())
            .unwrap()
    }

    pub fn journal(&self) -> Journal {
        sd_journal_open_directory(&self.path, JournalFlags::ASSUME_IMMUTABLE).unwrap()
    }

    pub fn now(&mut self) -> DualTimestamp {
        let mut ts = DualTimestamp::now();
        ts.monotonic = ts.monotonic.max(self.previous_ts.monotonic + 1);
        ts.realtime = ts.realtime.max(self.previous_ts.realtime + 1);
        self.previous_ts = ts;
        ts
    }

    /// Returns the offset of the entry.
    fn append_number(
        &mut self,
        f: &mut JournalFile,
        n: u32,
        boot_id: Option<Id128>,
        seqnum: Option<&mut u64>,
    ) -> u64 {
        let ts = self.now();
        let mut fields = vec![
            format!("NUMBER={n}"),
            format!("LESS_THAN_FIVE={}", if n < 5 { "yes" } else { "no" }),
        ];
        fields.extend(boot_id.map(|id| format!("_BOOT_ID={id}")));
        append(f, &ts, boot_id, &fields, seqnum, None).unwrap()
    }

    fn append_unreferenced_data(&self, f: &mut JournalFile, boot_id: Id128) {
        let ts = DualTimestamp {
            monotonic: usec_sub_unsigned(self.previous_ts.monotonic, 10),
            realtime: usec_sub_unsigned(self.previous_ts.realtime, 10),
        };
        let r = append(
            f,
            &ts,
            Some(boot_id),
            &[format!("_BOOT_ID={boot_id}")],
            None,
            None,
        );
        assert_eq!(r, Err(Errno::EREMCHG));
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = journal_directory_vacuum(&self.path, 3_000_000, 0, 0, true);
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub(super) fn append(
    f: &mut JournalFile,
    ts: &DualTimestamp,
    boot_id: Option<Id128>,
    fields: &[String],
    seqnum: Option<&mut u64>,
    seqnum_id: Option<&mut Id128>,
) -> Result<u64> {
    let iovec: Vec<_> = fields.iter().map(|f| f.as_bytes()).collect();
    journal_file_append_entry(f, Some(ts), boot_id, &iovec, seqnum, seqnum_id).map(|o| o.offset)
}

fn number(j: &mut Journal) -> u32 {
    let d = sd_journal_get_data(j, "NUMBER").unwrap();
    std::str::from_utf8(&d["NUMBER=".len()..])
        .unwrap()
        .parse()
        .unwrap()
}

fn check_numbers_down(j: &mut Journal, count: u32) {
    for i in 1..=count {
        assert_eq!(number(j), i);
        assert_eq!(sd_journal_next(j), Ok(i != count));
    }
}

fn check_numbers_up(j: &mut Journal, count: u32) {
    for i in (1..=count).rev() {
        assert_eq!(number(j), i);
        assert_eq!(sd_journal_previous(j), Ok(i != 1));
    }
}

fn setup_sequential(t: &mut TestDirectory) {
    let (mut f1, mut f2, mut f3) = (
        t.open("one.journal"),
        t.open("two.journal"),
        t.open("three.journal"),
    );
    let id = Some(sd_id128_randomize());
    t.append_number(&mut f1, 1, id, None);
    t.append_number(&mut f1, 2, id, None);
    t.append_number(&mut f1, 3, id, None);
    t.append_number(&mut f2, 4, id, None);
    let id = Some(sd_id128_randomize());
    t.append_number(&mut f2, 5, id, None);
    t.append_number(&mut f2, 6, id, None);
    t.append_number(&mut f3, 7, id, None);
    t.append_number(&mut f3, 8, id, None);
    let id = Some(sd_id128_randomize());
    t.append_number(&mut f3, 9, id, None);
    [f1, f2, f3]
        .into_iter()
        .for_each(journal_file_offline_close);
}

pub(super) fn setup_interleaved(t: &mut TestDirectory) {
    let mut f = [
        t.open("one.journal"),
        t.open("two.journal"),
        t.open("three.journal"),
    ];
    let id = Some(sd_id128_randomize());
    for n in 1..=9 {
        t.append_number(&mut f[(n as usize - 1) % 3], n, id, None);
    }
    f.into_iter().for_each(journal_file_offline_close);
}

/// For issue #29275.
fn setup_unreferenced_data(t: &mut TestDirectory) {
    let mut files = Vec::new();
    for (i, name) in ["one.journal", "two.journal", "three.journal"]
        .iter()
        .enumerate()
    {
        files.push(t.open_strict(name));
        let id = sd_id128_randomize();
        if i > 0 {
            t.append_unreferenced_data(&mut files[i - 1], id);
        }
        for n in 1..=3 {
            t.append_number(&mut files[i], i as u32 * 3 + n, Some(id), None);
        }
    }
    files.into_iter().for_each(journal_file_offline_close);
}

fn check_cursors(j: &mut Journal) {
    let mut cursors = Vec::new();
    sd_journal_seek_head(j).unwrap();
    while sd_journal_next(j).unwrap() {
        let cursor = sd_journal_get_cursor(j).unwrap();
        assert_eq!(sd_journal_test_cursor(j, &cursor), Ok(true));
        cursors.push(cursor);
    }

    for c in &cursors {
        sd_journal_seek_cursor(j, c).unwrap();
        sd_journal_next(j).unwrap();
        assert_eq!(sd_journal_test_cursor(j, c), Ok(true));
    }
    sd_journal_seek_head(j).unwrap();
    for c in &cursors {
        sd_journal_next(j).unwrap();
        assert_eq!(sd_journal_test_cursor(j, c), Ok(true));
    }
    for c in &cursors {
        sd_journal_seek_cursor(j, c).unwrap();
        sd_journal_previous(j).unwrap();
        assert_eq!(sd_journal_test_cursor(j, c), Ok(true));
    }
    sd_journal_seek_tail(j).unwrap();
    for c in cursors.iter().rev() {
        sd_journal_previous(j).unwrap();
        assert_eq!(sd_journal_test_cursor(j, c), Ok(true));
    }
}

fn check_skip(setup: fn(&mut TestDirectory)) {
    let mut t = TestDirectory::new("skip");
    setup(&mut t);

    // Seek to head, iterate down.
    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    check_numbers_down(&mut j, 9);

    // There is nothing before the first entry.
    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_previous(&mut j), Ok(false));
    check_numbers_down(&mut j, 9);

    // Seek to head twice.
    let mut j = t.journal();
    for _ in 0..2 {
        sd_journal_seek_head(&mut j).unwrap();
        assert_eq!(sd_journal_next(&mut j), Ok(true));
    }
    check_numbers_down(&mut j, 9);

    // Seek to head, move to previous, then iterate down.
    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_previous(&mut j), Ok(false));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    check_numbers_down(&mut j, 9);

    // Seek to head, walk several steps, then iterate down.
    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    for _ in 0..3 {
        assert_eq!(sd_journal_previous(&mut j), Ok(false));
    }
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    for _ in 0..2 {
        assert_eq!(sd_journal_previous(&mut j), Ok(false));
    }
    check_numbers_down(&mut j, 9);

    // Seek to tail, iterate up.
    let mut j = t.journal();
    sd_journal_seek_tail(&mut j).unwrap();
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    check_numbers_up(&mut j, 9);

    // Seek to tail twice.
    let mut j = t.journal();
    for _ in 0..2 {
        sd_journal_seek_tail(&mut j).unwrap();
        assert_eq!(sd_journal_previous(&mut j), Ok(true));
    }
    check_numbers_up(&mut j, 9);

    // Seek to tail, move to next, then iterate up.
    let mut j = t.journal();
    sd_journal_seek_tail(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(false));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    check_numbers_up(&mut j, 9);

    // Seek to tail, walk several steps, then iterate up.
    let mut j = t.journal();
    sd_journal_seek_tail(&mut j).unwrap();
    for _ in 0..3 {
        assert_eq!(sd_journal_next(&mut j), Ok(false));
    }
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    for _ in 0..2 {
        assert_eq!(sd_journal_next(&mut j), Ok(false));
    }
    check_numbers_up(&mut j, 9);

    // Seek to tail, skip to head, iterate down.
    let mut j = t.journal();
    sd_journal_seek_tail(&mut j).unwrap();
    assert_eq!(sd_journal_previous_skip(&mut j, 9), Ok(9));
    check_numbers_down(&mut j, 9);

    // Seek to tail, skip to head in a more complex way, then iterate down.
    let mut j = t.journal();
    sd_journal_seek_tail(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(false));
    assert_eq!(sd_journal_previous_skip(&mut j, 4), Ok(4));
    assert_eq!(sd_journal_previous_skip(&mut j, 5), Ok(5));
    assert_eq!(sd_journal_previous(&mut j), Ok(false));
    assert_eq!(sd_journal_previous_skip(&mut j, 5), Ok(0));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_previous_skip(&mut j, 5), Ok(1));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_previous_skip(&mut j, 5), Ok(3));
    check_numbers_down(&mut j, 9);

    // Seek to head, skip to tail, iterate up.
    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next_skip(&mut j, 9), Ok(9));
    check_numbers_up(&mut j, 9);

    // Seek to head, skip to tail in a more complex way, then iterate up.
    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_previous(&mut j), Ok(false));
    assert_eq!(sd_journal_next_skip(&mut j, 4), Ok(4));
    assert_eq!(sd_journal_next_skip(&mut j, 5), Ok(5));
    assert_eq!(sd_journal_next(&mut j), Ok(false));
    assert_eq!(sd_journal_next_skip(&mut j, 5), Ok(0));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    assert_eq!(sd_journal_next_skip(&mut j, 5), Ok(1));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    assert_eq!(sd_journal_previous(&mut j), Ok(true));
    assert_eq!(sd_journal_next_skip(&mut j, 5), Ok(3));
    check_numbers_up(&mut j, 9);

    // For issue #31516.
    let mut j = t.journal();
    let matches: [&[&str]; 6] = [
        &[],
        &["LESS_THAN_FIVE=yes"],
        &["LESS_THAN_FIVE=no"],
        &["LESS_THAN_FIVE=hoge"],
        &["LESS_THAN_FIVE=yes", "NUMBER=3"],
        &[
            "LESS_THAN_FIVE=yes",
            "NUMBER=3",
            "NUMBER=4",
            "NUMBER=5",
            "NUMBER=6",
        ],
    ];
    for m in matches {
        sd_journal_flush_matches(&mut j);
        for i in m {
            sd_journal_add_match(&mut j, i.as_bytes()).unwrap();
        }
        check_cursors(&mut j);
    }
}

#[test]
fn skip() {
    check_skip(setup_sequential);
    check_skip(setup_interleaved);
}

/// Reads the first entry, so that two.journal becomes the next candidate, and then removes that file while it is
/// open and mapped, as vacuuming does.
fn remove_unlinked_selected_file(truncate: bool, refresh_stat: bool) {
    let mut t = TestDirectory::new("unlinked");
    setup_interleaved(&mut t);

    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(number(&mut j), 1);

    let two = t.file("two.journal");
    let n = j.files.get_index_of(&two).unwrap();
    let f = &mut j.files[n];
    assert_eq!(f.location_type, LocationType::Seek);

    if truncate && !refresh_stat {
        sigbus_install();
    }

    // The file stays open and mapped while its name goes away.
    let file = std::fs::File::options().write(true).open(&two).unwrap();
    std::fs::remove_file(&two).unwrap();

    if truncate {
        // The lookup only looks at the size of the file when the entry is outside of the cached size. Truncating
        // to the offset of the entry and refreshing that size takes this path. Without refreshing, touching the
        // mapping raises SIGBUS and the lookup fails with EIO.
        ftruncate(
            &file,
            if refresh_stat {
                f.current_offset as i64
            } else {
                0
            },
        )
        .unwrap();
        if refresh_stat {
            assert_eq!(journal_file_fstat(f), Err(Errno::EIDRM));
        } else {
            assert_eq!(f.header.state(), STATE_OFFLINE);
            assert!(mmap_cache_fd_got_sigbus(&f.cache_fd));
        }
    } else {
        // A deallocated range reads back as zeroes.
        file.write_all_at(&[ObjectType::Unused as u8], f.current_offset)
            .unwrap();
        file.sync_all().unwrap();
    }

    let st = fstat(&f.fd).unwrap();
    assert_eq!(st.st_nlink, 0);
    if refresh_stat {
        assert_eq!(st.st_size as u64, f.current_offset);
    } else if truncate {
        assert_eq!(st.st_size, 0);
    }

    assert_eq!(sd_journal_next(&mut j), Ok(true));
    if truncate && !refresh_stat {
        sigbus_reset();
    }
    assert_eq!(number(&mut j), 3);
    assert!(j.file_by_path(&two).is_none());
}

/// Runs what changes the state of the whole process in one of its own.
pub(super) fn in_child(f: impl FnOnce() + std::panic::UnwindSafe) {
    // SAFETY: the child only runs the function and exits.
    match unsafe { fork() }.unwrap() {
        ForkResult::Child => {
            let r = std::panic::catch_unwind(f);
            // SAFETY: ends the child without the exit handlers of the test program.
            unsafe { libc::_exit(r.is_err().into()) }
        }
        ForkResult::Parent { child } => {
            assert_eq!(waitpid(child, None), Ok(WaitStatus::Exited(child, 0)))
        }
    }
}

#[test]
fn removes_unlinked_selected_file() {
    remove_unlinked_selected_file(false, false);
}

#[test]
fn removes_truncated_unlinked_selected_file() {
    in_child(|| remove_unlinked_selected_file(true, false));
}

#[test]
fn removes_truncated_unlinked_selected_file_after_fstat() {
    remove_unlinked_selected_file(true, true);
}

/// Corruption in a file that is still linked has to stay visible to the caller.
#[test]
fn keeps_linked_selected_file_with_error() {
    let mut t = TestDirectory::new("linked");
    setup_interleaved(&mut t);

    let mut j = t.journal();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(number(&mut j), 1);

    let two = t.file("two.journal");
    let f = j.file_by_path(&two).unwrap();
    assert_eq!(f.location_type, LocationType::Seek);
    let file = std::fs::File::options().write(true).open(&two).unwrap();
    file.write_all_at(&[ObjectType::Unused as u8], f.current_offset)
        .unwrap();
    file.sync_all().unwrap();

    assert_eq!(sd_journal_next(&mut j), Err(Errno::EBADMSG));
    assert!(j.file_by_path(&two).is_some());
}

fn assert_no_current_entry(j: &mut Journal) {
    assert_eq!(
        sd_journal_get_data(j, "NUMBER").err(),
        Some(Errno::EADDRNOTAVAIL)
    );
    assert_eq!(sd_journal_get_cursor(j), Err(Errno::EADDRNOTAVAIL));
    assert_eq!(sd_journal_get_realtime_usec(j), Err(Errno::EADDRNOTAVAIL));
    assert_eq!(sd_journal_get_monotonic_usec(j), Err(Errno::EADDRNOTAVAIL));
    assert_eq!(sd_journal_get_seqnum(j), Err(Errno::EADDRNOTAVAIL));
}

fn count_journal_entries(j: &mut Journal) -> u32 {
    sd_journal_seek_head(j).unwrap();
    let mut n = 0;
    while sd_journal_next(j).unwrap() {
        n += 1;
    }
    n
}

#[test]
fn reader_position_invalidation() {
    let mut t = TestDirectory::new("position");
    setup_sequential(&mut t);

    let j = &mut t.journal();
    assert_no_current_entry(j);

    sd_journal_seek_head(j).unwrap();
    assert_no_current_entry(j);
    for (step, moved, n) in [
        (sd_journal_next as fn(&mut Journal) -> Result<bool>, true, 1),
        (sd_journal_previous, false, 1),
        (sd_journal_next, true, 2),
        (sd_journal_previous, true, 1),
        (sd_journal_next, true, 2),
    ] {
        assert_eq!(step(j), Ok(moved));
        assert_eq!(number(j), n);
    }

    sd_journal_seek_tail(j).unwrap();
    assert_no_current_entry(j);
    assert_eq!(sd_journal_previous(j), Ok(true));
    assert_eq!(number(j), 9);
    assert_eq!(sd_journal_next(j), Ok(false));
    assert_eq!(number(j), 9);

    let first = |j: &mut Journal| {
        sd_journal_seek_head(j).unwrap();
        assert_eq!(sd_journal_next(j), Ok(true));
        number(j)
    };
    assert_eq!(first(j), 1);
    sd_journal_add_conjunction(j).unwrap();
    assert_eq!(number(j), 1);
    sd_journal_add_disjunction(j).unwrap();
    assert_eq!(number(j), 1);

    sd_journal_add_match(j, b"NUMBER=2").unwrap();
    assert_no_current_entry(j);
    assert_eq!(first(j), 2);

    // Neither changes anything, hence the entry stays the current one.
    sd_journal_add_match(j, b"NUMBER=2").unwrap();
    assert_eq!(number(j), 2);
    sd_journal_add_conjunction(j).unwrap();
    assert_eq!(number(j), 2);
    sd_journal_add_disjunction(j).unwrap();
    assert_eq!(number(j), 2);

    sd_journal_add_match(j, b"LESS_THAN_FIVE=yes").unwrap();
    assert_no_current_entry(j);
    assert_eq!(first(j), 2);

    sd_journal_flush_matches(j);
    assert_no_current_entry(j);
    assert_eq!(first(j), 1);
}

#[test]
fn cursor_and_data_lifetime() {
    const BINARY: &[u8] = b"BINARY=a\0b";
    const SMALL: &[u8] = b"SMALL=x";

    let mut t = TestDirectory::new("cursor");
    let mut seqnum_id = sd_id128_randomize();
    let boot_id = sd_id128_randomize();
    let ts = t.now();
    let mut seqnum = 0;

    let flags = libc::O_RDWR | libc::O_CREAT;
    let mut f = t
        .open_file(
            "test.journal",
            flags,
            JournalFileFlags::empty(),
            &mmap_cache_new(),
        )
        .unwrap();
    let iovec = [SMALL, BINARY];
    journal_file_append_entry(
        &mut f,
        Some(&ts),
        Some(boot_id),
        &iovec,
        Some(&mut seqnum),
        Some(&mut seqnum_id),
    )
    .unwrap();
    assert_eq!(seqnum, 1);
    journal_file_offline_close(f);

    let j = &mut t.journal();
    sd_journal_seek_head(j).unwrap();
    assert_eq!(sd_journal_next(j), Ok(true));

    let expected = format!(
        "s={seqnum_id};i=1;b={boot_id};m={:x};t={:x};x={:x}",
        ts.monotonic,
        ts.realtime,
        jenkins_hash64(SMALL) ^ jenkins_hash64(BINARY)
    );
    let cursor = sd_journal_get_cursor(j).unwrap();
    assert_eq!(cursor, expected);
    assert_eq!(sd_journal_test_cursor(j, &cursor), Ok(true));
    assert_eq!(sd_journal_test_cursor(j, "i=0"), Ok(false));
    assert_eq!(sd_journal_test_cursor(j, "broken"), Err(Errno::EINVAL));

    let with_unknown = format!("{cursor};q=ignored");
    assert_eq!(sd_journal_test_cursor(j, &with_unknown), Ok(true));
    assert_eq!(
        sd_journal_test_cursor(j, "provider=ignored"),
        Err(Errno::EINVAL)
    );
    sd_journal_seek_cursor(j, &with_unknown).unwrap();
    assert_no_current_entry(j);
    assert_eq!(sd_journal_next(j), Ok(true));
    assert_eq!(sd_journal_test_cursor(j, &cursor), Ok(true));

    // What is refused leaves the current entry alone.
    for bad in ["provider=ignored", "i=not-a-number", ""] {
        assert_eq!(sd_journal_seek_cursor(j, bad), Err(Errno::EINVAL));
        assert_eq!(sd_journal_test_cursor(j, &cursor), Ok(true));
    }

    sd_journal_set_data_threshold(j, 4);
    assert_eq!(sd_journal_get_data_threshold(j), 4);
    let data = sd_journal_get_data(j, "BINARY").unwrap();
    assert_eq!(&*data, BINARY);
    assert_eq!(sd_journal_get_realtime_usec(j), Ok(ts.realtime));
    assert_eq!(
        sd_journal_get_monotonic_usec(j),
        Ok((ts.monotonic, boot_id))
    );
    assert_eq!(sd_journal_test_cursor(j, &cursor), Ok(true));
    assert_eq!(&*data, BINARY);
    assert_eq!(sd_journal_get_data(j, "MISSING").err(), Some(Errno::ENOENT));

    sd_journal_set_data_threshold(j, 0);
    sd_journal_restart_data(j);
    assert_eq!(&*sd_journal_enumerate_data(j).unwrap().unwrap(), SMALL);
    assert_eq!(sd_journal_get_seqnum(j), Ok((seqnum, seqnum_id)));
    assert_eq!(&*sd_journal_enumerate_data(j).unwrap().unwrap(), BINARY);
    assert!(sd_journal_enumerate_data(j).unwrap().is_none());

    sd_journal_query_unique(j, "BINARY").unwrap();
    assert_eq!(&*sd_journal_enumerate_unique(j).unwrap().unwrap(), BINARY);
    assert!(sd_journal_enumerate_unique(j).unwrap().is_none());
    sd_journal_restart_unique(j);
    assert_eq!(&*sd_journal_enumerate_unique(j).unwrap().unwrap(), BINARY);

    sd_journal_restart_fields(j);
    let mut fields = Vec::new();
    while let Some(field) = sd_journal_enumerate_fields(j).unwrap() {
        sd_journal_get_realtime_usec(j).unwrap();
        fields.push(field);
    }
    fields.sort();
    assert_eq!(fields, ["BINARY", "SMALL"]);
}

#[test]
fn open_and_follow_edge_cases() {
    let mut t = TestDirectory::new("open");
    setup_sequential(&mut t);

    let (bad, moved, one, two) = (
        t.file("bad.journal"),
        t.file("moved.journal"),
        t.file("one.journal"),
        t.file("two.journal"),
    );
    std::fs::write(&bad, "not a journal\n").unwrap();

    assert_eq!(count_journal_entries(&mut t.journal()), 9);
    assert!(sd_journal_open_files(&[&bad], JournalFlags::ASSUME_IMMUTABLE).is_err());
    let mut j = sd_journal_open_files(&[&one, &two], JournalFlags::ASSUME_IMMUTABLE).unwrap();
    assert_eq!(count_journal_entries(&mut j), 6);

    let mut j = sd_journal_open_directory(&t.path, JournalFlags::empty()).unwrap();
    assert!(sd_journal_get_fd(&mut j).is_ok());
    assert_eq!(sd_journal_get_events(&mut j), Ok(libc::POLLIN.into()));
    assert_eq!(sd_journal_get_timeout(&mut j), Ok(None));
    assert_eq!(sd_journal_reliable_fd(&mut j), Ok(true));
    assert_eq!(sd_journal_process(&mut j), Ok(JournalEvent::Nop));

    let mut writer = t.open("one.journal");
    t.append_number(&mut writer, 10, None, None);
    let r = sd_journal_wait(&mut j, 5 * USEC_PER_SEC).unwrap();
    assert!(matches!(r, JournalEvent::Append | JournalEvent::Invalidate));
    sd_journal_flush_matches(&mut j);
    sd_journal_add_match(&mut j, b"NUMBER=10").unwrap();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(number(&mut j), 10);
    journal_file_offline_close(writer);

    let mut j = t.journal();
    assert_eq!(sd_journal_get_fd(&mut j).err(), Some(Errno::EUNATCH));
    assert_eq!(sd_journal_get_events(&mut j), Err(Errno::EUNATCH));
    assert_eq!(sd_journal_get_timeout(&mut j), Err(Errno::EUNATCH));
    assert_eq!(sd_journal_wait(&mut j, 0), Err(Errno::EUNATCH));
    assert_eq!(sd_journal_reliable_fd(&mut j), Ok(true));

    in_child(std::panic::AssertUnwindSafe(|| {
        assert_eq!(sd_journal_next(&mut j), Err(Errno::ECHILD));
        assert_eq!(sd_journal_get_fd(&mut j).err(), Some(Errno::ECHILD));
    }));

    // The directory is the one that was opened, no matter what has its name.
    let renamed = format!("{}.renamed", t.path);
    let directory_fd = OwnedFd::from(std::fs::File::open(&t.path).unwrap());
    let raw = directory_fd.as_raw_fd();
    let mut j = sd_journal_open_directory_fd(directory_fd, JournalFlags::ASSUME_IMMUTABLE).unwrap();
    std::fs::rename(&t.path, &renamed).unwrap();
    std::fs::create_dir(&t.path).unwrap();
    assert_eq!(count_journal_entries(&mut j), 10);
    assert_eq!(j.toplevel_fd.as_ref().unwrap().as_raw_fd(), raw);
    drop(j);
    std::fs::remove_dir(&t.path).unwrap();
    std::fs::rename(&renamed, &t.path).unwrap();

    // As are files.
    let fds = [&one, &two].map(|p| OwnedFd::from(std::fs::File::open(p).unwrap()));
    std::fs::rename(&one, &moved).unwrap();
    let mut j = sd_journal_open_files_fd(fds.into(), JournalFlags::ASSUME_IMMUTABLE).unwrap();
    std::fs::remove_file(&moved).unwrap();
    std::fs::remove_file(&two).unwrap();
    assert_eq!(count_journal_entries(&mut j), 7);
    sd_journal_flush_matches(&mut j);
    sd_journal_add_match(&mut j, b"NUMBER=10").unwrap();
    sd_journal_seek_head(&mut j).unwrap();
    assert_eq!(sd_journal_next(&mut j), Ok(true));
    assert_eq!(number(&mut j), 10);

    assert_eq!(
        sd_journal_open_files_fd(Vec::new(), JournalFlags::empty()).err(),
        Some(Errno::EBADF)
    );
}

fn check_boot_ids(setup: fn(&mut TestDirectory), n_expected: usize) {
    let mut t = TestDirectory::new("boot-id");
    setup(&mut t);

    let j = &mut t.journal();
    let ids = journal_get_boots(j, false, usize::MAX).unwrap();
    assert_eq!(ids.len(), n_expected);

    let n = n_expected as i32;
    for i in 0..n {
        let id = ids[i as usize].id;
        assert_eq!(journal_find_boot(j, Id128::NULL, i + 1), Ok(Some(id)));
        assert_eq!(journal_find_boot(j, Id128::NULL, i + 1 - n), Ok(Some(id)));
        for k in 0..n {
            assert_eq!(
                journal_find_boot(j, id, k - i),
                Ok(Some(ids[k as usize].id))
            );
        }
    }

    let reversed: Vec<_> = ids.iter().rev().cloned().collect();
    for i in 0..=n_expected + 1 {
        let limit = i.min(n_expected);
        assert_eq!(journal_get_boots(j, false, i).unwrap(), ids[..limit]);
        assert_eq!(journal_get_boots(j, true, i).unwrap(), reversed[..limit]);
    }
}

#[test]
fn boot_id() {
    check_boot_ids(setup_sequential, 3);
    check_boot_ids(setup_unreferenced_data, 3);
}

fn check_sequence_numbers(compact: bool) {
    set_requested(true, compact, Compression::Zstd);
    let mut t = TestDirectory::new("seq");
    let m = mmap_cache_new();
    let flags = libc::O_RDWR | libc::O_CREAT;
    let mut seqnum = 0;

    let mut one = t
        .open_file("one.journal", flags, JournalFileFlags::COMPRESS, &m)
        .unwrap();
    for n in 1..=2 {
        t.append_number(&mut one, n, None, Some(&mut seqnum));
        assert_eq!(seqnum, u64::from(n));
    }
    assert_eq!(one.header.state(), STATE_ONLINE);
    assert_ne!(one.header.file_id(), one.header.machine_id());
    assert_ne!(one.header.file_id(), one.header.tail_entry_boot_id());
    assert_eq!(one.header.file_id(), one.header.seqnum_id());
    let seqnum_id = one.header.seqnum_id();

    let path = t.file("two.journal");
    let compress = JournalFileFlags::COMPRESS;
    let mut two = journal_file_open(
        None,
        Some(&path),
        flags,
        compress,
        0o644,
        u64::MAX,
        None,
        &m,
        Some(&one),
    )
    .unwrap();
    assert_eq!(two.header.state(), STATE_ONLINE);
    assert_ne!(two.header.file_id(), one.header.file_id());
    assert_eq!(two.header.machine_id(), one.header.machine_id());
    assert_eq!(two.header.tail_entry_boot_id(), Id128::NULL);
    assert_eq!(two.header.seqnum_id(), one.header.seqnum_id());

    for n in 3..=4 {
        t.append_number(&mut two, n, None, Some(&mut seqnum));
        assert_eq!(seqnum, u64::from(n));
    }
    assert_eq!(
        two.header.tail_entry_boot_id(),
        one.header.tail_entry_boot_id()
    );
    for n in 5..=6 {
        t.append_number(&mut one, n, None, Some(&mut seqnum));
        assert_eq!(seqnum, u64::from(n));
    }

    // As after a restart of the system. Afterwards the same number is in both files, with the same ID.
    journal_file_offline_close(two);
    seqnum = 0;
    let mut two = t
        .open_file("two.journal", libc::O_RDWR, compress, &m)
        .unwrap();
    assert_eq!(two.header.seqnum_id(), seqnum_id);
    t.append_number(&mut two, 7, None, Some(&mut seqnum));
    assert_eq!(seqnum, 5);

    journal_file_offline_close(one);
    journal_file_offline_close(two);
}

#[test]
fn sequence_numbers() {
    check_sequence_numbers(false);
    check_sequence_numbers(true);
}

/// The offset of the first entry that is not before `needle`, or of the last one that is not after it. Candidates of
/// 0 are corrupted entries.
fn expected_result(
    needle: u64,
    candidates: &[u64],
    offset: &[u64],
    direction: Direction,
) -> Option<u64> {
    match direction {
        Direction::Down => {
            let i = candidates.iter().position(|c| *c == 0 || needle <= *c)?;
            (candidates[i] != 0).then(|| offset[i])
        }
        Direction::Up => {
            let i = candidates
                .iter()
                .position(|c| *c == 0 || needle < *c)
                .unwrap_or(candidates.len());
            Some(offset[i.checked_sub(1)?])
        }
    }
}

fn expected_result_next(
    needle: u64,
    candidates: &[u64],
    offset: &[u64],
    direction: Direction,
) -> Option<u64> {
    match direction {
        Direction::Down => offset
            .iter()
            .position(|o| needle < *o)
            .map(|i| candidates[i])
            .filter(|c| *c > 0),
        Direction::Up => {
            let n = offset
                .iter()
                .position(|o| needle <= *o)
                .unwrap_or(offset.len());
            candidates[..n].iter().rev().copied().find(|c| *c != 0)
        }
    }
}

fn verify(f: &mut JournalFile, seqnum: &[u64], offset_candidates: &[u64], offset: &[u64]) {
    let n = offset.len() as u64;
    let (first, last) = (offset[0], offset[offset.len() - 1]);
    let random_offset = || first - 1 + random_u64_range(last - first + 2);

    for direction in [Direction::Down, Direction::Up] {
        for i in (0..n + 2).chain((0..3 * n).map(|_| random_u64_range(n + 2))) {
            let r = journal_file_move_to_entry_by_seqnum(f, i, direction);
            assert_eq!(
                r,
                Ok(expected_result(i, seqnum, offset, direction)),
                "sequence number {i} {direction:?}"
            );
        }

        let near = offset.iter().flat_map(|o| [o - 1, *o, o + 1]);
        for i in near.chain((0..3 * n).map(|_| random_offset())) {
            let r = journal_file_move_to_entry_by_offset(f, i, direction);
            assert_eq!(
                r,
                Ok(expected_result(i, offset, offset, direction)),
                "offset {i} {direction:?}"
            );
        }

        let near = offset.iter().flat_map(|o| [o - 2, o - 1, *o, o + 1, o + 2]);
        for i in near.chain((0..3 * n).map(|_| random_offset())) {
            // Among corrupted entries an error is fine, too.
            let r = journal_file_next_entry(f, i, direction)
                .unwrap_or(None)
                .map(|o| o.offset);
            assert_eq!(
                r,
                expected_result_next(i, offset_candidates, offset, direction),
                "after {i} {direction:?}"
            );
        }
    }
}

fn check_generic_array_bisect(n: usize, num_corrupted: usize) {
    let mut t = TestDirectory::new("bisect");
    let mut f = t.open("test.journal");

    let mut seqnum = vec![0; n];
    let mut offset = vec![0; n];
    for i in 0..n {
        offset[i] = t.append_number(&mut f, i as u32, None, Some(&mut seqnum[i]));
        assert!(seqnum[i] > if i == 0 { 0 } else { seqnum[i - 1] });
        assert!(offset[i] > if i == 0 { 0 } else { offset[i - 1] });
    }
    let mut offset_candidates = offset.clone();
    verify(&mut f, &seqnum, &offset_candidates, &offset);

    // Resets the cache of entry array chains.
    assert!(
        journal_file_move_to_entry_by_offset(&mut f, offset[0], Direction::Down)
            .unwrap()
            .is_some()
    );

    for i in n - num_corrupted..n {
        journal_file_move_to_object(&mut f, ObjectType::Entry, offset[i])
            .unwrap()
            .set_entry_seqnum(0);
        seqnum[i] = 0;
        offset_candidates[i] = 0;
    }
    verify(&mut f, &seqnum, &offset_candidates, &offset);
    journal_file_offline_close(f);
}

#[test]
fn generic_array_bisect() {
    for n in 1..10 {
        for m in 1..=n {
            check_generic_array_bisect(n, m);
        }
    }
    check_generic_array_bisect(100, 40);
}

struct TestEntry {
    boot_id: Id128,
    ts: DualTimestamp,
    number: u32,
    data: u32,
}

/// The indices of the entries to expect in this direction, starting with the first one that `is_start` accepts.
fn expected_entries(
    entries: &[TestEntry],
    next: bool,
    data: u32,
    is_start: impl FnMut(&TestEntry) -> bool,
) -> Vec<usize> {
    let mut order: Vec<_> = (0..entries.len()).collect();
    if !next {
        order.reverse();
    }
    let mut is_start = is_start;
    order
        .into_iter()
        .skip_while(|i| !is_start(&entries[*i]))
        .filter(|i| data == 0 || data == entries[*i].data)
        .collect()
}

fn check_entries(j: &mut Journal, entries: &[TestEntry], next: bool, expected: &[usize]) {
    let step = if next {
        sd_journal_next
    } else {
        sd_journal_previous
    };
    for i in expected {
        let e = &entries[*i];
        assert_eq!(step(j), Ok(true));
        assert_eq!(
            sd_journal_get_monotonic_usec(j),
            Ok((e.ts.monotonic, e.boot_id))
        );
        assert_eq!(sd_journal_get_realtime_usec(j), Ok(e.ts.realtime));
        assert_eq!(number(j), e.number);
        assert_eq!(
            &*sd_journal_get_data(j, "DATA").unwrap(),
            format!("DATA={}", e.data).as_bytes()
        );
    }
    assert_eq!(step(j), Ok(false));
}

fn check_seek_monotonic(
    j: &mut Journal,
    entries: &[TestEntry],
    next: bool,
    boot_id: Id128,
    usec: Usec,
    data: u32,
) {
    sd_journal_seek_monotonic_usec(j, boot_id, usec).unwrap();
    let mut boot_found = false;
    // The start is an entry that matches, of this boot or, if there is none, of one after it.
    let expected = expected_entries(entries, next, data, |e| {
        let same_boot = e.boot_id == boot_id;
        boot_found |= same_boot;
        if data != 0 && data != e.data {
            return false;
        }
        match (same_boot, next) {
            (true, true) => usec <= e.ts.monotonic,
            (true, false) => usec >= e.ts.monotonic,
            (false, _) => boot_found,
        }
    });
    check_entries(j, entries, next, &expected);
}

fn check_seek_realtime(j: &mut Journal, entries: &[TestEntry], next: bool, usec: Usec, data: u32) {
    sd_journal_seek_realtime_usec(j, usec).unwrap();
    let expected = expected_entries(entries, next, data, |e| {
        (data == 0 || data == e.data)
            && if next {
                usec <= e.ts.realtime
            } else {
                usec >= e.ts.realtime
            }
    });
    check_entries(j, entries, next, &expected);
}

#[test]
fn seek_time() {
    let mut t = TestDirectory::new("seek-time");
    let m = mmap_cache_new();
    let strict = JournalFileFlags::STRICT_ORDER;
    let mut f = Some(
        t.open_file("test.journal", libc::O_RDWR | libc::O_CREAT, strict, &m)
            .unwrap(),
    );

    let mut seqnum = 1;
    let mut seqnum_id = sd_id128_randomize();
    let mut ts = t.now();
    let mut entries: Vec<TestEntry> = Vec::new();

    // Steps of the clocks, whether the system was rebooted, and DATA=
    for (realtime, monotonic, reboot, data) in [
        (0, 0, true, 100),
        (10, 10, false, 100),
        (10, 10, false, 200),
        // The realtime clock goes backwards, which takes a new file.
        (-100, 10, false, 200),
        (10, 10, false, 200),
        (10, 10, false, 100),
        (100, 10, false, 100),
        (10, 10, false, 200),
        (10, 10, false, 100),
        (10, -1000, true, 100),
        (10, 10, false, 100),
        (10, 10, false, 200),
        (10, 10, false, 200),
        (10, -2000, true, 100),
    ] {
        ts.realtime = ts.realtime.wrapping_add_signed(realtime);
        ts.monotonic = ts.monotonic.wrapping_add_signed(monotonic);
        let boot_id = if reboot {
            sd_id128_randomize()
        } else {
            entries.last().unwrap().boot_id
        };
        let number = entries.len() as u32 + 1;
        let fields = [
            format!("_BOOT_ID={boot_id}"),
            format!("NUMBER={number}"),
            format!("DATA={data}"),
        ];

        let file = f.as_mut().unwrap();
        if realtime < 0 {
            let r = append(
                file,
                &ts,
                Some(boot_id),
                &fields,
                Some(&mut seqnum),
                Some(&mut seqnum_id),
            );
            assert_eq!(r, Err(Errno::EREMCHG));
            f = Some(journal_file_rotate(&mut f, &m, strict, u64::MAX, None).unwrap());
        }
        append(
            f.as_mut().unwrap(),
            &ts,
            Some(boot_id),
            &fields,
            Some(&mut seqnum),
            Some(&mut seqnum_id),
        )
        .unwrap();
        entries.push(TestEntry {
            boot_id,
            ts,
            number,
            data,
        });
    }
    journal_file_offline_close(f.unwrap());

    let j = &mut t.journal();
    let n = entries.len() as u32;
    sd_journal_seek_head(j).unwrap();
    assert_eq!(sd_journal_next(j), Ok(true));
    check_numbers_down(j, n);
    sd_journal_seek_tail(j).unwrap();
    assert_eq!(sd_journal_previous(j), Ok(true));
    check_numbers_up(j, n);

    for data in [0, 100, 200, 300] {
        sd_journal_flush_matches(j);
        if data != 0 {
            sd_journal_add_match(j, format!("DATA={data}").as_bytes()).unwrap();
        }
        for e in &entries {
            for next in [true, false] {
                for usec in [e.ts.monotonic - 1, e.ts.monotonic, e.ts.monotonic + 1] {
                    check_seek_monotonic(j, &entries, next, e.boot_id, usec, data);
                    // Upstream passes the monotonic timestamp here, too, which is before or after everything.
                    check_seek_realtime(j, &entries, next, usec, data);
                }
            }
        }
    }
}

fn append_number_at(
    f: &mut JournalFile,
    n: u32,
    boot_id: Id128,
    machine_id: Option<Id128>,
    realtime: Usec,
    monotonic: Usec,
) {
    let mut fields = vec![format!("NUMBER={n}"), format!("_BOOT_ID={boot_id}")];
    fields.extend(machine_id.map(|id| format!("_MACHINE_ID={id}")));
    append(
        f,
        &DualTimestamp {
            realtime,
            monotonic,
        },
        Some(boot_id),
        &fields,
        None,
        None,
    )
    .unwrap();
}

fn check_cursors_and_numbers(t: &TestDirectory, n: u32) {
    let j = &mut t.journal();
    check_cursors(j);
    sd_journal_seek_head(j).unwrap();
    assert_eq!(sd_journal_next(j), Ok(true));
    check_numbers_down(j, n);
    sd_journal_seek_tail(j).unwrap();
    assert_eq!(sd_journal_previous(j), Ok(true));
    check_numbers_up(j, n);
}

/// For <https://github.com/systemd/systemd/issues/31516>: without a reliable clock the first entries of a boot may
/// have earlier timestamps than the last ones of the boot before it. The boots are ordered by their last timestamp,
/// hence for the cursor of entry 2 the entry of the other boot must not be preferred.
#[test]
fn cursor_with_broken_rtc() {
    let t = TestDirectory::new("cursor-rtc");
    let (mut f1, mut f2) = (t.open("one.journal"), t.open("two.journal"));
    let (boot1, boot2) = (sd_id128_randomize(), sd_id128_randomize());
    append_number_at(
        &mut f1,
        1,
        boot1,
        None,
        2 * USEC_PER_SEC,
        100 * USEC_PER_MSEC,
    );
    append_number_at(&mut f2, 2, boot2, None, USEC_PER_SEC, 100 * USEC_PER_MSEC);
    append_number_at(
        &mut f2,
        3,
        boot2,
        None,
        3 * USEC_PER_SEC,
        200 * USEC_PER_MSEC,
    );
    [f1, f2].into_iter().for_each(journal_file_offline_close);

    check_cursors_and_numbers(&t, 3);
}

/// For <https://github.com/systemd/systemd/issues/34169>: files of systemd-journal-remote have the machine ID of the
/// receiver in the header. Entries of different machines have to be ordered by realtime, not by boot.
#[test]
fn merge_interleaving() {
    let t = TestDirectory::new("merge");
    let mut f = [t.open("machine-a.journal"), t.open("machine-b.journal")];
    let ids = [0, 1].map(|_| (sd_id128_randomize(), sd_id128_randomize()));
    for n in 1..=6 {
        let i = (n as usize - 1) % 2;
        let (boot, machine) = ids[i];
        let monotonic = u64::from(n).div_ceil(2) * 100 * USEC_PER_MSEC;
        append_number_at(
            &mut f[i],
            n,
            boot,
            Some(machine),
            u64::from(n) * USEC_PER_SEC,
            monotonic,
        );
    }
    f.into_iter().for_each(journal_file_offline_close);

    check_cursors_and_numbers(&t, 6);
}
