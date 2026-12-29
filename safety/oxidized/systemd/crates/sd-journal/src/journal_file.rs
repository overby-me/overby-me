use std::cell::Cell;
use std::io::Write;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering::{Acquire, SeqCst};
use std::sync::atomic::{AtomicBool, AtomicU8, fence};
use std::thread::JoinHandle;

use bitflags::bitflags;
use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::{FileStat, fstat};
use sd_basic::chattr_util::{FS_NOCOW_FL, read_attr_fd};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::errno::strerror;
use sd_basic::fd_util::{AT_FDCWD, fd_get_path, fd_nonblock, format_proc_fd_path};
use sd_basic::filesystems::BTRFS_SUPER_MAGIC;
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{openat_report_new, posix_fallocate_loop};
use sd_basic::id128::{
    Id128, errno_is_machine_id_unset, sd_id128_get_boot, sd_id128_get_machine, sd_id128_randomize,
};
use sd_basic::io_util::pwrite_full;
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE, LOG_WARNING, log_enabled};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{path_extract_filename_full, path_startswith, path_to_bytes};
use sd_basic::random_util::random_u64;
use sd_basic::siphash24::siphash24;
use sd_basic::stat_util::{fd_is_fs_type, stat_verify_linked, stat_verify_regular};
use sd_basic::string_util::yes_no;
use sd_basic::sync_util::{fsync_directory_of_file, fsync_full};
use sd_basic::time::{
    DualTimestamp, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, format_timestamp, now,
};
use sd_basic::user_util::parse_uid;
use sd_basic::xattr_util::fd_setcrtime;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error, log_info,
};

use crate::journal_authenticate_internal::{
    JournalAuthContext, journal_file_auth_append_tag_first, journal_file_auth_append_tag_maybe,
    journal_file_auth_load, journal_file_auth_put_object,
};
use crate::journal_def::*;
use crate::lookup3::jenkins_hash64;
use crate::mmap_cache::{
    MMapCache, MMapCacheCategory, MMapFileDescriptor, Mapped, mmap_cache_add_fd, mmap_cache_fd_get,
    mmap_cache_fd_get_object, mmap_cache_fd_got_sigbus, type_to_category,
};
use crate::sigbus::page_size;
use crate::{Data, log_debug_synthetic, log_ratelimit_full, log_ratelimit_full_errno, percentage};
use sd_compress::{
    Compression, DEFAULT_COMPRESSION, compress_blob_journal, compression_from_string_harder,
    compression_supported_journal, decompress_blob_journal, decompress_startswith_journal,
};

const DEFAULT_DATA_HASH_TABLE_SIZE: u64 = 2047;
const DEFAULT_FIELD_HASH_TABLE_SIZE: u64 = 1023;

const DEFAULT_COMPRESS_THRESHOLD: u64 = 512;
const MIN_COMPRESS_THRESHOLD: u64 = 8;

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;
const GB: u64 = 1024 * MB;

pub const JOURNAL_FILE_SIZE_MIN: u64 = 512 * KB;
const JOURNAL_COMPACT_SIZE_MAX: u64 = u32::MAX as u64;

/// The bounds if max_use is deduced from the size of the file system
const MAX_USE_LOWER: u64 = MB;
const MAX_USE_UPPER: u64 = 4 * GB;

/// The bounds of min_use, i.e. how much is used even if keep_free suggests otherwise
const MIN_USE_LOW: u64 = MB;
const MIN_USE_HIGH: u64 = 16 * MB;

/// The upper bound if max_size is deduced from max_use
const MAX_SIZE_UPPER: u64 = 128 * MB;

/// The upper bound if keep_free is deduced from the size of the file system
const KEEP_FREE_UPPER: u64 = 4 * GB;

/// keep_free if the size of the file system is not known
const DEFAULT_KEEP_FREE: u64 = MB;

const DEFAULT_N_MAX_FILES: u64 = 100;

/// n_data was the first field that was added after the initial design of the format.
const HEADER_SIZE_MIN: u64 = Header::N_DATA - 8;

/// How many entries to keep in the entry array chain cache at max
const CHAIN_CACHE_MAX: usize = 20;

/// How much to increase the size of the file at once
const FILE_SIZE_INCREASE: u64 = 8 * MB;

/// Call fstat() at least this often, to notice that the file was deleted
const LAST_STAT_REFRESH_USEC: Usec = 5 * USEC_PER_SEC;

/// Longest hash chain to rotate after
const HASH_CHAIN_DEPTH_MAX: u64 = 100;

/// `u64::MAX` means "pick automatically", and 0 "no limit enforced".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalMetrics {
    /// how large journal files grow at max
    pub max_size: u64,
    /// how large journal files grow at least
    pub min_size: u64,
    /// how much disk space to use in total at max, keep_free permitting
    pub max_use: u64,
    /// how much disk space to use in total at least, even if keep_free says not to
    pub min_use: u64,
    /// how much to keep free on disk
    pub keep_free: u64,
    /// how many files to keep around at max
    pub n_max_files: u64,
}

