//! The .xz format, with LZMA2 and the filters of liblzma.

use sd_basic::sha256::Sha256;
use sd_basic::{Errno, Result};

use super::{Decoder, Encoder, Step, fill};
use filters::Filter;
use match_finder::{Finder, Options};

mod decoder;
pub(super) mod encoder;
mod filters;
mod lzma;
mod match_finder;

/// The first table is for one byte, each other for one that is followed by as many bytes as its index says.
const CRC32: [[u32; 256]; 8] = {
    let mut tables = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 * 8 {
        let mut c = if i < 256 {
            i as u32
        } else {
            tables[i / 256 - 1][i % 256]
        };
        let mut k = 0;
        while k < 8 {
            c = (c >> 1) ^ ((c & 1) * 0xEDB8_8320);
            k += 1;
        }
        tables[i / 256][i % 256] = c;
        i += 1;
    }
    tables
};

const CRC64: [[u64; 256]; 8] = {
    let mut tables = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 * 8 {
        let mut c = if i < 256 {
            i as u64
        } else {
            tables[i / 256 - 1][i % 256]
        };
        let mut k = 0;
        while k < 8 {
            c = (c >> 1) ^ ((c & 1) * 0xC96C_5795_D787_0F42);
            k += 1;
        }
        tables[i / 256][i % 256] = c;
        i += 1;
    }
    tables
};

/// Goes on from `crc`, which is 0 at the start.
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let (words, rest) = data.as_chunks::<8>();
    let mut crc = !crc;
    for word in words {
        let x = u64::from_le_bytes(*word) ^ u64::from(crc);
        crc = (0..8).fold(0, |c, i| {
            c ^ CRC32[7 - i][usize::from((x >> (8 * i)) as u8)]
        });
    }
    !rest
        .iter()
        .fold(crc, |c, b| c >> 8 ^ CRC32[0][usize::from(c as u8 ^ b)])
}

fn crc64(crc: u64, data: &[u8]) -> u64 {
    let (words, rest) = data.as_chunks::<8>();
    let mut crc = !crc;
    for word in words {
        let x = u64::from_le_bytes(*word) ^ crc;
        crc = (0..8).fold(0, |c, i| {
            c ^ CRC64[7 - i][usize::from((x >> (8 * i)) as u8)]
        });
    }
    !rest
        .iter()
        .fold(crc, |c, b| c >> 8 ^ CRC64[0][usize::from(c as u8 ^ b)])
}

enum Check {
    /// None, or one that liblzma does not know either and hence does not verify, of that size.
    Unverified(usize),
    Crc32(u32),
    Crc64(u64),
    Sha256(Sha256),
}

impl Check {
    fn new(id: u8) -> Self {
        match id {
            0 => Self::Unverified(0),
            1 => Self::Crc32(0),
            4 => Self::Crc64(0),
            10 => Self::Sha256(Sha256::new()),
            _ => Self::Unverified(4 << ((id - 1) / 3)),
        }
    }

    fn size(&self) -> usize {
        match self {
            Self::Unverified(n) => *n,
            Self::Crc32(_) => 4,
            Self::Crc64(_) => 8,
            Self::Sha256(_) => 32,
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Unverified(_) => {}
            Self::Crc32(c) => *c = crc32(*c, data),
            Self::Crc64(c) => *c = crc64(*c, data),
            Self::Sha256(h) => h.process_bytes(data),
        }
    }

    fn matches(self, value: &[u8]) -> bool {
        match self {
            Self::Unverified(_) => true,
            Self::Crc32(c) => value == c.to_le_bytes(),
            Self::Crc64(c) => value == c.to_le_bytes(),
            Self::Sha256(h) => value == h.finish(),
        }
    }
}

const MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];
const STREAM_HEADER_SIZE: usize = 12;

fn stream_header(check: u8) -> Vec<u8> {
    let mut v = MAGIC.to_vec();
    v.extend_from_slice(&[0, check]);
    v.extend_from_slice(&crc32(0, &[0, check]).to_le_bytes());
    v
}

fn write_vli(v: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        v.push(n as u8 | 0x80);
        n >>= 7;
    }
    v.push(n as u8);
}

