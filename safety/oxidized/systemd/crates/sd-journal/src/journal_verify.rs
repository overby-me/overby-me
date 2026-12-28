use sd_basic::stdio::stdout;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::ansi_color::{ansi_highlight_green, ansi_normal, colors_enabled, on_tty};
use sd_basic::errno::errno_of;
use sd_basic::fs_util::var_tmp_dir;
use sd_basic::id128::Id128;
use sd_basic::terminal_util::columns;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, Usec, format_timestamp, now};
use sd_basic::tmpfile_util::open_tmpfile_unlinkable;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_warning};

use crate::compress::{Compression, compression_to_string, decompress_blob_journal};
use crate::journal_authenticate_internal::*;
use crate::journal_def::*;
use crate::journal_file::*;
use crate::mmap_cache::*;

fn draw_progress(p: u64, last_usec: &mut Usec) {
    if !on_tty() {
        return;
    }
    let z = now(libc::CLOCK_MONOTONIC);
    if *last_usec != 0 && *last_usec + 40 * USEC_PER_MSEC > z {
        return;
    }
    *last_usec = z;

    let n = u64::from(3 * columns() / 4);
    let j = n * p / 65535;
    let k = n.saturating_sub(j);
    let (hide, show) = if colors_enabled() {
        ("\x1B[?25l", "\x1B[?25h")
    } else {
        ("", "")
    };
    let mut out = stdout();
    let _ = write!(
        out,
        "\r{hide}{}{}{}{} {:3}%\r{show}",
        ansi_highlight_green(),
        "█".repeat(j as usize),
        ansi_normal(),
        "░".repeat(k as usize),
        100 * p / 65535
    );
    let _ = out.flush();
}

/// scale * p / m, but saturates, and handles m == 0.
fn scale_progress(scale: u64, p: u64, m: u64) -> u64 {
    if p >= m {
        scale
    } else {
        scale.wrapping_mul(p) / m
    }
}

fn flush_progress() {
    if !on_tty() {
        return;
    }
    let n = (3 * columns() / 4) as usize;
    let mut out = stdout();
    let _ = write!(out, "\r{}\r", " ".repeat(n + 5));
    let _ = out.flush();
}

macro_rules! debug {
    ($offset:expr, $($arg:tt)+) => {{
        flush_progress();
        log_debug!("{:06x}: {}", $offset, format_args!($($arg)+));
    }};
}

macro_rules! warning {
    ($offset:expr, $($arg:tt)+) => {{
        flush_progress();
        log_warning!("{:06x}: {}", $offset, format_args!($($arg)+));
    }};
}

/// Evaluates to `Err(EBADMSG)`, which is what (almost) all of these are.
macro_rules! error {
    ($offset:expr, $($arg:tt)+) => {{
        flush_progress();
        log_error!("{:06x}: {}", $offset, format_args!($($arg)+));
        Err(Errno::EBADMSG)
    }};
}

macro_rules! error_errno {
    ($offset:expr, $error:expr, $($arg:tt)+) => {{
        flush_progress();
        log_error_errno!($error, "{:06x}: {}", $offset, format_args!($($arg)+))
    }};
}

fn type_name(o: &Object) -> &'static str {
    journal_object_type_to_string(o.type_()).unwrap_or("(null)")
}

fn hash_payload(f: &JournalFile, o: &Object, offset: u64, src: &[u8]) -> Result<u64> {
    match compression_from_object(o).ok_or(Errno::EBADMSG)? {
        Compression::None => Ok(journal_file_hash_data(f, src)),
        c => match decompress_blob_journal(c, src, DATA_SIZE_MAX as usize) {
            Ok(b) => Ok(journal_file_hash_data(f, &b)),
            Err(e) => Err(error_errno!(
                offset,
                e,
                "{} decompression failed",
                compression_to_string(c).unwrap_or("(null)")
            )),
        },
    }
}