/// `journal_reset_metrics()`
impl Default for JournalMetrics {
    fn default() -> Self {
        Self {
            max_size: u64::MAX,
            min_size: u64::MAX,
            max_use: u64::MAX,
            min_use: u64::MAX,
            keep_free: u64::MAX,
            n_max_files: u64::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocationType {
    /// The first and last entries, resp.
    #[default]
    Head,
    Tail,
    /// The entry was read already, the next one to read should probably not be this one again.
    Discrete,
    /// The precise location to go to and return, it was not read yet.
    Seek,
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct JournalFileFlags: u32 {
        const COMPRESS = 1 << 0;
        const SEAL = 1 << 1;
        const STRICT_ORDER = 1 << 2;
    }
}

pub(crate) const OFFLINE_JOINED: u8 = 0;
pub(crate) const OFFLINE_SYNCING: u8 = 1;
pub(crate) const OFFLINE_OFFLINING: u8 = 2;
pub(crate) const OFFLINE_CANCEL: u8 = 3;
pub(crate) const OFFLINE_AGAIN_FROM_SYNCING: u8 = 4;
pub(crate) const OFFLINE_AGAIN_FROM_OFFLINING: u8 = 5;
pub(crate) const OFFLINE_DONE: u8 = 6;

/// What a file shares with the thread that takes it offline.
#[derive(Debug, Default)]
pub(crate) struct OfflineState {
    state: AtomicU8,
    pub(crate) archive: AtomicBool,
}

impl OfflineState {
    pub(crate) fn get(&self) -> u8 {
        self.state.load(SeqCst)
    }

    pub(crate) fn set(&self, state: u8) {
        self.state.store(state, SeqCst);
    }

    /// Whether the state was `from`, and is `to` now
    pub(crate) fn change(&self, from: u8, to: u8) -> bool {
        self.state
            .compare_exchange(from, to, SeqCst, SeqCst)
            .is_ok()
    }
}

#[derive(Clone, Copy, Debug)]
struct ChainCacheItem {
    /// The offset of the cached entry array object
    array: u64,
    /// The offset of the first entry in the cached array
    begin: u64,
    /// The number of items in all arrays before the cached one in the chain
    total: u64,
    /// The index that was looked at last in the cached array, to optimize locality when bisecting
    last_index: u64,
}

/// An open journal file. Dropping it closes it, without marking it offline.
#[derive(Debug)]
pub struct JournalFile {
    // Dropped first, it refers to the fd.
    pub cache_fd: MMapFileDescriptor,
    pub fd: Arc<OwnedFd>,
    pub mode: u32,
    pub open_flags: i32,
    pub strict_order: bool,
    pub last_direction: Option<Direction>,
    pub location_type: LocationType,
    pub last_n_entries: u64,
    pub path: String,
    pub last_stat: FileStat,
    pub last_stat_usec: Usec,
    pub header: Header,
    pub data_hash_table: Option<HashTable>,
    pub field_hash_table: Option<HashTable>,
    pub current_offset: u64,
    pub current_seqnum: u64,
    pub current_realtime: u64,
    pub current_monotonic: u64,
    pub current_boot_id: Id128,
    pub current_xor_hash: u64,
    pub metrics: JournalMetrics,
    pub post_change_timer_period: Option<Usec>,
    pub post_change_deadline: Option<Usec>,
    chain_cache: IndexMap<u64, ChainCacheItem>,
    pub(crate) offline: Arc<OfflineState>,
    pub(crate) offline_thread: Option<JoinHandle<()>>,
    pub last_seen_generation: u32,
    pub compress_threshold_bytes: u64,
    pub auth_context: Option<Box<JournalAuthContext>>,
    pub newest_boot_id: Id128,
    pub newest_machine_id: Id128,
    pub newest_monotonic_usec: u64,
    pub newest_realtime_usec: u64,
    pub newest_entry_offset: u64,
    pub newest_state: u8,
}

pub const fn align64(x: u64) -> u64 {
    x.wrapping_add(7) & !7
}

pub const fn valid64(x: u64) -> bool {
    x & 7 == 0
}

/// Considers timestamps until the year 3112 valid.
pub const fn valid_realtime(u: u64) -> bool {
    u > 0 && u < 1 << 55
}

pub const fn valid_monotonic(u: u64) -> bool {
    u < 1 << 55
}

pub const fn valid_epoch(u: u64) -> bool {
    u < 1 << 55
}

fn page_align(n: u64) -> u64 {
    n.checked_next_multiple_of(page_size() as u64)
        .unwrap_or(u64::MAX)
}

fn page_align_down(n: u64) -> u64 {
    n - n % page_size() as u64
}

fn mmap_prot_from_open_flags(flags: i32) -> i32 {
    match flags & libc::O_ACCMODE {
        libc::O_RDONLY => libc::PROT_READ,
        libc::O_WRONLY => libc::PROT_WRITE,
        _ => libc::PROT_READ | libc::PROT_WRITE,
    }
}

/// The end of the object at `p`, which is `sz` long.
fn object_end(p: u64, sz: u64) -> Result<u64> {
    if sz > u64::MAX - 8 + 1 {
        return Err(Errno::EBADMSG);
    }
    p.checked_add(align64(sz)).ok_or(Errno::EBADMSG)
}

/// Same as [`journal_file_tail_end_by_mmap`], but without the mmap cache, hence it is thread safe.
pub(crate) fn tail_end_by_pread(fd: BorrowedFd<'_>, header: &Header) -> Result<u64> {
    match header.tail_object_offset() {
        0 => Ok(header.header_size()),
        p => object_end(
            p,
            read_object_header(fd, header, ObjectType::Unused, p)?.size(),
        ),
    }
}

pub fn journal_file_tail_end_by_mmap(f: &mut JournalFile) -> Result<u64> {
    match f.header.tail_object_offset() {
        0 => Ok(f.header.header_size()),
        p => object_end(
            p,
            journal_file_move_to_object(f, ObjectType::Unused, p)?.size(),
        ),
    }
}

/// Waits for the thread that takes the file offline, if there is one.
pub fn journal_file_set_offline_thread_join(f: &mut JournalFile) -> Result {
    if f.offline.get() == OFFLINE_JOINED {
        return Ok(());
    }

    log_debug!("Joining journal offlining thread for {}.", f.path);
    if let Some(thread) = f.offline_thread.take() {
        thread.join().ok().ok_or(Errno::EIO)?;
    }
    log_debug!("Journal offlining thread for {} joined.", f.path);

    f.offline.set(OFFLINE_JOINED);

    if mmap_cache_fd_got_sigbus(&f.cache_fd) {
        return Err(Errno::EIO);
    }
    Ok(())
}

fn journal_file_set_online(f: &mut JournalFile) -> Result {
    if !journal_file_writable(f) {
        return Err(Errno::EPERM);
    }

    loop {
        match f.offline.get() {
            // No offline thread, no need to wait.
            OFFLINE_JOINED => break,
            // Syncing, or restarted from syncing: canceled prior to offlining, no need to wait.
            s @ (OFFLINE_SYNCING | OFFLINE_AGAIN_FROM_SYNCING) => {
                if f.offline.change(s, OFFLINE_CANCEL) {
                    break;
                }
            }
            s => {
                // The restart from offlining is canceled, but the offlining has to complete.
                if s == OFFLINE_AGAIN_FROM_OFFLINING && !f.offline.change(s, OFFLINE_CANCEL) {
                    continue;
                }
                journal_file_set_offline_thread_join(f)?;
                break;
            }
        }
    }

    if mmap_cache_fd_got_sigbus(&f.cache_fd) {
        return Err(Errno::EIO);
    }

    match f.header.state() {
        STATE_ONLINE => Ok(()),
        STATE_OFFLINE => {
            f.header.set_state(STATE_ONLINE);
            let _ = nix::unistd::fsync(&*f.fd);
            Ok(())
        }
        _ => Err(Errno::EINVAL),
    }
}

/// The thread refers to nothing that is freed here, but C joins it, so that it never outlives its file.
impl Drop for JournalFile {
    fn drop(&mut self) {
        if let Some(thread) = self.offline_thread.take() {
            let _ = thread.join();
        }
    }
}

fn requested(name: &str, cached: &Cell<Option<bool>>) -> bool {
    cached.get().unwrap_or_else(|| {
        let b = match secure_getenv_bool(name) {
            Ok(b) => b,
            Err(e) => {
                if e != Errno::ENXIO {
                    log_debug_errno!(e, "Failed to parse ${name} environment variable, ignoring");
                }
                true
            }
        };
        cached.set(Some(b));
        b
    })
}

thread_local! {
    static KEYED_HASH: Cell<Option<bool>> = const { Cell::new(None) };
    static COMPACT: Cell<Option<bool>> = const { Cell::new(None) };
    static COMPRESSION: Cell<Option<Compression>> = const { Cell::new(None) };
}

fn keyed_hash_requested() -> bool {
    KEYED_HASH.with(|c| requested("SYSTEMD_JOURNAL_KEYED_HASH", c))
}

fn compact_mode_requested() -> bool {
    COMPACT.with(|c| requested("SYSTEMD_JOURNAL_COMPACT", c))
}

fn getenv_compression() -> Compression {
    let Some(e) = std::env::var_os("SYSTEMD_JOURNAL_COMPRESS") else {
        return DEFAULT_COMPRESSION;
    };
    let e = e.to_string_lossy();

    if let Ok(b) = parse_boolean(&e) {
        return if b {
            DEFAULT_COMPRESSION
        } else {
            Compression::None
        };
    }
    let Some(c) = compression_from_string_harder(&e) else {
        log_debug_errno_field!(
            Errno::EINVAL,
            "Failed to parse SYSTEMD_JOURNAL_COMPRESS value, ignoring: {e}"
        );
        return DEFAULT_COMPRESSION;
    };
    if !compression_supported_journal(c) {
        log_debug!("Unsupported compression algorithm specified, ignoring: {e}");
        return DEFAULT_COMPRESSION;
    }
    c
}

fn compression_requested() -> Compression {
    COMPRESSION.with(|cached| {
        cached.get().unwrap_or_else(|| {
            let c = getenv_compression();
            cached.set(Some(c));
            c
        })
    })
}

/// Overrides what the environment asks for, for the files that this thread creates.
#[cfg(test)]
pub(crate) fn set_requested(keyed_hash: bool, compact: bool, compression: Compression) {
    KEYED_HASH.set(Some(keyed_hash));
    COMPACT.set(Some(compact));
    COMPRESSION.set(Some(compression));
}

fn journal_file_init_header(
    fd: BorrowedFd<'_>,
    file_flags: JournalFileFlags,
    seal: bool,
    template: Option<&JournalFile>,
) -> Result {
    let mut incompatible_flags = 0;
    if file_flags.contains(JournalFileFlags::COMPRESS) {
        incompatible_flags |= compression_to_header_incompatible_flag(compression_requested());
    }
    if keyed_hash_requested() {
        incompatible_flags |= HEADER_INCOMPATIBLE_KEYED_HASH;
    }
    if compact_mode_requested() {
        incompatible_flags |= HEADER_INCOMPATIBLE_COMPACT;
    }
    let mut compatible_flags = HEADER_COMPATIBLE_TAIL_ENTRY_BOOT_ID;
    if seal {
        compatible_flags |= HEADER_COMPATIBLE_SEALED | HEADER_COMPATIBLE_SEALED_CONTINUOUS;
    }

    let h = Header(Mapped::from_bytes(&[0; HEADER_SIZE as usize]));
    h.0.write(0, HEADER_SIGNATURE);
    h.set_header_size(HEADER_SIZE);
    h.set_incompatible_flags(incompatible_flags);
    h.set_compatible_flags(compatible_flags);
    h.set_file_id(sd_id128_randomize());

    match sd_id128_get_machine() {
        Ok(id) => h.set_machine_id(id),
        // Without a valid machine ID (test environment?) the field stays all zeroes.
        Err(e) if errno_is_machine_id_unset(e) => {}
        Err(e) => return Err(e),
    }

    match template {
        Some(t) => {
            h.set_seqnum_id(t.header.seqnum_id());
            h.set_tail_entry_seqnum(t.header.tail_entry_seqnum());
        }
        None => h.set_seqnum_id(h.file_id()),
    }

    pwrite_full(fd, h.0.bytes(0, HEADER_SIZE as usize), 0)
}

fn journal_file_refresh_header(f: &mut JournalFile) -> Result {
    let r = journal_file_set_online(f);

    // The file was likely just created, so sync its directory, too.
    let _ = fsync_full(f.fd.as_fd());
    r
}

fn warn_wrong_flags(f: &JournalFile, compatible: bool) -> bool {
    // Everything that is known is supported.
    let (any, flags, type_) = if compatible {
        (
            HEADER_COMPATIBLE_ANY,
            f.header.compatible_flags(),
            "compatible",
        )
    } else {
        (
            HEADER_INCOMPATIBLE_ANY,
            f.header.incompatible_flags(),
            "incompatible",
        )
    };
    if flags & !any == 0 {
        return false;
    }
    log_debug!(
        "Journal file {} has unknown {type_} flags 0x{:x}",
        f.path,
        flags & !any
    );
    true
}

fn offset_is_valid(offset: u64, header_size: u64, tail_object_offset: u64) -> bool {
    offset == 0 || (valid64(offset) && offset >= header_size && offset <= tail_object_offset)
}

fn hash_table_is_valid(
    offset: u64,
    size: u64,
    header_size: u64,
    arena_size: u64,
    tail_object_offset: u64,
) -> bool {
    if (offset == 0) != (size == 0) {
        return false;
    }
    if offset == 0 {
        return true;
    }
    if offset <= HASH_TABLE_OBJECT_SIZE {
        return false;
    }
    let offset = offset - HASH_TABLE_OBJECT_SIZE;
    offset_is_valid(offset, header_size, tail_object_offset)
        && size <= header_size + arena_size - offset
}

#[expect(
    clippy::too_many_lines,
    reason = "as long as the function of upstream that it mirrors"
)]
fn journal_file_verify_header(f: &JournalFile) -> Result {
    let h = &f.header;
    let writable = journal_file_writable(f);

    if h.signature() != *HEADER_SIGNATURE {
        return Err(Errno::EBADMSG);
    }

    // Files with unknown incompatible flags are refused, and those with unknown compatible flags for writing.
    if warn_wrong_flags(f, false) || (writable && warn_wrong_flags(f, true)) {
        return Err(Errno::EPROTONOSUPPORT);
    }

    if h.state() >= STATE_MAX {
        return Err(Errno::EBADMSG);
    }

    let header_size = h.header_size();
    if header_size < HEADER_SIZE_MIN {
        return Err(Errno::EBADMSG);
    }

    // No writing to files with older or newer header structures.
    if writable && header_size != HEADER_SIZE {
        return Err(Errno::EPROTONOSUPPORT);
    }
    if writable && !h.has_tail_entry_boot_id() {
        return Err(Errno::EPROTONOSUPPORT);
    }

    if h.sealed() && !h.contains(Header::N_ENTRY_ARRAYS) {
        return Err(Errno::EBADMSG);
    }

    // Another process may be appending. It writes these last, so they are read before what they are compared with.
    let tail_entry_array = (
        u64::from(h.tail_entry_array_offset()),
        u64::from(h.tail_entry_array_n_entries()),
    );
    let tail_entry_offset = h.tail_entry_offset();
    fence(Acquire);
    let mut tail_object_offset = h.tail_object_offset();
    fence(Acquire);

    let mut arena_size = h.arena_size();
    if u64::MAX - header_size < arena_size {
        return Err(Errno::ENODATA);
    }

    let file_size = f.last_stat.st_size as u64;

    // Probably an unclean shutdown where the header was written, but the arena was not. For writing the
    // caller should rotate, for reading we can work with bounds checks.
    let mut truncated = false;
    if header_size + arena_size > file_size {
        if writable {
            return Err(Errno::ENODATA);
        }
        let available = file_size & !7;
        if header_size > available || available - header_size < OBJECT_HEADER_SIZE {
            return Err(Errno::ENODATA);
        }
        log_debug!(
            "Journal file {} claims a {arena_size} byte arena but is only {file_size} bytes on disk, clamping for recovery.",
            f.path
        );
        arena_size = available - header_size;
        truncated = true;
    }

    if truncated {
        // The tail may be in the lost region, so cap it at the last possible start of an object header.
        tail_object_offset = tail_object_offset.min(header_size + arena_size - OBJECT_HEADER_SIZE);
    }
    if !offset_is_valid(tail_object_offset, header_size, u64::MAX)
        || header_size + arena_size < tail_object_offset
        || header_size + arena_size - tail_object_offset < OBJECT_HEADER_SIZE
    {
        return Err(Errno::ENODATA);
    }

    if !hash_table_is_valid(
        h.data_hash_table_offset(),
        h.data_hash_table_size(),
        header_size,
        arena_size,
        tail_object_offset,
    ) || !hash_table_is_valid(
        h.field_hash_table_offset(),
        h.field_hash_table_size(),
        header_size,
        arena_size,
        tail_object_offset,
    ) {
        return Err(Errno::ENODATA);
    }

    let entry_array_offset = h.entry_array_offset();
    if !offset_is_valid(entry_array_offset, header_size, tail_object_offset) {
        return Err(Errno::ENODATA);
    }

    if !truncated && h.contains(Header::TAIL_ENTRY_ARRAY_OFFSET) {
        let (offset, n) = tail_entry_array;

        if !offset_is_valid(offset, header_size, tail_object_offset)
            || entry_array_offset > offset
            || (entry_array_offset == 0 && offset != 0)
            || (offset == 0) != (n == 0)
            || n * entry_array_item_size(f) > header_size + arena_size - offset
        {
            return Err(Errno::ENODATA);
        }
    }

    if !truncated && h.contains(Header::TAIL_ENTRY_OFFSET) {
        let offset = tail_entry_offset;

        if !offset_is_valid(offset, header_size, tail_object_offset) {
            return Err(Errno::ENODATA);
        }

        let ok = if offset > 0 {
            // If there is an entry, these fields must be filled,
            !h.tail_entry_boot_id().is_null()
                && valid_realtime(h.head_entry_realtime())
                && valid_realtime(h.tail_entry_realtime())
                && valid_monotonic(h.tail_entry_monotonic())
        } else {
            // else they must be zero.
            !(h.has_tail_entry_boot_id() && !h.tail_entry_boot_id().is_null())
                && h.head_entry_realtime() == 0
                && h.tail_entry_realtime() == 0
                && h.tail_entry_monotonic() == 0
        };
        if !ok {
            return Err(Errno::ENODATA);
        }
    }

    let n_objects = h.n_objects();
    if !truncated && n_objects > arena_size / OBJECT_HEADER_SIZE {
        return Err(Errno::ENODATA);
    }

    let n_entries = h.n_entries();
    if n_entries > n_objects
        || (h.contains(Header::N_DATA) && h.n_data() > n_objects)
        || (h.contains(Header::N_FIELDS) && h.n_fields() > n_objects)
        || (h.contains(Header::N_TAGS) && h.n_tags() > n_objects)
        || (h.contains(Header::N_ENTRY_ARRAYS) && h.n_entry_arrays() > n_objects)
        || (h.contains(Header::TAIL_ENTRY_ARRAY_N_ENTRIES)
            && u64::from(h.tail_entry_array_n_entries()) > n_entries)
    {
        return Err(Errno::ENODATA);
    }

    if writable {
        let machine_id = match sd_id128_get_machine() {
            Ok(id) => id,
            Err(e) if errno_is_machine_id_unset(e) => Id128::NULL,
            Err(e) => return Err(e),
        };
        if machine_id != h.machine_id() {
            return Err(log_debug_synthetic!(
                Errno::EHOSTDOWN,
                "Trying to open journal file from different host for writing, refusing."
            ));
        }

        match h.state() {
            STATE_ARCHIVED => return Err(Errno::ESHUTDOWN),
            STATE_ONLINE => {
                return Err(log_debug_synthetic!(
                    Errno::EBUSY,
                    "Journal file {} is already online. Assuming unclean closing.",
                    f.path
                ));
            }
            STATE_OFFLINE => {}
            state => {
                return Err(log_debug_synthetic!(
                    Errno::EBUSY,
                    "Journal file {} has unknown state {state}.",
                    f.path
                ));
            }
        }

        if h.field_hash_table_size() == 0 || h.data_hash_table_size() == 0 {
            return Err(Errno::EBADMSG);
        }
    }

    Ok(())
}

fn checked_fstat(fd: &OwnedFd) -> Result<FileStat> {
    let st = fstat(fd)?;
    stat_verify_regular(&st)?;
    // No appending to files that are already deleted
    stat_verify_linked(&st)?;
    Ok(st)
}

pub fn journal_file_fstat(f: &mut JournalFile) -> Result {
    f.last_stat = fstat(&*f.fd)?;
    f.last_stat_usec = now(libc::CLOCK_MONOTONIC);
    stat_verify_regular(&f.last_stat)?;
    stat_verify_linked(&f.last_stat)
}

fn fstatvfs(fd: BorrowedFd<'_>) -> Result<libc::statvfs> {
    let mut st = MaybeUninit::uninit();
    // SAFETY: there is room for the structure that the call fills in.
    Errno::result(unsafe { libc::fstatvfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: the call succeeded, so the structure is filled in.
    Ok(unsafe { st.assume_init() })
}

/// Makes sure that there is space for `size` bytes at `offset`. Files are not sparse, space is always
/// allocated here.
fn journal_file_allocate(f: &mut JournalFile, offset: u64, size: u64) -> Result {
    let max = page_align_down(u64::MAX);
    if size > max - offset {
        return Err(Errno::EINVAL);
    }

    if mmap_cache_fd_got_sigbus(&f.cache_fd) {
        return Err(Errno::EIO);
    }

    let old_header_size = f.header.header_size();
    let old_arena_size = f.header.arena_size();
    if old_header_size > max || old_arena_size > max - old_header_size {
        return Err(Errno::EBADMSG);
    }

    let old_size = old_header_size + old_arena_size;
    let mut new_size = page_align(offset + size).max(old_header_size);

    if new_size <= old_size {
        // The space is there already, but check now and then that the file was not deleted, so that data
        // is not thrown away.
        if f.last_stat_usec + LAST_STAT_REFRESH_USEC > now(libc::CLOCK_MONOTONIC) {
            return Ok(());
        }
        return journal_file_fstat(f);
    }

    if f.metrics.max_size > 0 && new_size > f.metrics.max_size {
        return Err(Errno::E2BIG);
    }

    // So that offsets fit into 32 bits
    if f.header.compact() && new_size > JOURNAL_COMPACT_SIZE_MAX {
        return Err(Errno::E2BIG);
    }

    if new_size > f.metrics.min_size
        && f.metrics.keep_free > 0
        && let Ok(svfs) = fstatvfs(f.fd.as_fd())
    {
        let available = svfs
            .f_bfree
            .saturating_mul(svfs.f_bsize)
            .saturating_sub(f.metrics.keep_free);
        if new_size - old_size > available {
            return Err(Errno::E2BIG);
        }
    }

    new_size = new_size.next_multiple_of(FILE_SIZE_INCREASE);
    if f.metrics.max_size > 0 && new_size > f.metrics.max_size {
        new_size = f.metrics.max_size;
    }

    posix_fallocate_loop(f.fd.as_fd(), old_size, new_size - old_size)?;

    f.header.set_arena_size(new_size - old_header_size);

    journal_file_fstat(f)
}

fn journal_file_move_to(
    f: &mut JournalFile,
    type_: ObjectType,
    keep_always: bool,
    offset: u64,
    size: u64,
) -> Result<Mapped> {
    if size == 0 {
        return Err(Errno::EINVAL);
    }
    let end = offset.checked_add(size).ok_or(Errno::EBADMSG)?;

    // Avoid SIGBUS on invalid accesses
    if end > f.last_stat.st_size as u64 {
        // Out of range? Refresh the size before trusting that check.
        journal_file_fstat(f)?;
        if end > f.last_stat.st_size as u64 {
            return Err(Errno::EADDRNOTAVAIL);
        }
    }

    mmap_cache_fd_get(
        &f.cache_fd,
        type_to_category(type_),
        keep_always,
        offset,
        size as usize,
        Some(f.last_stat.st_size as u64),
    )
}

fn minimum_header_size(o: &Object) -> u64 {
    match o.type_() {
        ObjectType::Data => o.data_payload_offset(),
        ObjectType::Field => FIELD_OBJECT_SIZE,
        ObjectType::Entry => ENTRY_OBJECT_SIZE,
        ObjectType::DataHashTable | ObjectType::FieldHashTable => HASH_TABLE_OBJECT_SIZE,
        ObjectType::EntryArray => ENTRY_ARRAY_OBJECT_SIZE,
        ObjectType::Tag => TAG_OBJECT_SIZE,
        ObjectType::Unused => OBJECT_HEADER_SIZE,
    }
}

fn type_name(t: ObjectType) -> &'static str {
    journal_object_type_to_string(t).unwrap_or("n/a")
}

fn check_object_header(o: &Object, type_: ObjectType) -> Result {
    let (s, offset) = (o.size(), o.offset);

    if s == 0 {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Attempt to move to uninitialized object: {offset}"
        ));
    }
    if s < OBJECT_HEADER_SIZE {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Attempt to move to overly short object with size {s}: {offset}"
        ));
    }
    let t = match ObjectType::from_u8(o.type_raw()) {
        None | Some(ObjectType::Unused) => {
            return Err(log_debug_synthetic!(
                Errno::EBADMSG,
                "Attempt to move to object with invalid type ({}): {offset}",
                o.type_raw()
            ));
        }
        Some(t) => t,
    };
    if type_ != ObjectType::Unused && t != type_ {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Found {} object while expecting {} object: {offset}",
            type_name(t),
            type_name(type_)
        ));
    }
    if s < minimum_header_size(o) {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Size of {} object ({s}) is smaller than the minimum object size ({}): {offset}",
            type_name(t),
            minimum_header_size(o)
        ));
    }
    Ok(())
}

