//! The journal export format, read from a file descriptor or pushed by the caller.

use std::ops::Range;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};

use sd_basic::errno::{errno_is_disconnect, errno_is_transient};
use sd_basic::escape::cescape_char;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::LOG_DEBUG;
use sd_basic::parse_util::safe_atou64;
use sd_basic::string_util::cellescape;
use sd_basic::time::DualTimestamp;
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_full_errno_field, log_notice,
    log_warning, log_warning_errno,
};

use crate::journal_def::{DATA_SIZE_MAX, ENTRY_SIZE_MAX};
use crate::journal_file::{journal_field_valid, valid_monotonic, valid_realtime};

const LINE_CHUNK: usize = 8 * 1024;
/// How many fields an entry can have, `IOV_MAX` of the kernel.
const IOV_MAX: usize = 1024;
const CELLESCAPE_DEFAULT_LENGTH: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    /// waiting to read, or reading line
    #[default]
    Line,
    /// reading binary data header
    DataStart,
    /// reading binary data
    Data,
    /// expecting newline
    DataFinish,
    Eof,
}

#[derive(Debug)]
pub enum ImporterFd {
    /// Read by the importer, and closed with it.
    Owned(OwnedFd),
    /// Never read or closed: the caller calls [`JournalImporter::push_data`].
    Passive(RawFd),
}

/// Upstream's functions `journal_importer_*()` are its methods.
#[derive(Debug)]
pub struct JournalImporter {
    fd: ImporterFd,
    pub name: Option<String>,

    /// What is filled. The spare capacity is where read() writes to.
    buf: Vec<u8>,
    /// offset to the beginning of live data in the buffer
    offset: usize,
    /// number of bytes since the beginning of data without a newline
    scanned: usize,

    /// used for binary fields: the field name length
    field_len: usize,
    /// and the size of the binary data chunk being processed
    data_size: usize,

    /// The fields of the entry that is being read, as positions in the buffer.
    fields: Vec<Range<usize>>,

    state: State,
    pub ts: DualTimestamp,
    pub boot_id: Id128,
}

impl JournalImporter {
    pub fn new(fd: ImporterFd, name: Option<String>) -> Self {
        Self {
            fd,
            name,
            buf: Vec::new(),
            offset: 0,
            scanned: 0,
            field_len: 0,
            data_size: 0,
            fields: Vec::new(),
            state: State::default(),
            ts: DualTimestamp::NULL,
            boot_id: Id128::default(),
        }
    }

    pub fn fd(&self) -> RawFd {
        match &self.fd {
            ImporterFd::Owned(fd) => fd.as_raw_fd(),
            ImporterFd::Passive(fd) => *fd,
        }
    }

    /// The fields of the entry, `FIELD=value`, once [`Self::process_data`] returned true.
    pub fn iovw(&self) -> Vec<&[u8]> {
        self.fields.iter().map(|r| &self.buf[r.clone()]).collect()
    }

    pub fn eof(&self) -> bool {
        self.state == State::Eof
    }

    pub fn bytes_remaining(&self) -> usize {
        self.buf.len()
    }

    /// `GREEDY_REALLOC()`, for `size` bytes in total.
    fn realloc_buffer(&mut self, size: usize) -> Result {
        if self.buf.capacity() >= size {
            return Ok(());
        }
        let additional = (size * 2).max(64) - self.buf.len();
        self.buf
            .try_reserve_exact(additional)
            .ok()
            .ok_or(Errno::ENOMEM)
    }

    /// Returns false at the end of the file.
    fn read(&mut self) -> Result<bool> {
        let fd = self.fd();
        let spare = self.buf.spare_capacity_mut();
        let size = spare.len();
        // SAFETY: the kernel writes at most `size` bytes into the spare capacity.
        let n = match Errno::result(unsafe { libc::read(fd, spare.as_mut_ptr().cast(), size) }) {
            Ok(n) => n as usize,
            Err(e) if errno_is_disconnect(e) => {
                let name = self.name.as_deref().unwrap_or("n/a");
                log_full_errno_field!(LOG_DEBUG, e, "Got disconnect for importer {name}.");
                return Ok(false);
            }
            Err(e) => {
                if !errno_is_transient(e) {
                    log_error_errno!(e, "read({fd}, ..., {size})");
                }
                return Err(e);
            }
        };
        // SAFETY: that many bytes were just written.
        unsafe { self.buf.set_len(self.buf.len() + n) };
        Ok(n > 0)
    }

