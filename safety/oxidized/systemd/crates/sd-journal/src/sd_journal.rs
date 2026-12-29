use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Once};

use bitflags::bitflags;
use indexmap::{IndexMap, IndexSet};
use nix::dir::{Dir, Type};
use nix::fcntl::{FcntlArg, OFlag, fcntl, openat};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::getuid;
use sd_basic::env_file::parse_env_file;
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_is_transient;
use sd_basic::escape::cescape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fd_util::{AT_FDCWD, fd_get_path, fd_nonblock};
use sd_basic::fileio::xopendirat;
use sd_basic::hostname_util::{ValidHostnameFlags, hostname_is_valid};
use sd_basic::id128::{
    Id128, id128_from_string_nonzero, id128_is_valid, sd_id128_from_string, sd_id128_get_machine,
};
use sd_basic::inotify_util::{
    INOTIFY_EVENT_MAX, InotifyEvent, inotify_add_watch_fd, inotify_events, inotify_init1,
};
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{
    PATH_MAX, path_equal, path_extract_directory, path_join, path_simplify, path_startswith,
};
use sd_basic::stat_util::{
    fd_is_network_fs, fd_verify_directory, stat_inode_same, stat_verify_regular,
};
use sd_basic::syslog_util::log_namespace_name_valid;
use sd_basic::time::{RateLimit, USEC_INFINITY, USEC_PER_SEC, Usec, now, usec_sub_unsigned};
use sd_basic::uid_classification::uid_for_system_journal;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full_errno_field};

use crate::Data;
use crate::catalog::{CATALOG_DATABASE, catalog_get};
use crate::journal_def::*;
use crate::journal_file::*;
use crate::lookup3::jenkins_hash64;
use crate::mmap_cache::{MMapCache, mmap_cache_new, mmap_cache_stats_log_debug};

pub const JOURNAL_FILES_MAX: usize = 7168;

const JOURNAL_FILES_RECHECK_USEC: Usec = 2 * USEC_PER_SEC;

/// The maximum size of a value that is filled into a catalog entry, so that all valid paths can be shown.
const REPLACE_VAR_MAX: usize = PATH_MAX;

const DEFAULT_DATA_THRESHOLD: usize = 64 * 1024;

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct JournalFlags: u32 {
        const LOCAL_ONLY = 1 << 0;
        const RUNTIME_ONLY = 1 << 1;
        const SYSTEM = 1 << 2;
        const CURRENT_USER = 1 << 3;
        const OS_ROOT = 1 << 4;
        /// All namespaces, not just the default or specified one
        const ALL_NAMESPACES = 1 << 5;
        /// The default namespace in addition to the specified one
        const INCLUDE_DEFAULT_NAMESPACE = 1 << 6;
        /// Entries added later may be ignored.
        const ASSUME_IMMUTABLE = 1 << 8;
    }
}

/// What woke up a reader
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalEvent {
    Nop,
    Append,
    Invalidate,
}

/// The terms of a match expression. Upstream prepends to its lists, here the newest match is the last one,
/// hence they are to be iterated in reverse.
#[derive(Clone, Debug)]
enum Match {
    /// With the hash for files without keyed hashes. That of the others is different for every file.
    Discrete {
        data: Vec<u8>,
        hash: u64,
    },
    Or(Vec<Match>),
    And(Vec<Match>),
}

impl Match {
    /// None for a concrete match
    fn terms(&mut self) -> Option<&mut Vec<Match>> {
        match self {
            Self::Or(l) | Self::And(l) => Some(l),
            Self::Discrete { .. } => None,
        }
    }
}

/// Where to read next, as far as it is known
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Location {
    pub type_: LocationType,
    /// With the ID of the sequence
    pub seqnum: Option<(u64, Id128)>,
    pub realtime: Option<u64>,
    /// With the boot ID
    pub monotonic: Option<(u64, Id128)>,
    pub xor_hash: Option<u64>,
}

#[derive(Debug)]
pub struct Directory {
    pub path: String,
    wd: Option<i32>,
    pub is_root: bool,
    last_seen_generation: u32,
}

/// The files whose newest entry is of a certain boot, as a heap with the newest one on top
#[derive(Debug)]
struct NewestByBootId {
    boot_id: Id128,
    prioq: Vec<usize>,
}

/// What the reader knows about a file in addition to [`JournalFile`]
#[derive(Debug)]
struct FileState {
    newest_boot_id_prioq_idx: Option<usize>,
    tail_timestamp_ratelimit: RateLimit,
}

/// `sd_journal`
#[derive(Debug)]
pub struct Journal {
    toplevel_fd: Option<Arc<OwnedFd>>,

    pub path: Option<String>,
    pub prefix: Option<String>,
    pub namespace: Option<String>,

    /// By simplified path, in the order in which they were found. Only this module adds and removes files,
    /// because there are indices that refer to them.
    pub files: IndexMap<String, JournalFile>,
    file_states: Vec<FileState>,
    mmap: MMapCache,

    /// Ordered by boot ID
    newest_by_boot_id: Vec<NewestByBootId>,

    pub current_location: Location,

    /// Index in `files`, see [`Journal::current_file`]
    current_file: Option<usize>,
    current_field: u64,

    level0: Option<Match>,
    /// Whether more matches go to the last term of level 0, and to the last term of that.
    level1: bool,
    level2: bool,
    /// Entries of these are not shown, which is up to whoever shows them.
    pub exclude_syslog_identifiers: IndexSet<String>,

    origin_id: u64,

    inotify_fd: Option<OwnedFd>,
    current_invalidate_counter: u32,
    last_invalidate_counter: u32,
    last_process_usec: Usec,
    generation: u32,

    unique_field: Option<String>,
    unique_file: Option<usize>,
    unique_offset: u64,

    fields_file: Option<usize>,
    fields_offset: u64,
    fields_hash_table_index: u64,

    pub flags: JournalFlags,

    pub on_network: bool,
    no_new_files: bool,
    no_inotify: bool,
    /// The file that was being iterated over was removed, hence the iteration is over.
    unique_file_lost: bool,
    pub fields_file_lost: bool,
    pub has_runtime_files: bool,
    pub has_persistent_files: bool,

    data_threshold: usize,

    /// By simplified path
    pub directories_by_path: IndexMap<String, Directory>,
    directories_by_wd: BTreeMap<i32, String>,

    /// The errors that occurred when opening files and directories, with one path for each kind
    pub errors: Vec<(Errno, Option<String>)>,
}

impl Journal {
    /// The file with the entry that was read last
    pub fn current_file(&self) -> Option<&JournalFile> {
        self.current_file.map(|i| &self.files[i])
    }

    pub fn current_file_mut(&mut self) -> Option<&mut JournalFile> {
        self.current_file.map(|i| &mut self.files[i])
    }

    /// The file with the value that [`sd_journal_enumerate_unique`] returned last
    pub fn unique_file(&self) -> Option<&JournalFile> {
        self.unique_file.map(|i| &self.files[i])
    }

    /// The file by its path, which does not need to be normalized
    pub fn file_by_path(&self, path: &str) -> Option<&JournalFile> {
        self.files.get(&path_simplify(path))
    }

    pub fn error(&self, e: Errno) -> Option<Option<&str>> {
        self.errors
            .iter()
            .find(|(i, _)| *i == e)
            .map(|(_, path)| path.as_deref())
    }
}

/// Changes in the child after a fork(), which must not use the journal of its parent.
fn origin_id_query() -> u64 {
    static ORIGIN_ID: AtomicU64 = AtomicU64::new(1);
    static REGISTERED: Once = Once::new();

    extern "C" fn child() {
        ORIGIN_ID.fetch_add(1, Relaxed);
    }

    REGISTERED.call_once(|| {
        // SAFETY: the handler only does what is async-signal-safe.
        unsafe { libc::pthread_atfork(None, None, Some(child)) };
    });
    ORIGIN_ID.load(Relaxed)
}

/// Whether this is a child of the process that opened the journal. Nothing works then.
pub fn journal_origin_changed(j: &Journal) -> bool {
    j.origin_id != origin_id_query()
}

fn check_origin(j: &Journal) -> Result {
    if journal_origin_changed(j) {
        Err(Errno::ECHILD)
    } else {
        Ok(())
    }
}

/// Remembers one path per error, so that the list cannot grow beyond bounds.
fn journal_put_error(j: &mut Journal, e: Errno, path: Option<&str>) {
    if j.error(e).is_none() {
        j.errors.push((e, path.map(String::from)));
    }
}

fn detach_location(j: &mut Journal) {
    j.current_file = None;
    j.current_field = 0;

    for f in j.files.values_mut() {
        journal_file_reset_location(f);
    }
}

fn location_of(type_: LocationType, f: &JournalFile, o: &Object) -> Location {
    Location {
        type_,
        seqnum: Some((o.entry_seqnum(), f.header.seqnum_id())),
        realtime: Some(o.entry_realtime()),
        monotonic: Some((o.entry_monotonic(), o.entry_boot_id())),
        xor_hash: Some(o.entry_xor_hash()),
    }
}

fn set_location(j: &mut Journal, i: usize, o: &Object) {
    let f = &mut j.files[i];
    j.current_location = location_of(LocationType::Discrete, f, o);
    j.current_file = Some(i);
    j.current_field = 0;

    // Let the file know that its candidate entry was picked.
    assert_eq!(
        f.location_type,
        LocationType::Seek,
        "not a candidate: {}",
        f.path
    );
    f.location_type = LocationType::Discrete;
}

fn match_is_valid(data: &[u8]) -> bool {
    if data.len() < 2 || data.starts_with(b"__") {
        return false;
    }
    let is_field = |c: &u8| matches!(c, b'_' | b'A'..=b'Z' | b'0'..=b'9');
    data.iter()
        .position(|c| !is_field(c))
        .is_some_and(|i| i > 0 && data[i] == b'=')
}

fn same_field(a: &[u8], b: &[u8]) -> bool {
    let field = |d: &[u8]| d.iter().position(|c| *c == b'=').unwrap_or(d.len());
    a[..field(a)] == b[..field(b)]
}

/// The last of the terms, or a new one if the last one is complete.
fn open_term<'a>(
    terms: &'a mut Vec<Match>,
    is_open: &mut bool,
    new: fn(Vec<Match>) -> Match,
) -> Option<&'a mut Vec<Match>> {
    if !*is_open {
        terms.push(new(Vec::new()));
        *is_open = true;
    }
    terms.last_mut()?.terms()
}

/// `FIELD=value`
pub fn sd_journal_add_match(j: &mut Journal, data: &[u8]) -> Result {
    check_origin(j)?;

    if !match_is_valid(data) {
        return Err(Errno::EINVAL);
    }

    // level 0: AND term
    // level 1: OR terms
    // level 2: AND terms
    // level 3: OR terms
    // level 4: concrete matches
    let level2 = j
        .level0
        .get_or_insert_with(|| Match::And(Vec::new()))
        .terms()
        .and_then(|level0| open_term(level0, &mut j.level1, Match::Or))
        .and_then(|level1| open_term(level1, &mut j.level2, Match::And))
        .ok_or(Errno::EINVAL)?;

    let hash = jenkins_hash64(data);

    let mut add_here = None;
    'search: for (i, l3) in level2.iter_mut().enumerate().rev() {
        for l4 in l3.terms().into_iter().flatten().rev() {
            // Always, at level 4
            let Match::Discrete { data: d, hash: h } = l4 else {
                continue;
            };

            // Exactly the same match already?
            if *h == hash && d == data {
                return Ok(());
            }

            if same_field(data, d) {
                add_here = Some(i);
                break 'search;
            }
        }
    }

    let i = add_here.unwrap_or_else(|| {
        level2.push(Match::Or(Vec::new()));
        level2.len() - 1
    });
    level2[i]
        .terms()
        .ok_or(Errno::EINVAL)?
        .push(Match::Discrete {
            data: data.to_vec(),
            hash,
        });

    detach_location(j);
    Ok(())
}

