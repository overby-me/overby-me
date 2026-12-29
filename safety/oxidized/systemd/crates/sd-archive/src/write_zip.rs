//! `archive_write_set_format_zip.c`: zip with deflate, as Info-ZIP has it on Unix.

use sd_compress::{Compression, Compressor};

use crate::charset::Charset;
use crate::entry::Entry;
use crate::output::Output;
use crate::write::unsupported;
use crate::{Error, Result};

const FLAG_LENGTH_AT_END: u16 = 1 << 3;
const FLAG_UTF8: u16 = 1 << 11;
const STORE: u16 = 0;
const DEFLATE: u16 = 8;
/// The first size, and the offset after the last one, that needs an extension.
const MAX_32: u64 = 0xFFFF_FFFF;
/// What is larger may become too large by compression.
const MAX_UNCOMPRESSED: u64 = 0xFF00_0000;

const GZIP_HEADER: usize = 10;
const GZIP_TRAILER: usize = 8;

/// A raw deflate stream and the checksum of its contents, both of which are what gzip consists of.
struct Deflate {
    compressor: Compressor,
    /// The end of the output so far, which may be the trailer.
    buffer: Vec<u8>,
    header_left: usize,
}

impl Deflate {
    fn new() -> Result<Self> {
        let compressor = Compressor::new(Compression::Gzip)
            .map_err(|_e| Error::from("Can't init deflate compressor"))?;
        Ok(Self {
            compressor,
            buffer: Vec::new(),
            header_left: GZIP_HEADER,
        })
    }

    /// What is ready of the stream.
    fn take(&mut self) -> Vec<u8> {
        let k = self.header_left.min(self.buffer.len());
        self.buffer.drain(..k);
        self.header_left -= k;
        let n = self.buffer.len().saturating_sub(GZIP_TRAILER);
        let rest = self.buffer.split_off(n);
        std::mem::replace(&mut self.buffer, rest)
    }

    fn write(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.compressor
            .write(data, &mut self.buffer)
            .map_err(|_e| Error::from("Compression failed"))?;
        Ok(self.take())
    }

