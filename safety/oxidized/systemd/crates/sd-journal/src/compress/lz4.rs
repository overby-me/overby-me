use std::hash::Hasher;
use std::io::Write;

use lz4_flex::frame::{BlockMode, BlockSize, FrameEncoder, FrameInfo};
use sd_basic::{Errno, Result};
use twox_hash::XxHash32;

use super::{Decoder, Encoder, Step, fill};

const MIN_MATCH: usize = 4;
/// The end of a block consists of at least that many literals.
const LAST_LITERALS: usize = 5;
/// No match starts in the last bytes of a block.
const MF_LIMIT: usize = 12;
/// How far back a match can be.
const WINDOW: usize = 64 * 1024;

/// Appends what the block `src` contains to `dst`, whose previous content is what matches may refer to:
/// at most `capacity` bytes, which is an error if there are more, unless `partial`.
fn decompress_block(src: &[u8], dst: &mut Vec<u8>, capacity: usize, partial: bool) -> Option<()> {
    let end = dst.len() + capacity;
    let mut ip = 0;

    let length = |ip: &mut usize, nibble: u8| {
        let mut n = usize::from(nibble);
        if nibble == 15 {
            loop {
                let b = *src.get(*ip)?;
                *ip += 1;
                n += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        Some(n)
    };

    loop {
        let token = *src.get(ip)?;
        ip += 1;

        let literals = length(&mut ip, token >> 4)?;
        let possible = literals.min(src.len() - ip).min(end - dst.len());
        if possible < literals && !partial {
            return None;
        }
        dst.extend_from_slice(&src[ip..ip + possible]);
        ip += possible;
        if ip == src.len() || (partial && dst.len() == end) {
            return Some(());
        }
        if !partial && (dst.len() + MF_LIMIT > end || ip + 2 + 1 + LAST_LITERALS > src.len()) {
            return None;
        }

        let offset = usize::from(u16::from_le_bytes(*src.get(ip..)?.first_chunk()?));
        ip += 2;
        let mut n = length(&mut ip, token & 15)? + MIN_MATCH;
        if offset == 0 || offset > dst.len() {
            return None;
        }
        if partial {
            n = n.min(end - dst.len());
        } else if n + LAST_LITERALS > end - dst.len() {
            return None;
        }
        let from = dst.len() - offset;
        // A match that overlaps with itself is a repetition.
        while n > 0 {
            let k = n.min(dst.len() - from);
            dst.extend_from_within(from..from + k);
            n -= k;
        }
    }
}

/// A block with the size of the content in front, in 8 bytes.
pub fn compress_blob(src: &[u8]) -> Result<Vec<u8>> {
    if src.len() < 9 {
        return Err(Errno::ENOBUFS);
    }
    if src.len() > i32::MAX as usize {
        return Err(Errno::EFBIG);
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
    let mut dst = Vec::new();
    dst.try_reserve_exact(size).ok().ok_or(Errno::ENOMEM)?;
    decompress_block(block, &mut dst, size, false)
        .filter(|()| dst.len() == size)
        .ok_or(Errno::EBADMSG)?;
    Ok(dst)
}

pub fn decompress_startswith(src: &[u8], prefix: &[u8], extra: u8) -> Result<bool> {
    let (_, block) = split_blob(src)?;
    let mut dst = Vec::new();
    // Too short and corrupted are the same here.
    Ok(
        decompress_block(block, &mut dst, prefix.len() + 1, true).is_some()
            && dst
                .split_last()
                .is_some_and(|(last, start)| start == prefix && *last == extra),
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
    linked: bool,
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
    /// What the last block contained, after the part of the content that it may refer to.
    out: Vec<u8>,
    out_start: usize,
}

impl Lz4 {
    pub fn new() -> Self {
        Self {
            state: State::Header,
            frame: Frame {
                linked: false,
                block_checksums: false,
                content_size: None,
                content_checksum: None,
                max_block_size: 0,
            },
            buffer: Vec::new(),
            out: Vec::new(),
            out_start: 0,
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
            linked: flg & 1 << 5 == 0,
            block_checksums: flg & 1 << 4 != 0,
            content_size: b[6..]
                .first_chunk()
                .filter(|_| has_content_size)
                .map(|s| u64::from_le_bytes(*s)),
            content_checksum: (flg & 1 << 2 != 0).then(|| XxHash32::with_seed(0)),
            max_block_size: 1 << (8 + 2 * (bd >> 4)),
        };
        self.out.clear();
        self.state = State::Block;
        Ok(n)
    }

    fn decode_block(&mut self, uncompressed: bool) -> Result {
        let mut data = &self.buffer[4..];
        if self.frame.block_checksums {
            let (d, checksum) = data.split_last_chunk().ok_or(Errno::EBADMSG)?;
            if XxHash32::oneshot(0, d) != u32::from_le_bytes(*checksum) {
                return Err(Errno::EBADMSG);
            }
            data = d;
        }
        let keep = if self.frame.linked { WINDOW } else { 0 };
        self.out.drain(..self.out.len().saturating_sub(keep));
        self.out_start = self.out.len();
        if uncompressed {
            self.out.extend_from_slice(data);
        } else {
            decompress_block(data, &mut self.out, self.frame.max_block_size, false)
                .ok_or(Errno::EBADMSG)?;
        }
        let out = &self.out[self.out_start..];
        if let Some(h) = &mut self.frame.content_checksum {
            h.write(out);
        }
        if let Some(n) = &mut self.frame.content_size {
            *n = n.checked_sub(out.len() as u64).ok_or(Errno::EBADMSG)?;
        }
        Ok(())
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
                    if !fill(&mut self.buffer, 4, input) {
                        return Ok(Step::NeedInput);
                    }
                    let header = self
                        .buffer
                        .first_chunk()
                        .map_or(0, |b| u32::from_le_bytes(*b));
                    if header == 0 {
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
                    let checksum = if self.frame.block_checksums { 4 } else { 0 };
                    if !fill(&mut self.buffer, 4 + size + checksum, input) {
                        return Ok(Step::NeedInput);
                    }
                    self.decode_block(header >> 31 != 0)?;
                    self.buffer.clear();
                    if self.out.len() > self.out_start {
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
        &self.out[self.out_start..]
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
    fn write(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.0.write_all(data).ok().ok_or(Errno::EIO)?;
        Ok(std::mem::take(self.0.get_mut()))
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        self.0.try_finish().ok().ok_or(Errno::EIO)?;
        Ok(std::mem::take(self.0.get_mut()))
    }
}