pub fn journal_add_match_pair(j: &mut Journal, field: &str, value: &str) -> Result {
    sd_journal_add_match(j, format!("{field}={value}").as_bytes())
}

/// `journal_add_matchf(j, format_args!("_PID={pid}"))`
pub fn journal_add_matchf(j: &mut Journal, args: fmt::Arguments<'_>) -> Result {
    sd_journal_add_match(j, args.to_string().as_bytes())
}

/// Matches added from now on have to apply in addition to all that were added before.
pub fn sd_journal_add_conjunction(j: &mut Journal) -> Result {
    check_origin(j)?;

    // Never is there a term without matches.
    j.level1 = false;
    j.level2 = false;
    Ok(())
}

/// Matches added from now on are an alternative to those added since the last conjunction or disjunction.
pub fn sd_journal_add_disjunction(j: &mut Journal) -> Result {
    check_origin(j)?;

    j.level2 = false;
    Ok(())
}

fn match_make_string(m: Option<&Match>) -> String {
    let (terms, separator) = match m {
        None => return "none".into(),
        Some(Match::Discrete { data, .. }) => return cescape(data),
        Some(Match::Or(l)) => (l, " OR "),
        Some(Match::And(l)) => (l, " AND "),
    };
    let l: Vec<_> = terms
        .iter()
        .rev()
        .map(|i| match_make_string(Some(i)))
        .collect();
    if l.len() > 1 {
        format!("({})", l.join(separator))
    } else {
        l.concat()
    }
}

pub fn journal_make_match_string(j: &Journal) -> String {
    match_make_string(j.level0.as_ref())
}

pub fn sd_journal_flush_matches(j: &mut Journal) {
    if journal_origin_changed(j) {
        return;
    }

    j.level0 = None;
    j.level1 = false;
    j.level2 = false;

    detach_location(j);
}

/// The heap of `src/basic/prioq.c`, as which of several files with the same timestamp comes first depends on it.
/// The items are indices in `files`.
struct NewestPrioq<'a> {
    files: &'a IndexMap<String, JournalFile>,
    states: &'a mut [FileState],
    items: &'a mut Vec<usize>,
}

impl NewestPrioq<'_> {
    fn before(&self, a: usize, b: usize) -> bool {
        self.files[self.items[a]].newest_monotonic_usec
            > self.files[self.items[b]].newest_monotonic_usec
    }

    fn swap(&mut self, a: usize, b: usize) {
        self.items.swap(a, b);
        self.states[self.items[a]].newest_boot_id_prioq_idx = Some(a);
        self.states[self.items[b]].newest_boot_id_prioq_idx = Some(b);
    }

    fn shuffle_up(&mut self, mut idx: usize) {
        while idx > 0 {
            let k = (idx - 1) / 2;
            if !self.before(idx, k) {
                break;
            }
            self.swap(idx, k);
            idx = k;
        }
    }

    fn shuffle_down(&mut self, mut idx: usize) -> usize {
        loop {
            let right = (idx + 1) * 2;
            let left = right - 1;
            if left >= self.items.len() {
                return idx;
            }
            let mut s = if self.before(left, idx) { left } else { idx };
            if right < self.items.len() && self.before(right, s) {
                s = right;
            }
            if s == idx {
                return idx;
            }
            self.swap(idx, s);
            idx = s;
        }
    }

    fn put(&mut self, file: usize) {
        let k = self.items.len();
        self.items.push(file);
        self.states[file].newest_boot_id_prioq_idx = Some(k);
        self.shuffle_up(k);
    }

    fn reshuffle(&mut self, idx: usize) {
        let k = self.shuffle_down(idx);
        self.shuffle_up(k);
    }

    fn remove(&mut self, idx: usize) {
        self.states[self.items[idx]].newest_boot_id_prioq_idx = None;
        self.items.swap_remove(idx);
        if let Some(moved) = self.items.get(idx) {
            self.states[*moved].newest_boot_id_prioq_idx = Some(idx);
            self.reshuffle(idx);
        }
    }
}

fn find_newest_by_boot_id(j: &Journal, boot_id: Id128) -> std::result::Result<usize, usize> {
    j.newest_by_boot_id
        .binary_search_by(|n| n.boot_id.cmp(&boot_id))
}

fn newest_prioq(j: &mut Journal, n: usize) -> NewestPrioq<'_> {
    NewestPrioq {
        files: &j.files,
        states: &mut j.file_states,
        items: &mut j.newest_by_boot_id[n].prioq,
    }
}

fn journal_file_unlink_newest_by_boot_id(j: &mut Journal, i: usize) {
    let Some(idx) = j.file_states[i].newest_boot_id_prioq_idx else {
        return;
    };
    if let Ok(n) = find_newest_by_boot_id(j, j.files[i].newest_boot_id) {
        newest_prioq(j, n).remove(idx);
    }
}

fn journal_file_reshuffle_newest_by_boot_id(j: &mut Journal, i: usize) {
    let boot_id = j.files[i].newest_boot_id;
    let n = find_newest_by_boot_id(j, boot_id).unwrap_or_else(|n| {
        j.newest_by_boot_id.insert(
            n,
            NewestByBootId {
                boot_id,
                prioq: Vec::new(),
            },
        );
        n
    });
    match j.file_states[i].newest_boot_id_prioq_idx {
        None => newest_prioq(j, n).put(i),
        Some(idx) => newest_prioq(j, n).reshuffle(idx),
    }
}

fn journal_file_find_newest_for_boot_id(j: &mut Journal, id: Id128) -> Result<usize> {
    let mut prev = None;

    // Refresh the timestamp from the header before it is used, and reshuffle the queue accordingly. Do this
    // only a couple of times, to not be caught in some update loop.
    let mut n_tries = 0;
    loop {
        let newest = find_newest_by_boot_id(j, id)
            .ok()
            .and_then(|n| j.newest_by_boot_id[n].prioq.first().copied());
        let Some(i) = newest else {
            return Err(crate::log_debug_synthetic!(
                Errno::ENODATA,
                "Requested delta for boot ID {id}, but we have no information about that boot ID."
            ));
        };

        if prev == Some(i) || n_tries >= 5 {
            return Ok(i);
        }
        prev = Some(i);
        n_tries += 1;

        let updated = journal_file_read_tail_timestamp(j, i).map_err(|e| {
            log_full_errno_field!(LOG_DEBUG, e, "Failed to read tail timestamp while trying to find newest journal file for boot ID {id}.")
        })?;
        if !updated {
            return Ok(i);
        }
    }
}

fn compare_boot_ids(j: &mut Journal, a: Id128, b: Id128) -> Ordering {
    let Ok(x) = journal_file_find_newest_for_boot_id(j, a) else {
        return Ordering::Equal;
    };
    let Ok(y) = journal_file_find_newest_for_boot_id(j, b) else {
        return Ordering::Equal;
    };
    let (x, y) = (&j.files[x], &j.files[y]);

    // The clocks of different machines might be as far off as the timestamps of the entries.
    if x.newest_machine_id != y.newest_machine_id {
        return Ordering::Equal;
    }

    x.newest_realtime_usec.cmp(&y.newest_realtime_usec)
}

fn compare_with_location(
    j: &mut Journal,
    i: usize,
    l: &Location,
    current_file: Option<usize>,
) -> Ordering {
    let f = &j.files[i];
    assert_eq!(
        f.location_type,
        LocationType::Seek,
        "not a candidate: {}",
        f.path
    );

    let seqnum_id = f.header.seqnum_id();
    let (seqnum, realtime, xor_hash) = (f.current_seqnum, f.current_realtime, f.current_xor_hash);
    let (monotonic, boot_id) = (f.current_monotonic, f.current_boot_id);

    if l.monotonic.is_some_and(|(_, id)| id == boot_id)
        && l.realtime == Some(realtime)
        && l.xor_hash == Some(xor_hash)
        && l.seqnum == Some((seqnum, seqnum_id))
        && current_file != Some(i)
    {
        return Ordering::Equal;
    }

    let mut r = Ordering::Equal;
    if let Some((n, id)) = l.seqnum
        && id == seqnum_id
    {
        r = seqnum.cmp(&n);
    }
    if r.is_eq()
        && let Some((t, id)) = l.monotonic
    {
        // Timestamps of the same boot can be compared. For different ones it might be known which boot was
        // earlier, if they are of the same machine.
        r = if id == boot_id {
            monotonic.cmp(&t)
        } else {
            compare_boot_ids(j, boot_id, id)
        };
    }
    if r.is_eq()
        && let Some(t) = l.realtime
    {
        r = realtime.cmp(&t);
    }
    if r.is_eq()
        && let Some(h) = l.xor_hash
    {
        r = xor_hash.cmp(&h);
    }
    r
}

// Matches work with offsets, and only the entry that wins is loaded. So a broken entry that loses against that of another
// term does no harm.

fn load_entry(f: &mut JournalFile, p: Option<u64>) -> Result<Option<Object>> {
    p.map(|p| journal_file_move_to_object(f, ObjectType::Entry, p))
        .transpose()
}

/// Whether the entry at `a` comes first in this direction.
fn is_nearer(a: u64, b: u64, direction: Direction) -> bool {
    match direction {
        Direction::Down => a < b,
        Direction::Up => a > b,
    }
}

fn match_hash(f: &JournalFile, data: &[u8], hash: u64) -> u64 {
    if f.header.keyed_hash() {
        journal_file_hash_data(f, data)
    } else {
        hash
    }
}

fn next_for_match(
    m: &Match,
    f: &mut JournalFile,
    after_offset: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    match m {
        Match::Discrete { data, hash } => {
            let hash = match_hash(f, data, *hash);
            let Some(d) = journal_file_find_data_object_with_hash(f, data, hash)? else {
                return Ok(None);
            };
            journal_file_move_to_entry_by_offset_for_data(f, &d, after_offset, direction)
        }

        // The earliest match beyond after_offset
        Match::Or(terms) => {
            let mut np = None;
            for i in terms.iter().rev() {
                if let Some(cp) = next_for_match(i, f, after_offset, direction)?
                    && np.is_none_or(|np| is_nearer(cp, np, direction))
                {
                    np = Some(cp);
                }
            }
            Ok(np)
        }

        // Jump to the next matching entry, until there is an offset that matches for all terms.
        Match::And(terms) => {
            let n = terms.len();
            let Some(first) = terms.last() else {
                return Ok(None);
            };
            let Some(mut np) = next_for_match(first, f, after_offset, direction)? else {
                return Ok(None);
            };
            if is_nearer(np, after_offset, direction) {
                return Err(Errno::EBADMSG);
            }

            let mut last_moved = 0;
            let mut i = 1 % n;
            while i != last_moved {
                let Some(cp) = next_for_match(&terms[n - 1 - i], f, np, direction)? else {
                    return Ok(None);
                };
                if is_nearer(cp, np, direction) {
                    return Err(Errno::EBADMSG);
                }
                if cp != np {
                    np = cp;
                    last_moved = i;
                }
                i = (i + 1) % n;
            }
            Ok(Some(np))
        }
    }
}

/// The last (or first, for `Up`) entry of a boot
fn move_to_end_of_boot(
    f: &mut JournalFile,
    boot_id: Id128,
    direction: Direction,
) -> Result<Option<u64>> {
    match direction {
        Direction::Down => {
            journal_file_move_to_entry_by_monotonic(f, boot_id, USEC_INFINITY, Direction::Up)
        }
        Direction::Up => journal_file_move_to_entry_by_monotonic(f, boot_id, 0, Direction::Down),
    }
}