    fn finish(mut self) -> Result<(Vec<u8>, u32)> {
        self.compressor
            .finish(&mut self.buffer)
            .map_err(|_e| Error::from("Compression failed"))?;
        let end = self.take();
        let crc = self.buffer.first_chunk().copied().unwrap_or_default();
        Ok((end, u32::from_le_bytes(crc)))
    }
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |crc, b| {
        (0..8).fold(crc ^ u32::from(*b), |c, _| {
            c >> 1 ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

/// `__archive_unix_to_dos()`: local time from 1980 on, in steps of two seconds.
fn dos_time(t: i64) -> u32 {
    const MIN: u32 = 0x0021_0000;
    const MAX: u32 = 0xFF9F_BF7D;
    // SAFETY: the structure is plain data.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both have the right type.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() || tm.tm_year < 80 {
        return MIN;
    }
    if tm.tm_year - 80 > 0x7F {
        return MAX;
    }
    let date = (tm.tm_year - 80) << 9 | (tm.tm_mon + 1) << 5 | tm.tm_mday;
    let time = tm.tm_hour << 11 | tm.tm_min << 5 | tm.tm_sec >> 1;
    ((date as u32) << 16 | time as u32).clamp(MIN, MAX)
}

/// Numbers of a record, all in little endian.
#[derive(Default)]
struct Record(Vec<u8>);

impl Record {
    fn new(signature: [u8; 4]) -> Self {
        Self(signature.to_vec())
    }

    fn u16(&mut self, n: u16) -> &mut Self {
        self.0.extend_from_slice(&n.to_le_bytes());
        self
    }

    fn u32(&mut self, n: u32) -> &mut Self {
        self.0.extend_from_slice(&n.to_le_bytes());
        self
    }

    fn u64(&mut self, n: u64) -> &mut Self {
        self.0.extend_from_slice(&n.to_le_bytes());
        self
    }

    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }

    /// The largest number stands for one in an extension.
    fn u32_or_max(&mut self, n: u64) -> &mut Self {
        self.u32(n.min(MAX_32) as u32)
    }
}

/// What the entry needs again at its end, or in the directory.
#[derive(Default)]
struct Current {
    offset: u64,
    version: u16,
    flags: u16,
    method: u16,
    time: u32,
    name: Vec<u8>,
    mode: u32,
    extra: Vec<u8>,
    mtime: Option<i64>,
    crc: u32,
    /// So much may still come.
    left: u64,
    uncompressed: u64,
    compressed: u64,
}

#[derive(Default)]
pub(crate) struct Zip {
    directory: Vec<u8>,
    entries: u64,
    current: Current,
    deflate: Option<Deflate>,
}

impl Zip {
    pub fn write_header(&mut self, out: &mut Output, charset: &Charset, entry: &Entry) -> Result {
        let Some(path) = &entry.pathname else {
            return Err("Can't record entry in zip file without pathname".into());
        };
        let type_ = entry.filetype();
        if !matches!(type_, libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK) {
            return unsupported(entry, "zip");
        }
        if path.is_empty() {
            return Err("ZIP format requires a non-empty pathname".into());
        }
        let mut name = path.clone();
        if type_ == libc::S_IFDIR && !name.ends_with(b"/") {
            name.push(b'/');
        }
        let Ok(name_length) = u16::try_from(name.len()) else {
            return Err("Pathname too long for ZIP format".into());
        };

        let mut e = Current {
            offset: out.position,
            version: 20,
            time: dos_time(entry.mtime.map_or(0, |t| t.0)),
            mode: entry.mode,
            mtime: entry.mtime.map(|t| t.0),
            method: STORE,
            ..Current::default()
        };
        if !name.is_ascii() && matches!(charset, Charset::Utf8) {
            e.flags |= FLAG_UTF8;
        }
        let target = entry.symlink().filter(|_| type_ == libc::S_IFLNK);
        let target = target.unwrap_or_default();
        let mut size = target.len() as u64;
        if type_ == libc::S_IFREG {
            size = entry.size() as u64;
            e.method = DEFLATE;
            e.flags |= FLAG_LENGTH_AT_END;
            e.left = size;
            if size > MAX_UNCOMPRESSED {
                e.version = 45;
            }
        } else {
            e.crc = crc32(target);
            e.uncompressed = size;
            e.compressed = size;
        }

        if entry.uid.is_some() || entry.gid.is_some() {
            let mut ux = Record::default();
            ux.bytes(b"ux\x0b\0\x01\x04")
                .u32(entry.uid.unwrap_or(0) as u32)
                .bytes(b"\x04")
                .u32(entry.gid.unwrap_or(0) as u32);
            e.extra = ux.0;
        }
        let mut local_extra = Record(e.extra.clone());
        let times = [entry.mtime, None, entry.ctime];
        let bits = (0..3).filter(|i| times[*i].is_some());
        let bits = bits.fold(0, |b, i| b | 1u8 << i);
        if bits != 0 {
            let n = 1 + 4 * bits.count_ones() as u16;
            local_extra.bytes(b"UT").u16(n).bytes(&[bits]);
            for t in times.into_iter().flatten() {
                local_extra.u32(t.0 as u32);
            }
        }
        if size > MAX_32 {
            // Empty, a hint that the sizes at the end have 64 bits.
            local_extra.u16(1).u16(0);
        }

        let mut h = Record::new(*b"PK\x03\x04");
        h.u16(e.version).u16(e.flags).u16(e.method).u32(e.time);
        if e.flags & FLAG_LENGTH_AT_END == 0 {
            h.u32(e.crc).u32(size as u32).u32(size as u32);
        } else {
            h.bytes(&[0; 12]);
        }
        h.u16(name_length).u16(local_extra.0.len() as u16);
        h.bytes(&name).bytes(&local_extra.0).bytes(target);
        out.write(&h.0)?;

        e.name = name;
        self.current = e;
        self.deflate = if type_ == libc::S_IFREG {
            Some(Deflate::new()?)
        } else {
            None
        };
        Ok(())
    }

    pub fn write_data(&mut self, out: &mut Output, data: &[u8]) -> Result {
        let e = &mut self.current;
        let n = e.left.min(data.len() as u64);
        let Some(deflate) = self.deflate.as_mut().filter(|_| n > 0) else {
            return Ok(());
        };
        let compressed = deflate.write(&data[..n as usize])?;
        out.write(&compressed)?;
        e.left -= n;
        e.uncompressed += n;
        e.compressed += compressed.len() as u64;
        Ok(())
    }

    pub fn finish_entry(&mut self, out: &mut Output) -> Result {
        let e = &mut self.current;
        if let Some(deflate) = self.deflate.take() {
            let (end, crc) = deflate.finish()?;
            out.write(&end)?;
            e.compressed += end.len() as u64;
            e.crc = crc;

            let mut d = Record::new(*b"PK\x07\x08");
            d.u32(crc);
            if e.compressed > MAX_32 || e.uncompressed > MAX_32 {
                d.u64(e.compressed).u64(e.uncompressed);
            } else {
                d.u32(e.compressed as u32).u32(e.uncompressed as u32);
            }
            out.write(&d.0)?;
        }

        let mut extra = Record(std::mem::take(&mut e.extra));
        if let Some(mtime) = e.mtime {
            extra.bytes(b"UT\x05\0\x01").u32(mtime as u32);
        }
        let mut version = e.version;
        if e.compressed >= MAX_32 || e.uncompressed >= MAX_32 || e.offset > MAX_32 {
            let sizes = [e.uncompressed, e.compressed, e.offset];
            let large = sizes.into_iter().filter(|n| *n >= MAX_32);
            extra.u16(1).u16(8 * large.clone().count() as u16);
            large.for_each(|n| {
                extra.u64(n);
            });
            version = version.max(45);
        }
        let mut h = Record::new(*b"PK\x01\x02");
        h.u16(3 << 8 | e.version).u16(version);
        h.u16(e.flags).u16(e.method).u32(e.time).u32(e.crc);
        h.u32_or_max(e.compressed).u32_or_max(e.uncompressed);
        h.u16(e.name.len() as u16).u16(extra.0.len() as u16);
        // Comment, number of the disk, and internal attributes
        h.bytes(&[0; 6]);
        h.u32(e.mode << 16).u32_or_max(e.offset);
        h.bytes(&e.name).bytes(&extra.0);
        self.directory.extend_from_slice(&h.0);
        self.entries += 1;
        Ok(())
    }

    /// The directory
    pub fn finish(&mut self, out: &mut Output) -> Result {
        let start = out.position;
        out.write(&self.directory)?;
        let end = out.position;
        let size = end - start;
        if size > MAX_32 || start > MAX_32 || self.entries > 0xFFFF {
            let mut d = Record::new(*b"PK\x06\x06");
            d.u64(44).u16(45).u16(45).u64(0);
            d.u64(self.entries).u64(self.entries).u64(size).u64(start);
            d.bytes(b"PK\x06\x07").u32(0).u64(end).u32(1);
            out.write(&d.0)?;
        }
        let entries = self.entries.min(0xFFFF) as u16;
        let mut d = Record::new(*b"PK\x05\x06");
        d.u32(0).u16(entries).u16(entries);
        d.u32_or_max(size).u32_or_max(start).u16(0);
        out.write(&d.0)
    }
}