/// Of blocks with these unpadded and uncompressed sizes.
fn stream_index(blocks: &[(u64, u64)]) -> Vec<u8> {
    let mut v = vec![0];
    write_vli(&mut v, blocks.len() as u64);
    for (unpadded, uncompressed) in blocks {
        write_vli(&mut v, *unpadded);
        write_vli(&mut v, *uncompressed);
    }
    v.resize(v.len().next_multiple_of(4), 0);
    let crc = crc32(0, &v);
    v.extend_from_slice(&crc.to_le_bytes());
    v
}

/// `backward_size` is that of the index, in units of four bytes and less one.
fn stream_footer(backward_size: u32, check: u8) -> Vec<u8> {
    let mut fields = backward_size.to_le_bytes().to_vec();
    fields.extend_from_slice(&[0, check]);
    let mut v = crc32(0, &fields).to_le_bytes().to_vec();
    v.extend_from_slice(&fields);
    v.extend_from_slice(b"YZ");
    v
}

fn read_vli(b: &mut &[u8]) -> Option<u64> {
    let mut n = 0;
    for i in 0..9 {
        let (byte, rest) = b.split_first()?;
        *b = rest;
        n |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return if *byte == 0 && i > 0 { None } else { Some(n) };
        }
    }
    None
}

struct Block {
    lzma2: decoder::Lzma2,
    /// In the order of decoding.
    filters: Vec<Filter>,
    check: Check,
    header_size: u64,
    /// Of the compressed and the uncompressed data, if in the header.
    sizes: (Option<u64>, Option<u64>),
    compressed: u64,
    uncompressed: u64,
}

/// The sizes of the blocks so far, or those in the index, which have to be the same. As with liblzma it takes no more memory if there are
/// more of them, so what is compared is their hash.
struct Sizes {
    n_blocks: u64,
    hash: Sha256,
}

impl Sizes {
    fn new() -> Self {
        Self {
            n_blocks: 0,
            hash: Sha256::new(),
        }
    }

    fn add(&mut self, unpadded: u64, uncompressed: u64) {
        self.n_blocks += 1;
        for n in [unpadded, uncompressed] {
            self.hash.process_bytes(n.to_le_bytes());
        }
    }
}

/// How far the index was read
struct Index {
    /// So many numbers are still to come, two for each block. `None` if that is not known yet.
    left: Option<u64>,
    /// Of those that were read
    hash: Sha256,
    crc: u32,
    size: u64,
}

impl Index {
    fn new() -> Self {
        let mut this = Self {
            left: None,
            hash: Sha256::new(),
            crc: 0,
            size: 0,
        };
        this.passed(&[0]);
        this
    }

    fn passed(&mut self, data: &[u8]) {
        self.crc = crc32(self.crc, data);
        self.size += data.len() as u64;
    }

    /// Reads more of the index. `false` if there is not enough input, and `None` if it is not the one of these blocks.
    fn read(&mut self, sizes: &Sizes, buffer: &mut Vec<u8>, input: &mut &[u8]) -> Option<bool> {
        while self.left != Some(0) {
            while buffer.last().is_none_or(|b| b & 0x80 != 0) && buffer.len() < 9 {
                if !fill(buffer, buffer.len() + 1, input) {
                    return Some(false);
                }
            }
            let n = read_vli(&mut buffer.as_slice())?;
            self.passed(buffer);
            buffer.clear();
            self.left = Some(match self.left {
                None if n == sizes.n_blocks => 2 * n,
                None => return None,
                Some(left) => {
                    self.hash.process_bytes(n.to_le_bytes());
                    left - 1
                }
            });
        }
        let padding = (self.size.next_multiple_of(4) - self.size) as usize;
        if !fill(buffer, padding + 4, input) {
            return Some(false);
        }
        let (zeros, crc) = buffer.split_last_chunk()?;
        self.passed(zeros);
        let is_right = zeros.iter().all(|b| *b == 0)
            && u32::from_le_bytes(*crc) == self.crc
            && self.hash.clone().finish() == sizes.hash.clone().finish();
        self.size += 4;
        buffer.clear();
        is_right.then_some(true)
    }
}

enum State {
    Header,
    BlockHeader,
    Block(Box<Block>),
    /// The padding and the check.
    BlockEnd(Box<Block>),
    Index(Box<Index>),
    /// What it says about the size of the index
    Footer(u32),
    /// Between streams, with the number of bytes of padding seen.
    Padding(u64),
}

