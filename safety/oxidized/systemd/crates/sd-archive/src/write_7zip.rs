//! `archive_write_set_format_7zip.c`: 7z, with the contents of all files in one stream of LZMA.
//!
//! What a hard link points to has no place in the format: it becomes an empty file, as with the library.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use sd_compress::{LzmaEncoder, crc32};

use crate::charset::Charset;
use crate::entry::Entry;
use crate::output::{Output, Temporary};
use crate::{Result, until_nul};

const END: u8 = 0x00;
const HEADER: u8 = 0x01;
const MAIN_STREAMS_INFO: u8 = 0x04;
const FILES_INFO: u8 = 0x05;
const PACK_INFO: u8 = 0x06;
const UNPACK_INFO: u8 = 0x07;
const SUB_STREAMS_INFO: u8 = 0x08;
const SIZE: u8 = 0x09;
const CRC: u8 = 0x0a;
const FOLDER: u8 = 0x0b;
const CODERS_UNPACK_SIZE: u8 = 0x0c;
const NUM_UNPACK_STREAM: u8 = 0x0d;
const EMPTY_STREAM: u8 = 0x0e;
const EMPTY_FILE: u8 = 0x0f;
const NAME: u8 = 0x11;
const CTIME: u8 = 0x12;
const ATIME: u8 = 0x13;
const MTIME: u8 = 0x14;
const ATTRIBUTES: u8 = 0x15;
const ENCODED_HEADER: u8 = 0x17;

const LZMA: [u8; 3] = [3, 1, 1];
const CODER_HAS_PROPERTIES: u8 = 0x20;

const ATTRIBUTE_READONLY: u32 = 0x01;
const ATTRIBUTE_DIRECTORY: u32 = 0x10;
const ATTRIBUTE_ARCHIVE: u32 = 0x20;
/// The upper 16 bits are the mode.
const ATTRIBUTE_UNIX: u32 = 0x8000;

type Time = Option<(i64, u32)>;

struct File {
    /// UTF-16 in little endian, with the zero at the end
    name: Vec<u8>,
    size: u64,
    mode: u32,
    mtime: Time,
    ctime: Time,
    atime: Time,
    crc: u32,
}

impl File {
    fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }
}

/// `__archive_unix_to_ntfs()`: tenths of a microsecond since 1601
fn ntfs_time((seconds, nanoseconds): (i64, u32)) -> u64 {
    if seconds < -11_644_473_600 {
        return 0;
    }
    // The library's addition fails for all times before 1970, and this is what it writes then.
    u64::try_from(seconds)
        .ok()
        .and_then(|s| s.checked_add(11_644_473_600)?.checked_mul(10_000_000))
        .and_then(|t| t.checked_add(u64::from(nanoseconds / 100)))
        .unwrap_or(u64::MAX)
}

/// Where a stream is, and how large it is before and after compression.
struct Stream {
    offset: u64,
    packed: u64,
    unpacked: u64,
}

#[derive(Default)]
struct Record(Vec<u8>);