fn move_by_boot_for_data(
    f: &mut JournalFile,
    direction: Direction,
    mut boot_id: Id128,
    d: &Object,
) -> Result<Option<u64>> {
    loop {
        // First, move to the last (or first) entry of the boot.
        let Some(end) = move_to_end_of_boot(f, boot_id, direction)? else {
            return Ok(None);
        };

        // Then, move to the first entry of the next boot (or the last entry of the previous boot).
        let Some(entry) = journal_file_next_entry(f, end, direction)? else {
            return Ok(None);
        };
        boot_id = entry.entry_boot_id();

        let start = if direction == Direction::Down {
            0
        } else {
            USEC_INFINITY
        };
        if let Some(p) =
            journal_file_move_to_entry_by_monotonic_for_data(f, d, boot_id, start, direction)?
        {
            return Ok(Some(p));
        }
    }
}

fn find_location_for_match(
    l: &Location,
    m: &Match,
    f: &mut JournalFile,
    direction: Direction,
) -> Result<Option<u64>> {
    match m {
        Match::Discrete { data, hash } => {
            let hash = match_hash(f, data, *hash);
            let Some(d) = journal_file_find_data_object_with_hash(f, data, hash)? else {
                return Ok(None);
            };
            find_location_for_data(l, f, &d, direction)
        }

        Match::Or(terms) => {
            let mut np = None;
            for i in terms.iter().rev() {
                if let Some(cp) = find_location_for_match(l, i, f, direction)?
                    && np.is_none_or(|np| is_nearer(cp, np, direction))
                {
                    np = Some(cp);
                }
            }
            Ok(np)
        }

        // First jump to the last match, and then find the next one where all matches match.
        Match::And(terms) => {
            let mut np = None;
            for i in terms.iter().rev() {
                let Some(cp) = find_location_for_match(l, i, f, direction)? else {
                    return Ok(None);
                };
                if np.is_none_or(|np| is_nearer(np, cp, direction)) {
                    np = Some(cp);
                }
            }
            match np {
                Some(np) => next_for_match(m, f, np, direction),
                None => Ok(None),
            }
        }
    }
}

fn find_location_for_data(
    l: &Location,
    f: &mut JournalFile,
    d: &Object,
    direction: Direction,
) -> Result<Option<u64>> {
    match (l.type_, direction) {
        (LocationType::Head, Direction::Up) | (LocationType::Tail, Direction::Down) => {
            return Ok(None);
        }
        (LocationType::Head | LocationType::Tail, _) => {
            return Ok(journal_file_move_to_entry_for_data(f, d, direction)?.map(|o| o.offset));
        }
        _ => {}
    }
    if let Some((seqnum, id)) = l.seqnum
        && id == f.header.seqnum_id()
    {
        return journal_file_move_to_entry_by_seqnum_for_data(f, d, seqnum, direction);
    }
    if let Some((monotonic, boot_id)) = l.monotonic
        && let Some(p) =
            journal_file_move_to_entry_by_monotonic_for_data(f, d, boot_id, monotonic, direction)?
    {
        return Ok(Some(p));
    }
    // If not found, fall back to the realtime, or go to the first entry of the next boot (or the last
    // entry of the previous boot).
    if let Some(realtime) = l.realtime {
        return journal_file_move_to_entry_by_realtime_for_data(f, d, realtime, direction);
    }
    if let Some((_, boot_id)) = l.monotonic {
        return move_by_boot_for_data(f, direction, boot_id, d);
    }
    Ok(journal_file_move_to_entry_for_data(f, d, direction)?.map(|o| o.offset))
}

fn find_location_with_matches(
    l: &Location,
    level0: Option<&Match>,
    f: &mut JournalFile,
    direction: Direction,
) -> Result<Option<Object>> {
    if let Some(m) = level0 {
        let p = find_location_for_match(l, m, f, direction)?;
        return load_entry(f, p);
    }

    match (l.type_, direction) {
        (LocationType::Head, Direction::Up) | (LocationType::Tail, Direction::Down) => {
            return Ok(None);
        }
        (LocationType::Head | LocationType::Tail, _) => {
            return journal_file_next_entry(f, 0, direction);
        }
        _ => {}
    }
    if let Some((seqnum, id)) = l.seqnum
        && id == f.header.seqnum_id()
    {
        let p = journal_file_move_to_entry_by_seqnum(f, seqnum, direction)?;
        return load_entry(f, p);
    }
    if let Some((monotonic, boot_id)) = l.monotonic
        && let Some(p) = journal_file_move_to_entry_by_monotonic(f, boot_id, monotonic, direction)?
    {
        return load_entry(f, Some(p));
    }
    // If not found, fall back to the realtime, or go to the first entry of the next boot (or the last entry of
    // the previous boot).
    if let Some(realtime) = l.realtime {
        let p = journal_file_move_to_entry_by_realtime(f, realtime, direction)?;
        return load_entry(f, p);
    }
    if let Some((_, boot_id)) = l.monotonic {
        let Some(end) = move_to_end_of_boot(f, boot_id, direction)? else {
            return Ok(None);
        };
        return journal_file_next_entry(f, end, direction);
    }
    journal_file_next_entry(f, 0, direction)
}

fn next_with_matches(
    level0: Option<&Match>,
    f: &mut JournalFile,
    direction: Direction,
) -> Result<Option<Object>> {
    let Some(m) = level0 else {
        return journal_file_next_entry(f, f.current_offset, direction);
    };

    // The next matching entry with an offset at least one step larger.
    let after = match direction {
        Direction::Down => f.current_offset + 1,
        Direction::Up => f.current_offset - 1,
    };
    let p = next_for_match(m, f, after, direction)?;
    load_entry(f, p)
}

/// Makes the location of the file a candidate for the next entry, if there is one.
fn next_beyond_location(j: &mut Journal, i: usize, direction: Direction) -> Result<bool> {
    // Doing this for every entry would make iterating slow. Once in a while is enough to keep the order of
    // the boots reasonably fresh, and makes up for inotify events that were missed.
    if j.file_states[i].tail_timestamp_ratelimit.below() {
        let _ = journal_file_read_tail_timestamp(j, i);
    }

    let f = &mut j.files[i];
    let n_entries = f.header.n_entries();
    let end = if direction == Direction::Down {
        LocationType::Tail
    } else {
        LocationType::Head
    };

    // At the end of the file already, unless the direction changed or new entries appeared.
    if f.last_direction == Some(direction)
        && f.location_type == end
        && n_entries == f.last_n_entries
    {
        return Ok(false);
    }

    f.last_n_entries = n_entries;

    if f.last_direction == Some(direction) && f.current_offset > 0 {
        // With `Seek` the work was done in a previous iteration, and the current location already points to a
        // candidate entry.
        if f.location_type != LocationType::Seek {
            let Some(c) = next_with_matches(j.level0.as_ref(), f, direction)? else {
                return Ok(false);
            };
            journal_file_save_location(f, &c, c.offset);
        }
    } else {
        let r = find_location_with_matches(&j.current_location, j.level0.as_ref(), f, direction);
        // `Seek` means that this is the first call after sd_journal_seek_monotonic_usec() or the like. There
        // may be no match for the location in this file, but in another one. The second call then uses the
        // sequence number, with which there may be a match in this file. So do not save the direction, as that
        // would end the second call at the check above.
        if matches!(r, Ok(Some(_))) || j.current_location.type_ != LocationType::Seek {
            f.last_direction = Some(direction);
        } else {
            debug_assert_eq!(f.last_direction, None, "{} was read before", f.path);
        }
        let Some(c) = r? else {
            return Ok(false);
        };
        journal_file_save_location(f, &c, c.offset);
    }

    // Advance until there is an entry that differs from the previous one, as of entries that exist in more
    // than one file all but one are suppressed.
    loop {
        if j.current_location.type_ != LocationType::Discrete {
            return Ok(true);
        }
        let l = j.current_location;
        let r = compare_with_location(j, i, &l, j.current_file);
        if if direction == Direction::Down {
            r.is_gt()
        } else {
            r.is_lt()
        } {
            return Ok(true);
        }

        let f = &mut j.files[i];
        let Some(c) = next_with_matches(j.level0.as_ref(), f, direction)? else {
            return Ok(false);
        };
        journal_file_save_location(f, &c, c.offset);
    }
}

fn compare_locations(j: &mut Journal, a: usize, b: usize) -> Ordering {
    let (af, bf) = (&j.files[a], &j.files[b]);
    for f in [af, bf] {
        assert_eq!(
            f.location_type,
            LocationType::Seek,
            "not a candidate: {}",
            f.path
        );
    }

    let same_seqnum_id = af.header.seqnum_id() == bf.header.seqnum_id();
    let same_boot = af.current_boot_id == bf.current_boot_id;
    let monotonic = af.current_monotonic.cmp(&bf.current_monotonic);
    let realtime = af.current_realtime.cmp(&bf.current_realtime);
    let xor_hash = af.current_xor_hash.cmp(&bf.current_xor_hash);
    let seqnum = af.current_seqnum.cmp(&bf.current_seqnum);

    // If contents, timestamps and seqnum match, these entries are identical.
    if same_boot
        && monotonic.is_eq()
        && realtime.is_eq()
        && xor_hash.is_eq()
        && same_seqnum_id
        && seqnum.is_eq()
    {
        return Ordering::Equal;
    }

    // If the numbers are the same for different data something is borked, make the best of it and compare by time.
    if same_seqnum_id && seqnum.is_ne() {
        return seqnum;
    }

    let r = if same_boot {
        monotonic
    } else {
        let (a, b) = (af.current_boot_id, bf.current_boot_id);
        compare_boot_ids(j, a, b)
    };
    r.then(realtime).then(xor_hash)
}

fn real_journal_next(j: &mut Journal, direction: Direction) -> Result<bool> {
    check_origin(j)?;

    loop {
        let mut new_file = None;
        let mut exact_match = None;

        let mut i = 0;
        while i < j.files.len() {
            match next_beyond_location(j, i, direction) {
                Err(e) => {
                    log_debug_errno!(e, "Can't iterate through {}, ignoring", j.files[i].path);
                    remove_file_real(j, i);
                    continue;
                }
                Ok(false) => {
                    j.files[i].location_type = if direction == Direction::Down {
                        LocationType::Tail
                    } else {
                        LocationType::Head
                    };
                    i += 1;
                    continue;
                }
                Ok(true) => {}
            }

            let found = match new_file {
                None => true,
                Some(n) => {
                    let r = compare_locations(j, i, n);
                    if direction == Direction::Down {
                        r.is_lt()
                    } else {
                        r.is_gt()
                    }
                }
            };
            if found {
                new_file = Some(i);
            }

            // Track the file that has exactly the entry of the cursor. Without a reliable clock,
            // compare_boot_ids() can order the boots incorrectly, and compare_locations() would prefer the
            // wrong file. See https://github.com/systemd/systemd/issues/31516
            let f = &j.files[i];
            if j.current_location.type_ == LocationType::Seek
                && j.current_location
                    .seqnum
                    .is_some_and(|s| s == (f.current_seqnum, f.header.seqnum_id()))
            {
                exact_match = Some(i);
            }
            i += 1;
        }

        let Some(n) = exact_match.or(new_file) else {
            return Ok(false);
        };

        let f = &mut j.files[n];
        let o = match journal_file_move_to_object(f, ObjectType::Entry, f.current_offset) {
            Ok(o) => o,
            Err(e) => {
                // Vacuuming can unlink and deallocate the file that was just picked, which surfaces as one of
                // these. Confirm that the file is really gone before dropping it: EIDRM already comes from
                // journal_file_fstat().
                if !matches!(
                    e,
                    Errno::EADDRNOTAVAIL | Errno::EBADMSG | Errno::EIDRM | Errno::EIO
                ) {
                    return Err(e);
                }
                if e != Errno::EIDRM && journal_file_fstat(f) != Err(Errno::EIDRM) {
                    return Err(e);
                }

                log_debug_errno!(
                    e,
                    "Can't read selected entry from removed journal file '{}', ignoring",
                    f.path
                );
                remove_file_real(j, n);
                continue;
            }
        };

        set_location(j, n, &o);
        return Ok(true);
    }
}

