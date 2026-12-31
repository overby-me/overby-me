//! A member as it is read from an archive, with what its extended header says about it.

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Deref;

use tar::{Entry, EntryType, Header};

const BLOCK: u64 = 512;

/// The header with the values that count.
#[derive(Clone)]
pub struct Stored {
    header: Header,
    /// The time, if it is in the extended header.
    seconds: Option<i64>,
    pub nanoseconds: Option<u32>,
    user: Option<Vec<u8>>,
    group: Option<Vec<u8>>,
}

impl Stored {
    /// Since 1970, or before it.
    pub fn seconds(&self) -> i64 {
        self.seconds
            .unwrap_or_else(|| self.header.mtime().unwrap_or(0) as i64)
    }

    pub fn username_bytes(&self) -> Option<&[u8]> {
        self.user
            .as_deref()
            .or_else(|| self.header.username_bytes())
    }

    pub fn groupname_bytes(&self) -> Option<&[u8]> {
        self.group
            .as_deref()
            .or_else(|| self.header.groupname_bytes())
    }
}

impl From<Header> for Stored {
    fn from(header: Header) -> Self {
        Self {
            header,
            seconds: None,
            nanoseconds: None,
            user: None,
            group: None,
        }
    }
}

impl Deref for Stored {
    type Target = Header;

    fn deref(&self) -> &Header {
        &self.header
    }
}

/// Where the parts of a file are that are no holes. In the archive one follows the other.
struct Map {
    parts: Vec<(u64, u64)>,
    index: usize,
}

pub struct Member<'a, R: Read> {
    entry: Entry<'a, R>,
    stored: Stored,
    name: Vec<u8>,
    size: u64,
    map: Option<Map>,
    /// In the file.
    position: u64,
}

impl<'a, R: Read> Deref for Member<'a, R> {
    type Target = Entry<'a, R>;

    fn deref(&self) -> &Entry<'a, R> {
        &self.entry
    }
}

fn corrupt() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Malformed extended header")
}

impl<'a, R: Read> Member<'a, R> {
    pub fn open(mut entry: Entry<'a, R>) -> io::Result<Self> {
        let mut stored = Stored::from(entry.header().clone());
        let mut name = entry.path_bytes().into_owned();
        let mut size = entry.size();
        // Of a file with holes: the numbers of its map, and its version if that is in the content.
        let mut numbers: Vec<u64> = Vec::new();
        let (mut is_sparse, mut is_map_in_content) = (false, false);
        for record in entry.pax_extensions()?.into_iter().flatten() {
            let record = record?;
            let Ok(keyword) = record.key() else { continue };
            let bytes = record.value_bytes();
            let number = || {
                record
                    .value()
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(corrupt)
            };
            match keyword {
                "uid" => stored.header.set_uid(number()?),
                "gid" => stored.header.set_gid(number()?),
                "uname" => stored.user = Some(bytes.to_vec()),
                "gname" => stored.group = Some(bytes.to_vec()),
                "mtime" => {
                    let value = record.value().map_err(|_| corrupt())?;
                    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
                    let mut seconds: i64 = whole.parse().map_err(|_| corrupt())?;
                    let digits = format!("{fraction:0<9.9}");
                    let mut nanoseconds: u32 = digits.parse().map_err(|_| corrupt())?;
                    if whole.starts_with('-') && nanoseconds > 0 {
                        // `-1.5` is half a second after -2.
                        (seconds, nanoseconds) = (seconds - 1, 1_000_000_000 - nanoseconds);
                    }
                    stored.seconds = Some(seconds);
                    stored.nanoseconds = Some(nanoseconds);
                }
                "GNU.sparse.name" => name = bytes.to_vec(),
                "GNU.sparse.size" | "GNU.sparse.realsize" => {
                    size = number()?;
                    is_sparse = true;
                }
                "GNU.sparse.major" => is_map_in_content = number()? > 0,
                "GNU.sparse.offset" | "GNU.sparse.numbytes" => numbers.push(number()?),
                "GNU.sparse.map" => {
                    let list = record.value().map_err(|_| corrupt())?;
                    let list: Result<_, _> = list.split(',').map(str::parse).collect();
                    numbers = list.map_err(|_| corrupt())?;
                }
                _ => {}
            }
        }
        if is_map_in_content {
            numbers = read_map(&mut entry)?;
        }
        if stored.header.entry_type() != EntryType::GNUSparse {
            stored.header.set_size(size);
        }
        let map = is_sparse.then(|| Map {
            parts: numbers
                .chunks_exact(2)
                .map(|pair| (pair[0], pair[1]))
                .collect(),
            index: 0,
        });
        // Each part starts behind the one before it, and none is outside of the file.
        let ends = map
            .iter()
            .flat_map(|map| &map.parts)
            .try_fold(0, |end, (start, length)| {
                start
                    .checked_add(*length)
                    .filter(|next| *start >= end && *next <= size)
            });
        ends.ok_or_else(corrupt)?;
        Ok(Self {
            entry,
            stored,
            name,
            size,
            map,
            position: 0,
        })
    }

