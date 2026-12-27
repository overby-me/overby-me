use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst, fence};

use nix::sys::signal::{SigSet, SigmaskHow, Signal, pthread_sigmask};
use sd_basic::chattr_util::{FS_NOCOW_FL, chattr_fd};
use sd_basic::copy::{CopyChattr, CopyFlags, copy_file_atomic_at_full};
use sd_basic::errno::errno_is_not_supported;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_warning_errno};

use crate::journal_authenticate_internal::journal_file_auth_append_tag;
use crate::journal_def::*;
use crate::journal_file::*;
use crate::mmap_cache::{MMapCache, Mapped};
use crate::{log_debug_synthetic, log_ratelimit_full};

const PAYLOAD_BUFFER_SIZE: usize = 16 * 1024;
const MINIMUM_HOLE_SIZE: u64 = 1024 * 1024 / 2;

/// Files that a thread is taking offline, to be closed when it is done.
pub type DeferredCloses = Vec<JournalFile>;

/// The state byte in the header of a file.
struct HeaderState(*const AtomicU8);

// SAFETY: points to an atomic in the mapped header, which stays mapped until the thread is joined, see Drop of
// JournalFile.
unsafe impl Send for HeaderState {}

impl HeaderState {
    fn set(&self, state: u8) {
        // SAFETY: as above.
        unsafe { &*self.0 }.store(state, SeqCst);
    }
}

/// What the offlining thread needs of a file. It must not use the mmap cache, that one is not thread safe.
struct Offlining {
    fd: Arc<OwnedFd>,
    state: HeaderState,
    offline: Arc<OfflineState>,
    path: String,
    mode: u32,
}

impl Offlining {
    fn new(f: &JournalFile) -> Self {
        Self {
            fd: f.fd.clone(),
            state: HeaderState(f.header.0.atomic_u8(Header::STATE)),
            offline: f.offline.clone(),
            path: f.path.clone(),
            mode: f.mode,
        }
    }

    /// A copy, which does not change: nobody writes to the file while it is offlining.
    fn read_header(&self) -> Result<Header> {
        let mut buf = [0; HEADER_SIZE as usize];
        if nix::sys::uio::pread(&*self.fd, &mut buf, 0)? != buf.len() {
            return Err(Errno::EIO);
        }
        Ok(Header(Mapped::from_bytes(&buf)))
    }

    fn punch_hole(&self, offset: u64, size: u64, what: &str) -> Result {
        // SAFETY: only takes numbers, and the fd is open.
        let r = unsafe {
            libc::fallocate(
                self.fd.as_raw_fd(),
                libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                offset as libc::off_t,
                size as libc::off_t,
            )
        };
        match Errno::result(r) {
            Ok(_) => Ok(()),
            Err(e) if errno_is_not_supported(e) => Err(log_debug_synthetic!(
                Errno::EOPNOTSUPP,
                "Hole punching not supported by backing file system, skipping."
            )),
            Err(e) => Err(log_debug_errno!(
                e,
                "Failed to punch hole {what} {}",
                self.path
            )),
        }
    }

    fn end_punch_hole(&self, header: &Header) -> Result {
        let p = tail_end_by_pread(self.fd.as_fd(), header)
            .map_err(|e| log_debug_errno!(e, "Failed to determine end of tail object"))?;
        let size = nix::sys::stat::fstat(&*self.fd)?.st_size as u64;
        match size.saturating_sub(p) {
            0..MINIMUM_HOLE_SIZE => Ok(()),
            sz => self.punch_hole(p, sz, "at end of journal file"),
        }
    }

    /// Frees the unused end of a chain of entry arrays.
    fn entry_array_punch_hole(&self, header: &Header, first: u64, n_entries: u64) -> Result {
        if n_entries == 0 {
            return Ok(());
        }

        let mut n_items = 0;
        let mut last = None;
        let mut q = first;
        while q != 0 {
            let o = read_object_header(self.fd.as_fd(), header, ObjectType::EntryArray, q)?;
            n_items += o.entry_array_n_items();
            q = o.entry_array_next_entry_array_offset();
            last = Some(o);
        }
        let Some(o) = last else {
            return Ok(());
        };

        let n_unused = n_items.checked_sub(n_entries).ok_or(Errno::EBADMSG)?;
        if n_unused == 0 {
            return Ok(());
        }
        let used = o
            .entry_array_n_items()
            .checked_sub(n_unused)
            .ok_or(Errno::EBADMSG)?;
        let offset = o.offset + ENTRY_ARRAY_OBJECT_SIZE + used * o.entry_array_item_size();
        match o.offset + o.size() - offset {
            0..MINIMUM_HOLE_SIZE => Ok(()),
            sz => self.punch_hole(offset, sz, "in entry array of"),
        }
    }