/// Various superficial tests about the length and possible field values. This does not follow any
/// references to other objects.
#[expect(
    clippy::too_many_lines,
    reason = "as long as the function of upstream that it mirrors"
)]
fn journal_file_object_verify(f: &JournalFile, offset: u64, o: &Object) -> Result {
    if o.flags() & OBJECT_COMPRESSED_MASK != 0 && o.type_() != ObjectType::Data {
        return error!(
            offset,
            "Found compressed object of type {} that isn't of type data, which is not allowed.",
            type_name(o)
        );
    }

    let size = o.size();
    match o.type_() {
        ObjectType::Data => {
            if o.data_entry_offset() == 0 {
                debug!(offset, "Unused data (entry_offset==0)");
            }
            if (o.data_entry_offset() == 0) != (o.data_n_entries() == 0) {
                return error!(offset, "Bad n_entries: {}", o.data_n_entries());
            }
            if size <= o.data_payload_offset() {
                return error!(
                    offset,
                    "Bad object size (<= {}): {size}",
                    o.data_payload_offset()
                );
            }

            let h1 = o.data_hash();
            let h2 = hash_payload(f, o, offset, o.data_payload())?;
            if h1 != h2 {
                return error!(offset, "Invalid hash ({h1:08x} vs. {h2:08x})");
            }

            if !valid64(o.data_next_hash_offset())
                || !valid64(o.data_next_field_offset())
                || !valid64(o.data_entry_offset())
                || !valid64(o.data_entry_array_offset())
            {
                return error!(
                    offset,
                    "Invalid offset (next_hash_offset={:06x}, next_field_offset={:06x}, entry_offset={:06x}, entry_array_offset={:06x}",
                    o.data_next_hash_offset(),
                    o.data_next_field_offset(),
                    o.data_entry_offset(),
                    o.data_entry_array_offset()
                );
            }
        }

        ObjectType::Field => {
            if size <= FIELD_OBJECT_SIZE {
                return error!(offset, "Bad field size (<= {FIELD_OBJECT_SIZE}): {size}");
            }

            let h1 = o.field_hash();
            let h2 = hash_payload(f, o, offset, o.field_payload())?;
            if h1 != h2 {
                return error!(offset, "Invalid hash ({h1:08x} vs. {h2:08x})");
            }

            if !valid64(o.field_next_hash_offset()) || !valid64(o.field_head_data_offset()) {
                return error!(
                    offset,
                    "Invalid offset (next_hash_offset={:06x}, head_data_offset={:06x}",
                    o.field_next_hash_offset(),
                    o.field_head_data_offset()
                );
            }
        }

        ObjectType::Entry => {
            if size < ENTRY_OBJECT_SIZE
                || !(size - ENTRY_OBJECT_SIZE).is_multiple_of(o.entry_item_size())
            {
                return error!(offset, "Bad entry size (<= {ENTRY_OBJECT_SIZE}): {size}");
            }
            let n = o.entry_n_items();
            if n == 0 {
                return error!(offset, "Invalid number items in entry: {n}");
            }
            if o.entry_seqnum() == 0 {
                return error!(offset, "Invalid entry seqnum: {:x}", o.entry_seqnum());
            }
            if !valid_realtime(o.entry_realtime()) {
                return error!(
                    offset,
                    "Invalid entry realtime timestamp: {}",
                    o.entry_realtime()
                );
            }
            if !valid_monotonic(o.entry_monotonic()) {
                return error!(
                    offset,
                    "Invalid entry monotonic timestamp: {}",
                    o.entry_monotonic()
                );
            }
            for i in 0..n {
                let q = o.entry_item_object_offset(i);
                if q == 0 || !valid64(q) {
                    return error!(offset, "Invalid entry item ({i}/{n}) offset: {q:06x}");
                }
            }
        }

        ObjectType::DataHashTable | ObjectType::FieldHashTable => {
            let n = o.hash_table_n_items();
            if size < HASH_TABLE_OBJECT_SIZE
                || !(size - HASH_TABLE_OBJECT_SIZE).is_multiple_of(HASH_ITEM_SIZE)
                || n == 0
            {
                return error!(offset, "Invalid {} size: {size}", type_name(o));
            }
            let items = hash_table_items(o);
            for i in 0..n {
                let (head, tail) = (items.head_hash_offset(i), items.tail_hash_offset(i));
                for (name, q) in [("head", head), ("tail", tail)] {
                    if !valid64(q) {
                        return error!(
                            offset,
                            "Invalid {} hash table item ({i}/{n}) {name}_hash_offset: {q:06x}",
                            type_name(o)
                        );
                    }
                }
                if (head != 0) != (tail != 0) {
                    return error!(
                        offset,
                        "Invalid {} hash table item ({i}/{n}): head_hash_offset={head:06x} tail_hash_offset={tail:06x}",
                        type_name(o)
                    );
                }
            }
        }

        ObjectType::EntryArray => {
            let n = o.entry_array_n_items();
            if size < ENTRY_ARRAY_OBJECT_SIZE
                || !(size - ENTRY_ARRAY_OBJECT_SIZE).is_multiple_of(o.entry_array_item_size())
                || n == 0
            {
                return error!(offset, "Invalid object entry array size: {size}");
            }
            let next = o.entry_array_next_entry_array_offset();
            if !valid64(next) {
                return error!(
                    offset,
                    "Invalid object entry array next_entry_array_offset: {next:06x}"
                );
            }
            for i in 0..n {
                let q = o.entry_array_item(i);
                if !valid64(q) {
                    return error!(offset, "Invalid object entry array item ({i}/{n}): {q:06x}");
                }
            }
        }

        ObjectType::Tag => {
            if size != TAG_OBJECT_SIZE {
                return error!(offset, "Invalid object tag size: {size}");
            }
            if !valid_epoch(o.tag_epoch()) {
                return error!(offset, "Invalid object tag epoch: {}", o.tag_epoch());
            }
        }

        ObjectType::Unused => {}
    }
    Ok(())
}

