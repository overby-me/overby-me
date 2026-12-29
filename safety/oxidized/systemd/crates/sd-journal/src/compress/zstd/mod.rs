//! The Zstandard format, RFC 8878.

use std::hash::Hasher;

use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use sd_basic::{Errno, Result, log_debug};
use twox_hash::XxHash64;

use super::{Decoder, Encoder, Step, fill};

mod encoder;
mod fse;
mod huffman;

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const BLOCK_SIZE_MAX: usize = 128 * 1024;
/// ZSTD_WINDOWLOG_LIMIT_DEFAULT: what needs more memory than that is refused, unless all of it is wanted.
const WINDOW_SIZE_MAX: u64 = 1 << 27;
/// ZSTD_WINDOWLOG_MAX
const WINDOW_LOG_MAX: u8 = 31;

struct FrameHeader {
    size: usize,
    window_size: u64,
    content_size: Option<u64>,
    has_checksum: bool,
}

enum Parsed {
    /// That many bytes are necessary to go on.
    Need(usize),
    /// Skippable, with the size of the content.
    Skip(u32),
    Frame(FrameHeader),
}

fn parse_frame_header(b: &[u8]) -> Result<Parsed> {
    let Some(magic) = b.first_chunk() else {
        return Ok(Parsed::Need(5));
    };
    if u32::from_le_bytes(*magic) & 0xFFFF_FFF0 == 0x184D_2A50 {
        return Ok(match b.get(4..).and_then(|b| b.first_chunk()) {
            Some(size) => Parsed::Skip(u32::from_le_bytes(*size)),
            None => Parsed::Need(8),
        });
    }
    if *magic != MAGIC {
        return Err(Errno::EBADMSG);
    }
    let Some(&descriptor) = b.get(4) else {
        return Ok(Parsed::Need(5));
    };
    let single_segment = descriptor & 0x20 != 0;
    let dict_id_size = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let content_size_size = match descriptor >> 6 {
        0 => usize::from(single_segment),
        n => 1 << n,
    };
    let window_size = usize::from(!single_segment);
    let size = 5 + window_size + dict_id_size + content_size_size;
    if b.len() < size {
        return Ok(Parsed::Need(size));
    }
    let number = |at: usize, n: usize| {
        b[at..at + n]
            .iter()
            .rev()
            .fold(0u64, |a, b| a << 8 | u64::from(*b))
    };
    if descriptor & 0x08 != 0 || number(5 + window_size, dict_id_size) != 0 {
        return Err(Errno::EBADMSG);
    }
    let content_size = match content_size_size {
        0 => None,
        2 => Some(number(size - 2, 2) + 256),
        n => Some(number(size - n, n)),
    };
    let window_size = if single_segment {
        content_size.unwrap_or(0)
    } else {
        let log = 10 + (b[5] >> 3);
        if log > WINDOW_LOG_MAX {
            return Err(Errno::EBADMSG);
        }
        let base = 1u64 << log;
        base + base / 8 * u64::from(b[5] & 7)
    };
    Ok(Parsed::Frame(FrameHeader {
        size,
        window_size,
        content_size,
        has_checksum: descriptor & 4 != 0,
    }))
}

/// `None` if it is not recorded.
pub fn frame_content_size(src: &[u8]) -> Result<Option<u64>> {
    match parse_frame_header(src)? {
        Parsed::Frame(h) => Ok(h.content_size),
        Parsed::Skip(_) => Ok(Some(0)),
        Parsed::Need(_) => Err(Errno::EBADMSG),
    }
}

enum State {
    Header,
    Skip(u32),
    Blocks,
    /// The last block was decoded.
    End,
}

pub struct Zstd {
    /// Whether to log what is wrong with the data.
    verbose: bool,
    /// Frames of at most this size may have any window.
    max_size: u64,
    state: State,
    decoder: FrameDecoder,
    header: Option<FrameHeader>,
    buffer: Vec<u8>,
    out: Vec<u8>,
    produced: u64,
    hash: XxHash64,
}