/// Lightweight checks, since this is part of every journal_file_move_to_object().
fn check_object(o: &Object) -> Result {
    let offset = o.offset;
    let bad = Err(Errno::EBADMSG);

    match o.type_() {
        ObjectType::Data => {
            if (o.data_entry_offset() == 0) != (o.data_n_entries() == 0) {
                log_debug!("Bad data n_entries: {}: {offset}", o.data_n_entries());
                return bad;
            }
            if o.size() <= o.data_payload_offset() {
                log_debug!(
                    "Bad data size (<= {}): {}: {offset}",
                    o.data_payload_offset(),
                    o.size()
                );
                return bad;
            }
            let (next_hash, next_field) = (o.data_next_hash_offset(), o.data_next_field_offset());
            if !valid64(next_hash)
                || !valid64(next_field)
                || !valid64(o.data_entry_offset())
                || !valid64(o.data_entry_array_offset())
            {
                log_debug!(
                    "Invalid offset, next_hash_offset={next_hash:06x}, next_field_offset={next_field:06x}, entry_offset={:06x}, entry_array_offset={:06x}: {offset}",
                    o.data_entry_offset(),
                    o.data_entry_array_offset()
                );
                return bad;
            }
            // Objects are only ever appended, hence a hash chain has to move strictly forward.
            if next_hash > 0 && next_hash <= offset {
                log_debug!("Invalid data object next_hash_offset: {next_hash}: {offset}");
                return bad;
            }
            // New data objects are prepended to the list of their field, which has to move strictly backward.
            if next_field >= offset {
                log_debug!("Invalid data object next_field_offset: {next_field}: {offset}");
                return bad;
            }
        }

        ObjectType::Field => {
            if o.size() <= FIELD_OBJECT_SIZE {
                log_debug!(
                    "Bad field size (<= {FIELD_OBJECT_SIZE}): {}: {offset}",
                    o.size()
                );
                return bad;
            }
            let next_hash = o.field_next_hash_offset();
            if !valid64(next_hash) || !valid64(o.field_head_data_offset()) {
                log_debug!(
                    "Invalid offset, next_hash_offset={next_hash:06x}, head_data_offset={:06x}: {offset}",
                    o.field_head_data_offset()
                );
                return bad;
            }
            if next_hash > 0 && next_hash <= offset {
                log_debug!("Invalid field object next_hash_offset: {next_hash}: {offset}");
                return bad;
            }
        }

        ObjectType::Entry => {
            let sz = o.size();
            if sz < ENTRY_OBJECT_SIZE
                || !(sz - ENTRY_OBJECT_SIZE).is_multiple_of(o.entry_item_size())
            {
                log_debug!("Bad entry size (<= {ENTRY_OBJECT_SIZE}): {sz}: {offset}");
                return bad;
            }
            if sz == ENTRY_OBJECT_SIZE {
                log_debug!("Invalid number items in entry: 0: {offset}");
                return bad;
            }
            if o.entry_seqnum() == 0 {
                log_debug!("Invalid entry seqnum: 0: {offset}");
                return bad;
            }
            if !valid_realtime(o.entry_realtime()) {
                log_debug!(
                    "Invalid entry realtime timestamp: {}: {offset}",
                    o.entry_realtime()
                );
                return bad;
            }
            if !valid_monotonic(o.entry_monotonic()) {
                log_debug!(
                    "Invalid entry monotonic timestamp: {}: {offset}",
                    o.entry_monotonic()
                );
                return bad;
            }
            if o.entry_boot_id().is_null() {
                log_debug!("Invalid object entry with an empty boot ID: {offset}");
                return bad;
            }
        }

        t @ (ObjectType::DataHashTable | ObjectType::FieldHashTable) => {
            let sz = o.size();
            if sz <= HASH_TABLE_OBJECT_SIZE
                || !(sz - HASH_TABLE_OBJECT_SIZE).is_multiple_of(HASH_ITEM_SIZE)
            {
                log_debug!("Invalid {} hash table size: {sz}: {offset}", type_name(t));
                return bad;
            }
        }

        ObjectType::EntryArray => {
            let sz = o.size();
            if sz <= ENTRY_ARRAY_OBJECT_SIZE
                || !(sz - ENTRY_ARRAY_OBJECT_SIZE).is_multiple_of(o.entry_array_item_size())
            {
                log_debug!("Invalid object entry array size: {sz}: {offset}");
                return bad;
            }
            // Entry arrays have to be in strictly increasing order.
            let next = o.entry_array_next_entry_array_offset();
            if !valid64(next) || (next > 0 && next <= offset) {
                log_debug!("Invalid object entry array next_entry_array_offset: {next}: {offset}");
                return bad;
            }
        }

        ObjectType::Tag => {
            if o.size() != TAG_OBJECT_SIZE {
                log_debug!("Invalid object tag size: {}: {offset}", o.size());
                return bad;
            }
            if !valid_epoch(o.tag_epoch()) {
                log_debug!("Invalid object tag epoch: {}: {offset}", o.tag_epoch());
                return bad;
            }
        }

        ObjectType::Unused => {}
    }

    Ok(())
}

pub fn journal_file_move_to_object(
    f: &mut JournalFile,
    type_: ObjectType,
    offset: u64,
) -> Result<Object> {
    if !valid64(offset) {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Attempt to move to {} object at non-64-bit boundary: {offset}",
            type_name(type_)
        ));
    }
    if offset < f.header.header_size() {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Attempt to move to {} object located in file header: {offset}",
            type_name(type_)
        ));
    }

    let compact = f.header.compact();
    let st_size = f.last_stat.st_size as u64;
    if let Some(map) =
        mmap_cache_fd_get_object(&f.cache_fd, type_to_category(type_), offset, st_size)
    {
        let o = Object {
            map,
            offset,
            compact,
        };
        check_object_header(&o, type_)?;
        if o.size() != o.map.len() as u64 {
            return Err(Errno::EBADMSG);
        }
        check_object(&o)?;
        return Ok(o);
    }

    let map = journal_file_move_to(f, type_, false, offset, OBJECT_HEADER_SIZE)?;
    let o = Object {
        map,
        offset,
        compact,
    };
    check_object_header(&o, type_)?;

    let map = journal_file_move_to(f, type_, false, offset, o.size())?;
    let o = Object {
        map,
        offset,
        compact,
    };
    check_object_header(&o, type_)?;
    if o.size() != o.map.len() as u64 {
        // Changed in between.
        return Err(Errno::EBADMSG);
    }
    check_object(&o)?;

    Ok(o)
}

/// Reads an object with pread(), thus without the mmap cache; only the fixed part of it is there.
pub(crate) fn read_object_header(
    fd: BorrowedFd<'_>,
    header: &Header,
    type_: ObjectType,
    offset: u64,
) -> Result<Object> {
    if !valid64(offset) {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Attempt to read {} object at non-64-bit boundary: {offset}",
            type_name(type_)
        ));
    }
    if offset < header.header_size() {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Attempt to read {} object located in file header: {offset}",
            type_name(type_)
        ));
    }

    let mut buf = [0u8; DATA_COMPACT_PAYLOAD as usize];
    let n = nix::sys::uio::pread(fd, &mut buf, offset as i64).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to read journal {} object at offset: {offset}",
            type_name(type_)
        )
    })? as u64;
    if n < OBJECT_HEADER_SIZE {
        return Err(log_debug_synthetic!(
            Errno::EIO,
            "Failed to read short {} object at offset: {offset}",
            type_name(type_)
        ));
    }

    let o = Object {
        map: Mapped::from_bytes(&buf),
        offset,
        compact: header.compact(),
    };
    check_object_header(&o, type_)?;
    if n < minimum_header_size(&o) {
        return Err(log_debug_synthetic!(
            Errno::EIO,
            "Short read while reading {} object: {offset}",
            type_name(type_)
        ));
    }
    check_object(&o)?;
    Ok(o)
}

fn inc_seqnum(seqnum: u64) -> u64 {
    // Skips u64::MAX and 0 when the numbers run out.
    if seqnum < u64::MAX - 1 { seqnum + 1 } else { 1 }
}

/// Picks the sequence number of the entry that is about to be added.
fn journal_file_entry_seqnum(f: &JournalFile, seqnum: Option<&mut u64>) -> u64 {
    let mut next = inc_seqnum(f.header.tail_entry_seqnum());
    if let Some(external) = seqnum {
        next = next.max(inc_seqnum(*external));
        *external = next;
    }

    f.header.set_tail_entry_seqnum(next);
    if f.header.head_entry_seqnum() == 0 {
        f.header.set_head_entry_seqnum(next);
    }
    next
}

pub fn journal_file_append_object(
    f: &mut JournalFile,
    type_: ObjectType,
    size: u64,
) -> Result<Object> {
    if type_ == ObjectType::Unused || size < OBJECT_HEADER_SIZE {
        return Err(Errno::EINVAL);
    }

    journal_file_set_online(f)?;
    let p = journal_file_tail_end_by_mmap(f)?;
    journal_file_allocate(f, p, size)?;

    let map = journal_file_move_to(f, type_, false, p, size)?;
    let mut header = [0; OBJECT_HEADER_SIZE as usize];
    header[0] = type_ as u8;
    header[8..].copy_from_slice(&size.to_le_bytes());
    map.write(0, &header);

    f.header.set_tail_object_offset(p);
    f.header.set_n_objects(f.header.n_objects() + 1);

    Ok(Object {
        map,
        offset: p,
        compact: f.header.compact(),
    })
}

fn journal_file_setup_data_hash_table(f: &mut JournalFile) -> Result {
    // An estimate of one hash table entry per 768 bytes of the file, at a fill level of at most 75%.
    let s = (f.metrics.max_size.wrapping_mul(4) / 768 / 3).max(DEFAULT_DATA_HASH_TABLE_SIZE);

    log_debug!("Reserving {s} entries in data hash table.");

    // The items are not zeroed on purpose: the space was just allocated and reads as zeroes. Writing them
    // would make the kernel instantiate large folios, each of which is then written back as a whole
    // whenever a single bucket changes, see upstream's #40262.
    let o = journal_file_append_object(
        f,
        ObjectType::DataHashTable,
        HASH_TABLE_OBJECT_SIZE + s * HASH_ITEM_SIZE,
    )?;

    f.header
        .set_data_hash_table_offset(o.offset + HASH_TABLE_OBJECT_SIZE);
    f.header.set_data_hash_table_size(s * HASH_ITEM_SIZE);
    Ok(())
}

fn journal_file_setup_field_hash_table(f: &mut JournalFile) -> Result {
    let s = DEFAULT_FIELD_HASH_TABLE_SIZE;
    log_debug!("Reserving {s} entries in field hash table.");

    let o = journal_file_append_object(
        f,
        ObjectType::FieldHashTable,
        HASH_TABLE_OBJECT_SIZE + s * HASH_ITEM_SIZE,
    )?;

    f.header
        .set_field_hash_table_offset(o.offset + HASH_TABLE_OBJECT_SIZE);
    f.header.set_field_hash_table_size(s * HASH_ITEM_SIZE);
    Ok(())
}

pub fn journal_file_map_data_hash_table(f: &mut JournalFile) -> Result {
    if f.data_hash_table.is_none() {
        let (p, s) = (
            f.header.data_hash_table_offset(),
            f.header.data_hash_table_size(),
        );
        f.data_hash_table = Some(HashTable(journal_file_move_to(
            f,
            ObjectType::DataHashTable,
            true,
            p,
            s,
        )?));
    }
    Ok(())
}

pub fn journal_file_map_field_hash_table(f: &mut JournalFile) -> Result {
    if f.field_hash_table.is_none() {
        let (p, s) = (
            f.header.field_hash_table_offset(),
            f.header.field_hash_table_size(),
        );
        f.field_hash_table = Some(HashTable(journal_file_move_to(
            f,
            ObjectType::FieldHashTable,
            true,
            p,
            s,
        )?));
    }
    Ok(())
}

fn hash_bucket(hash: u64, table_size: u64) -> Result<u64> {
    match table_size / HASH_ITEM_SIZE {
        0 => Err(Errno::EBADMSG),
        m => Ok(hash % m),
    }
}

fn journal_file_link_field(f: &mut JournalFile, o: &Object, hash: u64) -> Result {
    if o.type_() != ObjectType::Field {
        return Err(Errno::EBADMSG);
    }
    let h = hash_bucket(hash, f.header.field_hash_table_size())?;
    let table = f.field_hash_table.clone().ok_or(Errno::EBADMSG)?;

    o.set_field_next_hash_offset(0);
    o.set_field_head_data_offset(0);

    match table.tail_hash_offset(h) {
        0 => table.set_head_hash_offset(h, o.offset),
        p => journal_file_move_to_object(f, ObjectType::Field, p)?
            .set_field_next_hash_offset(o.offset),
    }
    table.set_tail_hash_offset(h, o.offset);

    if f.header.contains(Header::N_FIELDS) {
        f.header.set_n_fields(f.header.n_fields() + 1);
    }
    Ok(())
}