fn hash_table_items(o: &Object) -> HashTable {
    let at = HASH_TABLE_OBJECT_SIZE as usize;
    HashTable(o.map.sub(at, o.map.len() - at))
}

/// Sorted offsets of objects. They are kept in a file, for there may be more than fit into memory.
struct Offsets {
    cache: MMapFileDescriptor,
    file: BufWriter<File>,
    n: u64,
}

impl Offsets {
    fn new(m: &MMapCache, tmp_dir: &str, what: &str) -> Result<Self> {
        let fd = open_tmpfile_unlinkable(Some(tmp_dir), OFlag::O_RDWR | OFlag::O_CLOEXEC)
            .map_err(|e| log_error_errno!(e, "Failed to create {what} file"))?;
        let cache = mmap_cache_add_fd(m, fd.as_fd(), libc::PROT_READ | libc::PROT_WRITE);
        Ok(Self {
            cache,
            file: BufWriter::new(File::from(fd)),
            n: 0,
        })
    }

    fn write_uint64(&mut self, p: u64) -> Result {
        self.file
            .write_all(&p.to_ne_bytes())
            .ok()
            .ok_or(Errno::EIO)?;
        self.n += 1;
        Ok(())
    }

    fn flush(&mut self, what: &str) -> Result {
        self.file
            .flush()
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to flush {what} file stream"))
    }

    fn contains_uint64(&self, p: u64) -> bool {
        let (mut a, mut b) = (0, self.n);
        while a < b {
            let c = (a + b) / 2;
            // An error counts as a hit, as it does upstream: it says nothing about the journal.
            let Ok(z) =
                mmap_cache_fd_get(&self.cache, MMapCacheCategory::Any, false, c * 8, 8, None)
            else {
                return true;
            };
            let z = u64::from_ne_bytes(z.array(0));
            if z == p {
                return true;
            }
            if a + 1 >= b {
                return false;
            }
            if p < z { b = c } else { a = c }
        }
        false
    }
}

/// Where the objects are that others refer to.
struct Index {
    data: Offsets,
    entry: Offsets,
    entry_array: Offsets,
}