impl Zstd {
    pub fn new(verbose: bool, max_size: u64) -> Self {
        Self {
            verbose,
            max_size,
            state: State::Header,
            decoder: FrameDecoder::new(),
            header: None,
            buffer: Vec::new(),
            out: Vec::new(),
            produced: 0,
            hash: XxHash64::with_seed(0),
        }
    }
}

impl Zstd {
    fn try_step(&mut self, input: &mut &[u8]) -> Result<Step> {
        let bad = Errno::EBADMSG;
        loop {
            match self.state {
                State::Header => match parse_frame_header(&self.buffer)? {
                    Parsed::Need(n) => {
                        if !fill(&mut self.buffer, n, input) {
                            return Ok(Step::NeedInput);
                        }
                    }
                    Parsed::Skip(n) => {
                        self.buffer.clear();
                        self.state = State::Skip(n);
                    }
                    Parsed::Frame(h) => {
                        if h.window_size > WINDOW_SIZE_MAX
                            && h.content_size.is_none_or(|n| n > self.max_size)
                        {
                            return Err(bad);
                        }
                        self.decoder = FrameDecoder::new();
                        self.decoder.reset(&self.buffer[..h.size]).ok().ok_or(bad)?;
                        self.header = Some(h);
                        self.produced = 0;
                        self.hash = XxHash64::with_seed(0);
                        self.buffer.clear();
                        self.state = State::Blocks;
                    }
                },
                State::Skip(n) => {
                    let k = input.len().min(n as usize);
                    *input = &input[k..];
                    self.state = State::Skip(n - k as u32);
                    if n as usize > k {
                        return Ok(Step::NeedInput);
                    }
                    self.state = State::Header;
                    return Ok(Step::StreamEnd);
                }
                State::Blocks => {
                    let h = self.header.as_ref().ok_or(bad)?;
                    if !fill(&mut self.buffer, 3, input) {
                        return Ok(Step::NeedInput);
                    }
                    let b = &self.buffer;
                    let header = u32::from_le_bytes([b[0], b[1], b[2], 0]);
                    let (last, kind, size) =
                        (header & 1 != 0, header >> 1 & 3, (header >> 3) as usize);
                    if kind == 3 || size as u64 > h.window_size.max(1024).min(BLOCK_SIZE_MAX as u64)
                    {
                        return Err(bad);
                    }
                    let checksum = if last && h.has_checksum { 4 } else { 0 };
                    let size = if kind == 1 { 1 } else { size };
                    if !fill(&mut self.buffer, 3 + size + checksum, input) {
                        return Ok(Step::NeedInput);
                    }
                    self.decoder
                        .decode_blocks(self.buffer.as_slice(), BlockDecodingStrategy::UptoBlocks(1))
                        .ok()
                        .ok_or(bad)?;
                    self.buffer.clear();
                    self.out = self.decoder.collect().unwrap_or_default();
                    self.produced += self.out.len() as u64;
                    self.hash.write(&self.out);
                    if last {
                        self.state = State::End;
                    }
                    if !self.out.is_empty() {
                        return Ok(Step::Output);
                    }
                }
                State::End => {
                    let h = self.header.take().ok_or(bad)?;
                    if h.content_size.is_some_and(|n| n != self.produced)
                        || self
                            .decoder
                            .get_checksum_from_data()
                            .is_some_and(|c| c != self.hash.finish() as u32)
                    {
                        return Err(bad);
                    }
                    self.state = State::Header;
                    return Ok(Step::StreamEnd);
                }
            }
        }
    }
}

impl Decoder for Zstd {
    fn step(&mut self, input: &mut &[u8]) -> Result<Step> {
        self.try_step(input).inspect_err(|_| {
            if self.verbose {
                log_debug!("ZSTD decoder failed: Data corruption detected");
            }
        })
    }

    fn output(&self) -> &[u8] {
        &self.out
    }

    fn truncated(&self) -> Errno {
        if self.verbose {
            log_debug!("ZSTD stream ended unexpectedly, probably corrupted.");
        }
        Errno::EBADMSG
    }
}