fn journal_file_link_data(f: &mut JournalFile, o: &Object, hash: u64) -> Result {
    if o.type_() != ObjectType::Data {
        return Err(Errno::EBADMSG);
    }
    let h = hash_bucket(hash, f.header.data_hash_table_size())?;
    let table = f.data_hash_table.clone().ok_or(Errno::EBADMSG)?;

    o.set_data_next_hash_offset(0);
    o.set_data_next_field_offset(0);
    o.set_data_entry_offset(0);
    o.set_data_entry_array_offset(0);
    o.set_data_n_entries(0);

    match table.tail_hash_offset(h) {
        0 => table.set_head_hash_offset(h, o.offset),
        p => {
            journal_file_move_to_object(f, ObjectType::Data, p)?.set_data_next_hash_offset(o.offset)
        }
    }
    table.set_tail_hash_offset(h, o.offset);

    if f.header.contains(Header::N_DATA) {
        f.header.set_n_data(f.header.n_data() + 1);
    }
    Ok(())
}

/// The next item of a hash chain after the one at `p`, 0 at the end.
fn get_next_hash_offset(
    f: &JournalFile,
    p: u64,
    next: u64,
    depth: &mut u64,
    of_data: bool,
) -> Result<u64> {
    if next == 0 {
        return Ok(0);
    }
    if next <= p {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "Detected hash item loop in {}, refusing.",
            f.path
        ));
    }

    *depth += 1;

    // Record the depth of this chain if it is larger than all others so far.
    if journal_file_writable(f) {
        if of_data && f.header.contains(Header::DATA_HASH_CHAIN_DEPTH) {
            f.header
                .set_data_hash_chain_depth(f.header.data_hash_chain_depth().max(*depth));
        } else if !of_data && f.header.contains(Header::FIELD_HASH_CHAIN_DEPTH) {
            f.header
                .set_field_hash_chain_depth(f.header.field_hash_chain_depth().max(*depth));
        }
    }
    Ok(next)
}

/// Whether to treat an object that cannot be read as the end of its chain. Only when reading: when
/// writing it is not possible to know how to proceed safely.
fn chain_tail_lost(f: &JournalFile, e: Errno, offset: u64, type_: ObjectType) -> bool {
    if journal_file_writable(f) || !matches!(e, Errno::EBADMSG | Errno::EADDRNOTAVAIL) {
        return false;
    }
    log_debug_errno!(
        e,
        "Failed to read {} at offset {offset} of {}, treating it as the end of the chain",
        type_name(type_),
        f.path
    );
    true
}

pub fn journal_file_find_field_object_with_hash(
    f: &mut JournalFile,
    field: &[u8],
    hash: u64,
) -> Result<Option<Object>> {
    if field.is_empty() {
        return Err(Errno::EINVAL);
    }

    if f.header.field_hash_table_size() == 0 {
        return Ok(None);
    }
    journal_file_map_field_hash_table(f)?;

    let osize = FIELD_OBJECT_SIZE + field.len() as u64;
    let h = hash_bucket(hash, f.header.field_hash_table_size())?;
    let mut depth = 0;
    let mut p = f
        .field_hash_table
        .as_ref()
        .map_or(0, |t| t.head_hash_offset(h));
    while p > 0 {
        let o = match journal_file_move_to_object(f, ObjectType::Field, p) {
            Ok(o) => o,
            Err(e) if chain_tail_lost(f, e, p, ObjectType::Field) => break,
            Err(e) => return Err(e),
        };
        if o.field_hash() == hash && o.size() == osize && o.field_payload() == field {
            return Ok(Some(o));
        }
        p = get_next_hash_offset(f, p, o.field_next_hash_offset(), &mut depth, false)?;
    }
    Ok(None)
}

/// Files with keyed hashes use siphash, old ones the Jenkins hash.
pub fn journal_file_hash_data(f: &JournalFile, data: &[u8]) -> u64 {
    if f.header.keyed_hash() {
        siphash24(data, &f.header.file_id().bytes)
    } else {
        jenkins_hash64(data)
    }
}

pub fn journal_file_find_field_object(f: &mut JournalFile, field: &[u8]) -> Result<Option<Object>> {
    let hash = journal_file_hash_data(f, field);
    journal_file_find_field_object_with_hash(f, field, hash)
}

pub fn journal_file_find_data_object_with_hash(
    f: &mut JournalFile,
    data: &[u8],
    hash: u64,
) -> Result<Option<Object>> {
    if f.header.data_hash_table_size() == 0 {
        return Ok(None);
    }
    journal_file_map_data_hash_table(f)?;

    let h = hash_bucket(hash, f.header.data_hash_table_size())?;
    let mut depth = 0;
    let mut p = f
        .data_hash_table
        .as_ref()
        .map_or(0, |t| t.head_hash_offset(h));
    while p > 0 {
        let o = match journal_file_move_to_object(f, ObjectType::Data, p) {
            Ok(o) => o,
            Err(e) if chain_tail_lost(f, e, p, ObjectType::Data) => break,
            Err(e) => return Err(e),
        };
        if o.data_hash() == hash
            && journal_file_data_payload(f, Some(&o), p, None, 0)?.is_some_and(|d| *d == *data)
        {
            return Ok(Some(o));
        }
        p = get_next_hash_offset(f, p, o.data_next_hash_offset(), &mut depth, true)?;
    }
    Ok(None)
}

pub fn journal_file_find_data_object(f: &mut JournalFile, data: &[u8]) -> Result<Option<Object>> {
    let hash = journal_file_hash_data(f, data);
    journal_file_find_data_object_with_hash(f, data, hash)
}

/// Roughly POSIX's recommendations for environment variables, with some more requirements.
pub fn journal_field_valid(p: &[u8], allow_protected: bool) -> bool {
    !p.is_empty()
        && p.len() <= 64
        && (allow_protected || p[0] != b'_')
        && !p[0].is_ascii_digit()
        && p.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

fn journal_file_append_field(f: &mut JournalFile, field: &[u8]) -> Result<Object> {
    if !journal_field_valid(field, true) {
        return Err(Errno::EBADMSG);
    }

    let hash = journal_file_hash_data(f, field);
    if let Some(o) = journal_file_find_field_object_with_hash(f, field, hash)? {
        return Ok(o);
    }

    let o =
        journal_file_append_object(f, ObjectType::Field, FIELD_OBJECT_SIZE + field.len() as u64)?;
    o.set_field_hash(hash);
    o.map.write(FIELD_OBJECT_SIZE as usize, field);

    journal_file_link_field(f, &o, hash)?;
    journal_file_auth_put_object(f, ObjectType::Field, None, o.offset)?;
    Ok(o)
}

/// `None` if the payload is stored as it is.
fn maybe_compress_payload(f: &JournalFile, src: &[u8]) -> Option<(Vec<u8>, Compression)> {
    let c = journal_file_compression(f);
    if c == Compression::None || (src.len() as u64) < f.compress_threshold_bytes {
        return None;
    }

    let name = c.as_str();
    match compress_blob_journal(c, src, src.len() - 1, -1) {
        Ok(compressed) => {
            log_debug!(
                "Compressed data object {} -> {} using {name}",
                src.len(),
                compressed.len()
            );
            Some((compressed, c))
        }
        Err(e) => {
            log_debug_errno!(e, "Failed to compress data object using {name}, ignoring");
            None
        }
    }
}

fn journal_file_append_data(f: &mut JournalFile, data: &[u8]) -> Result<Object> {
    // An error of its own for data that is submitted for writing: EBADMSG is for bad messages that were
    // read, and EINVAL is too generic.
    if data.is_empty() {
        return Err(Errno::EUCLEAN);
    }

    let hash = journal_file_hash_data(f, data);
    if let Some(o) = journal_file_find_data_object_with_hash(f, data, hash)? {
        return Ok(o);
    }

    let eq = data.iter().position(|c| *c == b'=').ok_or(Errno::EUCLEAN)?;

    let payload_offset = if f.header.compact() {
        DATA_COMPACT_PAYLOAD
    } else {
        DATA_REGULAR_PAYLOAD
    };
    let o = journal_file_append_object(f, ObjectType::Data, payload_offset + data.len() as u64)?;
    o.set_data_hash(hash);

    match maybe_compress_payload(f, data) {
        None => o.map.write(payload_offset as usize, data),
        Some((compressed, c)) => {
            o.map.write(payload_offset as usize, &compressed);
            o.set_size(payload_offset + compressed.len() as u64);
            o.set_flags(o.flags() | compression_to_object_flag(c));
        }
    }

    journal_file_link_data(f, &o, hash)?;

    // The size may have changed.
    let o = journal_file_move_to_object(f, ObjectType::Data, o.offset)?;
    journal_file_auth_put_object(f, ObjectType::Data, Some(&o), o.offset)?;

    let fo = journal_file_append_field(f, &data[..eq])?;
    o.set_data_next_field_offset(fo.field_head_data_offset());
    fo.set_field_head_data_offset(o.offset);

    Ok(o)
}

/// The object, its payload as it is in the file, and how that is compressed.
fn raw_payload(
    f: &mut JournalFile,
    o: Option<&Object>,
    offset: u64,
) -> Result<(Mapped, Compression)> {
    let o = match o {
        Some(o) => o.clone(),
        None => journal_file_move_to_object(f, ObjectType::Data, offset)?,
    };
    let size = o
        .size()
        .checked_sub(o.data_payload_offset())
        .ok_or(Errno::EBADMSG)?;
    let c = compression_from_object(&o).ok_or(Errno::EPROTONOSUPPORT)?;
    if o.size() > o.map.len() as u64 {
        return Err(Errno::EBADMSG);
    }
    Ok((
        o.map.sub(o.data_payload_offset() as usize, size as usize),
        c,
    ))
}

fn payload_has_field(payload: &Mapped, c: Compression, field: &[u8]) -> Result<bool> {
    let payload = payload.bytes(0, payload.len());
    if c == Compression::None {
        return Ok(payload
            .strip_prefix(field)
            .is_some_and(|rest| rest.first() == Some(&b'=')));
    }
    decompress_startswith_journal(c, payload, field, b'=').map_err(|e| {
        log_debug_errno!(
            e,
            "Cannot decompress {} object of length {}",
            c.as_str(),
            payload.len()
        )
    })
}

/// Whether the payload is of `field`, without decompressing all of it.
pub fn journal_file_data_payload_has_field(
    f: &mut JournalFile,
    o: Option<&Object>,
    offset: u64,
    field: &[u8],
) -> Result<bool> {
    let (payload, c) = raw_payload(f, o, offset)?;
    payload_has_field(&payload, c, field)
}

/// The payload, decompressed if necessary. With a `field`, `None` if the payload is not of this field.
/// `data_threshold` has no effect, as upstream.
pub fn journal_file_data_payload(
    f: &mut JournalFile,
    o: Option<&Object>,
    offset: u64,
    field: Option<&[u8]>,
    _data_threshold: usize,
) -> Result<Option<Data>> {
    let (payload, c) = raw_payload(f, o, offset)?;
    if let Some(field) = field
        && !payload_has_field(&payload, c, field)?
    {
        return Ok(None);
    }
    if c == Compression::None {
        return Ok(Some(Data::Mapped(payload)));
    }
    let data = decompress_blob_journal(c, payload.bytes(0, payload.len()), DATA_SIZE_MAX as usize)?;
    Ok(Some(Data::Owned(data)))
}

fn entry_array_item_size(f: &JournalFile) -> u64 {
    if f.header.compact() { 4 } else { 8 }
}

/// What refers to a chain of entry arrays: the header to that of all entries, a data object to that of the
/// entries with this data.
enum ArrayAnchor<'a> {
    Header(Header),
    Data(&'a Object),
}

impl ArrayAnchor<'_> {
    fn first(&self) -> u64 {
        match self {
            Self::Header(h) => h.entry_array_offset(),
            Self::Data(o) => o.data_entry_array_offset(),
        }
    }

    fn set_first(&self, v: u64) {
        match self {
            Self::Header(h) => h.set_entry_array_offset(v),
            Self::Data(o) => o.set_data_entry_array_offset(v),
        }
    }

    /// The last array of the chain, and the number of entries in it, if the file has this.
    fn tail(&self) -> Option<(u32, u32)> {
        match self {
            Self::Header(h) => h
                .contains(Header::TAIL_ENTRY_ARRAY_N_ENTRIES)
                .then(|| (h.tail_entry_array_offset(), h.tail_entry_array_n_entries())),
            Self::Data(o) => o.compact.then(|| {
                (
                    o.data_tail_entry_array_offset(),
                    o.data_tail_entry_array_n_entries(),
                )
            }),
        }
    }

    fn set_tail(&self, offset: u32, n: u32) {
        match self {
            Self::Header(h) => {
                h.set_tail_entry_array_offset(offset);
                h.set_tail_entry_array_n_entries(n);
            }
            Self::Data(o) => {
                o.set_data_tail_entry_array_offset(offset);
                o.set_data_tail_entry_array_n_entries(n);
            }
        }
    }

    /// The number of entries in the chain. For a data object the caller updates it, since that one counts
    /// the entry that is not in the chain, too.
    fn set_n_entries(&self, n: u64) {
        if let Self::Header(h) = self {
            h.set_n_entries(n);
        }
    }
}

/// Appends the entry at `p` to a chain that has `hidx` entries.
fn link_entry_into_array(
    f: &mut JournalFile,
    anchor: &ArrayAnchor<'_>,
    hidx: u64,
    p: u64,
) -> Result {
    let tail = anchor.tail();
    let (mut a, mut i) = match tail {
        Some((offset, n)) => (u64::from(offset), u64::from(n)),
        None => (anchor.first(), hidx),
    };
    let mut n = 0;
    let mut last = None;

    while a > 0 {
        let o = journal_file_move_to_object(f, ObjectType::EntryArray, a)?;
        n = o.entry_array_n_items();
        if i < n {
            o.set_entry_array_item(i, p);
            anchor.set_n_entries(hidx + 1);
            if let Some((offset, n)) = tail {
                anchor.set_tail(offset, n + 1);
            }
            return Ok(());
        }
        i -= n;
        a = o.entry_array_next_entry_array_offset();
        last = Some(o);
    }

    n = if hidx > n {
        hidx.wrapping_add(1).wrapping_mul(2)
    } else {
        n * 2
    };
    n = n.max(4);
    if i >= n {
        // Only if the number of entries is corrupted.
        return Err(Errno::EBADMSG);
    }

    let size = ENTRY_ARRAY_OBJECT_SIZE + n * entry_array_item_size(f);
    let o = journal_file_append_object(f, ObjectType::EntryArray, size)?;
    journal_file_auth_put_object(f, ObjectType::EntryArray, Some(&o), o.offset)?;

    o.set_entry_array_item(i, p);

    match last {
        None => anchor.set_first(o.offset),
        Some(last) => last.set_entry_array_next_entry_array_offset(o.offset),
    }

    if f.header.contains(Header::N_ENTRY_ARRAYS) {
        f.header.set_n_entry_arrays(f.header.n_entry_arrays() + 1);
    }

    anchor.set_n_entries(hidx + 1);
    if tail.is_some() {
        anchor.set_tail(o.offset as u32, 1);
    }
    Ok(())
}

