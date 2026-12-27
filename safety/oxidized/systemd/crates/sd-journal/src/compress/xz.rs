use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Cursor, Read, Write};
use std::rc::Rc;

use lzma_rust2::filter::bcj::BcjReader;
use lzma_rust2::filter::delta::DeltaReader;
use lzma_rust2::{CheckType, EncodeMode, Lzma2Reader, LzmaOptions, MfType, XzOptions, XzWriter};
use sd_basic::sha256::Sha256;
use sd_basic::{Errno, Result};

use super::{Decoder, Encoder, Step, fill};

const CRC32: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

const CRC64: [u64; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u64;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xC96C_5795_D787_0F42
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

fn crc32(crc: u32, data: &[u8]) -> u32 {
    !data
        .iter()
        .fold(!crc, |c, b| (c >> 8) ^ CRC32[usize::from(c as u8 ^ b)])
}

fn crc64(crc: u64, data: &[u8]) -> u64 {
    !data
        .iter()
        .fold(!crc, |c, b| (c >> 8) ^ CRC64[usize::from(c as u8 ^ b)])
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

fn stream_footer(index_size: usize, check: u8) -> Vec<u8> {
    let mut fields = (index_size as u32 / 4 - 1).to_le_bytes().to_vec();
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

/// What the filters read from. They take running dry for the end.
struct Shared(Rc<RefCell<VecDeque<u8>>>);

impl Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().read(buf)
    }
}

/// The filters other than LZMA2.
struct Filters {
    input: Rc<RefCell<VecDeque<u8>>>,
    reader: Box<dyn Read>,
    /// What went in and did not come out yet.
    pending: usize,
    /// How much of that has to stay behind, for the filters look ahead.
    margin: usize,
}

impl Filters {
    fn new(filters: &[(u64, &[u8])]) -> Option<Self> {
        let input = Rc::new(RefCell::new(VecDeque::new()));
        let mut reader: Box<dyn Read> = Box::new(Shared(input.clone()));
        let mut n_bcj = 0;
        for (id, props) in filters.iter().rev() {
            if *id == 3 {
                let [distance] = props else { return None };
                reader = Box::new(DeltaReader::new(reader, usize::from(*distance) + 1));
                continue;
            }
            let start = match props {
                [] => 0,
                _ if props.len() == 4 => u32::from_le_bytes(*props.first_chunk()?) as usize,
                _ => return None,
            };
            n_bcj += 1;
            reader = match id {
                4 => Box::new(BcjReader::new_x86(reader, start)),
                5 => Box::new(BcjReader::new_ppc(reader, start)),
                6 => Box::new(BcjReader::new_ia64(reader, start)),
                7 => Box::new(BcjReader::new_arm(reader, start)),
                8 => Box::new(BcjReader::new_arm_thumb(reader, start)),
                9 => Box::new(BcjReader::new_sparc(reader, start)),
                10 => Box::new(BcjReader::new_arm64(reader, start)),
                11 => Box::new(BcjReader::new_riscv(reader, start)),
                _ => return None,
            };
        }
        // A branch filter fills its buffer of 4K, hence behind another one it reads more than it is
        // asked for: in that case wait for the end of the block.
        Some(Self {
            input,
            reader,
            pending: 0,
            margin: if n_bcj > 1 { usize::MAX } else { 64 },
        })
    }

    fn run(&mut self, data: &mut Vec<u8>, end: bool) -> Option<()> {
        self.pending += data.len();
        self.input.borrow_mut().extend(data.iter());
        let n = if end {
            self.pending
        } else {
            self.pending.saturating_sub(self.margin)
        };
        data.clear();
        data.resize(n, 0);
        self.reader.read_exact(data).ok()?;
        self.pending -= n;
        Some(())
    }
}

struct Block {
    lzma2: Lzma2Reader<Cursor<Vec<u8>>>,
    filters: Option<Filters>,
    check: Check,
    header_size: u64,
    /// Of the compressed and the uncompressed data, if in the header.
    sizes: (Option<u64>, Option<u64>),
    compressed: u64,
    uncompressed: u64,
}

enum State {
    Header,
    BlockHeader,
    Block(Box<Block>),
    /// The padding and the check.
    BlockEnd(Box<Block>),
    Index,
    Footer(usize),
    /// Between streams, with the number of bytes of padding seen.
    Padding(u64),
}

pub struct Xz {
    /// Whether other streams may follow. A `StreamEnd` is only reported if not.
    concatenated: bool,
    state: State,
    check: u8,
    blocks: Vec<(u64, u64)>,
    buffer: Vec<u8>,
    out: Vec<u8>,
}

impl Xz {
    pub fn new(concatenated: bool) -> Self {
        Self {
            concatenated,
            state: State::Header,
            check: 0,
            blocks: Vec::new(),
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
        // The dictionary is allocated in one piece, without a chance to report failure.
        Vec::<u8>::new()
            .try_reserve_exact(dict_size as usize + 16)
            .ok()?;

        Some(Block {
            lzma2: Lzma2Reader::new(Cursor::new(Vec::new()), dict_size, None),
            filters: if filters.is_empty() {
                None
            } else {
                Some(Filters::new(&filters)?)
            },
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
                    self.blocks.clear();
                    self.buffer.clear();
                    self.state = State::BlockHeader;
                }
                State::BlockHeader => {
                    if !fill(&mut self.buffer, 1, input) {
                        return Some(Step::NeedInput);
                    }
                    if self.buffer[0] == 0 {
                        self.state = State::Index;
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
                    if end {
                        self.buffer.clear();
                    } else {
                        // The reader stops at the end of a chunk if it is not asked for more.
                        self.out.resize(uncompressed, 0);
                        *block.lzma2.inner_mut() = Cursor::new(std::mem::take(&mut self.buffer));
                        block.lzma2.read_exact(&mut self.out).ok()?;
                    }
                    if let Some(f) = &mut block.filters {
                        f.run(&mut self.out, end)?;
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
                    self.blocks.push((
                        block.header_size + block.compressed + check_size as u64,
                        block.uncompressed,
                    ));
                    self.buffer.clear();
                }
                State::Index => {
                    let index = stream_index(&self.blocks);
                    let complete = fill(&mut self.buffer, index.len(), input);
                    if !index.starts_with(&self.buffer) {
                        return None;
                    }
                    if !complete {
                        return Some(Step::NeedInput);
                    }
                    self.buffer.clear();
                    self.state = State::Footer(index.len());
                }
                State::Footer(index_size) => {
                    if !fill(&mut self.buffer, 12, input) {
                        return Some(Step::NeedInput);
                    }
                    if self.buffer != stream_footer(*index_size, self.check) {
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

/// `ENOBUFS` for what is too short to become shorter.
pub fn compress_blob(src: &[u8], level: i32) -> Result<Vec<u8>> {
    let lzma_options = match level {
        ..0 => LzmaOptions::new(
            // 1 MB upstream. It is allocated in full, by whoever reads this, too.
            src.len().next_power_of_two().clamp(4096, 1 << 20) as u32,
            LzmaOptions::LC_DEFAULT,
            LzmaOptions::LP_DEFAULT,
            LzmaOptions::PB_DEFAULT,
            EncodeMode::Fast,
            128,
            MfType::Hc4,
            4,
        ),
        0..=9 => LzmaOptions::with_preset(level as u32),
        _ => return Err(Errno::EINVAL),
    };
    if src.len() < 80 {
        return Err(Errno::ENOBUFS);
    }
    let options = XzOptions {
        lzma_options,
        check_type: CheckType::None,
        block_size: None,
        filters: Vec::new(),
    };
    let compress = || {
        let mut w = XzWriter::new(Vec::new(), options)?;
        w.write_all(src)?;
        w.finish()
    };
    // Nothing but running out of space can go wrong.
    let r: std::io::Result<_> = compress();
    r.ok().ok_or(Errno::ENOBUFS)
}

pub struct XzEncoder {
    writer: Option<XzWriter<Vec<u8>>>,
    empty: bool,
}

impl XzEncoder {
    pub fn new() -> Result<Self> {
        let writer = XzWriter::new(Vec::new(), XzOptions::with_preset(6))
            .ok()
            .ok_or(Errno::EIO)?;
        Ok(Self {
            writer: Some(writer),
            empty: true,
        })
    }
}

impl Encoder for XzEncoder {
    fn write(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        let w = self.writer.as_mut().ok_or(Errno::EIO)?;
        w.write_all(data).ok().ok_or(Errno::EIO)?;
        self.empty = false;
        Ok(std::mem::take(w.inner_mut()))
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        let w = self.writer.take().ok_or(Errno::EIO)?;
        if self.empty {
            // The writer would add a block to the index that is not there.
            let check = CheckType::Crc64 as u8;
            let index = stream_index(&[]);
            return Ok([
                stream_header(check),
                index.clone(),
                stream_footer(index.len(), check),
            ]
            .concat());
        }
        w.finish().ok().ok_or(Errno::EIO)
    }
}