fn verify_data(f: &mut JournalFile, o: &Object, p: u64, index: &Index) -> Result {
    let n = o.data_n_entries();
    let mut a = o.data_entry_array_offset();

    // Entry array means at least two objects
    if a != 0 && n < 2 {
        return error!(
            p,
            "Entry array present (entry_array_offset={a:06x}, but n_entries={n})"
        );
    }
    if n == 0 {
        return Ok(());
    }

    let verify_reference = |f: &mut JournalFile, q: u64| -> Result {
        if !index.entry.contains_uint64(q) {
            return error!(p, "Data object references invalid entry at {q:06x}");
        }
        if journal_file_move_to_entry_by_offset(f, q, Direction::Down)?.is_none() {
            return error!(q, "Entry object doesn't exist in the main entry array");
        }
        Ok(())
    };

    let mut last = o.data_entry_offset();
    verify_reference(f, last)?;

    let mut i = 1;
    while i < n {
        if a == 0 {
            return error!(p, "Array chain too short");
        }
        if !index.entry_array.contains_uint64(a) {
            return error!(p, "Invalid array offset {a:06x}");
        }

        let o = journal_file_move_to_object(f, ObjectType::EntryArray, a)?;
        let next = o.entry_array_next_entry_array_offset();
        if next != 0 && next <= a {
            return error!(
                p,
                "Array chain has cycle (jumps back from {a:06x} to {next:06x})"
            );
        }

        for j in 0..o.entry_array_n_items().min(n - i) {
            let q = o.entry_array_item(j);
            if q <= last {
                return error!(p, "Data object's entry array not sorted ({q} <= {last})");
            }
            last = q;
            verify_reference(f, q)?;
            i += 1;
        }
        a = next;
    }
    Ok(())
}

fn map_data_hash_table(f: &mut JournalFile) -> Result<HashTable> {
    journal_file_map_data_hash_table(f)
        .and_then(|()| f.data_hash_table.clone().ok_or(Errno::EBADMSG))
        .map_err(|e| log_error_errno!(e, "Failed to map data hash table"))
}

fn verify_data_hash_table(
    f: &mut JournalFile,
    index: &Index,
    last_usec: &mut Usec,
    show_progress: bool,
) -> Result {
    let n = f.header.data_hash_table_size() / HASH_ITEM_SIZE;
    if n == 0 {
        return Ok(());
    }
    let table = map_data_hash_table(f)?;

    for i in 0..n {
        if show_progress {
            draw_progress(0xC000 + scale_progress(0x3FFF, i, n), last_usec);
        }

        let mut last = 0;
        let mut p = table.head_hash_offset(i);
        while p != 0 {
            if !index.data.contains_uint64(p) {
                return error!(p, "Invalid data object at hash entry {i} of {n}");
            }

            let o = journal_file_move_to_object(f, ObjectType::Data, p)?;
            let next = o.data_next_hash_offset();
            if next != 0 && next <= p {
                return error!(p, "Hash chain has a cycle in hash entry {i} of {n}");
            }
            if o.data_hash() % n != i {
                return error!(p, "Hash value mismatch in hash entry {i} of {n}");
            }

            verify_data(f, &o, p, index)?;
            last = p;
            p = next;
        }

        let tail = table.tail_hash_offset(i);
        if last != tail {
            return error!(
                last,
                "Tail hash pointer mismatch in hash table ({last} != {tail})"
            );
        }
    }
    Ok(())
}

fn data_object_in_hash_table(f: &mut JournalFile, hash: u64, p: u64, n_data: u64) -> Result<bool> {
    let n = f.header.data_hash_table_size() / HASH_ITEM_SIZE;
    if n == 0 {
        return Ok(false);
    }

    let mut q = map_data_hash_table(f)?.head_hash_offset(hash % n);
    // Upstream loops forever here if the chain has a cycle, which is only looked for later.
    for _ in 0..=n_data {
        if q == 0 {
            return Ok(false);
        }
        if q == p {
            return Ok(true);
        }
        q = journal_file_move_to_object(f, ObjectType::Data, q)?.data_next_hash_offset();
    }
    Ok(false)
}

