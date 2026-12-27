//! The journal as the source of an upload.

use std::rc::Rc;

use journal_remote::http_client::Upload;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::utf8::utf8_is_printable_newline;
use sd_basic::{Errno, Result, log_debug, log_error, log_error_errno, log_info};
use sd_journal::Data;
use sd_journal::sd_journal::*;

use crate::{Input, Uploader};

const JOURNAL_UPLOAD_POLL_TIMEOUT: Usec = 10 * USEC_PER_SEC;

/// What comes next, since an entry does not have to fit into one chunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EntryState {
    /// Nothing actually written yet.
    #[default]
    Cursor,
    Realtime,
    Monotonic,
    BootId,
    /// In between fields.
    NewField,
    /// In the middle of a text field.
    TextField,
    /// Writing the name of a binary field.
    BinaryFieldStart,
    /// Writing the size of a binary field.
    BinaryFieldSize,
    /// In the middle of a binary field.
    BinaryField,
    /// Writing '\n'
    Outro,
    /// Need to move to a new entry.
    Done,
}

/// The field that is being written.
#[derive(Default)]
pub struct Field {
    data: Option<Data>,
    position: usize,
}

impl Field {
    fn rest(&self) -> &[u8] {
        self.data.as_ref().map_or(&[], |d| &d[self.position..])
    }
}

/// `None` if the entry is damaged, in which case we leave it at what we have.
fn intact<T>(r: Result<T>, bad: &str, failed: &str) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(Errno::EBADMSG) => {
            log_debug!("Encountered bad or partially written {bad}, leaving.");
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to {failed}")),
    }
}

impl Uploader {
    /// Goes on with the entry until it is complete or `buf` has `size` bytes, or not enough room for what is next.
    fn write_entry(&mut self, buf: &mut Vec<u8>, size: usize) -> Result {
        use EntryState as S;
        let Some(j) = &mut self.journal else {
            return Err(Errno::ENOTCONN);
        };

        loop {
            let (line, next) = match self.entry_state {
                S::Cursor => {
                    self.current_cursor = None;
                    let r = intact(
                        sd_journal_get_cursor(j),
                        "entry while acquiring cursor",
                        "get cursor",
                    )?;
                    let Some(cursor) = r else {
                        self.entry_state = S::Outro;
                        continue;
                    };
                    let line = format!("__CURSOR={cursor}\n");
                    self.current_cursor = Some(cursor);
                    (line, S::Realtime)
                }
                S::Realtime => {
                    let r = sd_journal_get_realtime_usec(j);
                    let Some(realtime) = intact(r, "realtime timestamp", "get realtime timestamp")?
                    else {
                        self.entry_state = S::Outro;
                        continue;
                    };
                    (format!("__REALTIME_TIMESTAMP={realtime}\n"), S::Monotonic)
                }
                S::Monotonic | S::BootId => {
                    let what = if self.entry_state == S::BootId {
                        "boot ID"
                    } else {
                        "monotonic timestamp"
                    };
                    let r = intact(
                        sd_journal_get_monotonic_usec(j),
                        what,
                        "get monotonic timestamp",
                    )?;
                    let Some((monotonic, boot_id)) = r else {
                        self.entry_state = S::Outro;
                        continue;
                    };
                    if self.entry_state == S::Monotonic {
                        (format!("__MONOTONIC_TIMESTAMP={monotonic}\n"), S::BootId)
                    } else {
                        (format!("_BOOT_ID={boot_id}\n"), S::NewField)
                    }
                }
                S::NewField => {
                    let r = intact(
                        sd_journal_enumerate_data(j),
                        "data field",
                        "move to next field in entry",
                    )?;
                    let Some(data) = r.flatten() else {
                        self.entry_state = S::Outro;
                        continue;
                    };
                    // We already printed the boot id from the data in the header, hence let's suppress it here
                    if data.starts_with(b"_BOOT_ID=") {
                        continue;
                    }
                    self.entry_state = if utf8_is_printable_newline(&data, false) {
                        S::TextField
                    } else {
                        S::BinaryFieldStart
                    };
                    self.field = Field {
                        data: Some(data),
                        position: 0,
                    };
                    continue;
                }
                S::TextField | S::BinaryField => {
                    let room = size - buf.len();
                    let rest = self.field.rest();
                    if room > rest.len() {
                        buf.extend_from_slice(rest);
                        buf.push(b'\n');
                        self.entry_state = S::NewField;
                        continue;
                    }
                    buf.extend_from_slice(&rest[..room]);
                    self.field.position += room;
                    return Ok(());
                }
                S::BinaryFieldStart => {
                    let data = self.field.rest();
                    let Some(len) = data.iter().position(|c| *c == b'=').filter(|len| *len > 0)
                    else {
                        log_debug!(
                            "Encountered field without '='. Assuming field is still being written, leaving."
                        );
                        self.entry_state = S::Outro;
                        continue;
                    };
                    // need space for label + '\n'
                    if size - buf.len() < len + 1 {
                        return Ok(());
                    }
                    buf.extend_from_slice(&data[..len]);
                    buf.push(b'\n');
                    self.field.position = len + 1;
                    self.entry_state = S::BinaryFieldSize;
                    continue;
                }
                S::BinaryFieldSize => {
                    if size - buf.len() < 8 {
                        return Ok(());
                    }
                    let len = self.field.rest().len() as u64;
                    buf.extend_from_slice(&len.to_le_bytes());
                    self.entry_state = S::BinaryField;
                    continue;
                }
                S::Outro => {
                    if buf.len() < size {
                        buf.push(b'\n');
                        self.field = Field::default();
                        self.entry_state = S::Done;
                        self.entries_sent += 1;
                    }
                    return Ok(());
                }
                S::Done => return Ok(()),
            };
            if line.len() > size - buf.len() {
                // not enough space
                return Ok(());
            }
            buf.extend_from_slice(line.as_bytes());
            self.entry_state = next;
        }
    }

