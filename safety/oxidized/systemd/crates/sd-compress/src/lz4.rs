use std::hash::Hasher;
use std::io::Write;
use std::ops::Range;

use lz4_flex::frame::{BlockMode, BlockSize, FrameEncoder, FrameInfo};
use sd_basic::{Errno, Result};
use twox_hash::XxHash32;

use super::lz4_hc;
use super::window::{Block, SLACK, Window};
use super::{Decoder, Encoder, Step, fill};

const MIN_MATCH: usize = 4;
/// The end of a block consists of at least that many literals.
const LAST_LITERALS: usize = 5;
/// No match starts in the last bytes of a block.
const MF_LIMIT: usize = 12;
/// What 14 literals and a match take at most, and so much more that the end of the block does not matter.
const SHORT_INPUT: usize = 24;
const SHORT_OUTPUT: usize = 14 + 14 + MIN_MATCH + MF_LIMIT;
/// How far back a match can be.
const WINDOW: usize = 64 * 1024;

/// Appends what the block `src` contains to `out`. It is an error if there is more than fits, unless `PARTIAL`.
#[inline(never)]
fn decompress_block<'a, const PARTIAL: bool>(src: &[u8], out: Block<'a>) -> Option<Block<'a>> {
    let mut out = out.into_registers();
    let mut ip = 0;
    loop {
        let token = *src.get(ip)?;
        ip += 1;

        // By far the most common case is a short one, not close to any end: then all that has to be checked is the offset.
        if token < 0xf0
            && token & 15 != 15
            && out.room() >= SHORT_OUTPUT
            && let Some(next) = src.get(ip..).and_then(|s| s.first_chunk::<SHORT_INPUT>())
        {
            let literals = usize::from(token >> 4);
            out.append_short(next, literals);
            let offset = u16::from_le_bytes([next[literals & 15], next[(literals & 15) + 1]]);
            ip += literals + 2;
            out.copy_short(offset.into(), usize::from(token & 15) + MIN_MATCH)?;
            continue;
        }

        let mut literals = usize::from(token >> 4);
        if literals == 15 {
            literals = long_length(src, &mut ip)?;
        }
        let possible = literals.min(src.len() - ip).min(out.room());
        if possible < literals && !PARTIAL {
            return None;
        }
        out.append_start(&src[ip..], possible)?;
        ip += possible;
        if ip == src.len() || (PARTIAL && out.room() == 0) {
            return Some(out);
        }
        if !PARTIAL && (out.room() < MF_LIMIT || src.len() - ip < 2 + 1 + LAST_LITERALS) {
            return None;
        }

        let offset = usize::from(u16::from_le_bytes(*src.get(ip..)?.first_chunk()?));
        ip += 2;
        let mut n = usize::from(token & 15) + MIN_MATCH;
        if n == 15 + MIN_MATCH {
            n = long_length(src, &mut ip)?.checked_add(MIN_MATCH)?;
        }
        if PARTIAL {
            n = n.min(out.room());
        } else if n > out.room() - LAST_LITERALS {
            return None;
        }
        out.copy(offset, n)?;
    }
}

/// 15, and all the bytes up to one that is not 255.
fn long_length(src: &[u8], ip: &mut usize) -> Option<usize> {
    let mut n = 15;
    loop {
        let b = *src.get(*ip)?;
        *ip += 1;
        n = usize::checked_add(n, b.into())?;
        if b != 255 {
            return Some(n);
        }
    }
}

/// A block with the size of the content in front, in 8 bytes. From level 1 on it takes longer, and is smaller.
pub fn compress_blob(src: &[u8], level: i32) -> Result<Vec<u8>> {
    if src.len() < 9 {
        return Err(Errno::ENOBUFS);
    }
    if src.len() > i32::MAX as usize {
        return Err(Errno::EFBIG);
    }
    if level > 0 {
        let mut dst = (src.len() as u64).to_le_bytes().to_vec();
        lz4_hc::compress(src, level, &mut dst);
        return Ok(dst);
    }
    let mut dst = vec![0; 8 + lz4_flex::block::get_maximum_output_size(src.len())];
    dst[..8].copy_from_slice(&(src.len() as u64).to_le_bytes());
    let n = lz4_flex::block::compress_into(src, &mut dst[8..])
        .ok()
        .ok_or(Errno::ENOBUFS)?;
    dst.truncate(8 + n);
    Ok(dst)
}