    fn punch_holes(&self, header: &Header) -> Result {
        self.entry_array_punch_hole(header, header.entry_array_offset(), header.n_entries())?;

        let mut p = header.data_hash_table_offset();
        let end = p + header.data_hash_table_size();
        let mut items = [0; PAYLOAD_BUFFER_SIZE];
        while p < end {
            let m = (end - p).min(items.len() as u64) as usize;
            let n = nix::sys::uio::pread(&*self.fd, &mut items[..m], p as i64)
                .map_err(|e| log_debug_errno!(e, "Failed to read hash table items"))?;
            // Partial items are ignored.
            let n = n - n % HASH_ITEM_SIZE as usize;
            if n == 0 {
                break;
            }
            p += n as u64;

            for item in items[..n].as_chunks::<{ HASH_ITEM_SIZE as usize }>().0 {
                let mut q = u64::from_le_bytes(item[..8].try_into().unwrap_or_default());
                while q != 0 {
                    let o = match read_object_header(self.fd.as_fd(), header, ObjectType::Data, q) {
                        Ok(o) => o,
                        Err(e) => {
                            log_debug_errno!(e, "Invalid data object, ignoring");
                            break;
                        }
                    };
                    q = o.data_next_hash_offset();
                    if o.data_n_entries() == 0 {
                        continue;
                    }
                    let r = self.entry_array_punch_hole(
                        header,
                        o.data_entry_array_offset(),
                        o.data_n_entries() - 1,
                    );
                    // Other errors are ignored.
                    if r == Err(Errno::EOPNOTSUPP) {
                        return r;
                    }
                }
            }
        }
        Ok(())
    }

    /// May be called from a separate thread, so that the caller is not blocked by fsync().
    fn run(&self) {
        let archive = || self.offline.archive.load(SeqCst);

        loop {
            match self.offline.get() {
                OFFLINE_CANCEL => {
                    if self.offline.change(OFFLINE_CANCEL, OFFLINE_DONE) {
                        return;
                    }
                }

                s @ (OFFLINE_AGAIN_FROM_SYNCING | OFFLINE_AGAIN_FROM_OFFLINING) => {
                    self.offline.change(s, OFFLINE_SYNCING);
                }

                OFFLINE_SYNCING => {
                    if archive()
                        && let Ok(header) = self.read_header()
                    {
                        let _ = self.end_punch_hole(&header);
                        let _ = self.punch_holes(&header);
                    }

                    let _ = nix::unistd::fsync(&*self.fd);

                    if !self.offline.change(OFFLINE_SYNCING, OFFLINE_OFFLINING) {
                        continue;
                    }

                    self.state.set(if archive() {
                        STATE_ARCHIVED
                    } else {
                        STATE_OFFLINE
                    });
                    let _ = nix::unistd::fsync(&*self.fd);

                    if archive() {
                        self.reenable_cow();
                    }
                }

                OFFLINE_OFFLINING => {
                    if self.offline.change(OFFLINE_OFFLINING, OFFLINE_DONE) {
                        return;
                    }
                }

                OFFLINE_DONE => return,

                _ => {
                    log_debug!(
                        "OFFLINE_JOINED unexpected offline state for journal_file_set_offline_internal()"
                    );
                    return;
                }
            }
        }
    }