/// Whether there was another entry to go to
pub fn sd_journal_next(j: &mut Journal) -> Result<bool> {
    real_journal_next(j, Direction::Down)
}

pub fn sd_journal_previous(j: &mut Journal) -> Result<bool> {
    real_journal_next(j, Direction::Up)
}

/// The first or last entry after seeking there, else the next or, if not `advanced`, the previous one
pub fn sd_journal_step_one(j: &mut Journal, advanced: bool) -> Result<bool> {
    match j.current_location.type_ {
        LocationType::Head => sd_journal_next(j),
        LocationType::Tail => sd_journal_previous(j),
        _ => real_journal_next(
            j,
            if advanced {
                Direction::Down
            } else {
                Direction::Up
            },
        ),
    }
}

fn real_journal_next_skip(j: &mut Journal, direction: Direction, skip: u64) -> Result<u64> {
    check_origin(j)?;
    if skip > i32::MAX as u64 {
        return Err(Errno::ERANGE);
    }

    if skip == 0 {
        // Resolve the current location at least.
        if j.current_location.type_ != LocationType::Discrete {
            real_journal_next(j, direction)?;
        }
        return Ok(0);
    }

    for c in 0..skip {
        if !real_journal_next(j, direction)? {
            return Ok(c);
        }
    }
    Ok(skip)
}

/// How many entries it went
pub fn sd_journal_next_skip(j: &mut Journal, skip: u64) -> Result<u64> {
    real_journal_next_skip(j, Direction::Down, skip)
}

pub fn sd_journal_previous_skip(j: &mut Journal, skip: u64) -> Result<u64> {
    real_journal_next_skip(j, Direction::Up, skip)
}

/// The entry that was read last, with its file
fn current_entry(j: &mut Journal) -> Result<(&mut JournalFile, Object)> {
    check_origin(j)?;

    let f = j.current_file_mut().ok_or(Errno::EADDRNOTAVAIL)?;
    if f.current_offset == 0 {
        return Err(Errno::EADDRNOTAVAIL);
    }
    let o = journal_file_move_to_object(f, ObjectType::Entry, f.current_offset)?;
    Ok((f, o))
}

pub fn sd_journal_get_cursor(j: &mut Journal) -> Result<String> {
    let (f, o) = current_entry(j)?;
    Ok(format!(
        "s={};i={:x};b={};m={:x};t={:x};x={:x}",
        f.header.seqnum_id(),
        o.entry_seqnum(),
        o.entry_boot_id(),
        o.entry_monotonic(),
        o.entry_realtime(),
        o.entry_xor_hash()
    ))
}

/// `sscanf("%llx")`, which ignores what follows the number
fn scan_hex(s: &str) -> Result<u64> {
    let s = s.trim_start_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let (negative, s) = match s.as_bytes() {
        [b'-', ..] => (true, &s[1..]),
        [b'+', ..] => (false, &s[1..]),
        _ => (false, s),
    };
    let s = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    let digits = &s[..s.bytes().take_while(u8::is_ascii_hexdigit).count()];
    if digits.is_empty() {
        return Err(Errno::EINVAL);
    }
    Ok(match u64::from_str_radix(digits, 16) {
        Ok(n) if negative => n.wrapping_neg(),
        Ok(n) => n,
        Err(_) => u64::MAX,
    })
}

/// Calls `f` for every key and value of a cursor, until it returns `false`.
fn cursor_items(cursor: &str, mut f: impl FnMut(u8, &str) -> Result<bool>) -> Result<bool> {
    if cursor.is_empty() {
        return Err(Errno::EINVAL);
    }
    let mut p = Some(cursor);
    while let Some(word) =
        extract_first_word(&mut p, Some(";"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        let [key, b'=', ..] = word.as_bytes() else {
            return Err(Errno::EINVAL);
        };
        if !f(*key, &word[2..])? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn sd_journal_seek_cursor(j: &mut Journal, cursor: &str) -> Result {
    check_origin(j)?;

    let (mut seqnum_id, mut boot_id) = (None, None);
    let (mut seqnum, mut monotonic, mut realtime, mut xor_hash) = (None, None, None, None);
    cursor_items(cursor, |key, value| {
        match key {
            b's' => seqnum_id = Some(sd_id128_from_string(value)?),
            b'i' => seqnum = Some(scan_hex(value)?),
            b'b' => boot_id = Some(sd_id128_from_string(value)?),
            b'm' => monotonic = Some(scan_hex(value)?),
            b't' => realtime = Some(scan_hex(value)?),
            b'x' => xor_hash = Some(scan_hex(value)?),
            _ => {}
        }
        Ok(true)
    })?;

    let location = Location {
        type_: LocationType::Seek,
        seqnum: seqnum.zip(seqnum_id),
        realtime,
        monotonic: monotonic.zip(boot_id),
        xor_hash,
    };
    if location.seqnum.is_none() && location.monotonic.is_none() && location.realtime.is_none() {
        return Err(Errno::EINVAL);
    }

    detach_location(j);
    j.current_location = location;
    Ok(())
}

/// Whether the cursor is that of the current entry
pub fn sd_journal_test_cursor(j: &mut Journal, cursor: &str) -> Result<bool> {
    check_origin(j)?;
    if cursor.is_empty() {
        return Err(Errno::EINVAL);
    }
    let (f, o) = current_entry(j)?;
    cursor_items(cursor, |key, value| {
        Ok(match key {
            b's' => sd_id128_from_string(value)? == f.header.seqnum_id(),
            b'i' => scan_hex(value)? == o.entry_seqnum(),
            b'b' => sd_id128_from_string(value)? == o.entry_boot_id(),
            b'm' => scan_hex(value)? == o.entry_monotonic(),
            b't' => scan_hex(value)? == o.entry_realtime(),
            b'x' => scan_hex(value)? == o.entry_xor_hash(),
            _ => true,
        })
    })
}

fn seek(j: &mut Journal, location: Location) -> Result {
    check_origin(j)?;

    detach_location(j);
    j.current_location = location;
    Ok(())
}

pub fn sd_journal_seek_monotonic_usec(j: &mut Journal, boot_id: Id128, usec: Usec) -> Result {
    seek(
        j,
        Location {
            type_: LocationType::Seek,
            monotonic: Some((usec, boot_id)),
            ..Default::default()
        },
    )
}

pub fn sd_journal_seek_realtime_usec(j: &mut Journal, usec: Usec) -> Result {
    seek(
        j,
        Location {
            type_: LocationType::Seek,
            realtime: Some(usec),
            ..Default::default()
        },
    )
}

pub fn sd_journal_seek_head(j: &mut Journal) -> Result {
    seek(
        j,
        Location {
            type_: LocationType::Head,
            ..Default::default()
        },
    )
}

pub fn sd_journal_seek_tail(j: &mut Journal) -> Result {
    seek(
        j,
        Location {
            type_: LocationType::Tail,
            ..Default::default()
        },
    )
}

fn check_network(j: &mut Journal, fd: BorrowedFd<'_>) {
    if !j.on_network {
        // If in doubt look for changes regularly.
        j.on_network = fd_is_network_fs(fd).unwrap_or(true);
    }
}

fn file_has_type_prefix(prefix: &str, filename: &str) -> bool {
    filename
        .strip_prefix(prefix)
        .is_some_and(|s| matches!(s, ".journal" | ".journal~") || s.starts_with('@'))
}

fn is_journal_file_name(name: &str) -> bool {
    name.ends_with(".journal") || name.ends_with(".journal~")
}

fn file_type_wanted(mut flags: JournalFlags, filename: &str) -> bool {
    if !is_journal_file_name(filename) {
        return false;
    }

    if !flags.intersects(JournalFlags::SYSTEM | JournalFlags::CURRENT_USER) {
        return true;
    }

    if flags.contains(JournalFlags::CURRENT_USER) {
        let uid = getuid().as_raw();
        if file_has_type_prefix(&format!("user-{uid}"), filename) {
            return true;
        }

        // journald puts the data of system users into the system journal.
        if uid_for_system_journal(uid) {
            flags |= JournalFlags::SYSTEM;
        }
    }

    flags.contains(JournalFlags::SYSTEM) && file_has_type_prefix("system", filename)
}

fn path_has_prefix(j: &Journal, path: &str, prefix: &str) -> bool {
    j.toplevel_fd.is_none() && path_startswith(path, prefix).is_some()
}

fn track_file_disposition(j: &mut Journal, path: &str) {
    if !j.has_runtime_files && path_has_prefix(j, path, "/run") {
        j.has_runtime_files = true;
    } else if !j.has_persistent_files && path_has_prefix(j, path, "/var") {
        j.has_persistent_files = true;
    }
}

/// At least one of `fd` and `path` has to be there. `path` is replaced with the one that errors are about.
fn add_any_file_impl(
    j: &mut Journal,
    fd: Option<Arc<OwnedFd>>,
    path: &mut Option<Cow<'_, str>>,
) -> Result {
    let fd = match fd {
        Some(fd) => fd,
        None => {
            let p = path.as_deref().ok_or(Errno::EINVAL)?;
            let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
            // With a top-level directory the path is relative, else openat() would ignore the directory.
            let r = match &j.toplevel_fd {
                Some(dir) => openat(dir, p.trim_start_matches('/'), flags, Mode::empty()),
                None => openat(AT_FDCWD, p, flags, Mode::empty()),
            };
            let fd = r.map_err(|e| log_debug_errno!(e, "Failed to open journal file {p}"))?;
            fd_nonblock(fd.as_fd(), false)
                .map_err(|e| log_debug_errno!(e, "Failed to turn off O_NONBLOCK for {p}"))?;
            let resolved = fd_get_path(fd.as_fd())
                .map_err(|e| log_debug_errno!(e, "Failed to resolve path '{p}'"))?;
            *path = Some(resolved.into());
            Arc::new(fd)
        }
    };
    let path = path.as_deref();
    let name = path.unwrap_or("fd");

    let st = fstat(&fd).map_err(|e| log_debug_errno!(e, "Failed to fstat {name}"))?;
    stat_verify_regular(&st).map_err(|e| log_debug_errno!(e, "Refusing to open {name}"))?;

    if let Some(i) = path.and_then(|p| j.files.get_index_of(&path_simplify(p))) {
        let f = &mut j.files[i];
        if stat_inode_same(&f.last_stat, &st) {
            // Seen in this generation, so that process_q_overflow() can tell the files that are still there
            // from those that are gone.
            f.last_seen_generation = j.generation;
            let _ = journal_file_read_tail_timestamp(j, i);
            return Ok(());
        }

        // It got replaced, probably due to rotation.
        remove_file_real(j, i);
    }

    if j.files.len() >= JOURNAL_FILES_MAX {
        return Err(crate::log_debug_synthetic!(
            Errno::ETOOMANYREFS,
            "Too many open journal files, not adding {name}."
        ));
    }

    let f = journal_file_open_shared(
        Some(fd),
        path,
        libc::O_RDONLY,
        JournalFileFlags::empty(),
        0,
        0,
        None,
        &j.mmap,
        None,
    );
    let mut f = f.map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to open journal file {}",
            path.unwrap_or("from fd")
        )
    })?;

    // journal_file_open_shared() made up a path if there is none.
    let path = f.path.clone();
    let key = path_simplify(&path);
    if j.files.contains_key(&key) {
        return Err(Errno::EEXIST);
    }
    f.last_seen_generation = j.generation;
    let (i, _) = j.files.insert_full(key, f);
    j.file_states.push(FileState {
        newest_boot_id_prioq_idx: None,
        tail_timestamp_ratelimit: RateLimit::new(USEC_PER_SEC, 1),
    });

    track_file_disposition(j, &path);
    if !j.on_network {
        j.on_network = fd_is_network_fs(j.files[i].fd.as_fd()).unwrap_or(true);
    }
    let _ = journal_file_read_tail_timestamp(j, i);

    j.current_invalidate_counter = j.current_invalidate_counter.wrapping_add(1);

    log_debug!("File {path} added.");
    Ok(())
}

