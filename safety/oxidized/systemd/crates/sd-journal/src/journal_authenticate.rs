//! `src/shared/journal-authenticate.c`: sealing, with HMACs whose keys come from a generator that cannot be
//! turned back.

use std::fmt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr::NonNull;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::sys::uio::pread;
use sd_basic::hexdecoct::unhexchar;
use sd_basic::id128::{Id128, sd_id128_get_machine};
use sd_basic::memory_util::{explicit_bzero_safe, page_size};
use sd_basic::sha256::Sha256;
use sd_basic::time::{Usec, now, usec_sub_unsigned};
use sd_basic::{Errno, Result, log_debug, log_error_errno};

use crate::fsprg::*;
use crate::journal_def::*;
use crate::journal_file::{JournalFile, journal_file_append_object, journal_file_move_to_object};

pub const FSS_HEADER_SIGNATURE: [u8; 8] = *b"KSHHRHLP";
pub const FSS_HEADER_SIZE: usize = 88;

/// The beginning of the file with the sealing key, the state of the generator follows. Little endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FssHeader {
    pub signature: [u8; 8],
    pub compatible_flags: u32,
    pub incompatible_flags: u32,
    pub machine_id: Id128,
    /// last writer
    pub boot_id: Id128,
    pub header_size: u64,
    pub start_usec: u64,
    pub interval_usec: u64,
    pub fsprg_secpar: u16,
    pub fsprg_state_size: u64,
}

impl FssHeader {
    pub fn to_bytes(&self) -> [u8; FSS_HEADER_SIZE] {
        let mut b = [0; FSS_HEADER_SIZE];
        b[..8].copy_from_slice(&self.signature);
        b[8..12].copy_from_slice(&self.compatible_flags.to_le_bytes());
        b[12..16].copy_from_slice(&self.incompatible_flags.to_le_bytes());
        b[16..32].copy_from_slice(&self.machine_id.bytes);
        b[32..48].copy_from_slice(&self.boot_id.bytes);
        b[48..56].copy_from_slice(&self.header_size.to_le_bytes());
        b[56..64].copy_from_slice(&self.start_usec.to_le_bytes());
        b[64..72].copy_from_slice(&self.interval_usec.to_le_bytes());
        b[72..74].copy_from_slice(&self.fsprg_secpar.to_le_bytes());
        b[80..88].copy_from_slice(&self.fsprg_state_size.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; FSS_HEADER_SIZE]) -> Self {
        fn at<const N: usize>(b: &[u8], i: usize) -> [u8; N] {
            let mut a = [0; N];
            a.copy_from_slice(&b[i..i + N]);
            a
        }
        Self {
            signature: at(b, 0),
            compatible_flags: u32::from_le_bytes(at(b, 8)),
            incompatible_flags: u32::from_le_bytes(at(b, 12)),
            machine_id: Id128::from_bytes(at(b, 16)),
            boot_id: Id128::from_bytes(at(b, 32)),
            header_size: u64::from_le_bytes(at(b, 48)),
            start_usec: u64::from_le_bytes(at(b, 56)),
            interval_usec: u64::from_le_bytes(at(b, 64)),
            fsprg_secpar: u16::from_le_bytes(at(b, 72)),
            fsprg_state_size: u64::from_le_bytes(at(b, 80)),
        }
    }
}

/// The state of the generator in the file with the sealing key. It is mapped, so that all journal files that
/// are open share it: once one of them has moved on, no other can still use the old key.
struct FssFile {
    map: NonNull<libc::c_void>,
    map_size: usize,
    offset: usize,
    size: usize,
}

impl FssFile {
    /// The file has at least `offset` + `size` bytes.
    fn map(fd: BorrowedFd<'_>, offset: usize, size: usize) -> Result<Self> {
        let map_size = (offset + size)
            .checked_next_multiple_of(page_size())
            .ok_or(Errno::EBADMSG)?;
        // SAFETY: a new mapping, which does not replace any other.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        Ok(Self {
            map: NonNull::new(p).ok_or(Errno::EINVAL)?,
            map_size,
            offset,
            size,
        })
    }

    fn state_ptr(&self) -> *mut u8 {
        // SAFETY: open() checked that the state is in bounds of the mapping.
        unsafe { self.map.as_ptr().cast::<u8>().add(self.offset) }
    }

    fn state(&self) -> &[u8] {
        // SAFETY: in bounds of the mapping, which lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.state_ptr(), self.size) }
    }

    fn state_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and other contexts have mappings of their own.
        unsafe { std::slice::from_raw_parts_mut(self.state_ptr(), self.size) }
    }
}

impl Drop for FssFile {
    fn drop(&mut self) {
        // SAFETY: this owns the mapping, and all references to it are gone.
        unsafe { libc::munmap(self.map.as_ptr(), self.map_size) };
    }
}

