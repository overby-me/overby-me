//! `xz -l`: what the index at the end of each stream says about a file. Nothing is unpacked for it.
//!
//! The format is at <https://tukaani.org/xz/xz-file-format.txt>.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::names;

const HEADER_MAGIC: &[u8] = b"\xfd7zXZ\x00";
const FOOTER_MAGIC: &[u8] = b"YZ";
/// Of the header of a stream, and of its footer.
const HEADER_SIZE: u64 = 12;
/// The largest number that the format has.
const LARGEST: u64 = u64::MAX / 2;
const CORRUPT: &str = "Compressed data is corrupt";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    pub streams: u64,
    pub blocks: u64,
    pub compressed: u64,
    pub uncompressed: u64,
    /// One bit for each kind of check.
    pub checks: u16,
}

impl Summary {
    fn add(&self, other: &Self) -> Option<Self> {
        Some(Self {
            streams: self.streams.checked_add(other.streams)?,
            blocks: self.blocks.checked_add(other.blocks)?,
            compressed: self.compressed.checked_add(other.compressed)?,
            uncompressed: self.uncompressed.checked_add(other.uncompressed)?,
            checks: self.checks | other.checks,
        })
    }

    fn row(&self) -> String {
        format!(
            "{:>5} {:>7}  {:>11}  {:>11}  {:>5}  {:<7}",
            self.streams,
            self.blocks,
            size(self.compressed),
            size(self.uncompressed),
            self.ratio(),
            self.check_names(),
        )
    }

    fn ratio(&self) -> String {
        let ratio = self.compressed as f64 / self.uncompressed as f64;
        if self.uncompressed == 0 || ratio > 9.999 {
            return "---".to_string();
        }
        format!("{ratio:.3}")
    }

    fn check_names(&self) -> String {
        let name = |id: u32| match id {
            0 => "None".to_string(),
            1 => "CRC32".to_string(),
            4 => "CRC64".to_string(),
            10 => "SHA-256".to_string(),
            id => format!("Unknown-{id}"),
        };
        let used = (0..16).filter(|id| self.checks & (1 << id) != 0);
        used.map(name).collect::<Vec<_>>().join(",")
    }
}

/// With at most five digits, such as `1234.5 KiB`.
fn size(bytes: u64) -> String {
    if bytes < 10_000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut units = ["KiB", "MiB", "GiB", "TiB"].into_iter().peekable();
    loop {
        let unit = units.next().unwrap_or_default();
        if value <= 9999.9 || units.peek().is_none() {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
}

fn corrupt() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, CORRUPT)
}

fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

fn has_crc32(bytes: &[u8], crc: &[u8]) -> bool {
    crc32(bytes).to_le_bytes() == crc
}

/// A number of the format: seven bits in each byte, and the eighth says that another one follows.
fn number(bytes: &mut &[u8]) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..63).step_by(7) {
        let (first, rest) = bytes.split_first().ok_or_else(corrupt)?;
        *bytes = rest;
        value |= u64::from(first & 0x7f) << shift;
        if first & 0x80 == 0 {
            // A zero at the end would only make it longer.
            return if *first == 0 && shift > 0 {
                Err(corrupt())
            } else {
                Ok(value)
            };
        }
    }
    Err(corrupt())
}

fn read_at<R: Read + Seek>(file: &mut R, position: u64, length: u64) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(position))?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}

/// The blocks of an index: how many, and their sizes packed and unpacked.
fn read_index(index: &[u8]) -> io::Result<(u64, u64, u64)> {
    let (content, crc) = index
        .split_at_checked(index.len().wrapping_sub(4))
        .ok_or_else(corrupt)?;
    if content.first() != Some(&0) || !has_crc32(content, crc) {
        return Err(corrupt());
    }
    let mut rest = &content[1..];
    let count = number(&mut rest)?;
    let (mut packed, mut unpacked) = (0u64, 0u64);
    for _ in 0..count {
        let unpadded = number(&mut rest)?;
        if unpadded < 5 {
            return Err(corrupt());
        }
        let add = |sum: u64, more: u64| sum.checked_add(more).filter(|sum| *sum <= LARGEST);
        packed = add(packed, unpadded.next_multiple_of(4)).ok_or_else(corrupt)?;
        unpacked = add(unpacked, number(&mut rest)?).ok_or_else(corrupt)?;
    }
    if rest.len() > 3 || rest.iter().any(|byte| *byte != 0) {
        return Err(corrupt());
    }
    Ok((count, packed, unpacked))
}