fn add_any_file(j: &mut Journal, fd: Option<Arc<OwnedFd>>, path: Option<&str>) -> Result {
    let mut path = path.map(Cow::Borrowed);
    let r = add_any_file_impl(j, fd, &mut path);
    if let Err(e) = r {
        journal_put_error(j, e, path.as_deref());
    }
    r
}

/// The parent directories of the files that are open
pub fn journal_get_directories(j: &Journal) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for f in j.files.values() {
        // Ignore paths generated from descriptors.
        if path_startswith(&f.path, "/proc/").is_some() {
            continue;
        }
        match path_extract_directory(&f.path) {
            Ok(d) if !paths.iter().any(|p| path_equal(p, &d)) => paths.push(d),
            Ok(_) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to extract directory from {}, ignoring", f.path);
            }
        }
    }
    paths
}

fn add_file_by_name(j: &mut Journal, prefix: &str, filename: &str) -> Result {
    if j.no_new_files || !file_type_wanted(j.flags, filename) {
        return Ok(());
    }
    add_any_file(j, None, Some(&path_join(&[prefix, filename])))
}

fn remove_file_by_name(j: &mut Journal, prefix: &str, filename: &str) {
    if let Some(i) = j
        .files
        .get_index_of(&path_simplify(&path_join(&[prefix, filename])))
    {
        remove_file_real(j, i);
    }
}

/// Files after it move up by one.
fn remove_file_real(j: &mut Journal, i: usize) {
    journal_file_unlink_newest_by_boot_id(j, i);
    let Some((_, f)) = j.files.shift_remove_index(i) else {
        return;
    };
    j.file_states.remove(i);
    log_debug!("File {} removed.", f.path);

    if j.current_file == Some(i) {
        j.current_file = None;
        j.current_field = 0;
    }
    // Upstream does not go on with the next file either, as it looks for it when this one is gone.
    if j.unique_file == Some(i) {
        j.unique_file = None;
        j.unique_offset = 0;
        j.unique_file_lost = true;
    }
    if j.fields_file == Some(i) {
        j.fields_file = None;
        j.fields_offset = 0;
        j.fields_file_lost = true;
    }

    let queued = j.newest_by_boot_id.iter_mut().flat_map(|n| &mut n.prioq);
    let indices = [&mut j.current_file, &mut j.unique_file, &mut j.fields_file];
    for k in indices.into_iter().flatten().chain(queued) {
        if *k > i {
            *k -= 1;
        }
    }

    j.current_invalidate_counter = j.current_invalidate_counter.wrapping_add(1);
}

/// Whether the name is that of the directory for the local machine ID
fn dirname_is_machine_id(name: &str) -> Result<bool> {
    let machine = sd_id128_get_machine()?;
    let id = match name.split_once('.') {
        Some((_, namespace)) if !log_namespace_name_valid(namespace) => return Ok(false),
        Some((id, _)) => id,
        None => name,
    };
    Ok(sd_id128_from_string(id)? == machine)
}

fn dirname_has_namespace(name: &str, namespace: Option<&str>) -> bool {
    match (name.split_once('.'), namespace) {
        (Some((id, n)), Some(namespace)) => n == namespace && id128_is_valid(id),
        (None, None) => id128_is_valid(name),
        _ => false,
    }
}

fn dirent_is_journal_file(type_: Option<Type>, name: &str) -> bool {
    matches!(type_, Some(Type::File | Type::Symlink) | None) && is_journal_file_name(name)
}

/// Whether the directory might contain journal files, i.e. is a 128-bit ID, with a namespace or without.
fn dirent_is_journal_subdir(type_: Option<Type>, name: &str) -> bool {
    if !matches!(type_, Some(Type::Directory | Type::Symlink) | None) {
        return false;
    }
    match name.split_once('.') {
        None => id128_is_valid(name),
        Some((id, namespace)) => id128_is_valid(id) && log_namespace_name_valid(namespace),
    }
}

fn directory_open(j: &Journal, path: &str) -> Result<Dir> {
    match &j.toplevel_fd {
        None => Dir::open(
            path,
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ),
        Some(dir) => xopendirat(dir.as_fd(), path.trim_start_matches('/'), OFlag::empty()),
    }
}

fn directory_free(j: &mut Journal, key: &str) {
    let Some(d) = j.directories_by_path.shift_remove(key) else {
        return;
    };
    if let Some(wd) = d.wd
        && j.directories_by_wd.remove(&wd).is_some()
        && let Some(fd) = &j.inotify_fd
    {
        // SAFETY: plain integers.
        unsafe { libc::inotify_rm_watch(fd.as_raw_fd(), wd) };
    }
    log_directory_removed(&d);
}

fn log_directory_removed(d: &Directory) {
    if d.is_root {
        log_debug!("Root directory {} removed.", d.path);
    } else {
        log_debug!("Directory {} removed.", d.path);
    }
}

/// The key of the directory, `None` if it is there already as a directory of the other kind: a root directory
/// is not downgraded.
fn add_directory_impl(j: &mut Journal, path: &str, is_root: bool) -> Option<String> {
    let key = path_simplify(path);
    if let Some(existing) = j.directories_by_path.get(&key) {
        return (existing.is_root == is_root).then_some(key);
    }

    let d = Directory {
        path: path.into(),
        wd: None,
        is_root,
        last_seen_generation: 0,
    };
    j.directories_by_path.insert(key.clone(), d);
    j.current_invalidate_counter = j.current_invalidate_counter.wrapping_add(1);

    if is_root {
        log_debug!("Root directory {path} added.");
    } else {
        log_debug!("Directory {path} added.");
    }
    Some(key)
}

fn directory_enumerate(j: &mut Journal, path: &str, is_root: bool, d: &mut Dir) {
    for de in d.iter() {
        let de = match de {
            Ok(de) => de,
            Err(e) => {
                log_debug_errno!(e, "Failed to enumerate directory {path}, ignoring");
                return;
            }
        };
        let Ok(name) = de.file_name().to_str() else {
            // Paths are strings, so what is no UTF-8 cannot be opened.
            let name = path_join(&[path, &de.file_name().to_string_lossy()]);
            if is_journal_file_name(&name) {
                log_debug_errno!(Errno::EILSEQ, "Refusing to open {name}");
                journal_put_error(j, Errno::EILSEQ, Some(&name));
            }
            continue;
        };
        if dirent_is_journal_file(de.file_type(), name) {
            let _ = add_file_by_name(j, path, name);
        }
        if is_root && dirent_is_journal_subdir(de.file_type(), name) {
            let _ = add_directory(j, path, Some(name));
        }
    }
}

/// Watches the directory if that is enabled, and it is not being watched yet.
fn directory_watch(j: &mut Journal, key: &str, fd: BorrowedFd<'_>, mask: u32) {
    let (Some(m), Some(inotify_fd)) = (j.directories_by_path.get_mut(key), &j.inotify_fd) else {
        return;
    };
    if m.wd.is_some() {
        return;
    }

    let wd = match inotify_add_watch_fd(inotify_fd.as_fd(), fd, mask) {
        Ok(wd) => wd,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to watch journal directory '{}', ignoring",
                m.path
            );
            return;
        }
    };
    if j.directories_by_wd.contains_key(&wd) {
        log_debug_errno!(
            Errno::EEXIST,
            "Directory '{}' already being watched under a different path, ignoring",
            m.path
        );
        return;
    }
    j.directories_by_wd.insert(wd, key.into());
    m.wd = Some(wd);
}

const DIRECTORY_MASK: u32 = libc::IN_CREATE
    | libc::IN_MOVED_TO
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE
    | libc::IN_ONLYDIR;

fn update_directory(j: &mut Journal, path: &str, is_root: bool, mut d: Dir) {
    let Some(key) = add_directory_impl(j, path, is_root) else {
        return;
    };

    let mut mask = DIRECTORY_MASK;
    if !is_root {
        j.directories_by_path[&key].last_seen_generation = j.generation;
        mask |= libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT | libc::IN_MOVED_FROM;
    }
    directory_watch(j, &key, d.as_fd(), mask);

    if !j.no_new_files {
        let path = j.directories_by_path[&key].path.clone();
        directory_enumerate(j, &path, is_root, &mut d);
    }

    check_network(j, d.as_fd());
}

/// Adds a directory with journal files. If it is there already this updates the inotify watch, and looks at the
/// contents of the directory again.
fn add_directory(j: &mut Journal, prefix: &str, dirname: Option<&str>) -> Result {
    let path = path_join(&[prefix, dirname.unwrap_or_default()]);

    log_debug!("Considering directory '{path}'.");

    // Local is everything in a directory for the local machine ID, or in /run.
    if j.flags.contains(JournalFlags::LOCAL_ONLY)
        && !(dirname.is_some_and(|d| dirname_is_machine_id(d) == Ok(true))
            || path_has_prefix(j, &path, "/run"))
    {
        return Ok(());
    }

    if let Some(d) = dirname
        && !j.flags.contains(JournalFlags::ALL_NAMESPACES)
        && !dirname_has_namespace(d, j.namespace.as_deref())
        && !(j.flags.contains(JournalFlags::INCLUDE_DEFAULT_NAMESPACE)
            && dirname_has_namespace(d, None))
    {
        return Ok(());
    }

    match directory_open(j, &path) {
        Ok(d) => {
            update_directory(j, &path, false, d);
            Ok(())
        }
        Err(e) => {
            log_debug_errno!(e, "Failed to open directory '{path}'");
            journal_put_error(j, e, Some(&path));
            Err(e)
        }
    }
}

/// A copy of the descriptor of the top-level directory, as reading the directory changes the position.
fn open_toplevel(j: &Journal) -> Result<Dir> {
    let fd = j.toplevel_fd.as_ref().ok_or(Errno::EBADF)?;
    let copy = fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(3))?;
    // SAFETY: fcntl() just created it.
    let mut d = Dir::from_fd(unsafe { std::os::fd::FromRawFd::from_raw_fd(copy) })?;
    // rewinddir()
    drop(d.iter());
    Ok(d)
}

/// Adds a directory that has directories with journal files, or journal files. If it is there already this updates
/// the inotify watch, and looks at the contents of the directory again. Without a path it is the top-level directory.
fn add_root_directory(j: &mut Journal, p: Option<&str>, missing_ok: bool) -> Result {
    let (path, r) = match p {
        Some(p) => {
            log_debug!("Considering root directory '{p}'.");

            if j.flags.contains(JournalFlags::RUNTIME_ONLY) && !path_has_prefix(j, p, "/run") {
                return Err(Errno::EINVAL);
            }

            let path = j.prefix.clone().unwrap_or_default() + p;
            let r = directory_open(j, &path);
            if missing_ok && matches!(r, Err(Errno::ENOENT)) {
                return Ok(());
            }
            let r = r.map_err(|e| log_debug_errno!(e, "Failed to open root directory {path}"));
            (path, r)
        }
        None => (".".into(), open_toplevel(j)),
    };

    match r {
        Ok(d) => {
            update_directory(j, &path, true, d);
            Ok(())
        }
        Err(e) => {
            journal_put_error(j, e, Some(&path));
            Err(e)
        }
    }
}