/// `.lzma`, the format before .xz, as `lzma_alone_decoder()` reads it: at most `dst_max` bytes, `EBADMSG` if there are more. What follows
/// the end is ignored.
pub fn decompress_alone(src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    let decode = || {
        let (header, data) = src.split_first_chunk::<13>()?;
        let [props, d0, d1, d2, d3, size @ ..] = header;
        let size = u64::from_le_bytes(*size);
        decoder::Lzma2::new(u32::from_le_bytes([*d0, *d1, *d2, *d3]))?.decode_alone(
            *props,
            data,
            (size != u64::MAX).then_some(size),
            dst_max,
        )
    };
    decode().ok_or(Errno::EBADMSG)
}

pub struct Xz {
    /// Whether other streams may follow. A `StreamEnd` is only reported if not.
    concatenated: bool,
    state: State,
    check: u8,
    blocks: Sizes,
    buffer: Vec<u8>,
    out: Vec<u8>,
}

impl Xz {
    pub fn new(concatenated: bool) -> Self {
        Self {
            concatenated,
            state: State::Header,
            check: 0,
            blocks: Sizes::new(),
            buffer: Vec::new(),
            out: Vec::new(),
        }
    }

    fn parse_block_header(&self) -> Option<Block> {
        let (fields, crc) = self.buffer.split_last_chunk()?;
        if crc32(0, fields) != u32::from_le_bytes(*crc) {
            return None;
        }
        let flags = fields[1];
        if flags & 0x3C != 0 {
            return None;
        }
        let mut b = &fields[2..];
        let compressed = if flags & 0x40 != 0 {
            Some(read_vli(&mut b)?)
        } else {
            None
        };
        let uncompressed = if flags & 0x80 != 0 {
            Some(read_vli(&mut b)?)
        } else {
            None
        };
        if compressed == Some(0) {
            return None;
        }

        let mut filters = Vec::new();
        for _ in 0..=flags & 3 {
            let id = read_vli(&mut b)?;
            let size = usize::try_from(read_vli(&mut b)?).ok()?;
            filters.push((id, b.get(..size)?));
            b = &b[size..];
        }
        if b.iter().any(|b| *b != 0) {
            return None;
        }

        let Some((0x21, [dict])) = filters.pop() else {
            return None;
        };
        let dict_size = match dict {
            0..40 => (2 | u32::from(dict & 1)) << (dict / 2 + 11),
            40 => u32::MAX,
            _ => return None,
        };
        Some(Block {
            lzma2: decoder::Lzma2::new(dict_size)?,
            filters: filters
                .into_iter()
                .rev()
                .map(|(id, props)| Filter::new(id, props))
                .collect::<Option<_>>()?,
            check: Check::new(self.check),
            header_size: self.buffer.len() as u64,
            sizes: (compressed, uncompressed),
            compressed: 0,
            uncompressed: 0,
        })
    }

    /// The number of bytes that a chunk has in all, and what they decompress to.
    fn parse_chunk_header(b: &[u8]) -> Option<(usize, usize)> {
        let be16 = |i: usize| Some(usize::from(u16::from_be_bytes(*b.get(i..)?.first_chunk()?)));
        Some(match *b.first()? {
            0 => (1, 0),
            1 | 2 => {
                let n = be16(1)? + 1;
                (3 + n, n)
            }
            c @ 0x80.. => {
                let props = if c >= 0xC0 { 1 } else { 0 };
                (
                    5 + props + be16(3)? + 1,
                    (usize::from(c & 0x1F) << 16) + be16(1)? + 1,
                )
            }
            _ => return None,
        })
    }

