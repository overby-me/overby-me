//! An output file, shared by all sources that write to it.

use sd_basic::id128::Id128;
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::path_extract_directory;
use sd_basic::stat_util::is_dir;
use sd_basic::time::DualTimestamp;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info};
use sd_journal::journal_file::{
    JournalFile, JournalFileFlags, JournalMetrics, journal_file_append_entry,
    journal_file_rotate_suggested,
};
use sd_journal::journal_file_util::{journal_file_offline_close, journal_file_rotate};
use sd_journal::journal_vacuum::journal_directory_vacuum;
use sd_journal::mmap_cache::MMapCache;

pub struct Writer {
    pub journal: Option<JournalFile>,
    pub metrics: JournalMetrics,
    /// directory where we write, for vacuuming
    output: String,
    pub mmap: MMapCache,
    seqnum: u64,
}

impl Writer {
    /// `writer_new()`. `output` is the file or directory of the server.
    pub fn new(output: &str, metrics: JournalMetrics) -> Result<Self> {
        let output = if is_dir(output, true) == Ok(true) {
            output.to_owned()
        } else {
            path_extract_directory(output)?
        };
        Ok(Self {
            journal: None,
            metrics,
            output,
            mmap: MMapCache::default(),
            seqnum: 0,
        })
    }

    fn path(&self) -> &str {
        self.journal.as_ref().map_or("n/a", |j| &j.path)
    }

    /// Starts a new file and makes room for it.
    fn rotate(&mut self, file_flags: JournalFileFlags) -> Result {
        match journal_file_rotate(&mut self.journal, &self.mmap, file_flags, u64::MAX, None) {
            Ok(f) => self.journal = Some(f),
            Err(e) => {
                return Err(match &self.journal {
                    Some(f) => log_error_errno!(e, "Failed to rotate {}", f.path),
                    None => log_error_errno!(e, "Failed to create rotated journal"),
                });
            }
        }
        log_debug!("{}: Successfully rotated journal", self.path());
        journal_directory_vacuum(
            &self.output,
            self.metrics.max_use,
            self.metrics.n_max_files,
            0,
            true,
        )
        .map(drop)
    }

    fn append(&mut self, iovw: &[&[u8]], ts: &DualTimestamp, boot_id: Id128) -> Result {
        // Without a file an earlier attempt to rotate has failed.
        let f = self.journal.as_mut().ok_or(Errno::ENOENT)?;
        journal_file_append_entry(
            f,
            Some(ts),
            Some(boot_id),
            iovw,
            Some(&mut self.seqnum),
            None,
        )
        .map(drop)
    }

    /// `writer_write()`
    pub fn write(
        &mut self,
        iovw: &[&[u8]],
        ts: &DualTimestamp,
        boot_id: Id128,
        file_flags: JournalFileFlags,
    ) -> Result {
        if self
            .journal
            .as_ref()
            .is_some_and(|f| journal_file_rotate_suggested(f, 0, LOG_DEBUG))
        {
            log_info!(
                "{}: Journal header limits reached or header out-of-date, rotating",
                self.path()
            );
            self.rotate(file_flags)?;
        }

        match self.append(iovw, ts, boot_id) {
            Ok(()) => return Ok(()),
            Err(Errno::EBADMSG) => return Err(Errno::EBADMSG),
            Err(e) => log_debug_errno!(e, "{}: Write failed, rotating", self.path()),
        };
        self.rotate(file_flags)?;

        log_debug!("Retrying write.");
        self.append(iovw, ts, boot_id)
    }
}

/// `writer_free()`
impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(f) = self.journal.take() {
            log_debug!("Closing journal file {}.", f.path);
            journal_file_offline_close(f);
        }
    }
}