fn split_blob(src: &[u8]) -> Result<(u64, &[u8])> {
    let (size, block) = src.split_first_chunk().ok_or(Errno::EBADMSG)?;
    if block.is_empty() {
        return Err(Errno::EBADMSG);
    }
    if block.len() > i32::MAX as usize {
        return Err(Errno::EFBIG);
    }
    Ok((u64::from_le_bytes(*size), block))
}

pub fn decompress_blob(src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    let (size, block) = split_blob(src)?;
    let size = i32::try_from(size).ok().ok_or(Errno::EFBIG)? as usize;
    if dst_max > 0 && size > dst_max {
        return Err(Errno::ENOBUFS);
    }
    // No byte stands for more than 255.
    if size / 255 > block.len() {
        return Err(Errno::EBADMSG);
    }
    let mut dst = Vec::new();
    dst.try_reserve_exact(size + SLACK)
        .ok()
        .ok_or(Errno::ENOMEM)?;
    dst.resize(size + SLACK, 0);
    decompress_block::<false>(block, Block::new(&mut dst))
        .filter(|out| out.room() == 0)
        .ok_or(Errno::EBADMSG)?;
    dst.truncate(size);
    Ok(dst)
}

pub fn decompress_startswith(src: &[u8], prefix: &[u8], extra: u8) -> Result<bool> {
    let (_, block) = split_blob(src)?;
    let mut dst = vec![0; prefix.len() + 1 + SLACK];
    // Too short and corrupted are the same here.
    Ok(
        decompress_block::<true>(block, Block::new(&mut dst)).is_some_and(|out| out.room() == 0)
            && dst.starts_with(prefix)
            && dst[prefix.len()] == extra,
    )
}

const FRAME_MAGIC: u32 = 0x184D_2204;

enum State {
    Header,
    Skip(u64),
    Block,
    /// The end mark is behind us.
    Trailer,
}

struct Frame {
    block_checksums: bool,
    content_size: Option<u64>,
    content_checksum: Option<XxHash32>,
    max_block_size: usize,
}

/// The frame format.
pub struct Lz4 {
    state: State,
    frame: Frame,
    buffer: Vec<u8>,
    window: Window,
    /// Where the window has what the last block contained.
    out: Range<usize>,
}

impl Lz4 {
    pub fn new() -> Self {
        Self {
            state: State::Header,
            frame: Frame {
                block_checksums: false,
                content_size: None,
                content_checksum: None,
                max_block_size: 0,
            },
            buffer: Vec::new(),
            window: Window::new(),
            out: 0..0,
        }
    }

    /// The number of bytes that are needed to go on, or that this header has.
    fn parse_header(&mut self) -> Result<usize> {
        let bad = Errno::EBADMSG;
        let b = &self.buffer;
        let Some(magic) = b.first_chunk() else {
            return Ok(4);
        };
        let magic = u32::from_le_bytes(*magic);
        if magic & 0xFFFF_FFF0 == 0x184D_2A50 {
            if let Some(size) = b.get(4..8) {
                self.state =
                    State::Skip(u32::from_le_bytes([size[0], size[1], size[2], size[3]]).into());
            }
            return Ok(8);
        }
        if magic != FRAME_MAGIC {
            return Err(bad);
        }
        let Some(&[flg, bd]) = b.get(4..6).and_then(|x| x.first_chunk()) else {
            return Ok(7);
        };
        let has_content_size = flg & 1 << 3 != 0;
        let has_dict_id = flg & 1 != 0;
        if flg >> 6 != 1 || flg & 1 << 1 != 0 || bd & 0x8F != 0 || bd >> 4 < 4 {
            return Err(bad);
        }
        let n = 7 + if has_content_size { 8 } else { 0 } + if has_dict_id { 4 } else { 0 };
        if b.len() < n {
            return Ok(n);
        }
        if (XxHash32::oneshot(0, &b[4..n - 1]) >> 8) as u8 != b[n - 1] {
            return Err(bad);
        }
        self.frame = Frame {
            block_checksums: flg & 1 << 4 != 0,
            content_size: b[6..]
                .first_chunk()
                .filter(|_| has_content_size)
                .map(|s| u64::from_le_bytes(*s)),
            content_checksum: (flg & 1 << 2 != 0).then(|| XxHash32::with_seed(0)),
            max_block_size: 1 << (8 + 2 * (bd >> 4)),
        };
        // Blocks may refer to those before them, or not.
        let window = if flg & 1 << 5 == 0 { WINDOW } else { 0 };
        self.window.reset(window, self.frame.max_block_size, None);
        self.state = State::Block;
        Ok(n)
    }