    /// `None` at the end of the file.
    fn get_line(&mut self) -> Result<Option<Range<usize>>> {
        let end = loop {
            let start = self.scanned.max(self.offset);
            if let Some(n) = self.buf[start..].iter().position(|c| *c == b'\n') {
                break start + n + 1;
            }

            self.scanned = self.buf.len();
            if self.scanned as u64 >= DATA_SIZE_MAX {
                log_warning!("Entry is bigger than {DATA_SIZE_MAX} bytes.");
                return Err(Errno::ENOBUFS);
            }

            if matches!(self.fd, ImporterFd::Passive(_)) {
                // we have to wait for some data to come to us
                return Err(Errno::EAGAIN);
            }

            // We know that `filled` is at most DATA_SIZE_MAX, so if we reallocate it, we'll increase the
            // size at least a bit.
            const { assert!(DATA_SIZE_MAX < ENTRY_SIZE_MAX, "no room to grow") };
            if self.buf.capacity() - self.buf.len() < LINE_CHUNK {
                self.realloc_buffer((self.buf.len() + LINE_CHUNK).min(ENTRY_SIZE_MAX as usize))
                    .map_err(log_oom)?;
            }

            if !self.read()? {
                return Ok(None);
            }
        };

        let line = self.offset..end;
        self.offset = end;
        Ok(Some(line))
    }

    /// Where `size` bytes are, `None` if the file ends before.
    fn fill_fixed_size(&mut self, size: usize) -> Result<Option<usize>> {
        while self.buf.len() - self.offset < size {
            if matches!(self.fd, ImporterFd::Passive(_)) {
                // we have to wait for some data to come to us
                return Err(Errno::EAGAIN);
            }
            self.realloc_buffer(self.offset + size).map_err(log_oom)?;
            if !self.read()? {
                return Ok(None);
            }
        }
        let data = self.offset;
        self.offset += size;
        Ok(Some(data))
    }

    fn get_data_size(&mut self) -> Result<bool> {
        let Some(data) = self.fill_fixed_size(size_of::<u64>())? else {
            return Ok(false);
        };
        let size = u64::from_le_bytes(std::array::from_fn(|i| self.buf[data + i]));

        self.data_size = size as usize;
        if size > DATA_SIZE_MAX {
            log_warning!(
                "Stream declares field with size {size} > DATA_SIZE_MAX = {DATA_SIZE_MAX}"
            );
            return Err(Errno::EINVAL);
        }
        if size == 0 {
            log_warning!("Binary field with zero length");
        }
        Ok(true)
    }

    fn get_data_newline(&mut self) -> Result<bool> {
        let Some(data) = self.fill_fixed_size(1)? else {
            return Ok(false);
        };
        if self.buf[data] != b'\n' {
            let mut c = String::new();
            cescape_char(self.buf[data], &mut c);
            log_warning!("Expected newline, got '{c}'");
            return Err(Errno::EINVAL);
        }
        Ok(true)
    }

    /// Whether that was all there is to do about this line.
    fn process_special_field(&mut self, line: Range<usize>) -> Result<bool> {
        let line = &self.buf[line];
        if [&b"__CURSOR="[..], b"__SEQNUM=", b"__SEQNUM_ID="]
            .iter()
            .any(|p| line.starts_with(p))
        {
            // ignore __CURSOR=, __SEQNUM=, __SEQNUM_ID= which we cannot replicate
            return Ok(true);
        }

        // These are strings, which end at the first NUL.
        let string = |value: &[u8]| {
            let end = value.iter().position(|c| *c == 0).unwrap_or(value.len());
            String::from_utf8_lossy(&value[..end]).into_owned()
        };

        if let Some(value) = line.strip_prefix(b"__REALTIME_TIMESTAMP=") {
            let x = safe_atou64(&string(value)).map_err(|e| {
                let value = cellescape(string(value), CELLESCAPE_DEFAULT_LENGTH);
                log_warning_errno!(e, "Failed to parse __REALTIME_TIMESTAMP '{value}'")
            })?;
            if !valid_realtime(x) {
                log_warning!("__REALTIME_TIMESTAMP out of range, ignoring: {x}");
                return Err(Errno::ERANGE);
            }
            self.ts.realtime = x;
            return Ok(true);
        }

        if let Some(value) = line.strip_prefix(b"__MONOTONIC_TIMESTAMP=") {
            let x = safe_atou64(&string(value)).map_err(|e| {
                let value = cellescape(string(value), CELLESCAPE_DEFAULT_LENGTH);
                log_warning_errno!(e, "Failed to parse __MONOTONIC_TIMESTAMP '{value}'")
            })?;
            if !valid_monotonic(x) {
                log_warning!("__MONOTONIC_TIMESTAMP out of range, ignoring: {x}");
                return Err(Errno::ERANGE);
            }
            self.ts.monotonic = x;
            return Ok(true);
        }

        // Just a single underline, but it needs special treatment too.
        if let Some(value) = line.strip_prefix(b"_BOOT_ID=") {
            self.boot_id = sd_id128_from_string(&string(value)).map_err(|e| {
                let value = cellescape(string(value), CELLESCAPE_DEFAULT_LENGTH);
                log_warning_errno!(e, "Failed to parse _BOOT_ID '{value}'")
            })?;
            // store the field in the usual fashion too
            return Ok(false);
        }

        if let Some(value) = line.strip_prefix(b"__") {
            let value = cellescape(string(value), CELLESCAPE_DEFAULT_LENGTH);
            log_notice!("Unknown dunder line __{value}, ignoring.");
            return Ok(true);
        }

        Ok(false)
    }