pub fn inspect<R: Read + Seek>(file: &mut R) -> io::Result<Summary> {
    let length = file.seek(SeekFrom::End(0))?;
    let start = read_at(file, 0, length.min(HEADER_SIZE))?;
    let problem = match length {
        0 => Some("File is empty"),
        1..24 => Some("Too small to be a valid .xz file"),
        _ if !start.starts_with(HEADER_MAGIC) => Some("File format not recognized"),
        _ => None,
    };
    if let Some(problem) = problem {
        return Err(io::Error::new(io::ErrorKind::InvalidData, problem));
    }
    let mut summary = Summary {
        compressed: length,
        ..Summary::default()
    };
    // From the end to the start, since the size of the index is after it.
    let mut end = length;
    while end > 0 {
        if end % 4 != 0 || end < 2 * HEADER_SIZE {
            return Err(corrupt());
        }
        let footer = read_at(file, end - HEADER_SIZE, HEADER_SIZE)?;
        if footer[8..] == [0; 4] {
            // Zeros between and after streams, four at a time.
            end -= 4;
            continue;
        }
        let flags = &footer[8..10];
        if &footer[10..] != FOOTER_MAGIC || !has_crc32(&footer[4..10], &footer[..4]) {
            return Err(corrupt());
        }
        let stored = u32::from_le_bytes([footer[4], footer[5], footer[6], footer[7]]);
        let index_size = (u64::from(stored) + 1) * 4;
        let index_start = (end - HEADER_SIZE)
            .checked_sub(index_size)
            .ok_or_else(corrupt)?;
        let (count, packed, unpacked) = read_index(&read_at(file, index_start, index_size)?)?;
        let stream_start = index_start
            .checked_sub(packed)
            .and_then(|at| at.checked_sub(HEADER_SIZE));
        let stream_start = stream_start.ok_or_else(corrupt)?;
        let header = read_at(file, stream_start, HEADER_SIZE)?;
        let is_header = header.starts_with(HEADER_MAGIC)
            && &header[6..8] == flags
            && has_crc32(&header[6..8], &header[8..]);
        if !is_header || flags[0] != 0 || flags[1] > 15 {
            return Err(corrupt());
        }
        let stream = Summary {
            streams: 1,
            blocks: count,
            compressed: 0,
            uncompressed: unpacked,
            checks: 1 << flags[1],
        };
        summary = summary.add(&stream).ok_or_else(corrupt)?;
        if summary.uncompressed > LARGEST {
            return Err(corrupt());
        }
        end = stream_start;
    }
    Ok(summary)
}

/// Whether all of them could be read. Prints the table to `out`, and what is wrong to standard error.
pub fn list_files<W: Write>(paths: &[String], out: &mut W) -> io::Result<bool> {
    if paths.is_empty() {
        eprintln!("xz: --list does not support reading from standard input");
        return Ok(false);
    }
    let mut all_fine = true;
    let mut listed = 0;
    let mut total = Summary::default();
    for path in paths {
        let name = names::printable(path);
        let summary = match File::open(names::to_path(path)).and_then(|mut file| inspect(&mut file))
        {
            Ok(summary) => summary,
            Err(e) => {
                eprintln!("xz: {name}: {e}");
                all_fine = false;
                continue;
            }
        };
        if listed == 0 {
            writeln!(
                out,
                "Strms  Blocks   Compressed Uncompressed  Ratio  Check   Filename"
            )?;
        }
        writeln!(out, "{} {name}", summary.row())?;
        listed += 1;
        total = match total.add(&summary) {
            Some(total) => total,
            None => {
                eprintln!("xz: The total size of the files is too large");
                return Ok(false);
            }
        };
    }
    if listed > 1 {
        writeln!(out, "{}\n{} {listed} files", "-".repeat(79), total.row())?;
    }
    Ok(all_fine)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn packed(content: &[u8]) -> Vec<u8> {
        let mut packed = Vec::new();
        let format = crate::options::Format::Xz;
        crate::codec::compress_stream(content, &mut packed, 6, format, None).unwrap();
        packed
    }

    #[test]
    fn adds_up_streams_with_zeros_between_them() {
        let mut file = packed(b"AAA");
        file.extend([0; 8]);
        file.extend(packed(b"BBBB"));
        file.extend([0; 4]);
        let summary = inspect(&mut Cursor::new(&file)).unwrap();
        let expected = Summary {
            streams: 2,
            blocks: 2,
            compressed: file.len() as u64,
            uncompressed: 7,
            checks: 1 << 4,
        };
        assert_eq!(summary, expected);
    }

    #[test]
    fn refuses_what_is_damaged() {
        let whole = packed(b"hello");
        for end in 0..whole.len() {
            assert!(inspect(&mut Cursor::new(&whole[..end])).is_err(), "{end}");
        }
        // The blocks themselves are not read.
        let index = whole.len() - 20;
        for at in (0..12).chain(index..whole.len()) {
            let mut damaged = whole.clone();
            damaged[at] ^= 1;
            assert!(inspect(&mut Cursor::new(&damaged)).is_err(), "{at}");
        }
    }

    #[test]
    fn writes_sizes_like_xz() {
        for (bytes, text) in [
            (0, "0 B"),
            (9999, "9999 B"),
            (10_000, "9.8 KiB"),
            (10 << 20, "10.0 MiB"),
            (9999 << 20, "9999.0 MiB"),
            (6_148_914_691_236_517_206, "5592405.3 TiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }
}