/// Bytes that are erased when they are not needed anymore.
struct Secret(Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        explicit_bzero_safe(&mut self.0);
    }
}

enum FsprgState {
    /// Of a verification key, before the first seek.
    Unset,
    File(FssFile),
    Memory(Secret),
}

impl FsprgState {
    fn get(&self) -> &[u8] {
        match self {
            Self::Unset => &[],
            Self::File(f) => f.state(),
            Self::Memory(v) => &v.0,
        }
    }

    fn get_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Unset => &mut [],
            Self::File(f) => f.state_mut(),
            Self::Memory(v) => &mut v.0,
        }
    }
}

/// HMAC with SHA256, fed piece by piece.
struct Hmac {
    inner: Sha256,
    outer: Sha256,
}

impl Hmac {
    fn new(key: &[u8; 32]) -> Self {
        let pass = |padding: u8| {
            let mut block = [padding; 64];
            for (b, k) in block.iter_mut().zip(key) {
                *b ^= k;
            }
            let mut hash = Sha256::new();
            hash.process_bytes(block);
            explicit_bzero_safe(&mut block);
            hash
        };
        Self {
            inner: pass(0x36),
            outer: pass(0x5c),
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.inner.process_bytes(data);
    }

    fn finish(mut self) -> [u8; TAG_LENGTH] {
        self.outer.process_bytes(self.inner.finish());
        self.outer.finish()
    }
}

pub struct JournalAuthContext {
    /// While data for the next tag is being collected.
    hmac: Option<Hmac>,
    fss_start_usec: Usec,
    fss_interval_usec: Usec,
    fsprg_state: FsprgState,
    /// Of a verification key.
    fsprg_seed: Option<Secret>,
}

impl fmt::Debug for JournalAuthContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalAuthContext")
            .field("fss_start_usec", &self.fss_start_usec)
            .field("fss_interval_usec", &self.fss_interval_usec)
            .finish_non_exhaustive()
    }
}

/// Loads the sealing key of this machine. This is used to determine whether sealing should be enabled in the
/// header of a journal file, hence the header cannot be checked for whether it is.
pub(crate) fn journal_auth_load() -> Result<JournalAuthContext> {
    let machine = sd_id128_get_machine()?;

    #[cfg(test)]
    if let Some(path) = TEST_FSS_PATH.with_borrow(Clone::clone) {
        return journal_auth_load_file(&path, machine);
    }
    journal_auth_load_file(&format!("/var/log/journal/{machine}/fss"), machine)
}