    /// `iovw_put()`
    fn put(&mut self, field: Range<usize>) -> Result {
        if self.fields.len() >= IOV_MAX {
            return Err(Errno::E2BIG);
        }
        self.fields.push(field);
        Ok(())
    }

    fn ignore_invalid_field(&self, name: Range<usize>) {
        let name = &self.buf[name];
        log_debug!(
            "Ignoring invalid field: \"{}\"",
            cellescape(&name[..name.len().min(64)], 64)
        );
    }

    fn process_line(&mut self, line: Range<usize>) -> Result<bool> {
        if line.len() == 1 {
            // Received empty line, event is ready
            return Ok(true);
        }

        // MESSAGE=xxx\n
        // or
        // COREDUMP\n
        // LLLLLLLL0011223344...\n
        let chomped = line.start..line.end - 1;
        if let Some(sep) = self.buf[line.clone()].iter().position(|c| *c == b'=') {
            let name = line.start..line.start + sep;
            if !journal_field_valid(&self.buf[name.clone()], true) {
                self.ignore_invalid_field(name);
                return Ok(false);
            }
            if !self.process_special_field(chomped.clone())? {
                self.put(chomped)?;
            }
        } else {
            if !journal_field_valid(&self.buf[chomped.clone()], true) {
                self.ignore_invalid_field(chomped);
                return Ok(false);
            }

            self.buf[line.end - 1] = b'=';
            self.field_len = line.len();
            self.state = State::DataStart;
            // we cannot put the field in iovec until we have all data
        }
        Ok(false)
    }

    /// Whether there is an entry, see [`Self::iovw`]. Not to be called after [`Self::eof`].
    /// `EAGAIN` if more data has to come first.
    pub fn process_data(&mut self) -> Result<bool> {
        match self.state {
            State::Line => match self.get_line()? {
                Some(line) => return self.process_line(line),
                None => self.state = State::Eof,
            },

            State::DataStart => {
                self.state = match self.get_data_size()? {
                    false => State::Eof,
                    true if self.data_size > 0 => State::Data,
                    true => State::DataFinish,
                }
            }

            State::Data => match self.fill_fixed_size(self.data_size)? {
                None => self.state = State::Eof,
                Some(data) => {
                    // The name takes the place of the size, right before the data.
                    let field = data - size_of::<u64>() - self.field_len;
                    self.buf
                        .copy_within(field..field + self.field_len, field + size_of::<u64>());
                    self.put(field + size_of::<u64>()..data + self.data_size)?;
                    self.state = State::DataFinish;
                }
            },

            State::DataFinish => {
                if self.get_data_newline()? {
                    self.data_size = 0;
                    self.state = State::Line;
                } else {
                    self.state = State::Eof;
                }
            }

            // Whoever calls this after the end of the file made a mistake.
            State::Eof => return Err(Errno::EINVAL),
        }
        Ok(false)
    }

    pub fn push_data(&mut self, data: &[u8]) -> Result {
        if self.eof() {
            return Err(Errno::EINVAL);
        }
        self.realloc_buffer(self.buf.len() + data.len()).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to store received data of size {} (in addition to existing {} bytes with {} filled)",
                data.len(),
                self.buf.capacity(),
                self.buf.len()
            )
        })?;
        self.buf.extend_from_slice(data);
        Ok(())
    }

    /// Drops the entry that was returned last.
    pub fn drop_iovw(&mut self) {
        self.fields.clear();

        // possibly reset buffer position
        let remain = self.buf.len() - self.offset;
        if remain == 0 {
            self.buf.clear();
            (self.offset, self.scanned) = (0, 0);
        } else if self.offset > self.buf.capacity() - self.buf.len() && self.offset > remain {
            self.buf.drain(..self.offset);
            (self.offset, self.scanned) = (0, 0);
        }

        let old_size = self.buf.capacity();
        let mut target = old_size;
        while target > 16 * LINE_CHUNK && self.buf.len() < target / 2 {
            target /= 2;
        }
        if target < old_size {
            self.buf.shrink_to(target);
            log_debug!("Reallocated buffer from {old_size} to {target} bytes");
        }
    }
}

/// `journal_importer_cleanup()`
impl Drop for JournalImporter {
    fn drop(&mut self) {
        if let ImporterFd::Owned(fd) = &self.fd {
            log_debug!(
                "Closing {} (fd={})",
                self.name.as_deref().unwrap_or("importer"),
                fd.as_raw_fd()
            );
        }
    }
}

fn log_oom(e: Errno) -> Errno {
    log_error!("Out of memory.");
    e
}

#[cfg(test)]
#[path = "tests/journal_importer.rs"]
mod tests;