/// Only opens what is accessible, and ignores the rest.
fn add_search_paths(j: &mut Journal) {
    for p in ["/run/log/journal", "/var/log/journal"] {
        let _ = add_root_directory(j, Some(p), true);
    }
    if !j.flags.contains(JournalFlags::LOCAL_ONLY) {
        let _ = add_root_directory(j, Some("/var/log/journal/remote"), true);
    }
}

/// Adds the directories of the files that are open.
fn add_current_paths(j: &mut Journal) -> Result {
    debug_assert!(j.no_new_files, "only for files that were given");

    let paths: Vec<_> = j.files.values().map(|f| f.path.clone()).collect();
    paths
        .iter()
        .try_for_each(|p| add_directory(j, &path_extract_directory(p)?, None))
}

fn journal_new(flags: JournalFlags, path: Option<&str>, namespace: Option<&str>) -> Journal {
    let os_root = flags.contains(JournalFlags::OS_ROOT);
    Journal {
        toplevel_fd: None,
        path: path.filter(|_| !os_root).map(String::from),
        prefix: path.filter(|_| os_root).map(String::from),
        namespace: namespace.map(String::from),
        files: IndexMap::new(),
        file_states: Vec::new(),
        mmap: mmap_cache_new(),
        newest_by_boot_id: Vec::new(),
        current_location: Location::default(),
        current_file: None,
        current_field: 0,
        level0: None,
        level1: false,
        level2: false,
        exclude_syslog_identifiers: IndexSet::new(),
        origin_id: origin_id_query(),
        inotify_fd: None,
        current_invalidate_counter: 0,
        last_invalidate_counter: 0,
        last_process_usec: 0,
        generation: 0,
        unique_field: None,
        unique_file: None,
        unique_offset: 0,
        fields_file: None,
        fields_offset: 0,
        fields_hash_table_index: 0,
        flags,
        on_network: false,
        no_new_files: false,
        no_inotify: false,
        unique_file_lost: false,
        fields_file_lost: false,
        has_runtime_files: false,
        has_persistent_files: false,
        data_threshold: DEFAULT_DATA_THRESHOLD,
        directories_by_path: IndexMap::new(),
        directories_by_wd: BTreeMap::new(),
        errors: Vec::new(),
    }
}

fn check_flags(flags: JournalFlags, allowed: JournalFlags) -> Result {
    if allowed.contains(flags) {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn sd_journal_open_namespace(namespace: Option<&str>, flags: JournalFlags) -> Result<Journal> {
    check_flags(
        flags,
        JournalFlags::LOCAL_ONLY
            | JournalFlags::RUNTIME_ONLY
            | JournalFlags::SYSTEM
            | JournalFlags::CURRENT_USER
            | JournalFlags::ALL_NAMESPACES
            | JournalFlags::INCLUDE_DEFAULT_NAMESPACE
            | JournalFlags::ASSUME_IMMUTABLE,
    )?;

    let mut j = journal_new(flags, None, namespace);
    add_search_paths(&mut j);
    Ok(j)
}

pub fn sd_journal_open(flags: JournalFlags) -> Result<Journal> {
    sd_journal_open_namespace(None, flags)
}

/// Deprecated in favor of machined's OpenMachineRootDirectory() with [`sd_journal_open_directory_fd`].
pub fn sd_journal_open_container(machine: &str, flags: JournalFlags) -> Result<Journal> {
    check_flags(
        flags,
        JournalFlags::LOCAL_ONLY | JournalFlags::SYSTEM | JournalFlags::ASSUME_IMMUTABLE,
    )?;
    if !hostname_is_valid(machine, ValidHostnameFlags::empty()) {
        return Err(Errno::EINVAL);
    }

    let [root, class] = parse_env_file(
        &format!("/run/systemd/machines/{machine}"),
        ["ROOT", "CLASS"],
    )
    .map_err(|e| {
        if e == Errno::ENOENT {
            Errno::EHOSTDOWN
        } else {
            e
        }
    })?;
    let root = root.ok_or(Errno::ENODATA)?;
    if class.as_deref() != Some("container") {
        return Err(Errno::EIO);
    }

    let mut j = journal_new(flags, Some(&root), None);
    add_search_paths(&mut j);
    Ok(j)
}

const OPEN_DIRECTORY_ALLOWED_FLAGS: JournalFlags = JournalFlags::OS_ROOT
    .union(JournalFlags::SYSTEM)
    .union(JournalFlags::CURRENT_USER)
    .union(JournalFlags::ASSUME_IMMUTABLE);

/// With `OS_ROOT` the path is that of the root directory of an operating system.
pub fn sd_journal_open_directory(path: &str, flags: JournalFlags) -> Result<Journal> {
    check_flags(flags, OPEN_DIRECTORY_ALLOWED_FLAGS)?;

    let mut j = journal_new(flags, Some(path), None);
    if flags.contains(JournalFlags::OS_ROOT) {
        add_search_paths(&mut j);
    } else {
        add_root_directory(&mut j, Some(path), false)?;
    }
    Ok(j)
}

pub fn sd_journal_open_files(paths: &[impl AsRef<str>], flags: JournalFlags) -> Result<Journal> {
    check_flags(flags, JournalFlags::ASSUME_IMMUTABLE)?;

    let mut j = journal_new(flags, None, None);
    for path in paths {
        add_any_file(&mut j, None, Some(path.as_ref()))?;
    }
    j.no_new_files = true;
    Ok(j)
}

pub fn sd_journal_open_directory_fd(fd: OwnedFd, flags: JournalFlags) -> Result<Journal> {
    journal_open_directory_shared(&Arc::new(fd), flags)
}

/// Likewise, for a caller that also needs the descriptor, or keeps it if this fails.
pub fn journal_open_directory_shared(fd: &Arc<OwnedFd>, flags: JournalFlags) -> Result<Journal> {
    check_flags(flags, OPEN_DIRECTORY_ALLOWED_FLAGS)?;
    fd_verify_directory(fd.as_fd())?;

    let mut j = journal_new(flags, None, None);
    j.toplevel_fd = Some(fd.clone());
    if flags.contains(JournalFlags::OS_ROOT) {
        add_search_paths(&mut j);
    } else {
        add_root_directory(&mut j, None, false)?;
    }
    Ok(j)
}

pub fn sd_journal_open_files_fd(fds: Vec<OwnedFd>, flags: JournalFlags) -> Result<Journal> {
    let fds: Vec<_> = fds.into_iter().map(Arc::new).collect();
    journal_open_files_shared(&fds, flags)
}

/// Likewise, for a caller that keeps the descriptors if this fails.
pub fn journal_open_files_shared(fds: &[Arc<OwnedFd>], flags: JournalFlags) -> Result<Journal> {
    if fds.is_empty() {
        return Err(Errno::EBADF);
    }
    check_flags(flags, JournalFlags::ASSUME_IMMUTABLE)?;

    let mut j = journal_new(flags, None, None);
    for fd in fds {
        stat_verify_regular(&fstat(fd)?)?;
        add_any_file(&mut j, Some(fd.clone()), None)?;
    }
    j.no_new_files = true;
    j.no_inotify = true;
    Ok(j)
}

/// `sd_journal_close()`
impl Drop for Journal {
    fn drop(&mut self) {
        if journal_origin_changed(self) {
            return;
        }

        // Before the files are closed, so that there are windows to see.
        mmap_cache_stats_log_debug(&self.mmap);

        self.files.clear();
        self.directories_by_path
            .values()
            .for_each(log_directory_removed);
    }
}

fn journal_file_entry_get_machine_id(f: &mut JournalFile, o: &Object) -> Result<Id128> {
    const FIELD: &[u8] = b"_MACHINE_ID";

    for i in 0..o.entry_n_items() {
        let p = o.entry_item_object_offset(i);
        let d = match journal_file_data_payload(f, None, p, Some(FIELD), usize::MAX) {
            Ok(None) => continue,
            Ok(Some(d)) => d,
            Err(e @ (Errno::EADDRNOTAVAIL | Errno::EBADMSG)) => {
                log_debug_errno!(e, "Entry item {i} data object is bad, skipping over it");
                continue;
            }
            Err(e) => return Err(e),
        };
        let id = &d[FIELD.len() + 1..];
        if id.len() != Id128::STRING_LEN {
            return Err(Errno::EBADMSG);
        }
        return id128_from_string_nonzero(std::str::from_utf8(id).ok().ok_or(Errno::EINVAL)?);
    }

    Err(Errno::ENOENT)
}

/// Reads the timestamp of the most recently written entry, if there is a new one, and returns whether there was.
fn journal_file_read_tail_timestamp(j: &mut Journal, i: usize) -> Result<bool> {
    let f = &mut j.files[i];

    if j.flags.contains(JournalFlags::ASSUME_IMMUTABLE) && f.newest_entry_offset != 0 {
        return Ok(false);
    }

    let state = f.header.state();
    if state == f.newest_state && state == STATE_ARCHIVED && f.newest_entry_offset != 0 {
        return Ok(false);
    }

    let (mut offset, type_) = if f.header.contains(Header::TAIL_ENTRY_OFFSET) {
        (f.header.tail_entry_offset(), ObjectType::Entry)
    } else {
        (f.header.tail_object_offset(), ObjectType::Unused)
    };
    if offset == 0 {
        return Err(Errno::ENODATA);
    }
    if offset == f.newest_entry_offset {
        return Ok(false);
    }

    // In the hope that the last object is an entry, which it usually is. Without the "tail_entry_offset" field
    // in the header that is not certain, so there should be no noisy logging if it is not.
    let mut entry = match journal_file_move_to_object(f, type_, offset) {
        Ok(o) => (o.type_() == ObjectType::Entry).then_some(o),
        Err(e) => {
            log_debug_errno!(e, "Failed to move to last object in journal file, ignoring");
            offset = 0;
            None
        }
    };
    let (id, mo, rt) = match &entry {
        Some(o) => (o.entry_boot_id(), o.entry_monotonic(), o.entry_realtime()),
        // The timestamps in the header are equally good, but with old versions the boot ID there does not have
        // to match the monotonic timestamp.
        None if f.header.has_tail_entry_boot_id() && f.header.state() == STATE_ARCHIVED => {
            offset = u64::MAX;
            (
                f.header.tail_entry_boot_id(),
                f.header.tail_entry_monotonic(),
                f.header.tail_entry_realtime(),
            )
        }
        // This possibly means traversing the chain of entry arrays till the end.
        None => {
            let o = journal_file_next_entry(f, 0, Direction::Up)?.ok_or(Errno::ENODATA)?;
            if offset == 0 {
                offset = o.offset;
            }
            let r = (o.entry_boot_id(), o.entry_monotonic(), o.entry_realtime());
            entry = Some(o);
            r
        }
    };

    if mo > rt {
        // The monotonic clock is ahead of the realtime clock? That is weird, refuse to use the data.
        return Err(Errno::ENODATA);
    }

    // The header has the ID of the machine that wrote the file. The entries that systemd-journal-remote writes
    // are from other machines, and compare_boot_ids() should not consider their boots comparable. So take the ID
    // from the entry, if it has one.
    let mut mid = f.header.machine_id();
    if let Some(o) = &entry {
        match journal_file_entry_get_machine_id(f, o) {
            Ok(id) => mid = id,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to read _MACHINE_ID from tail entry, using header value"
                );
            }
        }
    }

    if offset == f.newest_entry_offset {
        if (
            f.newest_machine_id,
            f.newest_boot_id,
            f.newest_monotonic_usec,
            f.newest_realtime_usec,
        ) != (mid, id, mo, rt)
        {
            return Err(Errno::EBADMSG);
        }
        return Ok(false);
    }

    if f.newest_boot_id != id {
        journal_file_unlink_newest_by_boot_id(j, i);
    }

    let f = &mut j.files[i];
    f.newest_boot_id = id;
    f.newest_monotonic_usec = mo;
    f.newest_realtime_usec = rt;
    f.newest_machine_id = mid;
    f.newest_entry_offset = offset;
    f.newest_state = f.header.state();

    journal_file_reshuffle_newest_by_boot_id(j, i);
    Ok(true)
}