    /// Some file systems (btrfs) do not allow this once there is data in a file. Then it has to be rewritten.
    fn reenable_cow(&self) {
        let Err(e) = chattr_fd(self.fd.as_fd(), 0, FS_NOCOW_FL) else {
            return;
        };
        log_debug_errno!(
            e,
            "Failed to re-enable copy-on-write for {}, rewriting file",
            self.path
        );

        // VERIFY_LINKED, since vacuuming may delete the file meanwhile, which truncates it, and the copy would
        // be a broken journal file. See upstream's #24150 and #31222.
        if let Err(e) = copy_file_atomic_at_full(
            self.fd.as_fd(),
            "",
            AT_FDCWD,
            &self.path,
            self.mode,
            CopyChattr {
                flags: 0,
                mask: FS_NOCOW_FL,
            },
            CopyFlags::REPLACE
                | CopyFlags::FSYNC
                | CopyFlags::HOLES
                | CopyFlags::ALL_XATTRS
                | CopyFlags::VERIFY_LINKED,
            None,
        ) {
            log_debug_errno!(e, "Failed to rewrite {}", self.path);
        }
    }
}

/// Restarts an offlining thread that is at work. `false` if there is none.
fn journal_file_set_offline_try_restart(f: &JournalFile) -> bool {
    loop {
        let (from, to) = match f.offline.get() {
            OFFLINE_AGAIN_FROM_SYNCING | OFFLINE_AGAIN_FROM_OFFLINING => return true,
            s @ (OFFLINE_CANCEL | OFFLINE_SYNCING) => (s, OFFLINE_AGAIN_FROM_SYNCING),
            OFFLINE_OFFLINING => (OFFLINE_OFFLINING, OFFLINE_AGAIN_FROM_OFFLINING),
            _ => return false,
        };
        if f.offline.change(from, to) {
            return true;
        }
    }
}

/// Syncs the file and marks it offline. Without `wait` that happens in a thread, with which later calls of
/// this and of what writes to the file synchronize.
pub fn journal_file_set_offline(f: &mut JournalFile, wait: bool) -> Result {
    if !journal_file_writable(f) {
        return Err(Errno::EPERM);
    }

    let archive = f.offline.archive.load(SeqCst);
    let (target_state, target) = if archive {
        (STATE_ARCHIVED, "archived")
    } else {
        (STATE_OFFLINE, "offline")
    };

    log_ratelimit_full!(
        LOG_DEBUG,
        "Journal file {} is {} transitioning to {target}.",
        f.path,
        if wait {
            "synchronously"
        } else {
            "asynchronously"
        }
    );

    // A file that is offlining is implicitly online, and the thread may change the state. A thread that is
    // done has to be joined even if the state is the desired one.
    if !journal_file_is_offlining(f) && f.header.state() == target_state {
        log_ratelimit_full!(
            LOG_DEBUG,
            "Journal file {} is already {target}, waiting for offlining thread.",
            f.path
        );
        return journal_file_set_offline_thread_join(f);
    }

    let restarted = journal_file_set_offline_try_restart(f);
    if wait || !restarted {
        journal_file_set_offline_thread_join(f)?;
    }
    if restarted {
        return Ok(());
    }

    log_ratelimit_full!(
        LOG_DEBUG,
        "Starting new {} offlining operation for journal file {}.",
        if wait { "synchronous" } else { "asynchronous" },
        f.path
    );

    f.offline.set(OFFLINE_SYNCING);
    let offlining = Offlining::new(f);

    if wait {
        offlining.run();
        debug_assert_eq!(f.offline.get(), OFFLINE_DONE, "still offlining");
        f.offline.set(OFFLINE_JOINED);
        return Ok(());
    }

    // Signals are for the main thread, except for SIGBUS: the thread accesses the header through a mapping.
    let mut ss = SigSet::all();
    ss.remove(Signal::SIGBUS);
    let mut saved = SigSet::empty();
    if let Err(e) = pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&ss), Some(&mut saved)) {
        f.offline.set(OFFLINE_JOINED);
        return Err(e);
    }
    let thread = std::thread::Builder::new()
        .name("journal-offline".to_string())
        .spawn(move || offlining.run());
    let k = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&saved), None);

    match thread {
        Ok(thread) => f.offline_thread = Some(thread),
        Err(e) => {
            f.offline.set(OFFLINE_JOINED);
            return Err(sd_basic::errno::errno_of(&e));
        }
    }
    k
}

pub fn journal_file_is_offlining(f: &JournalFile) -> bool {
    fence(SeqCst);
    !matches!(f.offline.get(), OFFLINE_DONE | OFFLINE_JOINED)
}