    fn try_step(&mut self, input: &mut &[u8]) -> Option<Step> {
        loop {
            match &mut self.state {
                State::Header => {
                    if !fill(&mut self.buffer, 12, input) {
                        return Some(Step::NeedInput);
                    }
                    let check = self.buffer[7];
                    if check > 15 || self.buffer != stream_header(check) {
                        return None;
                    }
                    if self.concatenated && !matches!(check, 0 | 1 | 4 | 10) {
                        return None;
                    }
                    self.check = check;
                    self.blocks = Sizes::new();
                    self.buffer.clear();
                    self.state = State::BlockHeader;
                }
                State::BlockHeader => {
                    if !fill(&mut self.buffer, 1, input) {
                        return Some(Step::NeedInput);
                    }
                    if self.buffer[0] == 0 {
                        self.buffer.clear();
                        self.state = State::Index(Box::new(Index::new()));
                        continue;
                    }
                    let size = (usize::from(self.buffer[0]) + 1) * 4;
                    if !fill(&mut self.buffer, size, input) {
                        return Some(Step::NeedInput);
                    }
                    self.state = State::Block(Box::new(self.parse_block_header()?));
                    self.buffer.clear();
                }
                State::Block(block) => {
                    if !fill(&mut self.buffer, 1, input) {
                        return Some(Step::NeedInput);
                    }
                    // A chunk that is not compressed can be shorter than the header of one that is.
                    let header_size = match self.buffer[0] {
                        0 => 1,
                        1 | 2 => 3,
                        _ => 5,
                    };
                    if !fill(&mut self.buffer, header_size, input) {
                        return Some(Step::NeedInput);
                    }
                    let (size, uncompressed) = Self::parse_chunk_header(&self.buffer)?;
                    if !fill(&mut self.buffer, size, input) {
                        return Some(Step::NeedInput);
                    }

                    block.compressed += size as u64;
                    block.uncompressed += uncompressed as u64;
                    let too_much = |n: u64, limit: Option<u64>| limit.is_some_and(|l| n > l);
                    if too_much(block.compressed, block.sizes.0)
                        || too_much(block.uncompressed, block.sizes.1)
                    {
                        return None;
                    }

                    let end = uncompressed == 0;
                    self.out.clear();
                    if !end {
                        block.lzma2.decode_chunk(&self.buffer, &mut self.out)?;
                    }
                    self.buffer.clear();
                    for f in &mut block.filters {
                        f.decode(&mut self.out, end);
                    }
                    block.check.update(&self.out);
                    if end {
                        let State::Block(block) = std::mem::replace(&mut self.state, State::Header)
                        else {
                            return None;
                        };
                        self.state = State::BlockEnd(block);
                    }
                    if !self.out.is_empty() {
                        return Some(Step::Output);
                    }
                }
                State::BlockEnd(block) => {
                    let padding =
                        (block.compressed.next_multiple_of(4) - block.compressed) as usize;
                    let check_size = block.check.size();
                    if !fill(&mut self.buffer, padding + check_size, input) {
                        return Some(Step::NeedInput);
                    }
                    let State::BlockEnd(block) =
                        std::mem::replace(&mut self.state, State::BlockHeader)
                    else {
                        return None;
                    };
                    let (padding, check) = self.buffer.split_at(padding);
                    if padding.iter().any(|b| *b != 0)
                        || block.sizes.0.is_some_and(|n| n != block.compressed)
                        || block.sizes.1.is_some_and(|n| n != block.uncompressed)
                        || !block.check.matches(check)
                    {
                        return None;
                    }
                    self.blocks.add(
                        block.header_size + block.compressed + check_size as u64,
                        block.uncompressed,
                    );
                    self.buffer.clear();
                }
                State::Index(index) => {
                    if !index.read(&self.blocks, &mut self.buffer, input)? {
                        return Some(Step::NeedInput);
                    }
                    self.state = State::Footer(u32::try_from(index.size / 4 - 1).ok()?);
                }
                State::Footer(backward_size) => {
                    if !fill(&mut self.buffer, 12, input) {
                        return Some(Step::NeedInput);
                    }
                    if self.buffer != stream_footer(*backward_size, self.check) {
                        return None;
                    }
                    self.buffer.clear();
                    self.state = if self.concatenated {
                        State::Padding(0)
                    } else {
                        State::Header
                    };
                    if !self.concatenated {
                        return Some(Step::StreamEnd);
                    }
                }
                State::Padding(n) => {
                    let zeros = input.iter().take_while(|b| **b == 0).count();
                    *input = &input[zeros..];
                    *n += zeros as u64;
                    if input.is_empty() {
                        return Some(Step::NeedInput);
                    }
                    if *n % 4 != 0 {
                        return None;
                    }
                    self.state = State::Header;
                }
            }
        }
    }
}

impl Decoder for Xz {
    fn step(&mut self, input: &mut &[u8]) -> Result<Step> {
        self.try_step(input).ok_or(Errno::EBADMSG)
    }