impl Record {
    fn byte(&mut self, b: u8) -> &mut Self {
        self.0.push(b);
        self
    }

    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }

    /// The ones at the start of the first byte say how many bytes follow, in little endian. What is left of the first one has the
    /// highest bits.
    fn number(&mut self, n: u64) -> &mut Self {
        let extra = (0..8).find(|i| n >> (7 * i + 7) == 0).unwrap_or(8);
        let ones = !(0xFFu16 >> extra) as u8;
        let high = n.checked_shr(8 * extra).unwrap_or(0) as u8;
        self.byte(ones | high)
            .bytes(&n.to_le_bytes()[..extra as usize])
    }

    /// The highest of a byte comes first.
    fn bits(&mut self, bits: impl Iterator<Item = bool>) -> &mut Self {
        let bits: Vec<bool> = bits.collect();
        for group in bits.chunks(8) {
            let bits = group.iter().enumerate();
            self.byte(bits.fold(0, |b, (i, is_set)| b | u8::from(*is_set) << (7 - i)));
        }
        self
    }

    /// Ends with the size of the contents, as what comes then depends on what they are.
    fn stream(&mut self, s: &Stream) -> &mut Self {
        self.byte(PACK_INFO).number(s.offset).number(1);
        self.byte(SIZE).number(s.packed).byte(END);
        // One folder, which is not elsewhere, with one coder
        self.byte(UNPACK_INFO).byte(FOLDER).bytes(&[1, 0, 1]);
        self.byte(LZMA.len() as u8 | CODER_HAS_PROPERTIES)
            .bytes(&LZMA)
            .byte(LzmaEncoder::PROPERTIES.len() as u8)
            .bytes(&LzmaEncoder::PROPERTIES);
        self.byte(CODERS_UNPACK_SIZE).number(s.unpacked)
    }

    /// `files` are those that are in the stream.
    fn files_in_stream(&mut self, files: &[File]) {
        self.byte(SUB_STREAMS_INFO);
        // The last one has the rest.
        if let Some((_, others)) = files.split_last().filter(|l| !l.1.is_empty()) {
            self.byte(NUM_UNPACK_STREAM).number(files.len() as u64);
            self.byte(SIZE);
            others.iter().for_each(|f| {
                self.number(f.size);
            });
        }
        self.byte(CRC).byte(1);
        files.iter().for_each(|f| {
            self.bytes(&f.crc.to_le_bytes());
        });
        self.byte(END);
    }

    fn times(&mut self, type_: u8, times: &[Time]) {
        let known = times.iter().flatten().count();
        if known == 0 {
            return;
        }
        let size = 2 + 8 * known as u64;
        self.byte(type_);
        if known == times.len() {
            self.number(size).byte(1);
        } else {
            self.number(size + times.len().div_ceil(8) as u64).byte(0);
            self.bits(times.iter().map(Option::is_some));
        }
        self.byte(0);
        times.iter().flatten().for_each(|t| {
            self.bytes(&ntfs_time(*t).to_le_bytes());
        });
    }

    fn files(&mut self, files: &[File]) {
        let is_empty = |f: &&File| f.size == 0;
        let n = files.len() as u64;
        self.byte(FILES_INFO).number(n);
        let n_empty = files.iter().filter(is_empty).count();
        if n_empty > 0 {
            self.byte(EMPTY_STREAM).number(n.div_ceil(8));
            self.bits(files.iter().map(|f| f.size == 0));
        }
        if files.iter().filter(is_empty).any(|f| !f.is_dir()) {
            self.byte(EMPTY_FILE).number(n_empty.div_ceil(8) as u64);
            self.bits(files.iter().filter(is_empty).map(|f| !f.is_dir()));
        }

        let names: usize = files.iter().map(|f| f.name.len()).sum();
        self.byte(NAME).number(names as u64 + 1).byte(0);
        files.iter().for_each(|f| {
            self.bytes(&f.name);
        });
        self.times(MTIME, &files.iter().map(|f| f.mtime).collect::<Vec<_>>());
        self.times(CTIME, &files.iter().map(|f| f.ctime).collect::<Vec<_>>());
        self.times(ATIME, &files.iter().map(|f| f.atime).collect::<Vec<_>>());

        self.byte(ATTRIBUTES).number(2 + 4 * n).bytes(&[1, 0]);
        for f in files {
            let type_ = if f.is_dir() {
                ATTRIBUTE_DIRECTORY
            } else {
                ATTRIBUTE_ARCHIVE
            };
            let readonly = if f.mode & 0o222 == 0 {
                ATTRIBUTE_READONLY
            } else {
                0
            };
            self.bytes(&(f.mode << 16 | ATTRIBUTE_UNIX | type_ | readonly).to_le_bytes());
        }
        self.byte(END);
    }
}

#[derive(Default)]
pub(crate) struct SevenZip {
    /// Those with contents
    files: Vec<File>,
    empty: Vec<File>,
    /// By length and name. The longest one comes first.
    directories: BTreeMap<Reverse<(usize, Vec<u8>)>, File>,
    encoder: Option<LzmaEncoder>,
    /// The archive without its first 32 bytes, which say where its end is
    temporary: Temporary,
    unpacked: u64,
    /// So much of the current file may still come.
    left: u64,
}