pub fn journal_file_offline_close(mut f: JournalFile) {
    if let Err(e) = journal_file_auth_append_tag(&mut f) {
        log_debug_errno!(e, "Failed to append tag when closing journal, ignoring");
    }

    if f.post_change_deadline.take().is_some() {
        journal_file_post_change(&f);
    }

    let _ = journal_file_set_offline(&mut f, true);
}

/// Moves a corrupted file out of the way and starts a new one.
#[allow(clippy::too_many_arguments)]
pub fn journal_file_open_reliably(
    fname: &str,
    open_flags: i32,
    file_flags: JournalFileFlags,
    mode: u32,
    compress_threshold_bytes: u64,
    mut metrics: Option<&mut JournalMetrics>,
    mmap_cache: &MMapCache,
) -> Result<JournalFile> {
    let r = journal_file_open(
        None,
        Some(fname),
        open_flags,
        file_flags,
        mode,
        compress_threshold_bytes,
        metrics.as_deref_mut(),
        mmap_cache,
        None,
    );
    let e = match r {
        Err(
            e @ (Errno::EBADMSG // Corrupted
            | Errno::EADDRNOTAVAIL // Referenced object offset out of bounds
            | Errno::ENODATA // Truncated
            | Errno::EHOSTDOWN // Other machine
            | Errno::EPROTONOSUPPORT // Incompatible feature
            | Errno::EBUSY // Unclean shutdown
            | Errno::ESHUTDOWN // Already archived
            | Errno::EIO // IO error, including SIGBUS on mmap
            | Errno::EIDRM), // File has been deleted
        ) => e,
        r => return r,
    };

    if open_flags & libc::O_ACCMODE == libc::O_RDONLY
        || open_flags & libc::O_CREAT == 0
        || !fname.ends_with(".journal")
    {
        return Err(e);
    }

    log_warning_errno!(
        e,
        "File {fname} corrupted or uncleanly shut down, renaming and replacing"
    );

    // The new file continues with the sequence number and ID of the corrupted one, if that can be read.
    let old_file = journal_file_open(
        None,
        Some(fname),
        open_flags & !(libc::O_ACCMODE | libc::O_CREAT | libc::O_EXCL) | libc::O_RDONLY,
        file_flags,
        0,
        compress_threshold_bytes,
        None,
        mmap_cache,
        None,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to continue sequence from file {fname}, ignoring"))
    .ok();

    journal_file_dispose(AT_FDCWD, fname)?;

    journal_file_open(
        None,
        Some(fname),
        open_flags,
        file_flags,
        mode,
        compress_threshold_bytes,
        metrics,
        mmap_cache,
        old_file.as_ref(),
    )
}

pub fn journal_file_initiate_close(
    mut f: JournalFile,
    deferred_closes: Option<&mut DeferredCloses>,
) {
    match deferred_closes {
        Some(deferred_closes) => {
            let _ = journal_file_set_offline(&mut f, false);
            deferred_closes.push(f);
        }
        None => journal_file_offline_close(f),
    }
}

/// Archives the file and returns its successor. `f` is `None` afterwards, unless archiving failed.
pub fn journal_file_rotate(
    f: &mut Option<JournalFile>,
    mmap_cache: &MMapCache,
    file_flags: JournalFileFlags,
    compress_threshold_bytes: u64,
    mut deferred_closes: Option<&mut DeferredCloses>,
) -> Result<JournalFile> {
    let old = f.as_mut().ok_or(Errno::EINVAL)?;

    if let Err(e) = journal_file_auth_append_tag(old) {
        log_debug_errno!(e, "Failed to append tag when closing journal, ignoring");
    }

    let path = journal_file_archive(old)?;

    if let Some(deferred_closes) = deferred_closes.as_deref_mut() {
        deferred_closes
            .drain(..)
            .for_each(journal_file_offline_close);
    }

    let r = journal_file_open(
        None,
        Some(&path),
        old.open_flags,
        file_flags,
        old.mode,
        compress_threshold_bytes,
        None,
        mmap_cache,
        Some(old),
    );

    if let Some(old) = f.take() {
        journal_file_initiate_close(old, deferred_closes);
    }
    r
}