#[cfg(test)]
thread_local! {
    /// The path is not configurable, and tests must not touch the one of the host.
    static TEST_FSS_PATH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn journal_auth_load_file(path: &str, machine: Id128) -> Result<JournalAuthContext> {
    let fd = open(
        path,
        OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        Mode::empty(),
    )
    .inspect_err(|e| {
        if *e != Errno::ENOENT {
            log_error_errno!(*e, "Failed to open {path}");
        }
    })?;

    let st_size = fstat(&fd)?.st_size as u64;
    if st_size < FSS_HEADER_SIZE as u64 {
        return Err(Errno::ENODATA);
    }
    let mut buf = [0; FSS_HEADER_SIZE];
    if pread(&fd, &mut buf, 0)? != buf.len() {
        return Err(Errno::ENODATA);
    }
    let header = FssHeader::from_bytes(&buf);

    if header.signature != FSS_HEADER_SIGNATURE {
        return Err(Errno::EBADMSG);
    }
    if header.incompatible_flags != 0 {
        return Err(Errno::EPROTONOSUPPORT);
    }
    if header.header_size < FSS_HEADER_SIZE as u64 || !fsprg_secpar_is_valid(header.fsprg_secpar) {
        return Err(Errno::EBADMSG);
    }
    let state_size = fsprg_state_size(header.fsprg_secpar);
    if header.fsprg_state_size != state_size as u64 {
        return Err(Errno::EBADMSG);
    }
    let fss_file_size = header
        .header_size
        .checked_add(header.fsprg_state_size)
        .ok_or(Errno::EBADMSG)?;
    if st_size < fss_file_size {
        return Err(Errno::ENODATA);
    }
    if machine != header.machine_id {
        return Err(Errno::EHOSTDOWN);
    }
    if header.start_usec == 0 || header.interval_usec == 0 {
        return Err(Errno::EBADMSG);
    }

    let header_size = usize::try_from(header.header_size)
        .ok()
        .ok_or(Errno::EBADMSG)?;
    Ok(JournalAuthContext {
        hmac: None,
        fss_start_usec: header.start_usec,
        fss_interval_usec: header.interval_usec,
        fsprg_state: FsprgState::File(FssFile::map(fd.as_fd(), header_size, state_size)?),
        fsprg_seed: None,
    })
}

/// A number as scanf()'s `%lx` understands it, removed from the front of `s`.
fn scan_hex(s: &mut &[u8]) -> Option<u64> {
    let mut rest = s.trim_ascii_start();
    let negative = rest.first() == Some(&b'-');
    if matches!(rest.first(), Some(b'-' | b'+')) {
        rest = &rest[1..];
    }
    if let [b'0', b'x' | b'X', digits @ ..] = rest {
        rest = digits;
    }
    let mut n = None;
    while let Some(d) = rest.first().and_then(|c| unhexchar(*c)) {
        n = Some(
            n.unwrap_or(0u64)
                .checked_mul(16)
                .map_or(u64::MAX, |n| n | u64::from(d)),
        );
        rest = &rest[1..];
    }
    *s = rest;
    n.map(|n: u64| if negative { n.wrapping_neg() } else { n })
}

/// Loads a verification key: the seed in hexadecimal digits, among which dashes may be, followed by the time
/// of the first epoch in intervals, and the interval, "SEED/START-INTERVAL".
pub(crate) fn journal_auth_load_key(key: &str) -> Result<JournalAuthContext> {
    let mut seed = Secret(vec![0; FSPRG_RECOMMENDED_SEEDLEN]);
    let mut k = key.as_bytes();

    let digit = |k: &mut &[u8]| -> Result<u8> {
        let (c, rest) = k.split_first().ok_or(Errno::EKEYREJECTED)?;
        *k = rest;
        unhexchar(*c).ok_or(Errno::EKEYREJECTED)
    };
    for b in &mut seed.0 {
        while let [b'-', rest @ ..] = k {
            k = rest;
        }
        *b = digit(&mut k)? << 4 | digit(&mut k)?;
    }

    let parse = |mut k: &[u8]| {
        k = k.strip_prefix(b"/")?;
        let start = scan_hex(&mut k)?;
        k = k.strip_prefix(b"-")?;
        let interval = scan_hex(&mut k)?;
        if start == 0 || interval == 0 {
            return None;
        }
        Some((start.checked_mul(interval)?, interval))
    };
    let (fss_start_usec, fss_interval_usec) = parse(k).ok_or(Errno::EKEYREJECTED)?;

    Ok(JournalAuthContext {
        hmac: None,
        fss_start_usec,
        fss_interval_usec,
        fsprg_state: FsprgState::Unset,
        fsprg_seed: Some(seed),
    })
}

/// When the epoch begins and ends.
pub(crate) fn journal_auth_epoch_to_realtime_usec(
    c: &JournalAuthContext,
    epoch: u64,
) -> Result<(Usec, Usec)> {
    let start = epoch
        .checked_mul(c.fss_interval_usec)
        .and_then(|s| s.checked_add(c.fss_start_usec))
        .ok_or(Errno::ERANGE)?;
    let end = start
        .checked_add(c.fss_interval_usec)
        .ok_or(Errno::ERANGE)?;
    Ok((start, end))
}

pub(crate) fn journal_auth_next_evolve_usec(c: &JournalAuthContext) -> Result<Usec> {
    let epoch = fsprg_get_epoch(c.fsprg_state.get())?;
    Ok(journal_auth_epoch_to_realtime_usec(c, epoch)?.1)
}

/// Only possible with a verification key.
pub(crate) fn journal_auth_seek(c: &mut JournalAuthContext, goal: u64) -> Result {
    let seed = c.fsprg_seed.as_ref().ok_or(Errno::EINVAL)?;

    if let FsprgState::Unset = c.fsprg_state {
        c.fsprg_state =
            FsprgState::Memory(Secret(vec![0; fsprg_state_size(FSPRG_RECOMMENDED_SECPAR)]));
    } else {
        let epoch = fsprg_get_epoch(c.fsprg_state.get())?;
        if goal == epoch {
            return Ok(());
        }
        if goal == epoch.wrapping_add(1) {
            return fsprg_evolve(c.fsprg_state.get_mut());
        }
    }

    log_debug!("Seeking FSPRG key to {goal}.");
    fsprg_generate_state(
        FSPRG_RECOMMENDED_SECPAR,
        goal,
        &seed.0,
        c.fsprg_state.get_mut(),
    )
}

fn running(c: &mut JournalAuthContext) -> Result<&mut Hmac> {
    if c.hmac.is_none() {
        // Let's pass 256 bit from FSPRG to HMAC
        let mut key = [0; 256 / 8];
        fsprg_get_key(c.fsprg_state.get(), &mut key)?;
        c.hmac = Some(Hmac::new(&key));
        explicit_bzero_safe(&mut key);
    }
    c.hmac.as_mut().ok_or(Errno::EINVAL)
}

pub(crate) fn journal_auth_start(c: &mut JournalAuthContext) -> Result {
    running(c).map(|_| ())
}

pub(crate) fn journal_auth_end(c: &mut JournalAuthContext) -> Result<[u8; TAG_LENGTH]> {
    Ok(c.hmac.take().ok_or(Errno::EINVAL)?.finish())
}

pub(crate) fn journal_auth_put_header(c: &mut JournalAuthContext, f: &JournalFile) -> Result {
    let hmac = running(c)?;

    // All but state+reserved, tail_entry_boot_id, arena_size, and what is behind the sizes of the hash
    // tables, for these are mutable.
    for range in [0..16, 24..56, 72..96, 104..136] {
        hmac.update(f.header.0.bytes(range.start, range.len()));
    }
    Ok(())
}

pub(crate) fn journal_auth_put_object(
    c: &mut JournalAuthContext,
    f: &mut JournalFile,
    type_: ObjectType,
    o: Option<&Object>,
    p: u64,
) -> Result {
    let hmac = running(c)?;

    let moved;
    let o = match o {
        None => {
            moved = journal_file_move_to_object(f, type_, p)?;
            &moved
        }
        Some(o) if type_ != ObjectType::Unused && o.type_() != type_ => return Err(Errno::EBADMSG),
        Some(o) => o,
    };

    let header_size = OBJECT_HEADER_SIZE as usize;
    hmac.update(o.map.bytes(0, header_size));

    match o.type_() {
        ObjectType::Data => {
            // All but hash and payload are mutable
            hmac.update(&o.data_hash().to_le_bytes());
            hmac.update(o.data_payload());
        }
        ObjectType::Field => {
            // Same here
            hmac.update(&o.field_hash().to_le_bytes());
            hmac.update(o.field_payload());
        }
        // All
        ObjectType::Entry => hmac.update(o.map.bytes(header_size, o.map.len() - header_size)),
        // Nothing: everything is mutable
        ObjectType::FieldHashTable | ObjectType::DataHashTable | ObjectType::EntryArray => {}
        ObjectType::Tag => {
            // All but the tag itself
            hmac.update(&o.tag_seqnum().to_le_bytes());
            hmac.update(&o.tag_epoch().to_le_bytes());
        }
        ObjectType::Unused => return Err(Errno::EINVAL),
    }
    Ok(())
}

pub(crate) fn journal_auth_append_tag(c: &mut JournalAuthContext, f: &mut JournalFile) -> Result {
    journal_auth_start(c)?;

    let o = journal_file_append_object(f, ObjectType::Tag, TAG_OBJECT_SIZE)?;
    let seqnum = f.header.n_tags() + 1;
    f.header.set_n_tags(seqnum);
    o.set_tag_seqnum(seqnum);

    let epoch = fsprg_get_epoch(c.fsprg_state.get())?;
    o.set_tag_epoch(epoch);

    log_debug!("Writing tag {seqnum} for epoch {epoch}");

    // Add the tag object itself, so that we can protect its header. This will exclude the actual hash
    // value in it.
    journal_auth_put_object(c, f, ObjectType::Tag, Some(&o), o.offset)?;

    o.set_tag_tag(&journal_auth_end(c)?);
    Ok(())
}

pub(crate) fn journal_auth_append_tag_first(
    c: &mut JournalAuthContext,
    f: &mut JournalFile,
) -> Result {
    log_debug!("Calculating first tag...");

    journal_auth_put_header(c, f)?;

    let p = f
        .header
        .field_hash_table_offset()
        .checked_sub(HASH_TABLE_OBJECT_SIZE)
        .ok_or(Errno::EINVAL)?;
    journal_auth_put_object(c, f, ObjectType::FieldHashTable, None, p)?;

    let p = f
        .header
        .data_hash_table_offset()
        .checked_sub(HASH_TABLE_OBJECT_SIZE)
        .ok_or(Errno::EINVAL)?;
    journal_auth_put_object(c, f, ObjectType::DataHashTable, None, p)?;

    journal_auth_append_tag(c, f)
}

/// Appends tags up to the epoch of `realtime` (0: now), and forgets the keys used for them.
pub(crate) fn journal_auth_append_tag_maybe(
    c: &mut JournalAuthContext,
    f: &mut JournalFile,
    realtime: Usec,
) -> Result {
    let realtime = if realtime == 0 {
        now(libc::CLOCK_REALTIME)
    } else {
        realtime
    };
    let goal = usec_sub_unsigned(realtime, c.fss_start_usec) / c.fss_interval_usec;

    while fsprg_get_epoch(c.fsprg_state.get())? < goal {
        journal_auth_append_tag(c, f)?;
        fsprg_evolve(c.fsprg_state.get_mut())?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/journal_authenticate.rs"]
pub(crate) mod tests;