fn verify_entry(f: &mut JournalFile, o: &Object, p: u64, data: &Offsets, last: bool) -> Result {
    for i in 0..o.entry_n_items() {
        let q = o.entry_item_object_offset(i);
        if !data.contains_uint64(q) {
            return error!(p, "Invalid data object of entry");
        }

        let u = journal_file_move_to_object(f, ObjectType::Data, q)?;
        if !data_object_in_hash_table(f, u.data_hash(), q, data.n)? {
            return error!(p, "Data object missing from hash table");
        }

        // The last entry object has a very high chance of not being referenced as journal files almost
        // always run out of space during linking of entry items when trying to add a new entry array so
        // let's not error in that scenario.
        let referenced =
            journal_file_move_to_entry_by_offset_for_data(f, &u, p, Direction::Down)?.is_some();
        if !referenced && !last {
            return error!(
                p,
                "Entry object not referenced by linked data object at {q:06x}"
            );
        }
    }
    Ok(())
}

fn verify_entry_array(
    f: &mut JournalFile,
    index: &Index,
    last_usec: &mut Usec,
    show_progress: bool,
) -> Result {
    let n = f.header.n_entries();
    let mut a = f.header.entry_array_offset();
    let (mut i, mut last) = (0, 0);

    while i < n {
        if show_progress {
            draw_progress(0x8000 + scale_progress(0x3FFF, i, n), last_usec);
        }
        if a == 0 {
            return error!(a, "Array chain too short at {i} of {n}");
        }
        if !index.entry_array.contains_uint64(a) {
            return error!(a, "Invalid array {i} of {n}");
        }

        let array = journal_file_move_to_object(f, ObjectType::EntryArray, a)?;
        let next = array.entry_array_next_entry_array_offset();
        if next != 0 && next <= a {
            return error!(
                a,
                "Array chain has cycle at {i} of {n} (jumps back from to {next:06x})"
            );
        }

        for j in 0..array.entry_array_n_items().min(n - i) {
            let p = array.entry_array_item(j);
            if p <= last {
                return error!(a, "Entry array not sorted at {i} of {n}");
            }
            last = p;
            if !index.entry.contains_uint64(p) {
                return error!(a, "Invalid array entry at {i} of {n}");
            }

            let o = journal_file_move_to_object(f, ObjectType::Entry, p)?;
            verify_entry(f, &o, p, &index.data, i + 1 == n)?;
            i += 1;
        }
        a = next;
    }
    Ok(())
}

fn verify_hash_table(
    o: &Object,
    p: u64,
    n_hash_tables: &mut u64,
    header_offset: u64,
    header_size: u64,
) -> Result {
    if *n_hash_tables > 1 {
        return error!(p, "More than one {}: {n_hash_tables}", type_name(o));
    }
    let offset = p + HASH_TABLE_OBJECT_SIZE;
    if header_offset != offset {
        return error!(
            p,
            "Header offset for {} invalid ({header_offset} != {offset})",
            type_name(o)
        );
    }
    let size = o.size() - HASH_TABLE_OBJECT_SIZE;
    if header_size != size {
        return error!(
            p,
            "Header size for {} invalid ({header_size} != {size})",
            type_name(o)
        );
    }
    *n_hash_tables += 1;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    pub first_contained: Usec,
    /// Up to when seals exist, 0 if the file is not sealed.
    pub last_validated: Usec,
    pub last_contained: Usec,
}

/// `ENOKEY` if the file is sealed, but there is no `key`.
pub fn journal_file_verify(
    f: &mut JournalFile,
    key: Option<&str>,
    show_progress: bool,
) -> Result<Verified> {
    if let Some(key) = key {
        journal_file_auth_load_key(f, key)
            .map_err(|e| log_error_errno!(e, "Failed to load verification key"))?;
    } else if f.header.sealed() {
        return Err(Errno::ENOKEY);
    }

    let mut p = 0;
    let r = verify(f, show_progress, &mut p);
    if show_progress {
        flush_progress();
    }
    if r.is_err() {
        let size = f.last_stat.st_size as u64;
        log_error!(
            "File corruption detected at {}:{p} (of {size} bytes, {}%).",
            f.path,
            p.wrapping_mul(100).checked_div(size).unwrap_or(0)
        );
    }
    r
}