    pub fn header(&self) -> &Stored {
        &self.stored
    }

    pub fn path_bytes(&self) -> &[u8] {
        &self.name
    }

    /// Of the file, with its holes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// With holes.
    pub fn is_sparse(&self) -> bool {
        self.map.is_some() || self.stored.entry_type() == EntryType::GNUSparse
    }

    /// Writes the content, but nothing for the holes of a file that had some.
    pub fn copy_to(&mut self, file: &mut std::fs::File) -> io::Result<()> {
        if !self.is_sparse() {
            return io::copy(self, file).map(drop);
        }
        let mut block = Vec::new();
        loop {
            block.clear();
            self.by_ref().take(8 * BLOCK).read_to_end(&mut block)?;
            if block.is_empty() {
                break;
            }
            if block.iter().all(|byte| *byte == 0) {
                file.seek(SeekFrom::Current(block.len() as i64))?;
            } else {
                file.write_all(&block)?;
            }
        }
        file.set_len(self.size)
    }
}

/// The map of version 1.0: how many parts, then where each one is and how long, a line for each number.
fn read_map(content: &mut impl Read) -> io::Result<Vec<u64>> {
    let mut numbers = Vec::new();
    let mut text = Vec::new();
    loop {
        let start = text.len();
        content.by_ref().take(BLOCK).read_to_end(&mut text)?;
        if text.len() - start != BLOCK as usize {
            return Err(corrupt());
        }
        while let Some(end) = text.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = text.drain(..=end).collect();
            let number = str::from_utf8(&line[..end])
                .ok()
                .and_then(|line| line.parse::<u64>().ok());
            numbers.push(number.ok_or_else(corrupt)?);
            if numbers[0].checked_mul(2) == Some(numbers.len() as u64 - 1) {
                return Ok(numbers.split_off(1));
            }
        }
    }
}

impl<R: Read> Read for Member<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(map) = &mut self.map else {
            return self.entry.read(buf);
        };
        loop {
            let (start, length) = map.parts.get(map.index).copied().unwrap_or((self.size, 0));
            if self.position < start {
                let hole = (start - self.position).min(buf.len() as u64);
                buf[..hole as usize].fill(0);
                self.position += hole;
                return Ok(hole as usize);
            }
            let left = start + length - self.position;
            if left > 0 && !buf.is_empty() {
                let wanted = left.min(buf.len() as u64) as usize;
                let count = self.entry.read(&mut buf[..wanted])?;
                if count == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.position += count as u64;
                return Ok(count);
            }
            if map.index >= map.parts.len() || buf.is_empty() {
                return Ok(0);
            }
            map.index += 1;
            // The next part starts with a block of its own.
            if map.index < map.parts.len() {
                let padding = length.next_multiple_of(BLOCK) - length;
                io::copy(&mut self.entry.by_ref().take(padding), &mut io::sink())?;
            }
        }
    }
}
