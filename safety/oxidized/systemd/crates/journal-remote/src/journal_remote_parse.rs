//! A source of entries: a file, a pipe, or the body of an HTTP request.

use std::cell::RefCell;
use std::os::fd::RawFd;
use std::rc::Rc;

use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning, log_warning_errno_field};
use sd_compress::Compression;
use sd_event::SourceId;
use sd_journal::journal_file::JournalFileFlags;
use sd_journal::journal_importer::{ImporterFd, JournalImporter};

use crate::journal_remote_write::Writer;

pub struct RemoteSource {
    pub importer: JournalImporter,
    writer: Rc<RefCell<Writer>>,

    pub event: Option<SourceId>,
    /// Goes on with what has been read already.
    pub buffer_event: Option<SourceId>,
    pub compression: Compression,
    /// What to accept of an HTTP client the next time.
    pub encoding: Option<String>,
}

impl RemoteSource {
    /// `source_new()`
    pub fn new(fd: ImporterFd, name: String, writer: Rc<RefCell<Writer>>) -> Self {
        let passive = if matches!(fd, ImporterFd::Passive(_)) {
            "passive "
        } else {
            ""
        };
        let importer = JournalImporter::new(fd, Some(name));
        log_debug!(
            "Creating source for {passive}fd:{} ({})",
            importer.fd(),
            importer.name.as_deref().unwrap_or("")
        );
        Self {
            importer,
            writer,
            event: None,
            buffer_event: None,
            compression: Compression::None,
            encoding: None,
        }
    }

    pub fn fd(&self) -> RawFd {
        self.importer.fd()
    }

    pub fn name(&self) -> &str {
        self.importer.name.as_deref().unwrap_or("n/a")
    }

    /// `process_source()`. Returns whether an entry was written, which `event_count` counts.
    pub fn process(&mut self, file_flags: JournalFileFlags, event_count: &mut u64) -> Result<bool> {
        if !self.importer.process_data()? {
            return Ok(false);
        }

        // We have a full event
        let iovw = self.importer.iovw();
        let r = if iovw.is_empty() {
            log_warning!("Entry with no payload, skipping");
            Ok(true)
        } else {
            let mut writer = self.writer.borrow_mut();
            match writer.write(&iovw, &self.importer.ts, self.importer.boot_id, file_flags) {
                Ok(()) => {
                    *event_count += 1;
                    Ok(true)
                }
                Err(e @ (Errno::EBADMSG | Errno::EADDRNOTAVAIL)) => {
                    log_warning_errno_field!(e, "Entry is invalid, ignoring.");
                    Ok(false)
                }
                Err(e) => {
                    let size: usize = iovw.iter().map(|f| f.len()).sum();
                    Err(log_error_errno!(e, "Failed to write entry of {size} bytes"))
                }
            }
        };
        self.importer.drop_iovw();
        r
    }
}