/// `p` is the object that is being looked at, for the message about the failure.
#[expect(
    clippy::too_many_lines,
    reason = "as long as the function of upstream that it mirrors"
)]
fn verify(f: &mut JournalFile, show_progress: bool, p: &mut u64) -> Result<Verified> {
    let tmp_dir = var_tmp_dir()
        .map_err(|e| log_error_errno!(e, "Failed to determine temporary directory"))?;
    let m = mmap_cache_fd_cache(&f.cache_fd).clone();
    let mut index = Index {
        data: Offsets::new(&m, &tmp_dir, "data")?,
        entry: Offsets::new(&m, &tmp_dir, "entry")?,
        entry_array: Offsets::new(&m, &tmp_dir, "entry array")?,
    };

    if f.header.compatible_flags() & !HEADER_COMPATIBLE_ANY != 0 {
        log_error!("Cannot verify file with unknown extensions.");
        return Err(Errno::EOPNOTSUPP);
    }

    const RESERVED: std::ops::Range<usize> = 17..24;
    for i in RESERVED {
        if f.header.0.u8(i) != 0 {
            return error!(i, "Reserved field is non-zero");
        }
    }

    let sealed = f.header.sealed();
    if sealed && !f.header.sealed_continuous() {
        warning!(
            *p,
            "This log file was sealed with an old journald version where the sequence of seals might not be continuous. We cannot guarantee completeness."
        );
    }

    let mut last_usec = 0;
    let (mut last_tag, mut last_epoch, mut last_tag_realtime, mut last_tag_realtime_end) =
        (0, 0, 0, 0);
    let mut last_entry_seqnum = None;
    let mut last_entry_monotonic: Option<(Id128, u64)> = None;
    let mut last_entry_realtime = None;
    let (mut min_entry_realtime, mut max_entry_realtime) = (USEC_INFINITY, 0);
    let (mut n_objects, mut n_fields, mut n_tags) = (0u64, 0u64, 0u64);
    let (mut n_data_hash_tables, mut n_field_hash_tables) = (0, 0);
    let (mut found_main_entry_array, mut found_last) = (false, false);

    // First iteration: we go through all objects, verify the superficial structure, headers, hashes.

    *p = f.header.header_size();
    // Early exit if there are no objects in the file, at all
    while f.header.tail_object_offset() != 0 {
        if show_progress {
            draw_progress(
                scale_progress(0x7FFF, *p, f.header.tail_object_offset()),
                &mut last_usec,
            );
        }

        let o = journal_file_move_to_object(f, ObjectType::Unused, *p)
            .map_err(|e| error_errno!(*p, e, "Invalid object"))?;

        let tail = f.header.tail_object_offset();
        if *p > tail {
            return error!(
                Header::TAIL_OBJECT_OFFSET - 8,
                "Invalid tail object pointer ({p} > {tail})"
            );
        }
        n_objects += 1;

        journal_file_object_verify(f, *p, &o)
            .map_err(|e| error_errno!(*p, e, "Invalid object contents"))?;

        let flags = o.flags();
        if (flags & OBJECT_COMPRESSED_MASK).count_ones() > 1 {
            let _: Result = error!(
                *p,
                "Object has multiple compression flags set (flags: 0x{flags:x})"
            );
            return Err(Errno::EINVAL);
        }
        if flags & OBJECT_COMPRESSED_XZ != 0 && !f.header.compressed_xz() {
            return error!(*p, "XZ compressed object in file without XZ compression");
        }
        if flags & OBJECT_COMPRESSED_LZ4 != 0 && !f.header.compressed_lz4() {
            return error!(*p, "LZ4 compressed object in file without LZ4 compression");
        }
        if flags & OBJECT_COMPRESSED_ZSTD != 0 && !f.header.compressed_zstd() {
            return error!(
                *p,
                "ZSTD compressed object in file without ZSTD compression"
            );
        }

        match o.type_() {
            ObjectType::Data => index.data.write_uint64(*p)?,
            ObjectType::Field => n_fields += 1,

            ObjectType::Entry => {
                if sealed && n_tags == 0 {
                    return error!(*p, "First entry before first tag");
                }
                index.entry.write_uint64(*p)?;

                let (seqnum, monotonic, realtime) =
                    (o.entry_seqnum(), o.entry_monotonic(), o.entry_realtime());
                if realtime < last_tag_realtime {
                    return error!(
                        *p,
                        "Older entry after newer tag ({realtime} < {last_tag_realtime})"
                    );
                }

                let head = f.header.head_entry_seqnum();
                match last_entry_seqnum {
                    None if seqnum != head => {
                        return error!(
                            *p,
                            "Head entry sequence number incorrect ({seqnum} != {head})"
                        );
                    }
                    Some(last) if last >= seqnum => {
                        return error!(
                            *p,
                            "Entry sequence number out of synchronization ({last} >= {seqnum})"
                        );
                    }
                    _ => last_entry_seqnum = Some(seqnum),
                }

                let boot_id = o.entry_boot_id();
                if let Some((id, last)) = last_entry_monotonic
                    && id == boot_id
                    && last > monotonic
                {
                    return error!(
                        *p,
                        "Entry timestamp out of synchronization ({last} > {monotonic})"
                    );
                }
                last_entry_monotonic = Some((boot_id, monotonic));

                let head = f.header.head_entry_realtime();
                if last_entry_realtime.is_none() && realtime != head {
                    return error!(
                        *p,
                        "Head entry realtime timestamp incorrect ({realtime} != {head})"
                    );
                }
                last_entry_realtime = Some(realtime);
                max_entry_realtime = max_entry_realtime.max(realtime);
                min_entry_realtime = min_entry_realtime.min(realtime);
            }

            ObjectType::DataHashTable => verify_hash_table(
                &o,
                *p,
                &mut n_data_hash_tables,
                f.header.data_hash_table_offset(),
                f.header.data_hash_table_size(),
            )?,

            ObjectType::FieldHashTable => verify_hash_table(
                &o,
                *p,
                &mut n_field_hash_tables,
                f.header.field_hash_table_offset(),
                f.header.field_hash_table_size(),
            )?,

            ObjectType::EntryArray => {
                index.entry_array.write_uint64(*p)?;
                if *p == f.header.entry_array_offset() {
                    if found_main_entry_array {
                        return error!(*p, "More than one main entry array");
                    }
                    found_main_entry_array = true;
                }
            }

            ObjectType::Tag => {
                if !sealed {
                    return error!(*p, "Tag object in file without sealing");
                }
                let (seqnum, epoch) = (o.tag_seqnum(), o.tag_epoch());
                if seqnum != n_tags + 1 {
                    return error!(
                        *p,
                        "Tag sequence number out of synchronization ({seqnum} != {})",
                        n_tags + 1
                    );
                }
                if f.header.sealed_continuous() {
                    if !(n_tags == 0
                        || (n_tags == 1 && epoch == last_epoch)
                        || epoch == last_epoch + 1)
                    {
                        return error!(
                            *p,
                            "Epoch sequence not continuous ({epoch} vs {last_epoch})"
                        );
                    }
                } else if epoch < last_epoch {
                    return error!(
                        *p,
                        "Epoch sequence out of synchronization ({epoch} < {last_epoch})"
                    );
                }

                debug!(*p, "Checking tag {seqnum}...");
                let (rt, rt_end) = journal_file_auth_epoch_to_realtime_usec(f, epoch)?;
                let format = |t: Usec| format_timestamp(t).unwrap_or_else(|| "(null)".to_string());

                if let Some(realtime) = last_entry_realtime
                    && realtime >= rt_end
                {
                    return error!(
                        *p,
                        "tag/entry realtime timestamp out of synchronization ({realtime} >= {rt_end})"
                    );
                }
                if max_entry_realtime >= rt_end {
                    return error!(
                        *p,
                        "Entry realtime ({max_entry_realtime}, {}) is too late with respect to tag ({rt_end}, {})",
                        format(max_entry_realtime),
                        format(rt_end)
                    );
                }
                if min_entry_realtime < rt {
                    return error!(
                        *p,
                        "Entry realtime ({min_entry_realtime}, {}) is too early with respect to tag ({rt}, {})",
                        format(min_entry_realtime),
                        format(rt)
                    );
                }
                min_entry_realtime = USEC_INFINITY;

                // OK, now we know the epoch. So let's now set it, and calculate the HMAC for everything
                // since the last tag.
                journal_file_auth_seek(f, epoch)?;
                journal_file_auth_start(f)?;
                let mut q = last_tag;
                if last_tag == 0 {
                    journal_file_auth_put_header(f)?;
                    q = f.header.header_size();
                }
                while q <= *p {
                    let o = journal_file_move_to_object(f, ObjectType::Unused, q)?;
                    journal_file_auth_put_object(f, ObjectType::Unused, Some(&o), q)?;
                    q += align64(o.size());
                }
                if journal_file_auth_end(f)? != o.tag_tag() {
                    return error!(*p, "Tag failed verification");
                }

                last_tag_realtime = rt;
                last_tag_realtime_end = rt_end;
                last_tag = *p + align64(o.size());
                last_epoch = epoch;
                n_tags += 1;
            }

            ObjectType::Unused => {}
        }

        if *p == f.header.tail_object_offset() {
            found_last = true;
            break;
        }
        *p += align64(o.size());
    }

    let h = f.header.clone();
    if !found_last && h.tail_object_offset() != 0 {
        let tail = h.tail_object_offset();
        return error!(tail, "Tail object pointer dead ({tail} != 0)");
    }

    // The constants are the ends of the fields.
    let counts = [
        (Header::N_OBJECTS, "Object", n_objects, h.n_objects()),
        (Header::N_ENTRIES, "Entry", index.entry.n, h.n_entries()),
        (Header::N_DATA, "Data", index.data.n, h.n_data()),
        (Header::N_FIELDS, "Field", n_fields, h.n_fields()),
        (Header::N_TAGS, "Tag", n_tags, h.n_tags()),
        (
            Header::N_ENTRY_ARRAYS,
            "Entry array",
            index.entry_array.n,
            h.n_entry_arrays(),
        ),
    ];
    for (end, what, n, expected) in counts {
        if h.contains(end) && n != expected {
            return error!(end - 8, "{what} number mismatch ({n} != {expected})");
        }
    }

    if !found_main_entry_array && h.entry_array_offset() != 0 {
        return error!(0, "Missing main entry array");
    }
    if let Some(seqnum) = last_entry_seqnum
        && seqnum != h.tail_entry_seqnum()
    {
        return error!(
            Header::TAIL_ENTRY_SEQNUM - 8,
            "Tail entry sequence number incorrect ({seqnum} != {})",
            h.tail_entry_seqnum()
        );
    }
    if let Some((boot_id, monotonic)) = last_entry_monotonic
        && boot_id == h.tail_entry_boot_id()
        && h.has_tail_entry_boot_id()
        && monotonic != h.tail_entry_monotonic()
    {
        return error!(
            0,
            "Invalid tail monotonic timestamp ({monotonic} != {})",
            h.tail_entry_monotonic()
        );
    }
    if let Some(realtime) = last_entry_realtime
        && realtime != h.tail_entry_realtime()
    {
        return error!(
            0,
            "Invalid tail realtime timestamp ({realtime} != {})",
            h.tail_entry_realtime()
        );
    }

    index.data.flush("data")?;
    index.entry.flush("entry")?;
    index.entry_array.flush("entry array")?;

    // Second iteration: we follow all objects referenced from the two entry points: the object hash
    // table and the entry array. We also check that everything referenced (directly or indirectly) in
    // the data hash table also exists in the entry array, and vice versa. Note that we do not care for
    // unreferenced objects. We only care that everything that is referenced is consistent.

    verify_entry_array(f, &index, &mut last_usec, show_progress)?;
    verify_data_hash_table(f, &index, &mut last_usec, show_progress)?;

    Ok(Verified {
        first_contained: h.head_entry_realtime(),
        last_validated: last_tag_realtime_end,
        last_contained: h.tail_entry_realtime(),
    })
}

#[cfg(test)]
#[path = "tests/journal_verify.rs"]
mod tests;