/// Links the entry at `offset` to the data object at `p`. The first one is in the object itself.
fn journal_file_link_entry_item(f: &mut JournalFile, offset: u64, p: u64) -> Result {
    let o = journal_file_move_to_object(f, ObjectType::Data, p)?;

    match o.data_n_entries() {
        u64::MAX => return Err(Errno::EBADMSG),
        0 => o.set_data_entry_offset(offset),
        hidx => link_entry_into_array(f, &ArrayAnchor::Data(&o), hidx - 1, offset)?,
    }
    o.set_data_n_entries(o.data_n_entries() + 1);
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct EntryItem {
    object_offset: u64,
    hash: u64,
}

fn journal_file_link_entry(f: &mut JournalFile, o: &Object, items: &[EntryItem]) -> Result {
    if o.type_() != ObjectType::Entry {
        return Err(Errno::EBADMSG);
    }

    fence(SeqCst);

    let n_entries = f.header.n_entries();
    link_entry_into_array(
        f,
        &ArrayAnchor::Header(f.header.clone()),
        n_entries,
        o.offset,
    )?;

    if f.header.head_entry_realtime() == 0 {
        f.header.set_head_entry_realtime(o.entry_realtime());
    }
    f.header.set_tail_entry_realtime(o.entry_realtime());
    f.header.set_tail_entry_monotonic(o.entry_monotonic());
    if f.header.contains(Header::TAIL_ENTRY_OFFSET) {
        f.header.set_tail_entry_offset(o.offset);
    }

    let mut r = Ok(());
    for item in items {
        // If there is no space for a new entry array, link the others nevertheless: it might still be
        // possible for those that do not need one.
        match journal_file_link_entry_item(f, o.offset, item.object_offset) {
            Err(Errno::E2BIG) => r = Err(Errno::E2BIG),
            k => k?,
        }
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn journal_file_append_entry_internal(
    f: &mut JournalFile,
    ts: &DualTimestamp,
    boot_id: Id128,
    machine_id: Option<Id128>,
    xor_hash: u64,
    items: &[EntryItem],
    seqnum: Option<&mut u64>,
    seqnum_id: Option<&mut Id128>,
) -> Result<Object> {
    if f.strict_order {
        // Optional, so that bisection is fully deterministic. journald asks for it, and rotates if one of
        // these errors comes up; tools that combine files from several sources may not.
        let tail = f.header.tail_entry_realtime();
        if ts.realtime < tail {
            return Err(log_debug_synthetic!(
                Errno::EREMCHG,
                "Realtime timestamp {} smaller than previous realtime timestamp {tail}, refusing entry.",
                ts.realtime
            ));
        }

        let tail = f.header.tail_entry_monotonic();
        if boot_id == f.header.tail_entry_boot_id() && ts.monotonic < tail {
            return Err(log_debug_synthetic!(
                Errno::ENOTNAM,
                "Monotonic timestamp {} smaller than previous monotonic timestamp {tail} while having the same boot ID, refusing entry.",
                ts.monotonic
            ));
        }
    }

    if let Some(id) = seqnum_id {
        if id.is_null() {
            *id = f.header.seqnum_id();
        } else if *id != f.header.seqnum_id() {
            // Entries that were numbered by different counters cannot be in the same file.
            if f.header.n_entries() != 0 {
                return Err(log_debug_synthetic!(
                    Errno::EILSEQ,
                    "Sequence number IDs don't match, refusing entry."
                ));
            }
            f.header.set_seqnum_id(*id);
        }
    }

    if let Some(id) = machine_id
        && f.header.machine_id().is_null()
    {
        f.header.set_machine_id(id);
    }

    let item_size = if f.header.compact() { 4 } else { 16 };
    let o = journal_file_append_object(
        f,
        ObjectType::Entry,
        ENTRY_OBJECT_SIZE + items.len() as u64 * item_size,
    )?;

    o.set_entry_seqnum(journal_file_entry_seqnum(f, seqnum));
    o.set_entry_realtime(ts.realtime);
    o.set_entry_monotonic(ts.monotonic);
    o.set_entry_xor_hash(xor_hash);
    f.header.set_tail_entry_boot_id(boot_id);
    o.set_entry_boot_id(boot_id);

    for (i, item) in items.iter().enumerate() {
        o.set_entry_item(i as u64, item.object_offset, item.hash);
    }

    journal_file_auth_put_object(f, ObjectType::Entry, Some(&o), o.offset)?;
    journal_file_link_entry(f, &o, items)?;
    Ok(o)
}

/// Triggers an inotify event, which writes to a mapping do not.
pub fn journal_file_post_change(f: &JournalFile) {
    fence(SeqCst);

    if let Err(e) = nix::unistd::ftruncate(&*f.fd, f.last_stat.st_size) {
        log_debug_errno!(e, "Failed to truncate file to its own size");
    }
}

/// From now on changes are not posted at once: `post_change_deadline` is set to a point in
/// CLOCK_MONOTONIC, at which the caller has to call [`journal_file_post_change`] and clear it. Not to
/// be called when the event loop is exiting already.
pub fn journal_file_enable_post_change_timer(f: &mut JournalFile, period: Usec) {
    f.post_change_timer_period = Some(period);
}

/// `seqnum` is an external sequence number counter: it and the one of the file are both updated to the
/// maximum of both. `seqnum_id` is the ID of that counter, updated likewise.
pub fn journal_file_append_entry(
    f: &mut JournalFile,
    ts: Option<&DualTimestamp>,
    boot_id: Option<Id128>,
    iovec: &[&[u8]],
    seqnum: Option<&mut u64>,
    seqnum_id: Option<&mut Id128>,
) -> Result<Object> {
    if iovec.is_empty() {
        return Err(Errno::EINVAL);
    }

    let ts = match ts {
        None => DualTimestamp::now(),
        Some(ts) => {
            if !valid_realtime(ts.realtime) {
                return Err(log_debug_synthetic!(
                    Errno::EBADMSG,
                    "Invalid realtime timestamp {}, refusing entry.",
                    ts.realtime
                ));
            }
            if !valid_monotonic(ts.monotonic) {
                return Err(log_debug_synthetic!(
                    Errno::EBADMSG,
                    "Invalid monotonic timestamp {}, refusing entry.",
                    ts.monotonic
                ));
            }
            *ts
        }
    };

    let boot_id = match boot_id {
        None => sd_id128_get_boot()?,
        Some(id) if id.is_null() => {
            return Err(log_debug_synthetic!(
                Errno::EBADMSG,
                "Empty boot ID, refusing entry."
            ));
        }
        Some(id) => id,
    };

    let machine_id = match sd_id128_get_machine() {
        Ok(id) => Some(id),
        Err(e) if errno_is_machine_id_unset(e) => None,
        Err(e) => return Err(e),
    };

    journal_file_auth_append_tag_maybe(f, ts.realtime)?;

    let keyed = f.header.keyed_hash();
    let mut xor_hash = 0;
    let mut items = Vec::with_capacity(iovec.len());
    for data in iovec {
        let o = journal_file_append_data(f, data)?;

        // The XOR hash identifies a record across files, and is part of cursors. So it cannot be made of
        // hashes that are keyed with the ID of the file, and always uses the Jenkins hash.
        xor_hash ^= if keyed {
            jenkins_hash64(data)
        } else {
            o.data_hash()
        };

        items.push(EntryItem {
            object_offset: o.offset,
            hash: o.data_hash(),
        });
    }

    // Order by the position on disk, to improve seek times on rotating media.
    items.sort_unstable_by_key(|i| i.object_offset);
    items.dedup_by_key(|i| i.object_offset);

    let mut r = journal_file_append_entry_internal(
        f, &ts, boot_id, machine_id, xor_hash, &items, seqnum, seqnum_id,
    );

    // After a SIGBUS any other error is likely just an effect of the zeroed page that replaced the file.
    if mmap_cache_fd_got_sigbus(&f.cache_fd) {
        r = Err(Errno::EIO);
    }

    match f.post_change_timer_period {
        None => journal_file_post_change(f),
        Some(period) => {
            if f.post_change_deadline.is_none() {
                f.post_change_deadline = Some(now(libc::CLOCK_MONOTONIC) + period);
            }
        }
    }
    r
}

fn chain_cache_put(
    f: &mut JournalFile,
    first: u64,
    array: u64,
    begin: u64,
    total: u64,
    last_index: u64,
) {
    let item = ChainCacheItem {
        array,
        begin,
        total,
        last_index,
    };

    if let Some(ci) = f.chain_cache.get_mut(&first) {
        *ci = item;
        return;
    }
    // The first array of a chain is not worth caching.
    if array == first {
        return;
    }
    if f.chain_cache.len() >= CHAIN_CACHE_MAX {
        f.chain_cache.shift_remove_index(0);
    }
    f.chain_cache.insert(first, item);
}

/// One step into the given direction, `false` at the end of the array.
fn bump_array_index(i: &mut u64, direction: Direction, n: u64) -> bool {
    match direction {
        Direction::Down if *i + 1 < n => *i += 1,
        Direction::Up if *i > 0 => *i -= 1,
        _ => return false,
    }
    true
}

/// The array after or before the one at `offset`, 0 if there is none.
fn bump_entry_array(
    f: &mut JournalFile,
    o: Option<&Object>,
    offset: u64,
    first: u64,
    direction: Direction,
) -> Result<u64> {
    if direction == Direction::Down {
        return match o {
            Some(o) if o.type_() == ObjectType::EntryArray => {
                Ok(o.entry_array_next_entry_array_offset())
            }
            _ => Err(Errno::EBADMSG),
        };
    }

    // The chain is singly linked, so the previous one has to be searched from the start.
    let (mut p, mut q) = (first, 0);
    while p > 0 && p != offset {
        let o = journal_file_move_to_object(f, ObjectType::EntryArray, p)?;
        q = p;
        p = o.entry_array_next_entry_array_offset();
    }
    // Not found, so the file is likely corrupted.
    if p == 0 {
        return Err(Errno::EBADMSG);
    }
    Ok(q)
}

fn is_bad_object(e: Errno) -> bool {
    matches!(e, Errno::EBADMSG | Errno::EADDRNOTAVAIL)
}

/// The entry at index `i` of the chain that starts at `first`, or the next one into the given direction
/// that is not corrupted.
fn generic_array_get(
    f: &mut JournalFile,
    first: u64,
    mut i: u64,
    direction: Direction,
) -> Result<Option<Object>> {
    let mut a = first;
    let mut t = 0;
    let mut k = 0;
    let mut array = None;
    // Whether to continue with the array after or before the current one
    let mut bump = false;

    if let Some(ci) = f.chain_cache.get(&first)
        && i > ci.total
    {
        a = ci.array;
        i -= ci.total;
        t = ci.total;
    }

    while a > 0 {
        let o = match journal_file_move_to_object(f, ObjectType::EntryArray, a) {
            Ok(o) => o,
            Err(e) if is_bad_object(e) => {
                // Corrupted: downwards this is taken for the end of the chain, upwards for the start of
                // the search in the array before.
                if direction == Direction::Down {
                    return Ok(None);
                }
                bump = true;
                break;
            }
            Err(e) => return Err(e),
        };
        k = o.entry_array_n_items();
        if k == 0 {
            return Ok(None);
        }
        if i < k {
            array = Some(o);
            break;
        }
        i -= k;
        t += k;
        a = o.entry_array_next_entry_array_offset();
        array = Some(o);
    }

    while a > 0 {
        if bump {
            a = bump_entry_array(f, array.as_ref(), a, first, direction)?;
            if a == 0 {
                return Ok(None);
            }
            let o = journal_file_move_to_object(f, ObjectType::EntryArray, a)?;
            k = o.entry_array_n_items();
            array = Some(o);
            if k == 0 {
                break;
            }
            if direction == Direction::Down {
                i = 0;
            } else {
                // The total does not include the array we moved to.
                t = t.checked_sub(k).ok_or(Errno::EBADMSG)?;
                i = k - 1;
            }
        }

        let Some(o) = array.clone() else {
            return Ok(None);
        };
        loop {
            let p = o.entry_array_item(i);
            match journal_file_move_to_object(f, ObjectType::Entry, p) {
                Ok(entry) => {
                    chain_cache_put(f, first, a, o.entry_array_item(0), t, i);
                    return Ok(Some(entry));
                }
                // Most likely it did not get synced to disk properly, so see whether the next one works.
                Err(e) if is_bad_object(e) => {
                    log_debug!("Entry item {i} is bad, skipping over it.")
                }
                Err(e) => return Err(e),
            }
            if !bump_array_index(&mut i, direction, k) {
                break;
            }
        }

        if direction == Direction::Down {
            t += k;
        }
        bump = true;
    }

    Ok(None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Test {
    /// The object passes the test.
    Found,
    /// The object is before the one that is looked for.
    Left,
    /// The object is after the one that is looked for.
    Right,
    /// There is no matching object in this array and the ones before.
    GotoNext,
    /// There is no matching object in this array and the ones after.
    GotoPrevious,
}

impl Test {
    fn compare(value: u64, needle: u64) -> Self {
        match value.cmp(&needle) {
            std::cmp::Ordering::Equal => Self::Found,
            std::cmp::Ordering::Less => Self::Left,
            std::cmp::Ordering::Greater => Self::Right,
        }
    }
}

type TestObject = fn(&mut JournalFile, u64, u64) -> Result<Test>;

/// What is left of an array to search: at most `m` items, between two indices, both included.
struct Range {
    m: u64,
    left: u64,
    right: u64,
}

fn generic_array_bisect_step(
    f: &mut JournalFile,
    array: &Object,
    i: u64,
    needle: u64,
    test_object: TestObject,
    direction: Direction,
    range: &mut Range,
) -> Result<Test> {
    if !(range.left <= i && i <= range.right && range.right < range.m) {
        return Err(Errno::EBADMSG);
    }

    let r = match array.entry_array_item(i) {
        0 => Err(Errno::EBADMSG),
        p => test_object(f, p, needle),
    };
    let r = match r {
        Ok(r) => r,
        Err(e) if is_bad_object(e) => {
            log_debug_errno_field!(
                e,
                "Encountered invalid entry while bisecting, cutting algorithm short."
            );

            if i == range.left {
                // Either the first entry of the array is corrupted, so the array before is the one to go
                // to, or we go downwards and the object at i-1 was tested before with the result Left, so
                // there is no match in the whole chain.
                debug_assert!(
                    i == 0 || (range.right - range.left <= 1 && direction == Direction::Down),
                    "item {i} of {} to {}",
                    range.left,
                    range.right
                );
                return Ok(Test::GotoPrevious);
            }

            range.m = i;
            range.right = i - 1;
            return Ok(Test::Right);
        }
        Err(e) => return Err(e),
    };

    // More than one entry may match. Downwards the first one of these is looked for, upwards the last one.
    let r = match (r, direction) {
        (Test::Found, Direction::Down) => Test::Right,
        (Test::Found, Direction::Up) => Test::Left,
        (r, _) => r,
    };

    if r == Test::Right {
        if direction == Direction::Down {
            range.right = i;
        } else {
            if i == 0 {
                return Ok(Test::GotoPrevious);
            }
            range.right = i - 1;
        }
    } else if direction == Direction::Down {
        if i == range.m - 1 {
            return Ok(Test::GotoNext);
        }
        range.left = i + 1;
    } else {
        range.left = i;
    }
    Ok(r)
}

/// Finds the object that is closest to `needle` in the chain of entry arrays that starts at `first` and has
/// `n` items. If several objects match, it is the first one of them downwards and the last one upwards. If
/// none does, it is the one after the needle, or before it, respectively.
/// Returns its offset, and its index in the chain.
#[expect(
    clippy::too_many_lines,
    reason = "as long as the function of upstream that it mirrors"
)]
fn generic_array_bisect(
    f: &mut JournalFile,
    first: u64,
    mut n: u64,
    needle: u64,
    test_object: TestObject,
    direction: Direction,
) -> Result<Option<(u64, u64)>> {
    if n == 0 {
        return Ok(None);
    }

    let mut a = first;
    let mut t = 0;
    let mut last_index = u64::MAX;

    if let Some(ci) = f.chain_cache.get(&first).copied()
        && n > ci.total
        && ci.begin != 0
    {
        // The chain was searched before: maybe we can skip ahead to where that ended. There is no way back
        // in a chain, so test that first.
        match test_object(f, ci.begin, needle) {
            Err(e) if is_bad_object(e) => {
                log_debug_errno!(e, "Cached entry is corrupted, ignoring");
            }
            Err(e) => return Err(e),
            Ok(Test::Left) => {
                a = ci.array;
                n -= ci.total;
                t = ci.total;
                last_index = ci.last_index;
            }
            Ok(_) => {}
        }
    }

    // The array and the index in it, `None` if it is the last entry of the array before `a`.
    let mut found = None;

    'chain: loop {
        if a == 0 {
            return Ok(None);
        }

        let array = match journal_file_move_to_object(f, ObjectType::EntryArray, a) {
            Ok(array) => array,
            Err(e) if chain_tail_lost(f, e, a, ObjectType::EntryArray) => break 'chain,
            Err(e) => return Err(e),
        };

        let k = array.entry_array_n_items();
        let m_original = k.min(n);
        if m_original == 0 {
            return Ok(None);
        }
        let mut range = Range {
            m: m_original,
            left: 0,
            right: m_original - 1,
        };

        // Upwards, the last entry of the array before may pass the test and the first one of this array not.
        // Then the former is the result, so the latter has to be tested.
        if direction == Direction::Up
            && range.left < range.right
            && generic_array_bisect_step(f, &array, 0, needle, test_object, direction, &mut range)?
                == Test::GotoPrevious
        {
            break 'chain;
        }

        // The last entry tells whether to go to the next array.
        let right = range.right;
        let r = generic_array_bisect_step(
            f,
            &array,
            right,
            needle,
            test_object,
            direction,
            &mut range,
        )?;
        if r == Test::GotoPrevious {
            break 'chain;
        }

        if r == Test::Right {
            // The neighbors of the index that was looked at last may limit the range early.
            if last_index > 0 && range.left < last_index - 1 && last_index - 1 < range.right {
                let r = generic_array_bisect_step(
                    f,
                    &array,
                    last_index - 1,
                    needle,
                    test_object,
                    direction,
                    &mut range,
                )?;
                if r == Test::GotoPrevious {
                    break 'chain;
                }
            }
            if last_index < u64::MAX && range.left < last_index + 1 && last_index + 1 < range.right
            {
                let r = generic_array_bisect_step(
                    f,
                    &array,
                    last_index + 1,
                    needle,
                    test_object,
                    direction,
                    &mut range,
                )?;
                if r == Test::GotoPrevious {
                    break 'chain;
                }
            }

            loop {
                if range.left == range.right {
                    // If a corrupted entry cut the array short, the entry at `left` was not tested yet
                    // when going downwards. Upwards it always was.
                    if range.m != m_original && direction == Direction::Down {
                        let left = range.left;
                        let r = generic_array_bisect_step(
                            f,
                            &array,
                            left,
                            needle,
                            test_object,
                            direction,
                            &mut range,
                        )?;
                        if matches!(r, Test::GotoPrevious | Test::GotoNext) {
                            return Ok(None);
                        }
                    }
                    found = Some((array, range.left));
                    break 'chain;
                }

                let i = (range.left + range.right + u64::from(direction == Direction::Up)) / 2;
                match generic_array_bisect_step(
                    f,
                    &array,
                    i,
                    needle,
                    test_object,
                    direction,
                    &mut range,
                )? {
                    Test::GotoPrevious => break 'chain,
                    // A corrupted entry cut the array short.
                    Test::GotoNext => return Ok(None),
                    _ => {}
                }
            }
        }

        // Not in this array, or its last entry is the result.
        if k >= n {
            if direction == Direction::Up {
                found = Some((array, n - 1));
                break 'chain;
            }
            return Ok(None);
        }

        n -= k;
        t += k;
        last_index = u64::MAX;
        a = array.entry_array_next_entry_array_offset();
    }

    let (array, i) = match found {
        Some(found) => found,
        None => {
            // There is no array before the first one, and downwards there is no match in the one before.
            if t == 0 || direction == Direction::Down {
                return Ok(None);
            }
            a = bump_entry_array(f, None, a, first, Direction::Up)?;
            if a == 0 {
                return Ok(None);
            }
            let array = journal_file_move_to_object(f, ObjectType::EntryArray, a)?;
            let p = array.entry_array_n_items();
            if p == 0 || t < p {
                return Err(Errno::EBADMSG);
            }
            t -= p;
            (array, p - 1)
        }
    };

    let begin = array.entry_array_item(0);
    if begin == 0 {
        return Err(Errno::EBADMSG);
    }
    chain_cache_put(f, first, a, begin, t, i);

    match array.entry_array_item(i) {
        0 => Err(Errno::EBADMSG),
        p => Ok(Some((p, t + i))),
    }
}

/// As above, for the entries of the data object `d`, the first of which is not in the chain.
/// Returns the offset of an entry.
fn generic_array_bisect_for_data(
    f: &mut JournalFile,
    d: &Object,
    needle: u64,
    test_object: TestObject,
    direction: Direction,
) -> Result<Option<u64>> {
    if d.type_() != ObjectType::Data {
        return Err(Errno::EBADMSG);
    }
    let n = d.data_n_entries();
    if n == 0 {
        return Ok(None);
    }
    let extra = d.data_entry_offset();
    let first = d.data_entry_array_offset();

    let r = test_object(f, extra, needle)?;
    match direction {
        // The first entry matches, or is the first one after the needle.
        Direction::Down if matches!(r, Test::Found | Test::Right) => return Ok(Some(extra)),
        Direction::Down => {}
        // All entries are after the needle.
        Direction::Up if r == Test::Right => return Ok(None),
        // The first entry may match, but others in the chain may, too.
        Direction::Up => {}
    }

    match generic_array_bisect(f, first, n - 1, needle, test_object, direction)? {
        Some((p, _)) => Ok(Some(p)),
        None if direction == Direction::Down => Ok(None),
        None => Ok(Some(extra)),
    }
}

fn bisect_all(
    f: &mut JournalFile,
    needle: u64,
    test_object: TestObject,
    direction: Direction,
) -> Result<Option<u64>> {
    let (first, n) = (f.header.entry_array_offset(), f.header.n_entries());
    Ok(generic_array_bisect(f, first, n, needle, test_object, direction)?.map(|(p, _)| p))
}

fn test_object_offset(_f: &mut JournalFile, p: u64, needle: u64) -> Result<Test> {
    if p == 0 {
        return Err(Errno::EBADMSG);
    }
    Ok(Test::compare(p, needle))
}

// All journal_file_move_to_entry_by_*() return the offset of the entry and do not load it, like upstream if it is not
// asked for the object. The entry may be broken, which is no error for a caller that does not need it.

pub fn journal_file_move_to_entry_by_offset(
    f: &mut JournalFile,
    p: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    bisect_all(f, p, test_object_offset, direction)
}

fn test_object_seqnum(f: &mut JournalFile, p: u64, needle: u64) -> Result<Test> {
    Ok(Test::compare(
        journal_file_move_to_object(f, ObjectType::Entry, p)?.entry_seqnum(),
        needle,
    ))
}

pub fn journal_file_move_to_entry_by_seqnum(
    f: &mut JournalFile,
    seqnum: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    bisect_all(f, seqnum, test_object_seqnum, direction)
}

fn test_object_realtime(f: &mut JournalFile, p: u64, needle: u64) -> Result<Test> {
    Ok(Test::compare(
        journal_file_move_to_object(f, ObjectType::Entry, p)?.entry_realtime(),
        needle,
    ))
}

pub fn journal_file_move_to_entry_by_realtime(
    f: &mut JournalFile,
    realtime: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    bisect_all(f, realtime, test_object_realtime, direction)
}

fn test_object_monotonic(f: &mut JournalFile, p: u64, needle: u64) -> Result<Test> {
    Ok(Test::compare(
        journal_file_move_to_object(f, ObjectType::Entry, p)?.entry_monotonic(),
        needle,
    ))
}

fn find_data_object_by_boot_id(f: &mut JournalFile, boot_id: Id128) -> Result<Option<Object>> {
    journal_file_find_data_object(f, format!("_BOOT_ID={boot_id}").as_bytes())
}

pub fn journal_file_move_to_entry_by_monotonic(
    f: &mut JournalFile,
    boot_id: Id128,
    monotonic: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    let Some(o) = find_data_object_by_boot_id(f, boot_id)? else {
        return Ok(None);
    };
    generic_array_bisect_for_data(f, &o, monotonic, test_object_monotonic, direction)
}

pub fn journal_file_reset_location(f: &mut JournalFile) {
    f.location_type = LocationType::Head;
    f.current_offset = 0;
    f.current_seqnum = 0;
    f.current_realtime = 0;
    f.current_monotonic = 0;
    f.current_boot_id = Id128::NULL;
    f.current_xor_hash = 0;

    // Otherwise next_beyond_location() may think that it hit the end already, see upstream's #29216.
    f.last_direction = None;
}

pub fn journal_file_save_location(f: &mut JournalFile, o: &Object, offset: u64) {
    f.location_type = LocationType::Seek;
    f.current_offset = offset;
    f.current_seqnum = o.entry_seqnum();
    f.current_realtime = o.entry_realtime();
    f.current_monotonic = o.entry_monotonic();
    f.current_boot_id = o.entry_boot_id();
    f.current_xor_hash = o.entry_xor_hash();
}

fn check_properly_ordered(new_offset: u64, old_offset: u64, direction: Direction) -> bool {
    old_offset != 0
        && new_offset != 0
        && match direction {
            Direction::Down => new_offset > old_offset,
            Direction::Up => new_offset < old_offset,
        }
}

/// The entry after or before offset `p`; if that is 0, the first or last one.
pub fn journal_file_next_entry(
    f: &mut JournalFile,
    p: u64,
    direction: Direction,
) -> Result<Option<Object>> {
    let n = f.header.n_entries();
    if n == 0 {
        return Ok(None);
    }
    let first = f.header.entry_array_offset();

    if p == 0 {
        return generic_array_get(
            f,
            first,
            if direction == Direction::Down {
                0
            } else {
                n - 1
            },
            direction,
        );
    }

    // The nearest entry is not read here, since it may not be the one we want, and it may be broken.
    let Some((q, mut i)) = generic_array_bisect(
        f,
        first,
        f.header.n_entries(),
        p,
        test_object_offset,
        direction,
    )?
    else {
        return Ok(None);
    };
    if p == q && !bump_array_index(&mut i, direction, n) {
        return Ok(None);
    }

    let Some(o) = generic_array_get(f, first, i, direction)? else {
        return Ok(None);
    };
    if !check_properly_ordered(o.offset, p, direction) {
        return Err(log_debug_synthetic!(
            Errno::EBADMSG,
            "{}: entry array not properly ordered at entry index {i}",
            f.path
        ));
    }
    Ok(Some(o))
}

/// The first or last entry with the data `d`.
pub fn journal_file_move_to_entry_for_data(
    f: &mut JournalFile,
    d: &Object,
    direction: Direction,
) -> Result<Option<Object>> {
    if d.type_() != ObjectType::Data {
        return Err(Errno::EBADMSG);
    }
    let n = d.data_n_entries();
    if n == 0 {
        return Ok(None);
    }
    // The entry that is in the data object itself is not in the chain.
    let n = n - 1;
    let extra = d.data_entry_offset();
    let mut r = Ok(None);

    if direction == Direction::Down && extra > 0 {
        match journal_file_move_to_object(f, ObjectType::Entry, extra) {
            Err(e) if is_bad_object(e) => r = Err(e),
            o => return o.map(Some),
        }
    }

    if n > 0 {
        let i = if direction == Direction::Down {
            0
        } else {
            n - 1
        };
        r = generic_array_get(f, d.data_entry_array_offset(), i, direction);
        match &r {
            Ok(None) => {}
            Err(e) if is_bad_object(*e) => {}
            _ => return r,
        }
    }

    if direction == Direction::Up && extra > 0 {
        r = journal_file_move_to_object(f, ObjectType::Entry, extra).map(Some);
    }
    r
}

pub fn journal_file_move_to_entry_by_offset_for_data(
    f: &mut JournalFile,
    d: &Object,
    p: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    generic_array_bisect_for_data(f, d, p, test_object_offset, direction)
}

pub fn journal_file_move_to_entry_by_monotonic_for_data(
    f: &mut JournalFile,
    d: &Object,
    boot_id: Id128,
    monotonic: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    if d.type_() != ObjectType::Data {
        return Err(Errno::EBADMSG);
    }

    let Some(o) = find_data_object_by_boot_id(f, boot_id)? else {
        return Ok(None);
    };
    let Some(mut z) =
        generic_array_bisect_for_data(f, &o, monotonic, test_object_monotonic, direction)?
    else {
        return Ok(None);
    };

    // Continue until an entry has both the data and the boot ID, stepping through either in turn.
    loop {
        let Some(p) = journal_file_move_to_entry_by_offset_for_data(f, d, z, direction)? else {
            return Ok(None);
        };
        if p == z {
            return Ok(Some(p));
        }

        let Some(q) = journal_file_move_to_entry_by_offset_for_data(f, &o, p, direction)? else {
            return Ok(None);
        };
        if p == q {
            return Ok(Some(p));
        }
        z = q;
    }
}

pub fn journal_file_move_to_entry_by_seqnum_for_data(
    f: &mut JournalFile,
    d: &Object,
    seqnum: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    generic_array_bisect_for_data(f, d, seqnum, test_object_seqnum, direction)
}

pub fn journal_file_move_to_entry_by_realtime_for_data(
    f: &mut JournalFile,
    d: &Object,
    realtime: u64,
    direction: Direction,
) -> Result<Option<u64>> {
    generic_array_bisect_for_data(f, d, realtime, test_object_realtime, direction)
}

pub fn journal_file_dump(f: &mut JournalFile) {
    journal_file_print_header(f);

    let mut p = f.header.header_size();
    while p != 0 {
        let Ok(o) = journal_file_move_to_object(f, ObjectType::Unused, p) else {
            log_error!("File corrupt");
            return;
        };

        let s = type_name(o.type_());
        match o.type_() {
            ObjectType::Entry => log_info!(
                "Type: {s} seqnum={} monotonic={} realtime={}\n",
                o.entry_seqnum(),
                o.entry_monotonic(),
                o.entry_realtime()
            ),
            ObjectType::Tag => log_info!(
                "Type: {s} seqnum={} epoch={}\n",
                o.tag_seqnum(),
                o.tag_epoch()
            ),
            _ => log_info!("Type: {s} \n"),
        }

        if let Some(c) = compression_from_object(&o)
            && c != Compression::None
        {
            log_info!("Flags: {c}\n");
        }

        p = if p == f.header.tail_object_offset() {
            0
        } else {
            p.wrapping_add(align64(o.size()))
        };
    }
}

fn percent(n: u64, all: u64) -> String {
    // What printf() makes of 0/0
    if (n, all) == (0, 0) {
        "-nan".into()
    } else {
        format!("{:.1}", percentage(n, all))
    }
}

pub fn journal_file_print_header(f: &mut JournalFile) {
    let rotate = journal_file_rotate_suggested(f, 0, LOG_DEBUG);
    let h = &f.header;
    let flag = |set: bool, name: &'static str| if set { name } else { "" };
    let timestamp = |t: Usec| format_timestamp(t).unwrap_or_else(|| " --- ".to_string());

    let path = [b"File path: ", &*path_to_bytes(&f.path), b"\n"].concat();
    let _ = sd_basic::stdio::stdout().write_all(&path);
    println!("File ID: {}", h.file_id());
    println!("Machine ID: {}", h.machine_id());
    println!("Boot ID: {}", h.tail_entry_boot_id());
    println!("Sequential number ID: {}", h.seqnum_id());
    let state = match h.state() {
        STATE_OFFLINE => "OFFLINE",
        STATE_ONLINE => "ONLINE",
        STATE_ARCHIVED => "ARCHIVED",
        _ => "UNKNOWN",
    };
    println!("State: {state}");
    println!(
        "Compatible flags:{}{}{}{}",
        flag(h.sealed(), " SEALED"),
        flag(h.sealed_continuous(), " SEALED_CONTINUOUS"),
        flag(h.has_tail_entry_boot_id(), " TAIL_ENTRY_BOOT_ID"),
        flag(h.compatible_flags() & !HEADER_COMPATIBLE_ANY != 0, " ???")
    );
    println!(
        "Incompatible flags:{}{}{}{}{}{}",
        flag(h.compressed_xz(), " COMPRESSED-XZ"),
        flag(h.compressed_lz4(), " COMPRESSED-LZ4"),
        flag(h.compressed_zstd(), " COMPRESSED-ZSTD"),
        flag(h.keyed_hash(), " KEYED-HASH"),
        flag(h.compact(), " COMPACT"),
        flag(
            h.incompatible_flags() & !HEADER_INCOMPATIBLE_ANY != 0,
            " ???"
        )
    );
    let data_items = h.data_hash_table_size() / HASH_ITEM_SIZE;
    let field_items = h.field_hash_table_size() / HASH_ITEM_SIZE;
    println!("Header size: {}", h.header_size());
    println!("Arena size: {}", h.arena_size());
    println!("Data hash table size: {data_items}");
    println!("Field hash table size: {field_items}");
    println!("Rotate suggested: {}", yes_no(rotate));
    println!("Head sequential number: {0} ({0:x})", h.head_entry_seqnum());
    println!("Tail sequential number: {0} ({0:x})", h.tail_entry_seqnum());
    println!(
        "Head realtime timestamp: {} ({:x})",
        timestamp(h.head_entry_realtime()),
        h.head_entry_realtime()
    );
    println!(
        "Tail realtime timestamp: {} ({:x})",
        timestamp(h.tail_entry_realtime()),
        h.tail_entry_realtime()
    );
    println!(
        "Tail monotonic timestamp: {} ({:x})",
        format_timespan(h.tail_entry_monotonic(), USEC_PER_MSEC),
        h.tail_entry_monotonic()
    );
    println!("Objects: {}", h.n_objects());
    println!("Entry objects: {}", h.n_entries());

    if h.contains(Header::N_DATA) {
        println!("Data objects: {}", h.n_data());
        println!("Data hash table fill: {}%", percent(h.n_data(), data_items));
    }
    if h.contains(Header::N_FIELDS) {
        println!("Field objects: {}", h.n_fields());
        println!(
            "Field hash table fill: {}%",
            percent(h.n_fields(), field_items)
        );
    }
    if h.contains(Header::N_TAGS) {
        println!("Tag objects: {}", h.n_tags());
    }
    if h.contains(Header::N_ENTRY_ARRAYS) {
        println!("Entry array objects: {}", h.n_entry_arrays());
    }
    if h.contains(Header::FIELD_HASH_CHAIN_DEPTH) {
        println!("Deepest field hash chain: {}", h.field_hash_chain_depth());
    }
    if h.contains(Header::DATA_HASH_CHAIN_DEPTH) {
        println!("Deepest data hash chain: {}", h.data_hash_chain_depth());
    }
    if let Ok(st) = fstat(&*f.fd) {
        println!("Disk usage: {}", format_bytes(st.st_blocks as u64 * 512));
    }
}

/// With the copy-on-write logic of btrfs our write pattern is slow.
fn journal_file_warn_btrfs(fd: BorrowedFd<'_>, path: &str) {
    match fd_is_fs_type(fd, BTRFS_SUPER_MAGIC) {
        Err(e) => {
            log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to determine if journal is on btrfs");
            return;
        }
        Ok(false) => return,
        Ok(true) => {}
    }

    match read_attr_fd(fd) {
        Err(e) => {
            log_ratelimit_full_errno!(LOG_WARNING, e, "Failed to read file attributes");
        }
        Ok(attrs) if attrs & FS_NOCOW_FL != 0 => {
            log_debug!("Detected btrfs file system with copy-on-write disabled, all is good.");
        }
        Ok(_) => log_ratelimit_full!(
            LOG_NOTICE,
            "Creating journal file {path} on a btrfs file system, and copy-on-write is enabled. This is likely to slow down journal access substantially, please consider turning off the copy-on-write file attribute on the journal directory, using chattr +C."
        ),
    }
}

/// Fills in the automatic values.
fn journal_default_metrics(m: &mut JournalMetrics, fd: BorrowedFd<'_>, compact: bool) {
    let fs_size = match fstatvfs(fd) {
        Ok(ss) => ss.f_frsize.saturating_mul(ss.f_blocks),
        Err(e) => {
            log_debug_errno!(e, "Failed to determine disk size");
            0
        }
    };

    if m.max_use == u64::MAX {
        // 10% of the file system
        m.max_use = if fs_size > 0 {
            page_align(fs_size / 10).clamp(MAX_USE_LOWER, MAX_USE_UPPER)
        } else {
            MAX_USE_LOWER
        };
    } else {
        m.max_use = page_align(m.max_use);
        if m.max_use != 0 {
            m.max_use = m.max_use.max(JOURNAL_FILE_SIZE_MIN * 2);
        }
    }

    if m.min_use == u64::MAX {
        // 2% of the file system
        m.min_use = if fs_size > 0 {
            page_align(fs_size / 50).clamp(MIN_USE_LOW, MIN_USE_HIGH)
        } else {
            MIN_USE_LOW
        };
    }
    m.min_use = m.min_use.min(m.max_use);

    m.max_size = if m.max_size == u64::MAX {
        page_align(m.max_use / 8).min(MAX_SIZE_UPPER)
    } else {
        page_align(m.max_size)
    };
    if compact {
        m.max_size = m.max_size.min(JOURNAL_COMPACT_SIZE_MAX);
    }
    if m.max_size != 0 {
        m.max_size = m.max_size.max(JOURNAL_FILE_SIZE_MIN);
        if m.max_use != 0 {
            m.max_use = m.max_use.max(m.max_size.saturating_mul(2));
        }
    }

    m.min_size = if m.min_size == u64::MAX {
        JOURNAL_FILE_SIZE_MIN
    } else {
        page_align(m.min_size).clamp(
            JOURNAL_FILE_SIZE_MIN,
            if m.max_size == 0 {
                u64::MAX
            } else {
                m.max_size
            },
        )
    };

    if m.keep_free == u64::MAX {
        // 5% of the file system
        m.keep_free = if fs_size > 0 {
            page_align(fs_size / 20).min(KEEP_FREE_UPPER)
        } else {
            DEFAULT_KEEP_FREE
        };
    }

    if m.n_max_files == u64::MAX {
        m.n_max_files = DEFAULT_N_MAX_FILES;
    }

    log_debug!(
        "Fixed min_use={} max_use={} max_size={} min_size={} keep_free={} n_max_files={}",
        format_bytes(m.min_use),
        format_bytes(m.max_use),
        format_bytes(m.max_size),
        format_bytes(m.min_size),
        format_bytes(m.keep_free),
        m.n_max_files
    );
}

/// Opens `fd` if there is one (which the result then owns), `fname` else. The automatic values in `metrics`
/// are filled in, and the file uses the result.
#[allow(clippy::too_many_arguments)]
pub fn journal_file_open(
    fd: Option<OwnedFd>,
    fname: Option<&str>,
    open_flags: i32,
    file_flags: JournalFileFlags,
    mode: u32,
    compress_threshold_bytes: u64,
    metrics: Option<&mut JournalMetrics>,
    mmap_cache: &MMapCache,
    template: Option<&JournalFile>,
) -> Result<JournalFile> {
    journal_file_open_shared(
        fd.map(Arc::new),
        fname,
        open_flags,
        file_flags,
        mode,
        compress_threshold_bytes,
        metrics,
        mmap_cache,
        template,
    )
}

/// Likewise, for a caller that keeps `fd` if this fails.
#[allow(clippy::too_many_arguments)]
pub(crate) fn journal_file_open_shared(
    fd: Option<Arc<OwnedFd>>,
    fname: Option<&str>,
    open_flags: i32,
    file_flags: JournalFileFlags,
    mode: u32,
    compress_threshold_bytes: u64,
    metrics: Option<&mut JournalMetrics>,
    mmap_cache: &MMapCache,
    template: Option<&JournalFile>,
) -> Result<JournalFile> {
    let accmode = open_flags & libc::O_ACCMODE;
    if !matches!(accmode, libc::O_RDONLY | libc::O_RDWR)
        || (accmode == libc::O_RDONLY && open_flags & libc::O_CREAT != 0)
        || (open_flags & libc::O_CREAT != 0 && fname.is_some_and(|n| !n.ends_with(".journal")))
    {
        return Err(Errno::EINVAL);
    }

    let writable = accmode != libc::O_RDONLY;
    let mut unlink_on_failure = None;
    let r = (|| {
        let (fd, path, newly_created, st) = match (fd, fname) {
            (None, None) => return Err(Errno::EINVAL),
            (None, Some(fname)) => {
                // O_NONBLOCK, so that a device node or FIFO fails quickly. It has no effect for regular files.
                let flags =
                    OFlag::from_bits_retain(open_flags | libc::O_CLOEXEC | libc::O_NONBLOCK);
                let (fd, newly_created) = openat_report_new(AT_FDCWD, fname, flags, mode)?;
                if newly_created {
                    unlink_on_failure = Some(fname);
                }
                fd_nonblock(fd.as_fd(), false)?;
                let path = fd_get_path(fd.as_fd())?;
                let st = if newly_created {
                    None
                } else {
                    Some(checked_fstat(&fd)?)
                };
                (Arc::new(fd), path, newly_created, st)
            }
            (Some(fd), fname) => {
                // Without a path, something explanatory and vaguely useful
                let path = fname.map_or_else(|| format_proc_fd_path(fd.as_fd()), str::to_string);
                let st = checked_fstat(&fd)?;
                // There is no telling whether a file that was passed in is new.
                let newly_created = st.st_size == 0 && writable;
                (fd, path, newly_created, Some(st))
            }
        };
        let cache_fd = mmap_cache_add_fd(
            mmap_cache,
            fd.as_fd(),
            mmap_prot_from_open_flags(open_flags),
        );

        let mut auth_context = None;
        if newly_created {
            journal_file_warn_btrfs(fd.as_fd(), &path);

            // So that vacuuming knows the age of the file, even if it ends up corrupted one day. Without
            // extended attributes there are still mtime, atime and ctime.
            let _ = fd_setcrtime(fd.as_fd(), 0);

            // Without the FSPRG state there is no sealing.
            if file_flags.contains(JournalFileFlags::SEAL) {
                auth_context = journal_file_auth_load().ok();
            }
            journal_file_init_header(fd.as_fd(), file_flags, auth_context.is_some(), template)?;
        }
        let last_stat = match st {
            Some(st) if !newly_created => st,
            _ => checked_fstat(&fd)?,
        };
        if (last_stat.st_size as u64) < HEADER_SIZE_MIN {
            return Err(Errno::ENODATA);
        }

        let header = match mmap_cache_fd_get(
            &cache_fd,
            MMapCacheCategory::Header,
            true,
            0,
            page_size(),
            Some(last_stat.st_size as u64),
        ) {
            Ok(map) => Header(map),
            // Some file systems (jffs2, p9fs) do not support mmap() properly. Make that recognizable.
            Err(Errno::EINVAL) => return Err(Errno::EAFNOSUPPORT),
            Err(e) => return Err(e),
        };

        let mut f = JournalFile {
            cache_fd,
            fd,
            mode,
            open_flags,
            strict_order: file_flags.contains(JournalFileFlags::STRICT_ORDER),
            last_direction: None,
            location_type: LocationType::Head,
            last_n_entries: 0,
            path,
            last_stat,
            last_stat_usec: now(libc::CLOCK_MONOTONIC),
            header,
            data_hash_table: None,
            field_hash_table: None,
            current_offset: 0,
            current_seqnum: 0,
            current_realtime: 0,
            current_monotonic: 0,
            current_boot_id: Id128::NULL,
            current_xor_hash: 0,
            metrics: JournalMetrics {
                max_size: 0,
                min_size: 0,
                max_use: 0,
                min_use: 0,
                keep_free: 0,
                n_max_files: 0,
            },
            post_change_timer_period: None,
            post_change_deadline: None,
            chain_cache: IndexMap::new(),
            offline: Arc::default(),
            offline_thread: None,
            last_seen_generation: 0,
            compress_threshold_bytes: match compress_threshold_bytes {
                u64::MAX => DEFAULT_COMPRESS_THRESHOLD,
                n => n.max(MIN_COMPRESS_THRESHOLD),
            },
            auth_context,
            newest_boot_id: Id128::NULL,
            newest_machine_id: Id128::NULL,
            newest_monotonic_usec: 0,
            newest_realtime_usec: 0,
            newest_entry_offset: 0,
            newest_state: 0,
        };

        let r = journal_file_open_finish(&mut f, newly_created, metrics, template);
        if mmap_cache_fd_got_sigbus(&f.cache_fd) {
            return Err(Errno::EIO);
        }
        r?;
        Ok(f)
    })();

    match &r {
        Ok(f) => log_effective_settings(f),
        Err(_) => {
            if let Some(fname) = unlink_on_failure {
                let _ = nix::unistd::unlink(fname);
            }
        }
    }
    r
}

fn journal_file_open_finish(
    f: &mut JournalFile,
    newly_created: bool,
    metrics: Option<&mut JournalMetrics>,
    template: Option<&JournalFile>,
) -> Result {
    let writable = journal_file_writable(f);

    if !newly_created {
        journal_file_verify_header(f)?;

        if writable && f.header.sealed() {
            f.auth_context = Some(journal_file_auth_load()?);
        }
    }

    if writable {
        if let Some(metrics) = metrics {
            journal_default_metrics(metrics, f.fd.as_fd(), f.header.compact());
            f.metrics = *metrics;
        } else if let Some(template) = template {
            f.metrics = template.metrics;
        }
        journal_file_refresh_header(f)?;
    }

    if newly_created {
        journal_file_setup_field_hash_table(f)?;
        journal_file_setup_data_hash_table(f)?;
        journal_file_auth_append_tag_first(f)?;
    }

    if let Some(period) = template.and_then(|t| t.post_change_timer_period) {
        journal_file_enable_post_change_timer(f, period);
    }
    Ok(())
}

fn log_effective_settings(f: &JournalFile) {
    static LAST: Mutex<Option<(bool, bool, Compression, u64)>> = Mutex::new(None);

    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let settings = (
        f.header.sealed(),
        f.header.keyed_hash(),
        journal_file_compression(f),
        f.compress_threshold_bytes,
    );
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some(settings) {
        return;
    }
    *last = Some(settings);
    let (seal, keyed_hash, compression, threshold) = settings;
    log_debug!(
        "Journal effective settings seal={} keyed_hash={} compress={} compress_threshold_bytes={}",
        yes_no(seal),
        yes_no(keyed_hash),
        compression.as_str(),
        format_bytes(threshold)
    );
}

/// `EREMOTE` if this is not the name of an online or offline user journal; archived and disposed ones are not
/// parsed.
pub fn journal_file_parse_uid_from_filename(path: &str) -> Result<u32> {
    let (name, is_directory) = path_extract_filename_full(path)?;
    if is_directory {
        return Err(Errno::EISDIR);
    }
    let uid = name
        .strip_prefix("user-")
        .and_then(|n| n.strip_suffix(".journal"))
        .ok_or(Errno::EREMOTE)?;
    if uid.contains('@') {
        return Err(Errno::EREMOTE);
    }
    parse_uid(uid)
}

/// Renames the file, and has it marked as archived when it goes offline. Returns the previous path.
pub fn journal_file_archive(f: &mut JournalFile) -> Result<String> {
    if !journal_file_writable(f) {
        return Err(Errno::EINVAL);
    }
    // Was the file passed to us as fd? Then the path is made up, and there is nothing that could be renamed.
    if path_startswith(&f.path, "/proc/self/fd").is_some() {
        return Err(Errno::EINVAL);
    }

    let stem = f.path.strip_suffix(".journal").ok_or(Errno::EINVAL)?;
    let p = format!(
        "{stem}@{}-{:016x}-{:016x}.journal",
        f.header.seqnum_id(),
        f.header.head_entry_seqnum(),
        f.header.head_entry_realtime()
    );

    // It is fine if the file is deleted already.
    match nix::fcntl::renameat(AT_FDCWD, f.path.as_str(), AT_FDCWD, p.as_str()) {
        Ok(()) | Err(Errno::ENOENT) => {}
        Err(e) => return Err(e),
    }
    let _ = fsync_directory_of_file(f.fd.as_fd());

    // The state in the header stays as it is: journal_file_set_offline() skips files that are not online,
    // and then would not sync this one.
    f.offline.archive.store(true, SeqCst);

    Ok(std::mem::replace(&mut f.path, p))
}

/// Marks a file as corrupted or uncleanly shut down by giving it another name, without looking into it, so
/// that it is not written to anymore.
pub fn journal_file_dispose(dir_fd: BorrowedFd<'_>, fname: &str) -> Result {
    let stem = fname.strip_suffix(".journal").ok_or(Errno::EINVAL)?;
    let p = format!(
        "{stem}@{:016x}-{:016x}.journal~",
        now(libc::CLOCK_REALTIME),
        random_u64()
    );
    nix::fcntl::renameat(dir_fd, fname, dir_fd, p.as_str())
}

/// Copies the entry `o` of `from`. `seqnum` and `seqnum_id` as in [`journal_file_append_entry`].
pub fn journal_file_copy_entry(
    from: &mut JournalFile,
    to: &mut JournalFile,
    o: &Object,
    seqnum: Option<&mut u64>,
    seqnum_id: Option<&mut Id128>,
) -> Result {
    if !journal_file_writable(to) {
        return Err(Errno::EPERM);
    }

    let ts = DualTimestamp {
        realtime: o.entry_realtime(),
        monotonic: o.entry_monotonic(),
    };
    let n = o.entry_n_items();
    let mut items = Vec::with_capacity(n as usize);
    let mut xor_hash = 0;

    for i in 0..n {
        let data =
            match journal_file_data_payload(from, None, o.entry_item_object_offset(i), None, 0) {
                Ok(Some(data)) => data,
                Ok(None) => continue,
                Err(e) if is_bad_object(e) => {
                    log_debug_errno!(e, "Entry item {i} data object is bad, skipping over it");
                    continue;
                }
                Err(e) => return Err(e),
            };

        let u = match journal_file_append_data(to, &data) {
            Ok(u) => u,
            Err(Errno::EUCLEAN) => {
                log_debug!(
                    "Entry item {i} invalid, skipping over it: {}",
                    strerror(Errno::EUCLEAN)
                );
                continue;
            }
            Err(e) => return Err(e),
        };

        xor_hash ^= if to.header.keyed_hash() {
            jenkins_hash64(&data)
        } else {
            u.data_hash()
        };
        items.push(EntryItem {
            object_offset: u.offset,
            hash: u.data_hash(),
        });
    }

    if items.is_empty() {
        return Ok(());
    }

    let machine_id = Some(from.header.machine_id());
    let r = journal_file_append_entry_internal(
        to,
        &ts,
        o.entry_boot_id(),
        machine_id,
        xor_hash,
        &items,
        seqnum,
        seqnum_id,
    );

    if mmap_cache_fd_got_sigbus(&to.cache_fd) {
        return Err(Errno::EIO);
    }
    r.map(|_| ())
}

/// The timestamps of the first and the last entry, `ENOENT` if there are none.
pub fn journal_file_get_cutoff_realtime_usec(f: &mut JournalFile) -> Result<(Usec, Usec)> {
    let from = f.header.head_entry_realtime();
    if from == 0 {
        return Err(Errno::ENOENT);
    }
    // The header may be stale after an unclean shutdown, so the last entry is read.
    let o = journal_file_next_entry(f, 0, Direction::Up)?.ok_or(Errno::ENOENT)?;
    Ok((from, o.entry_realtime()))
}

/// `None` if there are no entries of this boot.
pub fn journal_file_get_cutoff_monotonic_usec(
    f: &mut JournalFile,
    boot_id: Id128,
) -> Result<Option<(Usec, Usec)>> {
    let Some(d) = find_data_object_by_boot_id(f, boot_id)? else {
        return Ok(None);
    };
    if d.data_n_entries() == 0 {
        return Ok(None);
    }
    let from =
        journal_file_move_to_object(f, ObjectType::Entry, d.data_entry_offset())?.entry_monotonic();
    let to = journal_file_move_to_entry_for_data(f, &d, Direction::Up)?;
    Ok(to.map(|o| (from, o.entry_monotonic())))
}

pub fn journal_file_rotate_suggested(f: &JournalFile, max_file_usec: Usec, log_level: i32) -> bool {
    let h = &f.header;

    // New header fields mean new features.
    if h.header_size() < HEADER_SIZE {
        log_ratelimit_full!(
            log_level,
            "{} uses an outdated header, suggesting rotation.",
            f.path
        );
        return true;
    }

    // Is a hash table filled to more than 75%?
    let (n_data, n_data_items) = (h.n_data(), h.data_hash_table_size() / HASH_ITEM_SIZE);
    if n_data.wrapping_mul(4) > n_data_items * 3 {
        log_ratelimit_full!(
            log_level,
            "Data hash table of {} has a fill level at {:.1} ({n_data} of {n_data_items} items, {} file size, {} bytes per hash table item), suggesting rotation.",
            f.path,
            percentage(n_data, n_data_items),
            f.last_stat.st_size,
            f.last_stat.st_size as u64 / n_data
        );
        return true;
    }

    let (n_fields, n_field_items) = (h.n_fields(), h.field_hash_table_size() / HASH_ITEM_SIZE);
    if n_fields.wrapping_mul(4) > n_field_items * 3 {
        log_ratelimit_full!(
            log_level,
            "Field hash table of {} has a fill level at {:.1} ({n_fields} of {n_field_items} items), suggesting rotation.",
            f.path,
            percentage(n_fields, n_field_items)
        );
        return true;
    }

    // With too many hash collisions somebody is most likely playing games with us.
    if h.data_hash_chain_depth() > HASH_CHAIN_DEPTH_MAX {
        log_ratelimit_full!(
            log_level,
            "Data hash table of {} has deepest hash chain of length {}, suggesting rotation.",
            f.path,
            h.data_hash_chain_depth()
        );
        return true;
    }
    if h.field_hash_chain_depth() > HASH_CHAIN_DEPTH_MAX {
        log_ratelimit_full!(
            log_level,
            "Field hash table of {} has deepest hash chain of length at {}, suggesting rotation.",
            f.path,
            h.field_hash_chain_depth()
        );
        return true;
    }

    if n_data > 0 && n_fields == 0 {
        log_ratelimit_full!(
            log_level,
            "Data objects of {} are not indexed by field objects, suggesting rotation.",
            f.path
        );
        return true;
    }

    if max_file_usec > 0 {
        let head = h.head_entry_realtime();
        if head > 0 && now(libc::CLOCK_REALTIME) > head.saturating_add(max_file_usec) {
            log_ratelimit_full!(
                log_level,
                "Oldest entry in {} is older than the configured file retention duration ({}), suggesting rotation.",
                f.path,
                format_timespan(max_file_usec, USEC_PER_SEC)
            );
            return true;
        }
    }

    false
}

/// `JOURNAL_FILE_COMPRESSION()`
pub fn journal_file_compression(f: &JournalFile) -> Compression {
    if f.header.compressed_xz() {
        Compression::Xz
    } else if f.header.compressed_lz4() {
        Compression::Lz4
    } else if f.header.compressed_zstd() {
        Compression::Zstd
    } else {
        Compression::None
    }
}

pub fn journal_object_type_to_string(t: ObjectType) -> Option<&'static str> {
    Some(match t {
        ObjectType::Unused => "unused",
        ObjectType::Data => "data",
        ObjectType::Field => "field",
        ObjectType::Entry => "entry",
        ObjectType::DataHashTable => "data hash table",
        ObjectType::FieldHashTable => "field hash table",
        ObjectType::EntryArray => "entry array",
        ObjectType::Tag => "tag",
    })
}

/// `COMPRESSION_FROM_OBJECT()`, `None` if more than one flag is set.
pub fn compression_from_object(o: &Object) -> Option<Compression> {
    match o.flags() & OBJECT_COMPRESSED_MASK {
        0 => Some(Compression::None),
        OBJECT_COMPRESSED_XZ => Some(Compression::Xz),
        OBJECT_COMPRESSED_LZ4 => Some(Compression::Lz4),
        OBJECT_COMPRESSED_ZSTD => Some(Compression::Zstd),
        _ => None,
    }
}

pub fn compression_to_object_flag(c: Compression) -> u8 {
    match c {
        Compression::Xz => OBJECT_COMPRESSED_XZ,
        Compression::Lz4 => OBJECT_COMPRESSED_LZ4,
        Compression::Zstd => OBJECT_COMPRESSED_ZSTD,
        _ => 0,
    }
}

pub fn compression_to_header_incompatible_flag(c: Compression) -> u32 {
    match c {
        Compression::Xz => HEADER_INCOMPATIBLE_COMPRESSED_XZ,
        Compression::Lz4 => HEADER_INCOMPATIBLE_COMPRESSED_LZ4,
        Compression::Zstd => HEADER_INCOMPATIBLE_COMPRESSED_ZSTD,
        _ => 0,
    }
}

pub fn journal_file_writable(f: &JournalFile) -> bool {
    f.open_flags & libc::O_ACCMODE != libc::O_RDONLY
}

#[cfg(test)]
#[path = "tests/journal_file.rs"]
mod tests;