impl SevenZip {
    pub fn write_header(&mut self, charset: &Charset, entry: &Entry) -> Result {
        let mut target = Vec::new();
        let mut size = 0;
        match entry.filetype() {
            libc::S_IFREG => size = entry.size() as u64,
            libc::S_IFLNK => {
                target = charset
                    .encode(until_nul(entry.symlink().unwrap_or_default()))
                    .ok_or("symlink path could not be converted to UTF-8")?;
                size = target.len() as u64;
            }
            _ => {}
        }
        // The library forgets this error for the first file with contents, whose name has other characters then.
        let path = until_nul(entry.pathname.as_deref().unwrap_or_default());
        let name = charset.encode_utf16(path).ok_or(
            "A filename cannot be converted to UTF-16LE;You should disable making Joliet extension",
        )?;
        let name = name.into_iter().chain([0]).flat_map(u16::to_le_bytes);
        let file = File {
            name: name.collect(),
            size,
            mode: entry.mode,
            mtime: entry.mtime,
            ctime: entry.ctime,
            atime: entry.atime,
            crc: 0,
        };

        if file.is_dir() {
            let key = Reverse((file.name.len(), file.name.clone()));
            self.directories.entry(key).or_insert(file);
        } else if file.size == 0 {
            self.empty.push(file);
        } else {
            self.left = file.size;
            self.files.push(file);
        }
        self.write_data(&target)
    }

    pub fn write_data(&mut self, data: &[u8]) -> Result {
        let data = &data[..self.left.min(data.len() as u64) as usize];
        let Some(file) = self.files.last_mut().filter(|_| !data.is_empty()) else {
            return Ok(());
        };
        file.crc = crc32(file.crc, data);
        self.left -= data.len() as u64;
        self.unpacked += data.len() as u64;
        let mut out = Vec::new();
        self.encoder.get_or_insert_default().write(data, &mut out);
        self.temporary.write(&out)
    }

    pub fn finish_entry(&mut self) -> Result {
        const ZEROS: [u8; 1024] = [0; 1024];
        while self.left > 0 {
            self.write_data(&ZEROS)?;
        }
        Ok(())
    }

    /// Where the header is, its size, and its checksum
    fn header(&mut self) -> Result<(u64, u64, u32)> {
        let mut files = std::mem::take(&mut self.files);
        let n_stored = files.len();
        files.append(&mut self.empty);
        files.extend(std::mem::take(&mut self.directories).into_values());
        if files.is_empty() {
            return Ok((0, 0, 0));
        }
        if let Some(encoder) = self.encoder.take() {
            let mut out = Vec::new();
            encoder.finish(&mut out);
            self.temporary.write(&out)?;
        }

        let mut header = Record::default();
        header.byte(HEADER);
        if n_stored > 0 {
            header.byte(MAIN_STREAMS_INFO).stream(&Stream {
                offset: 0,
                packed: self.temporary.size,
                unpacked: self.unpacked,
            });
            header.byte(END).files_in_stream(&files[..n_stored]);
            header.byte(END);
        }
        header.files(&files);
        header.byte(END);

        let mut offset = self.temporary.size;
        // 7z does not compress the header of a single file either.
        if files.len() > 1 {
            let mut packed = Vec::new();
            let mut encoder = LzmaEncoder::default();
            encoder.write(&header.0, &mut packed);
            encoder.finish(&mut packed);
            self.temporary.write(&packed)?;

            let crc = crc32(0, &header.0);
            let stream = Stream {
                offset,
                packed: packed.len() as u64,
                unpacked: header.0.len() as u64,
            };
            header = Record::default();
            header.byte(ENCODED_HEADER).stream(&stream);
            header.byte(CRC).byte(1).bytes(&crc.to_le_bytes());
            header.byte(END).byte(END);
            offset = self.temporary.size;
        }
        self.temporary.write(&header.0)?;
        Ok((offset, header.0.len() as u64, crc32(0, &header.0)))
    }

    pub fn finish(&mut self, out: &mut Output) -> Result {
        let (offset, size, crc) = self.header()?;
        let mut start = Record::default();
        start
            .bytes(&offset.to_le_bytes())
            .bytes(&size.to_le_bytes());
        start.bytes(&crc.to_le_bytes());
        out.write(b"7z\xBC\xAF\x27\x1C\x00\x03")?;
        out.write(&crc32(0, &start.0).to_le_bytes())?;
        out.write(&start.0)?;
        self.temporary.copy(0, self.temporary.size, out)
    }
}