    fn check_update_watchdog(&mut self) {
        let Some(period) = self.watchdog_usec else {
            return;
        };
        let after = now(libc::CLOCK_MONOTONIC);
        if after.saturating_sub(self.watchdog_timestamp) > period / 2 {
            log_debug!("Update watchdog timer");
            let _ = sd_notify(false, "WATCHDOG=1");
            self.watchdog_timestamp = after;
        }
    }

    /// There is nothing more for now, or at all.
    fn journal_exhausted(&mut self, message: &str) {
        if self.input_event.is_some() {
            log_debug!("{message}, waiting for journal.");
        } else {
            log_info!("{message}, closing journal.");
            self.close_journal_input();
        }
        self.uploading = false;
    }

    pub fn journal_input_callback(&mut self, size: usize) -> Upload {
        self.check_update_watchdog();

        let mut buf = Vec::with_capacity(size);
        while buf.len() < size {
            let Some(j) = &mut self.journal else { break };
            if self.entry_state == EntryState::Done {
                match sd_journal_next(j) {
                    Ok(true) => self.entry_state = EntryState::Cursor,
                    Ok(false) => {
                        self.journal_exhausted("No more entries");
                        break;
                    }
                    Err(Errno::EBADMSG) => {
                        self.journal_exhausted("Read bad or partially written entry");
                        break;
                    }
                    Err(e) => {
                        log_error_errno!(e, "Failed to move to next entry in journal");
                        return Upload::Abort;
                    }
                }
            }

            if self.write_entry(&mut buf, size).is_err() {
                return Upload::Abort;
            }
            if buf.is_empty() {
                log_error!("Buffer space is too small to write entry.");
                return Upload::Abort;
            }
            if self.entry_state != EntryState::Done {
                // This means that all available space was used up
                break;
            }
            log_debug!(
                "Entry {} ({}) has been uploaded.",
                self.entries_sent,
                self.current_cursor.as_deref().unwrap_or("n/a")
            );
        }
        self.compress(buf)
    }

    pub fn close_journal_input(&mut self) {
        if self.journal.is_some() {
            log_debug!("Closing journal input.");
            self.event.drop_source(&mut self.input_event);
            self.field = Field::default();
            self.journal = None;
        }
        self.timeout = 0;
    }

    fn process_journal_input(&mut self, skip: u64) -> Result {
        if self.uploading {
            return Ok(());
        }
        let Some(j) = &mut self.journal else {
            return Ok(());
        };
        let r = sd_journal_next_skip(j, skip)
            .map_err(|e| log_error_errno!(e, "Failed to skip to next entry"))?;
        if r < skip {
            return Ok(());
        }

        // have data
        self.entry_state = EntryState::Cursor;
        self.start_upload(Input::Journal);
        Ok(())
    }

    pub fn check_journal_input(&mut self) -> Result {
        if self.input_event.is_some()
            && let Some(j) = &mut self.journal
        {
            match sd_journal_process(j) {
                Ok(JournalEvent::Nop) => return Ok(()),
                Ok(_) => {}
                Err(e) => {
                    log_error_errno!(e, "Failed to process journal");
                    self.close_journal_input();
                    return Err(e);
                }
            }
        }
        self.process_journal_input(1)
    }

    pub fn open_journal_for_upload(
        &mut self,
        mut j: Journal,
        cursor: Option<&str>,
        after_cursor: bool,
        follow: bool,
    ) -> Result {
        sd_journal_set_data_threshold(&mut j, 0);

        if follow {
            use std::os::fd::AsRawFd;
            let fd = sd_journal_get_fd(&mut j)
                .map_err(|e| log_error_errno!(e, "sd_journal_get_fd failed"))?
                .as_raw_fd();
            let events = sd_journal_get_events(&mut j)?;
            self.timeout = if sd_journal_reliable_fd(&mut j)? {
                USEC_INFINITY
            } else {
                JOURNAL_UPLOAD_POLL_TIMEOUT
            };

            let handler = Rc::new(|u: &mut Self, _, _| {
                if u.uploading {
                    return Ok(());
                }
                log_debug!("Detected journal input, checking for new data.");
                u.check_journal_input()
            });
            let id = self
                .event
                .add_io(fd, events as u32, handler)
                .map_err(|e| log_error_errno!(e, "Failed to register input event"))?;
            self.event.set_description(id, "journal-input");
            self.input_event = Some(id);

            let timeout = if self.timeout == USEC_INFINITY {
                -1
            } else {
                self.timeout as i64
            };
            log_debug!("Listening for journal events on fd:{fd}, timeout {timeout}");
        } else {
            log_debug!("Not listening for journal events.");
        }

        if let Some(cursor) = cursor {
            sd_journal_seek_cursor(&mut j, cursor)
                .map_err(|e| log_error_errno!(e, "Failed to seek to cursor {cursor}"))?;
        }

        self.journal = Some(j);
        self.process_journal_input(u64::from(after_cursor))
    }
}