/// A frame with the size of the content in the header, which previous versions of the journal require. `ENOBUFS` if it is
/// longer than `max_size`.
pub fn compress_blob(src: &[u8], max_size: usize) -> Result<Vec<u8>> {
    let n = src.len() as u64;
    let mut encoder = encoder::Encoder::new(Some(n));
    let (flag, size) = match n {
        0..256 => (0, 1),
        256..65792 => (1, 2),
        65792..0xFFFF_FFFF => (2, 4),
        _ => (3, 8),
    };
    let single_segment = n <= u64::from(encoder.window_size());
    let mut dst = Vec::with_capacity(src.len().min(max_size) + 32);
    dst.extend_from_slice(&MAGIC);
    dst.push(flag << 6 | u8::from(single_segment) << 5);
    if !single_segment {
        dst.push(WINDOW_BYTE);
    }
    let field = if flag == 1 { n - 256 } else { n };
    dst.extend_from_slice(&field.to_le_bytes()[..size]);
    if src.is_empty() {
        dst.extend_from_slice(&EMPTY_BLOCK);
    }
    encoder.encode(src, 0..src.len(), encoder::FIRST, true, &mut dst, max_size);
    if dst.len() > max_size {
        return Err(Errno::ENOBUFS);
    }
    Ok(dst)
}

/// The size of the window in the header.
const WINDOW_BYTE: u8 = ((encoder::WINDOW_LOG - 10) << 3) as u8;
/// The last one, without contents.
const EMPTY_BLOCK: [u8; 3] = [1, 0, 0];

/// Creates a single frame with a checksum, but without the size of the content.
pub struct ZstdEncoder {
    encoder: encoder::Encoder,
    /// The data in the window, and what is not encoded yet from `done` on.
    buffer: Vec<u8>,
    done: usize,
    /// The position of the first byte of `buffer`.
    base: u32,
    started: bool,
    hash: XxHash64,
}

impl ZstdEncoder {
    pub fn new() -> Self {
        Self {
            encoder: encoder::Encoder::new(None),
            buffer: Vec::new(),
            done: 0,
            base: encoder::FIRST,
            started: false,
            hash: XxHash64::with_seed(0),
        }
    }

    /// The header, if it was not written yet. Only that nothing follows is known at this point.
    fn start(&mut self, is_empty: bool) -> Vec<u8> {
        if std::mem::replace(&mut self.started, true) {
            return Vec::new();
        }
        let mut v = MAGIC.to_vec();
        v.extend_from_slice(if is_empty {
            &[0x24, 0]
        } else {
            &[0x04, WINDOW_BYTE]
        });
        v
    }

    /// Encodes the next `n` bytes of the buffer.
    fn encode(&mut self, n: usize, is_last: bool, out: &mut Vec<u8>) {
        let range = self.done..self.done + n;
        self.done = range.end;
        self.base = self
            .encoder
            .encode(&self.buffer, range, self.base, is_last, out, usize::MAX);
    }
}

impl Encoder for ZstdEncoder {
    fn write(&mut self, mut data: &[u8]) -> Result<Vec<u8>> {
        let window = self.encoder.window_size() as usize;
        self.hash.write(data);
        let mut out = self.start(false);
        while !data.is_empty() {
            // Moving the window only once it was filled again takes one copy of each byte.
            if self.done > 2 * window {
                let n = self.done - window;
                self.buffer.drain(..n);
                self.done -= n;
                self.base = self.base.wrapping_add(n as u32);
            }
            let missing = self.done + BLOCK_SIZE_MAX - self.buffer.len();
            let (part, rest) = data.split_at(missing.min(data.len()));
            self.buffer.extend_from_slice(part);
            data = rest;
            if part.len() == missing {
                self.encode(BLOCK_SIZE_MAX, false, &mut out);
            }
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        let mut out = self.start(true);
        let n = self.buffer.len() - self.done;
        if n > 0 {
            self.encode(n, true, &mut out);
        } else {
            out.extend_from_slice(&EMPTY_BLOCK);
        }
        out.extend_from_slice(&(self.hash.finish() as u32).to_le_bytes());
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../../tests/zstd.rs"]
mod tests;