    /// Decodes one block with its size in front and the checksum behind it.
    fn decode_block(&mut self, data: &[u8], uncompressed: bool) -> Option<()> {
        let mut data = &data[4..];
        if self.frame.block_checksums {
            let (d, checksum) = data.split_last_chunk()?;
            if XxHash32::oneshot(0, d) != u32::from_le_bytes(*checksum) {
                return None;
            }
            data = d;
        }
        let mut block = self.window.block(self.frame.max_block_size)?;
        if uncompressed {
            block.append(data)?;
        } else {
            block = decompress_block::<false>(data, block)?;
        }
        self.out = block.written();
        self.window.commit(self.out.clone());
        let out = self.window.get(self.out.clone());
        if let Some(h) = &mut self.frame.content_checksum {
            h.write(out);
        }
        if let Some(n) = &mut self.frame.content_size {
            *n = n.checked_sub(out.len() as u64)?;
        }
        Some(())
    }
}

impl Decoder for Lz4 {
    fn step(&mut self, input: &mut &[u8]) -> Result<Step> {
        loop {
            match self.state {
                State::Header => {
                    let need = self.parse_header()?;
                    if matches!(self.state, State::Header) {
                        if !fill(&mut self.buffer, need, input) {
                            return Ok(Step::NeedInput);
                        }
                    } else {
                        self.buffer.clear();
                    }
                }
                State::Skip(n) => {
                    let k = n.min(input.len() as u64);
                    *input = &input[k as usize..];
                    self.state = State::Skip(n - k);
                    if n > k {
                        return Ok(Step::NeedInput);
                    }
                    self.state = State::Header;
                    return Ok(Step::StreamEnd);
                }
                State::Block => {
                    // Nothing has to be copied if all of it is there.
                    let is_direct = self.buffer.is_empty() && input.len() >= 4;
                    if !is_direct && !fill(&mut self.buffer, 4, input) {
                        return Ok(Step::NeedInput);
                    }
                    let head = if is_direct { *input } else { &self.buffer };
                    let header = head.first_chunk().map_or(0, |b| u32::from_le_bytes(*b));
                    if header == 0 {
                        if is_direct {
                            *input = &input[4..];
                        }
                        self.buffer.clear();
                        if self.frame.content_size.is_some_and(|n| n != 0) {
                            return Err(Errno::EBADMSG);
                        }
                        self.state = State::Trailer;
                        continue;
                    }
                    let size = (header & 0x7FFF_FFFF) as usize;
                    if size > self.frame.max_block_size {
                        return Err(Errno::EBADMSG);
                    }
                    let end = 4 + size + if self.frame.block_checksums { 4 } else { 0 };
                    let uncompressed = header >> 31 != 0;
                    if is_direct && input.len() >= end {
                        let (data, rest) = input.split_at(end);
                        *input = rest;
                        self.decode_block(data, uncompressed)
                    } else {
                        if !fill(&mut self.buffer, end, input) {
                            return Ok(Step::NeedInput);
                        }
                        let mut data = std::mem::take(&mut self.buffer);
                        let r = self.decode_block(&data, uncompressed);
                        data.clear();
                        self.buffer = data;
                        r
                    }
                    .ok_or(Errno::EBADMSG)?;
                    if !self.out.is_empty() {
                        return Ok(Step::Output);
                    }
                }
                State::Trailer => {
                    if let Some(h) = &self.frame.content_checksum {
                        if !fill(&mut self.buffer, 4, input) {
                            return Ok(Step::NeedInput);
                        }
                        if self.buffer != h.finish_32().to_le_bytes() {
                            return Err(Errno::EBADMSG);
                        }
                        self.buffer.clear();
                    }
                    self.state = State::Header;
                    return Ok(Step::StreamEnd);
                }
            }
        }
    }

    fn output(&self) -> &[u8] {
        self.window.get(self.out.clone())
    }
}

pub struct Lz4Encoder(FrameEncoder<Vec<u8>>);

impl Lz4Encoder {
    pub fn new() -> Self {
        let info = FrameInfo::new()
            .block_size(BlockSize::Max256KB)
            .block_mode(BlockMode::Linked);
        Self(FrameEncoder::with_frame_info(info, Vec::new()))
    }
}

impl Encoder for Lz4Encoder {
    fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result {
        self.0.write_all(data).ok().ok_or(Errno::EIO)?;
        out.append(self.0.get_mut());
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result {
        self.0.try_finish().ok().ok_or(Errno::EIO)?;
        out.append(self.0.get_mut());
        Ok(())
    }
}