    fn output(&self) -> &[u8] {
        &self.out
    }

    fn can_end(&self) -> bool {
        matches!(self.state, State::Padding(n) if n % 4 == 0)
    }
}

/// With nothing about the sizes in it, as the filters are LZMA2 only.
fn block_header(o: &Options) -> Vec<u8> {
    // For a power of two, which all presets have. 40 would be the last one.
    let dict = (o.dict_size.ilog2() as u8).saturating_sub(12) * 2;
    let mut v = vec![2, 0, 0x21, 1, dict, 0, 0, 0];
    let crc = crc32(0, &v);
    v.extend_from_slice(&crc.to_le_bytes());
    v
}

/// `ENOBUFS` for what does not get shorter, or not as short as `max_size`.
pub fn compress_blob(src: &[u8], max_size: usize, level: i32) -> Result<Vec<u8>> {
    let mut options = match level {
        ..0 => Options {
            dict_size: 1 << 20,
            fast: true,
            finder: Finder::Hc4,
            nice_len: 128,
            depth: 4,
        },
        _ => Options::preset(level as usize).ok_or(Errno::EINVAL)?,
    };
    if src.len() < 80 {
        return Err(Errno::ENOBUFS);
    }
    // Upstream leaves it as it is. But the tables are cleared for each blob, and readers have to allocate it.
    let needed = src.len().next_power_of_two().max(1 << 12);
    options.dict_size = options
        .dict_size
        .min(u32::try_from(needed).unwrap_or(u32::MAX));

    let header = block_header(&options);
    let mut out = [stream_header(0), header.clone()].concat();
    encoder::Lzma2::new(&options, Some(src.len())).encode(src, true, &mut out, max_size);
    if out.len() > max_size {
        return Err(Errno::ENOBUFS);
    }
    let unpadded = (out.len() - STREAM_HEADER_SIZE) as u64;
    out.resize(out.len().next_multiple_of(4), 0);
    let index = stream_index(&[(unpadded, src.len() as u64)]);
    out.extend_from_slice(&index);
    out.extend(stream_footer(index.len() as u32 / 4 - 1, 0));
    Ok(out)
}

const CHECK_CRC64: u8 = 4;

/// What `lzma_easy_encoder()` does with the default preset.
pub struct XzEncoder {
    lzma2: encoder::Lzma2,
    /// Only written if there is data.
    block_header: Vec<u8>,
    /// Of the block, with its header.
    compressed: u64,
    uncompressed: u64,
    crc: u64,
    started: bool,
}

impl XzEncoder {
    pub fn new() -> Result<Self> {
        let options = Options::preset(6).ok_or(Errno::EINVAL)?;
        Ok(Self {
            lzma2: encoder::Lzma2::new(&options, None),
            block_header: block_header(&options),
            compressed: 0,
            uncompressed: 0,
            crc: 0,
            started: false,
        })
    }

    fn encode(&mut self, data: &[u8], finish: bool, out: &mut Vec<u8>) {
        let start = out.len();
        out.append(&mut self.block_header);
        self.lzma2.encode(data, finish, out, usize::MAX);
        self.compressed += (out.len() - start) as u64;
        self.uncompressed += data.len() as u64;
        self.crc = crc64(self.crc, data);
    }

    /// The beginning of the stream, if it was not written yet.
    fn start(&mut self, out: &mut Vec<u8>) {
        if !std::mem::replace(&mut self.started, true) {
            out.extend(stream_header(CHECK_CRC64));
        }
    }
}

impl Encoder for XzEncoder {
    fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result {
        self.start(out);
        self.encode(data, false, out);
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result {
        self.start(out);
        let mut blocks = Vec::new();
        if self.uncompressed > 0 {
            self.encode(&[], true, out);
            let padding = self.compressed.next_multiple_of(4) - self.compressed;
            out.extend((0..padding).map(|_| 0));
            out.extend_from_slice(&self.crc.to_le_bytes());
            blocks.push((self.compressed + 8, self.uncompressed));
        }
        let index = stream_index(&blocks);
        out.extend_from_slice(&index);
        out.extend(stream_footer(index.len() as u32 / 4 - 1, CHECK_CRC64));
        Ok(())
    }
}
