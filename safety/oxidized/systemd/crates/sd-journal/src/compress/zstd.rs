use std::hash::Hasher;

use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use sd_basic::{Errno, Result, log_debug};
use twox_hash::XxHash64;

use super::{Decoder, Encoder, Step, fill};

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const BLOCK_SIZE_MAX: usize = 128 * 1024;
/// ZSTD_WINDOWLOG_LIMIT_DEFAULT: what needs more memory than that is refused.
const WINDOW_SIZE_MAX: u64 = 1 << 27;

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
        let base = 1u64 << (10 + (b[5] >> 3));
        base + base / 8 * u64::from(b[5] & 7)
    };
    if window_size > WINDOW_SIZE_MAX {
        return Err(Errno::EBADMSG);
    }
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
    state: State,
    decoder: FrameDecoder,
    header: Option<FrameHeader>,
    buffer: Vec<u8>,
    out: Vec<u8>,
    produced: u64,
    hash: XxHash64,
}

impl Zstd {
    pub fn new(verbose: bool) -> Self {
        Self {
            verbose,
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

const BLOCK_HEADER_SIZE: usize = 3;
/// What the matches that ruzstd creates refer to at most.
const WINDOW_LOG: u8 = 17;

/// The blocks for `data`, without a header, the last one marked as such if `last`.
fn encode_blocks(data: &[u8], last: bool) -> Vec<u8> {
    let frame = compress_to_vec(data, CompressionLevel::Fastest);
    // The header of the encoder always has a descriptor and the window, and a checksum at the end.
    let mut blocks = frame[6..frame.len() - 4].to_vec();
    if !last {
        let mut at = 0;
        while let Some(&[a, b, c]) = blocks.get(at..).and_then(|b| b.first_chunk()) {
            blocks[at] = a & !1;
            let size = (u32::from_le_bytes([a, b, c, 0]) >> 3) as usize;
            at += 3 + if a >> 1 & 3 == 1 { 1 } else { size };
        }
    }
    blocks
}

/// A frame with the size of the content in the header, which previous versions of the journal require.
pub fn compress_blob(src: &[u8]) -> Vec<u8> {
    let n = src.len() as u64;
    let (flag, size) = match n {
        0..256 => (0, 1),
        256..65792 => (1, 2),
        65792..0xFFFF_FFFF => (2, 4),
        _ => (3, 8),
    };
    let single_segment = n <= 1 << WINDOW_LOG;
    let mut dst = MAGIC.to_vec();
    dst.push(flag << 6 | u8::from(single_segment) << 5);
    if !single_segment {
        dst.push((WINDOW_LOG - 10) << 3);
    }
    let field = if flag == 1 { n - 256 } else { n };
    dst.extend_from_slice(&field.to_le_bytes()[..size]);
    let blocks = encode_blocks(src, true);
    // The window of a single segment is as large as the content, and no block may be larger than the window.
    if single_segment && blocks.len() - BLOCK_HEADER_SIZE > src.len() {
        dst.extend_from_slice(&(src.len() as u32 * 8 + 1).to_le_bytes()[..BLOCK_HEADER_SIZE]);
        dst.extend_from_slice(src);
    } else {
        dst.extend(blocks);
    }
    dst
}

/// Creates a single frame with a checksum.
pub struct ZstdEncoder {
    started: bool,
    pending: Vec<u8>,
    hash: XxHash64,
}

impl ZstdEncoder {
    pub fn new() -> Self {
        Self {
            started: false,
            pending: Vec::new(),
            hash: XxHash64::with_seed(0),
        }
    }

    fn header(&mut self) -> Vec<u8> {
        if std::mem::replace(&mut self.started, true) {
            return Vec::new();
        }
        let mut v = MAGIC.to_vec();
        v.extend_from_slice(&[4, (WINDOW_LOG - 10) << 3]);
        v
    }
}

impl Encoder for ZstdEncoder {
    fn write(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.hash.write(data);
        self.pending.extend_from_slice(data);
        let n = self.pending.len() / BLOCK_SIZE_MAX * BLOCK_SIZE_MAX;
        let mut out = self.header();
        if n > 0 {
            out.extend(encode_blocks(&self.pending[..n], false));
            self.pending.drain(..n);
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        let mut out = self.header();
        out.extend(encode_blocks(&self.pending, true));
        out.extend_from_slice(&(self.hash.finish() as u32).to_le_bytes());
        self.pending.clear();
        Ok(out)
    }
}