pub fn sd_journal_get_realtime_usec(j: &mut Journal) -> Result<Usec> {
    let t = current_entry(j)?.1.entry_realtime();
    if valid_realtime(t) {
        Ok(t)
    } else {
        Err(Errno::EBADMSG)
    }
}

pub fn journal_get_entry_boot_id(j: &mut Journal) -> Result<Id128> {
    Ok(current_entry(j)?.1.entry_boot_id())
}

/// With the boot ID that the timestamp belongs to. Upstream's ESTALE, if the caller did not ask for the boot
/// ID and it is not the current one, is up to the caller.
pub fn sd_journal_get_monotonic_usec(j: &mut Journal) -> Result<(Usec, Id128)> {
    let (_, o) = current_entry(j)?;
    let t = o.entry_monotonic();
    if valid_monotonic(t) {
        Ok((t, o.entry_boot_id()))
    } else {
        Err(Errno::EBADMSG)
    }
}

pub fn sd_journal_get_seqnum(j: &mut Journal) -> Result<(u64, Id128)> {
    let (f, o) = current_entry(j)?;
    Ok((o.entry_seqnum(), f.header.seqnum_id()))
}

fn field_is_valid(field: &[u8]) -> bool {
    !field.is_empty()
        && !field.starts_with(b"__")
        && field
            .iter()
            .all(|c| matches!(c, b'_' | b'A'..=b'Z' | b'0'..=b'9'))
}

/// Upstream's `JOURNAL_ERRNO_IS_UNAVAILABLE_FIELD()`: the field is too large, or its compression not supported.
pub fn journal_errno_is_unavailable_field(e: Errno) -> bool {
    matches!(e, Errno::ENOBUFS | Errno::E2BIG | Errno::EPROTONOSUPPORT)
}

/// `FIELD=value`, `ENOENT` if the entry does not have the field.
pub fn sd_journal_get_data(j: &mut Journal, field: &str) -> Result<Data> {
    let data_threshold = j.data_threshold;
    check_origin(j)?;
    if !field_is_valid(field.as_bytes()) {
        return Err(Errno::EINVAL);
    }

    let (f, o) = current_entry(j)?;
    for i in 0..o.entry_n_items() {
        let p = o.entry_item_object_offset(i);
        match journal_file_data_payload(f, None, p, Some(field.as_bytes()), data_threshold) {
            Ok(None) => {}
            Ok(Some(d)) => return Ok(d),
            Err(e @ (Errno::EADDRNOTAVAIL | Errno::EBADMSG)) => {
                log_debug_errno!(e, "Entry item {i} data object is bad, skipping over it");
            }
            Err(e) => return Err(e),
        }
    }

    Err(Errno::ENOENT)
}

pub fn sd_journal_enumerate_data(j: &mut Journal) -> Result<Option<Data>> {
    let (data_threshold, mut i) = (j.data_threshold, j.current_field);
    let (f, o) = current_entry(j)?;
    let mut r = Ok(None);

    let n = o.entry_n_items();
    while i < n {
        let p = o.entry_item_object_offset(i);
        r = journal_file_data_payload(f, None, p, None, data_threshold);
        match &r {
            Err(e @ (Errno::EADDRNOTAVAIL | Errno::EBADMSG)) => {
                log_debug_errno!(*e, "Entry item {i} data object is bad, skipping over it");
                r = Ok(None);
                i += 1;
            }
            Err(_) => break,
            Ok(_) => {
                i += 1;
                break;
            }
        }
    }

    j.current_field = i;
    r
}

/// Skips fields that are too large, or whose compression is not supported.
pub fn sd_journal_enumerate_available_data(j: &mut Journal) -> Result<Option<Data>> {
    loop {
        match sd_journal_enumerate_data(j) {
            Err(e) if journal_errno_is_unavailable_field(e) => j.current_field += 1,
            r => return r,
        }
    }
}

pub fn sd_journal_restart_data(j: &mut Journal) {
    if !journal_origin_changed(j) {
        j.current_field = 0;
    }
}

fn reiterate_all_paths(j: &mut Journal) -> Result {
    if j.no_new_files {
        return add_current_paths(j);
    }
    if j.flags.contains(JournalFlags::OS_ROOT) {
        add_search_paths(j);
        return Ok(());
    }
    if j.toplevel_fd.is_some() {
        return add_root_directory(j, None, false);
    }
    if let Some(path) = j.path.clone() {
        return add_root_directory(j, Some(&path), true);
    }
    add_search_paths(j);
    Ok(())
}

fn check_mutable(j: &Journal) -> Result {
    if j.flags.contains(JournalFlags::ASSUME_IMMUTABLE) {
        Err(Errno::EUNATCH)
    } else {
        Ok(())
    }
}

/// The inotify fd, which is there after the first call. `EMEDIUMTYPE` if the files were opened by descriptor.
pub fn sd_journal_get_fd(j: &mut Journal) -> Result<BorrowedFd<'_>> {
    check_origin(j)?;
    check_mutable(j)?;

    if j.no_inotify {
        return Err(Errno::EMEDIUMTYPE);
    }

    if j.inotify_fd.is_none() {
        j.inotify_fd = Some(inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?);

        log_debug!("Reiterating files to get inotify watches established.");
        reiterate_all_paths(j)?;
    }

    j.inotify_fd.as_ref().map(AsFd::as_fd).ok_or(Errno::EBADF)
}

/// What to poll() the fd for
pub fn sd_journal_get_events(j: &mut Journal) -> Result<i32> {
    sd_journal_get_fd(j)?;
    Ok(libc::POLLIN.into())
}

/// A point in CLOCK_MONOTONIC, `None` if there is no need to wake up without an event.
pub fn sd_journal_get_timeout(j: &mut Journal) -> Result<Option<Usec>> {
    sd_journal_get_fd(j)?;

    // On the network changes have to be looked for regularly.
    Ok(j.on_network.then(|| {
        j.last_process_usec
            .saturating_add(JOURNAL_FILES_RECHECK_USEC)
    }))
}

/// After an overrun of the queue the list of files has to be brought back in sync with what is on disk. Everything
/// that is still there gets the new generation, what does not have it afterwards is gone.
fn process_q_overflow(j: &mut Journal) {
    log_debug!("Inotify queue overrun, reiterating everything.");

    j.generation = j.generation.wrapping_add(1);
    let _ = reiterate_all_paths(j);

    let mut i = 0;
    while i < j.files.len() {
        let f = &j.files[i];
        if f.last_seen_generation == j.generation {
            i += 1;
            continue;
        }
        log_debug!(
            "File '{}' hasn't been seen in this enumeration, removing.",
            f.path
        );
        remove_file_real(j, i);
    }

    let gone: Vec<_> = j
        .directories_by_path
        .iter()
        .filter(|(_, m)| m.last_seen_generation != j.generation && !m.is_root)
        .map(|(key, m)| (key.clone(), m.path.clone()))
        .collect();
    for (key, path) in gone {
        log_debug!("Directory '{path}' hasn't been seen in this enumeration, removing.");
        directory_free(j, &key);
    }

    log_debug!("Reiteration complete.");
}

fn process_inotify_event(j: &mut Journal, e: &InotifyEvent<'_>) {
    const CHANGED: u32 = libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_MODIFY | libc::IN_ATTRIB;

    if e.mask & libc::IN_Q_OVERFLOW != 0 {
        process_q_overflow(j);
        return;
    }

    let Some(key) = j.directories_by_wd.get(&e.wd).cloned() else {
        if e.mask & libc::IN_IGNORED == 0 {
            log_debug!("Unexpected inotify event.");
        }
        return;
    };
    let d = &j.directories_by_path[&key];
    let (path, is_root) = (d.path.clone(), d.is_root);
    let name = std::str::from_utf8(e.name).unwrap_or_default();

    if e.mask & libc::IN_ISDIR == 0 && is_journal_file_name(name) {
        if e.mask & CHANGED != 0 {
            let _ = add_file_by_name(j, &path, name);
        } else if e.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_UNMOUNT) != 0 {
            remove_file_by_name(j, &path, name);
        }
    } else if !is_root && e.name.is_empty() {
        if e.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT) != 0 {
            directory_free(j, &key);
        }
    } else if is_root
        && e.mask & libc::IN_ISDIR != 0
        && id128_is_valid(name)
        && e.mask & CHANGED != 0
    {
        let _ = add_directory(j, &path, Some(name));
    }
}

fn determine_change(j: &mut Journal) -> JournalEvent {
    let b = j.current_invalidate_counter != j.last_invalidate_counter;
    j.last_invalidate_counter = j.current_invalidate_counter;
    if b {
        JournalEvent::Invalidate
    } else {
        JournalEvent::Append
    }
}

/// Takes note of what changed since the last call. To be called when the fd is ready, or the timeout has passed.
pub fn sd_journal_process(j: &mut Journal) -> Result<JournalEvent> {
    check_origin(j)?;

    // Without the fd there is nothing to process.
    if j.inotify_fd.is_none() {
        return Ok(JournalEvent::Nop);
    }
    check_mutable(j)?;

    j.last_process_usec = now(libc::CLOCK_MONOTONIC);
    j.last_invalidate_counter = j.current_invalidate_counter;

    let mut got_something = false;
    let mut buffer = [0; INOTIFY_EVENT_MAX];
    loop {
        let Some(fd) = &j.inotify_fd else {
            return Ok(determine_change(j));
        };
        let l = match nix::unistd::read(fd, &mut buffer) {
            Ok(l) => l,
            Err(e) if errno_is_transient(e) => {
                return Ok(if got_something {
                    determine_change(j)
                } else {
                    JournalEvent::Nop
                });
            }
            Err(e) => return Err(e),
        };

        got_something = true;
        for e in inotify_events(&buffer[..l], LOG_DEBUG) {
            process_inotify_event(j, &e);
        }
    }
}

/// `USEC_INFINITY` waits forever.
pub fn sd_journal_wait(j: &mut Journal, mut timeout: Usec) -> Result<JournalEvent> {
    check_origin(j)?;
    check_mutable(j)?;

    if j.inotify_fd.is_none() {
        sd_journal_get_fd(j)?;

        // journald might have done some vacuuming while nobody watched. Get rid of the deleted files now, so that
        // they do not stay around indefinitely.
        let mut i = 0;
        while i < j.files.len() {
            let f = &mut j.files[i];
            match journal_file_fstat(f) {
                Err(Errno::EIDRM) => {
                    remove_file_real(j, i);
                    continue;
                }
                Err(e) => {
                    log_debug_errno!(e, "Failed to fstat() journal file '{}', ignoring", f.path);
                }
                Ok(()) => {}
            }
            i += 1;
        }

        // Something might have changed before anybody watched, hence do not wait.
        return Ok(determine_change(j));
    }

    if let Some(t) = sd_journal_get_timeout(j)? {
        timeout = timeout.min(usec_sub_unsigned(t, now(libc::CLOCK_MONOTONIC)));
    }

    let fd = j.inotify_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();
    while let Err(e) = fd_wait_for_event(fd, libc::POLLIN, timeout) {
        if e != Errno::EINTR {
            return Err(e);
        }
    }

    sd_journal_process(j)
}

/// `None` if there are no entries at all.
pub fn sd_journal_get_cutoff_realtime_usec(j: &mut Journal) -> Result<Option<(Usec, Usec)>> {
    merge_cutoffs(j, |f| journal_file_get_cutoff_realtime_usec(f).map(Some))
}

/// `None` if there are no entries of this boot.
pub fn sd_journal_get_cutoff_monotonic_usec(
    j: &mut Journal,
    boot_id: Id128,
) -> Result<Option<(Usec, Usec)>> {
    merge_cutoffs(j, |f| journal_file_get_cutoff_monotonic_usec(f, boot_id))
}

fn merge_cutoffs(
    j: &mut Journal,
    cutoff: impl Fn(&mut JournalFile) -> Result<Option<(Usec, Usec)>>,
) -> Result<Option<(Usec, Usec)>> {
    check_origin(j)?;

    let mut all: Option<(Usec, Usec)> = None;
    for f in j.files.values_mut() {
        let (from, to) = match cutoff(f) {
            Ok(None) | Err(Errno::ENOENT) => continue,
            Ok(Some(c)) => c,
            Err(e) => return Err(e),
        };
        all = Some(all.map_or((from, to), |(a, b)| (a.min(from), b.max(to))));
    }
    Ok(all)
}

pub fn journal_print_header(j: &mut Journal) {
    for (i, f) in j.files.values_mut().enumerate() {
        if i > 0 {
            println!();
        }
        journal_file_print_header(f);
    }
}

/// In bytes on disk
pub fn sd_journal_get_usage(j: &mut Journal) -> Result<u64> {
    check_origin(j)?;

    j.files.values().try_fold(0u64, |sum, f| {
        let b = (fstat(&f.fd)?.st_blocks as u64)
            .checked_mul(512)
            .ok_or(Errno::EOVERFLOW)?;
        sum.checked_add(b).ok_or(Errno::EOVERFLOW)
    })
}

/// [`sd_journal_enumerate_unique`] then returns all values of the field.
pub fn sd_journal_query_unique(j: &mut Journal, field: &str) -> Result {
    check_origin(j)?;
    if !field_is_valid(field.as_bytes()) {
        return Err(Errno::EINVAL);
    }

    j.unique_field = Some(field.into());
    j.unique_file = None;
    j.unique_offset = 0;
    j.unique_file_lost = false;
    Ok(())
}

/// Whether one of the files before file `n` has an object. Files that have no fields indexed are skipped.
fn found_in_earlier_file(
    j: &mut Journal,
    n: usize,
    mut find: impl FnMut(&mut JournalFile, bool) -> Result<bool>,
) -> Result<bool> {
    let keyed_hash = j.files[n].header.keyed_hash();
    for of in j.files.values_mut().take(n) {
        if of.header.contains(Header::N_FIELDS) && of.header.n_fields() == 0 {
            continue;
        }
        // The hash can only be reused among files without keyed hashes.
        let same_hash = !keyed_hash && !of.header.keyed_hash();
        if find(of, same_hash)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn next_file(j: &Journal, n: usize) -> Option<usize> {
    Some(n + 1).filter(|n| *n < j.files.len())
}

/// `FIELD=value`
pub fn sd_journal_enumerate_unique(j: &mut Journal) -> Result<Option<Data>> {
    check_origin(j)?;
    let field = j.unique_field.clone().ok_or(Errno::EINVAL)?;
    let k = field.len();

    if j.unique_file.is_none() {
        if j.unique_file_lost || j.files.is_empty() {
            return Ok(None);
        }
        j.unique_file = Some(0);
        j.unique_offset = 0;
    }

    loop {
        let Some(n) = j.unique_file else {
            return Ok(None);
        };
        let f = &mut j.files[n];

        // Proceed to the next data object in the linked list of the field.
        j.unique_offset = if j.unique_offset == 0 {
            journal_file_find_field_object(f, field.as_bytes())?
                .map_or(0, |o| o.field_head_data_offset())
        } else {
            journal_file_move_to_object(f, ObjectType::Data, j.unique_offset)?
                .data_next_field_offset()
        };

        // At the end of the list start again with the next file.
        if j.unique_offset == 0 {
            j.unique_file = next_file(j, n);
            continue;
        }

        let o = journal_file_move_to_object(f, ObjectType::Data, j.unique_offset)?;
        let odata =
            journal_file_data_payload(f, Some(&o), j.unique_offset, None, j.data_threshold)?
                .ok_or(Errno::EBADMSG)?;

        // At least the name of the field and "=" have to be there.
        if odata.len() <= k {
            return Err(crate::log_debug_synthetic!(
                Errno::EBADMSG,
                "{}:offset {:06x}: object has size {}, expected at least {}",
                f.path,
                j.unique_offset,
                odata.len(),
                k + 1
            ));
        }
        if !odata.starts_with(field.as_bytes()) || odata[k] != b'=' {
            return Err(crate::log_debug_synthetic!(
                Errno::EBADMSG,
                "{}:offset {:06x}: object does not start with \"{field}=\"",
                f.path,
                j.unique_offset
            ));
        }

        // Was this returned already, for one of the files before?
        let hash = o.data_hash();
        let found = found_in_earlier_file(j, n, |of, same_hash| {
            Ok(if same_hash {
                journal_file_find_data_object_with_hash(of, &odata, hash)?
            } else {
                journal_file_find_data_object(of, &odata)?
            }
            .is_some())
        })?;
        if !found {
            return Ok(Some(odata));
        }
    }
}

/// Skips values that are too large, or whose compression is not supported.
pub fn sd_journal_enumerate_available_unique(j: &mut Journal) -> Result<Option<Data>> {
    loop {
        match sd_journal_enumerate_unique(j) {
            // The next call goes on with the next value.
            Err(e) if journal_errno_is_unavailable_field(e) => {}
            r => return r,
        }
    }
}

pub fn sd_journal_restart_unique(j: &mut Journal) {
    if journal_origin_changed(j) {
        return;
    }
    j.unique_file = None;
    j.unique_offset = 0;
    j.unique_file_lost = false;
}

/// The names of all fields
pub fn sd_journal_enumerate_fields(j: &mut Journal) -> Result<Option<String>> {
    check_origin(j)?;

    if j.fields_file.is_none() {
        if j.fields_file_lost || j.files.is_empty() {
            return Ok(None);
        }
        j.fields_file = Some(0);
        j.fields_hash_table_index = 0;
        j.fields_offset = 0;
    }

    loop {
        let Some(n) = j.fields_file else {
            return Ok(None);
        };
        let f = &mut j.files[n];

        if j.fields_offset == 0 {
            // Not positioned at a field yet, so pick the first one.
            journal_file_map_field_hash_table(f)?;
            let table = f.field_hash_table.as_ref().ok_or(Errno::EBADMSG)?;
            let m = f.header.field_hash_table_size() / HASH_ITEM_SIZE;
            while j.fields_hash_table_index < m {
                j.fields_offset = table.head_hash_offset(j.fields_hash_table_index);
                if j.fields_offset != 0 {
                    break;
                }
                j.fields_hash_table_index += 1;
            }

            if j.fields_hash_table_index >= m {
                j.fields_file = next_file(j, n);
                j.fields_offset = 0;
                j.fields_hash_table_index = 0;
                continue;
            }
        } else {
            let o = journal_file_move_to_object(f, ObjectType::Field, j.fields_offset)?;
            j.fields_offset = o.field_next_hash_offset();
            if j.fields_offset == 0 {
                j.fields_hash_table_index += 1;
                continue;
            }
        }

        let o = journal_file_move_to_object(f, ObjectType::Unused, j.fields_offset)?;
        if o.type_() != ObjectType::Field {
            return Err(crate::log_debug_synthetic!(
                Errno::EBADMSG,
                "{}:offset {:06x}: object has type {}, expected {}",
                f.path,
                j.fields_offset,
                o.type_raw(),
                ObjectType::Field as u8
            ));
        }
        let field = o.field_payload();

        // Was this returned already, for one of the files before?
        let found = found_in_earlier_file(j, n, |of, same_hash| {
            Ok(if same_hash {
                journal_file_find_field_object_with_hash(of, field, o.field_hash())?
            } else {
                journal_file_find_field_object(of, field)?
            }
            .is_some())
        })?;
        if found {
            continue;
        }

        if field.contains(&0) {
            return Err(Errno::EBADMSG);
        }
        let sz = if j.data_threshold > 0 {
            field.len().min(j.data_threshold)
        } else {
            field.len()
        };
        let field = &field[..sz];
        if !field_is_valid(field) {
            return Err(Errno::EBADMSG);
        }
        return Ok(Some(String::from_utf8_lossy(field).into_owned()));
    }
}

pub fn sd_journal_restart_fields(j: &mut Journal) {
    if journal_origin_changed(j) {
        return;
    }
    j.fields_file = None;
    j.fields_hash_table_index = 0;
    j.fields_offset = 0;
    j.fields_file_lost = false;
}

/// Whether changes wake up whoever polls the fd, without a timeout.
pub fn sd_journal_reliable_fd(j: &mut Journal) -> Result<bool> {
    check_origin(j)?;
    Ok(!j.on_network)
}

/// `replace_var()` of upstream: replaces every `@FOO@` with what `lookup` returns for `FOO`.
fn replace_var(text: &str, mut lookup: impl FnMut(&str) -> Vec<u8>) -> Vec<u8> {
    fn variable(b: &str) -> Option<&str> {
        let b = b.strip_prefix('@')?;
        let k = b
            .bytes()
            .take_while(|c| matches!(c, b'A'..=b'Z' | b'_'))
            .count();
        (k > 0 && b.as_bytes().get(k) == Some(&b'@')).then(|| &b[..k])
    }

    let mut out = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if let Some(v) = text
            .is_char_boundary(i)
            .then(|| variable(&text[i..]))
            .flatten()
        {
            out.extend(lookup(v));
            i += v.len() + 2;
        } else {
            out.push(text.as_bytes()[i]);
            i += 1;
        }
    }
    out
}

fn lookup_field(j: &mut Journal, field: &str) -> Vec<u8> {
    match sd_journal_get_data(j, field) {
        Ok(data) if data.len() <= REPLACE_VAR_MAX => {
            let value = &data[field.len() + 1..];
            // Up to the first NUL byte, as it becomes a part of a string.
            value[..value.iter().position(|c| *c == 0).unwrap_or(value.len())].to_vec()
        }
        _ => field.into(),
    }
}

/// The catalog entry for the current entry, with the values of its fields filled in
pub fn sd_journal_get_catalog(j: &mut Journal) -> Result<String> {
    let text = journal_get_catalog_bytes(j)?;
    Ok(String::from_utf8(text)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Likewise, with values that may not be UTF-8
pub fn journal_get_catalog_bytes(j: &mut Journal) -> Result<Vec<u8>> {
    let data = sd_journal_get_data(j, "MESSAGE_ID")?;
    let id = std::str::from_utf8(&data["MESSAGE_ID=".len()..])
        .ok()
        .ok_or(Errno::EINVAL)?;
    let id = sd_id128_from_string(id)?;

    let database = secure_getenv("SYSTEMD_CATALOG");
    let text = catalog_get(database.as_deref().unwrap_or(CATALOG_DATABASE), id)?;
    Ok(replace_var(&text, |field| lookup_field(j, field)))
}

pub fn sd_journal_get_catalog_for_message_id(id: Id128) -> Result<String> {
    catalog_get(CATALOG_DATABASE, id)
}

/// 0 is no limit.
pub fn sd_journal_set_data_threshold(j: &mut Journal, sz: usize) {
    j.data_threshold = sz;
}

pub fn sd_journal_get_data_threshold(j: &Journal) -> usize {
    j.data_threshold
}

pub fn sd_journal_has_runtime_files(j: &Journal) -> bool {
    j.has_runtime_files
}

pub fn sd_journal_has_persistent_files(j: &Journal) -> bool {
    j.has_persistent_files
}

#[cfg(test)]
#[path = "tests/journal_interleaving.rs"]
mod test_journal_interleaving;

#[cfg(test)]
#[path = "tests/journal.rs"]
mod test_journal;

#[cfg(test)]
#[path = "tests/sd_journal.rs"]
mod tests;
