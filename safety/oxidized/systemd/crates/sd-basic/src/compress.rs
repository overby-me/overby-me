//! Compression of files and of fields in the journal, compatible with what upstream writes.
//!
//! There is no encoder for xz here, only a decoder, and nothing for gzip and bzip2. These are
//! `EPROTONOSUPPORT`, as with an upstream that was built without the library.

use crate::io_util::{loop_write, sparse_write};
use crate::{Errno, Result};
use lz4_flex::frame::{BlockMode, BlockSize, FrameDecoder, FrameEncoder, FrameInfo};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::BorrowedFd;

string_table! {
    /// The names are those importd uses, the variants have the numbers that the journal stores.
    pub enum Compression {
        None = "uncompressed",
        Xz = "xz",
        Lz4 = "lz4",
        Zstd = "zstd",
        Gzip = "gzip",
        Bzip2 = "bzip2",
    }
}

/// Of the pipe, and so of what is read at once.
pub const COMPRESS_PIPE_BUFFER_SIZE: usize = 128 * 1024;

const EXTENSIONS: [&str; Compression::COUNT] = ["", ".xz", ".lz4", ".zst", ".gz", ".bz2"];
const UPPERCASE: [&str; Compression::COUNT] = ["NONE", "XZ", "LZ4", "ZSTD", "GZIP", "BZIP2"];

fn from_table(table: &[&str], s: &str) -> Option<Compression> {
    table
        .iter()
        .position(|e| *e == s)
        .map(|i| Compression::ALL[i])
}

pub fn compression_uppercase_to_string(c: Compression) -> &'static str {
    UPPERCASE[c as usize]
}

pub fn compression_uppercase_from_string(s: &str) -> Option<Compression> {
    from_table(&UPPERCASE, s)
}

/// With the dot.
pub fn compression_extension_to_string(c: Compression) -> &'static str {
    EXTENSIONS[c as usize]
}

pub fn compression_extension_from_string(s: &str) -> Option<Compression> {
    from_table(&EXTENSIONS, s)
}

/// In lower or in upper case, but not mixed.
pub fn compression_from_string_harder(s: &str) -> Option<Compression> {
    Compression::from_string(s).or_else(|| compression_uppercase_from_string(s))
}

pub fn compression_from_filename(filename: &str) -> Compression {
    filename
        .rfind('.')
        .and_then(|i| compression_extension_from_string(&filename[i..]))
        .unwrap_or(Compression::None)
}

/// What we can decompress and journal files may use.
pub fn compression_supported_journal(c: Compression) -> bool {
    matches!(
        c,
        Compression::None | Compression::Xz | Compression::Lz4 | Compression::Zstd
    )
}

/// What we can decompress.
pub fn compression_supported(c: Compression) -> bool {
    compression_supported_journal(c)
}

/// What we can compress, which is less than we can decompress.
pub fn compression_can_compress(c: Compression) -> bool {
    matches!(c, Compression::None | Compression::Lz4 | Compression::Zstd)
}

pub fn compression_detect_from_magic(data: &[u8]) -> Option<Compression> {
    [
        (Compression::Gzip, &b"\x1f\x8b"[..]),
        (Compression::Xz, b"\xfd7zXZ\0"),
        (Compression::Zstd, b"\x28\xb5\x2f\xfd"),
        (Compression::Lz4, b"\x04\x22\x4d\x18"),
        (Compression::Bzip2, b"BZh"),
    ]
    .into_iter()
    .find(|(_, magic)| data.starts_with(magic))
    .map(|(c, _)| c)
}

fn unsupported(compression: Compression) -> Errno {
    if compression == Compression::None {
        Errno::EOPNOTSUPP
    } else {
        Errno::EPROTONOSUPPORT
    }
}

/// `ENOBUFS` if the result has more than `dst_max` bytes, or the data is not worth it. A negative
/// level is the default.
pub fn compress_blob(
    compression: Compression,
    src: &[u8],
    dst_max: usize,
    level: i32,
) -> Result<Vec<u8>> {
    let dst = match compression {
        Compression::Lz4 => {
            // The fast variant for all levels, the other one is not available here.
            if src.len() < 9 {
                return Err(Errno::ENOBUFS);
            }
            if src.len() > i32::MAX as usize {
                return Err(Errno::EFBIG);
            }
            // The size goes in front, in 64 bits.
            [
                &(src.len() as u64).to_le_bytes(),
                lz4_flex::block::compress(src).as_slice(),
            ]
            .concat()
        }
        Compression::Zstd => {
            zstd::bulk::compress(src, level.max(0)).map_err(|_e| Errno::EBADMSG)?
        }
        c => return Err(unsupported(c)),
    };
    if dst.len() > dst_max {
        Err(Errno::ENOBUFS)
    } else {
        Ok(dst)
    }
}

/// Collects up to a number of bytes, and then refuses any more.
struct Limited {
    buf: Vec<u8>,
    max: usize,
}

impl Write for Limited {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let n = b.len().min(self.max - self.buf.len());
        self.buf.extend_from_slice(&b[..n]);
        if n == 0 && !b.is_empty() {
            Err(io::ErrorKind::StorageFull.into())
        } else {
            Ok(n)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The first `max` bytes. Reading stops there, so it does not notice corruption beyond.
fn decompress_limited(compression: Compression, src: &[u8], max: usize) -> Result<Vec<u8>> {
    let mut out = Limited {
        buf: Vec::new(),
        max,
    };
    match compression {
        Compression::Xz => {
            let r = xz_decode_streams(src, &mut out);
            if r.is_err() && out.buf.len() < max {
                return Err(Errno::EBADMSG);
            }
        }
        Compression::Zstd => {
            zstd::zstd_safe::get_frame_content_size(src).map_err(|_e| Errno::EBADMSG)?;
            let decoder =
                zstd::stream::read::Decoder::with_buffer(src).map_err(|_e| Errno::ENOMEM)?;
            decoder
                .take(max as u64)
                .read_to_end(&mut out.buf)
                .map_err(|e| {
                    if e.kind() == io::ErrorKind::UnexpectedEof {
                        log_debug!("ZSTD stream ended unexpectedly, probably corrupted.");
                    } else {
                        log_debug!("ZSTD decoder failed: {e}");
                    }
                    Errno::EBADMSG
                })?;
        }
        Compression::Lz4 => {
            let (size, block) = lz4_split(src)?;
            let mut buf = vec![0; size];
            match lz4_flex::block::decompress_into(block, &mut buf) {
                Ok(n) if n == size => {}
                _ => return Err(Errno::EBADMSG),
            }
            buf.truncate(max);
            out.buf = buf;
        }
        c => return Err(unsupported(c)),
    }
    Ok(out.buf)
}

fn lz4_split(src: &[u8]) -> Result<(usize, &[u8])> {
    let (size, block) = src
        .split_first_chunk::<8>()
        .filter(|s| !s.1.is_empty())
        .ok_or(Errno::EBADMSG)?;
    match i32::try_from(u64::from_le_bytes(*size)) {
        Ok(size) if block.len() <= i32::MAX as usize => Ok((size as usize, block)),
        _ => Err(Errno::EFBIG),
    }
}

/// `dst_max` limits the size of the result, 0 means that there is no limit. Data beyond it is cut
/// off, except that for lz4, where the size is known in advance, it is `ENOBUFS`.
pub fn decompress_blob(compression: Compression, src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    let max = if dst_max == 0 { usize::MAX } else { dst_max };
    if compression == Compression::Lz4 && lz4_split(src)?.0 > max {
        return Err(Errno::ENOBUFS);
    }
    decompress_limited(compression, src, max)
}

/// Whether the decompressed data starts with the prefix, followed by the byte `extra`.
pub fn decompress_startswith(
    compression: Compression,
    src: &[u8],
    prefix: &[u8],
    extra: u8,
) -> Result<bool> {
    let start = decompress_limited(compression, src, prefix.len() + 1)?;
    Ok(start.split_last() == Some((&extra, prefix)))
}

const XZ_MAGIC: &[u8] = b"\xfd7zXZ\0";

/// Where the last of possibly several concatenated xz streams starts.
fn xz_last_stream(src: &[u8]) -> Option<usize> {
    // The footer has the size of the index, and that the sizes of the blocks before it.
    let footer = src.len().checked_sub(12)?;
    if src.len() % 4 != 0 || !src.ends_with(b"YZ") {
        return None;
    }
    let backward_size = u32::from_le_bytes(src[footer + 4..footer + 8].try_into().ok()?);
    let index = footer.checked_sub((backward_size as usize + 1) * 4)?;
    let mut p = &src[index..footer];
    let mut number = || {
        let mut n = 0u64;
        for shift in (0..63).step_by(7) {
            let (first, rest) = p.split_first()?;
            p = rest;
            n |= u64::from(first & 0x7f) << shift;
            if first & 0x80 == 0 {
                return Some(n);
            }
        }
        None
    };
    // The indicator is 0, then comes the number of records.
    if number()? != 0 {
        return None;
    }
    let mut blocks = 0u64;
    for _ in 0..number()? {
        blocks = blocks.checked_add(number()?.checked_next_multiple_of(4)?)?;
        number()?;
    }
    let start = index
        .checked_sub(usize::try_from(blocks).ok()?)?
        .checked_sub(12)?;
    src[start..].starts_with(XZ_MAGIC).then_some(start)
}

/// Decodes all streams. The decoder only does one at a time, and has to be told where it ends.
fn xz_decode_streams(
    src: &[u8],
    out: &mut impl Write,
) -> std::result::Result<(), lzma_rs::error::Error> {
    let mut starts = Vec::new();
    let mut end = src.len();
    while end > 0 {
        // Without a proper end this is for the decoder to complain about.
        let start = xz_last_stream(&src[..end]).unwrap_or(0);
        starts.push(start..end);
        end = start;
        // There may be padding in between, but not in front.
        while end >= 4 && src[end - 4..end] == [0; 4] {
            end -= 4;
        }
    }
    if starts.is_empty() {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    starts
        .into_iter()
        .rev()
        .try_for_each(|stream| lzma_rs::xz_decompress(&mut &src[stream], out))
}

/// Reads a descriptor, and remembers how much there was and whether that failed.
struct Input<'a> {
    fd: BorrowedFd<'a>,
    left: u64,
    total: u64,
    error: Option<Errno>,
}

impl<'a> Input<'a> {
    fn new(fd: BorrowedFd<'a>, max_bytes: u64) -> Self {
        Self {
            fd,
            left: max_bytes,
            total: 0,
            error: None,
        }
    }
}

impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let m = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        match nix::unistd::read(self.fd, &mut buf[..m]) {
            Ok(n) => {
                self.total += n as u64;
                if self.left != u64::MAX {
                    self.left -= n as u64;
                }
                Ok(n)
            }
            Err(e) => {
                self.error = Some(e);
                Err(e.into())
            }
        }
    }
}

/// Writes to a descriptor, with holes if possible, and remembers why that failed.
struct Output<'a> {
    fd: BorrowedFd<'a>,
    left: u64,
    total: u64,
    sparse: bool,
    error: Option<Errno>,
}

impl<'a> Output<'a> {
    fn new(fd: BorrowedFd<'a>, max_bytes: u64, sparse: bool) -> Self {
        Self {
            fd,
            left: max_bytes,
            total: 0,
            sparse,
            error: None,
        }
    }
}

impl Write for Output<'_> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let r = if self.left != u64::MAX && self.left < b.len() as u64 {
            Err(Errno::EFBIG)
        } else if self.sparse {
            sparse_write(self.fd, b, 64).map(drop)
        } else {
            loop_write(self.fd, b)
        };
        if let Err(e) = r {
            self.error = Some(e);
            return Err(e.into());
        }
        if self.left != u64::MAX {
            self.left -= b.len() as u64;
        }
        self.total += b.len() as u64;
        Ok(b.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "one decimal of a percentage for a log message, computed as upstream does"
)]
fn percent(out: u64, input: u64) -> f64 {
    out as f64 / input as f64 * 100.0
}

/// Compresses up to `max_bytes` (`u64::MAX` for all) and returns how many these were.
pub fn compress_stream(
    compression: Compression,
    fdf: BorrowedFd<'_>,
    fdt: BorrowedFd<'_>,
    max_bytes: u64,
) -> Result<u64> {
    let mut input = Input::new(fdf, max_bytes);
    let mut output = Output::new(fdt, u64::MAX, false);
    let r = (|| -> io::Result<()> {
        let mut buf = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
        let mut copy = |to: &mut dyn Write| {
            loop {
                match input.read(&mut buf)? {
                    0 => return Ok::<(), io::Error>(()),
                    n => to.write_all(&buf[..n])?,
                }
            }
        };
        match compression {
            Compression::Zstd => {
                let mut encoder = zstd::stream::write::Encoder::new(
                    &mut output,
                    zstd::DEFAULT_COMPRESSION_LEVEL,
                )?;
                encoder.include_checksum(true)?;
                copy(&mut encoder)?;
                encoder.finish()?;
            }
            Compression::Lz4 => {
                let info = FrameInfo::new()
                    .block_size(BlockSize::Max256KB)
                    .block_mode(BlockMode::Linked);
                let mut encoder = FrameEncoder::with_frame_info(info, &mut output);
                copy(&mut encoder)?;
                // Without any data there would not even be a header.
                if encoder.get_ref().total == 0 {
                    encoder.flush()?;
                }
                encoder.finish().map_err(io::Error::other)?;
            }
            _ => {}
        }
        Ok(())
    })();
    if !matches!(compression, Compression::Zstd | Compression::Lz4) {
        return Err(unsupported(compression));
    }
    r.map_err(|_e| input.error.or(output.error).unwrap_or(Errno::EIO))?;

    if input.total == 0 {
        log_debug!("{compression} compression finished (no input data)");
    } else {
        log_debug!(
            "{compression} compression finished ({} -> {} bytes, {:.1}%)",
            input.total,
            output.total,
            percent(output.total, input.total)
        );
    }
    Ok(input.total)
}

/// Follows the structure of an lz4 file as it is read. The decoder takes a file that ends between
/// two blocks for complete.
struct Lz4Tracker<R> {
    r: R,
    state: Lz4State,
    /// The part of the current field that was seen, unless it is of no interest.
    field: Vec<u8>,
    skip: u64,
    flags: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lz4State {
    Magic,
    Descriptor,
    BlockSize,
    /// Another kind of frame.
    Unknown,
}

impl<R: BufRead> Lz4Tracker<R> {
    fn new(r: R) -> Self {
        Self {
            r,
            state: Lz4State::Magic,
            field: Vec::new(),
            skip: 0,
            flags: 0,
        }
    }

    fn between_frames(&self) -> bool {
        self.state == Lz4State::Magic && self.field.is_empty() && self.skip == 0
    }

    fn follow(&mut self, mut b: &[u8]) {
        while !b.is_empty() && self.state != Lz4State::Unknown {
            if self.skip > 0 {
                let n = self.skip.min(b.len() as u64);
                self.skip -= n;
                b = &b[n as usize..];
                continue;
            }
            self.field.push(b[0]);
            b = &b[1..];
            let flag = |mask: u8, size: u64| if self.flags & mask != 0 { size } else { 0 };
            match (self.state, self.field.as_slice()) {
                (Lz4State::Magic, [0x04, 0x22, 0x4d, 0x18]) => self.state = Lz4State::Descriptor,
                (Lz4State::Magic, [_, _, _, _]) => self.state = Lz4State::Unknown,
                (Lz4State::Descriptor, [flags, _]) => {
                    // The size of the content, the ID of a dictionary, and a checksum.
                    self.flags = *flags;
                    self.skip = u64::from(flags & 8) + u64::from(flags & 1) * 4 + 1;
                    self.state = Lz4State::BlockSize;
                }
                (Lz4State::BlockSize, [0, 0, 0, 0]) => {
                    self.skip = flag(4, 4);
                    self.state = Lz4State::Magic;
                }
                (Lz4State::BlockSize, [a, b, c, d]) => {
                    self.skip =
                        u64::from(u32::from_le_bytes([*a, *b, *c, d & 0x7f])) + flag(0x10, 4);
                }
                _ => continue,
            }
            self.field.clear();
        }
    }
}

impl<R: BufRead> Read for Lz4Tracker<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.r.read(buf)?;
        self.follow(&buf[..n]);
        Ok(n)
    }
}

/// Writes only make holes in a regular file, not beyond an `O_APPEND`, and not over existing data.
fn should_sparse(fd: BorrowedFd<'_>) -> Result<bool> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let st = nix::sys::stat::fstat(fd)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Ok(false);
    }
    if OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?).contains(OFlag::O_APPEND) {
        return Ok(false);
    }
    Ok(position(fd)? >= st.st_size)
}

fn position(fd: BorrowedFd<'_>) -> Result<libc::off_t> {
    nix::unistd::lseek(fd, 0, nix::unistd::Whence::SeekCur)
}

/// `EFBIG` if there are more than `max_bytes` (`u64::MAX` for no limit), `EBADMSG` for data that is
/// damaged, incomplete, or followed by something else.
pub fn decompress_stream(
    compression: Compression,
    fdf: BorrowedFd<'_>,
    fdt: BorrowedFd<'_>,
    max_bytes: u64,
) -> Result {
    let mut input = Input::new(fdf, u64::MAX);
    let mut output = Output::new(fdt, max_bytes, should_sparse(fdt).unwrap_or(false));
    let reader = BufReader::with_capacity(COMPRESS_PIPE_BUFFER_SIZE, &mut input);
    let ok = match compression {
        Compression::Zstd => zstd_decode(reader, &mut output),
        Compression::Lz4 => lz4_decode(reader, &mut output),
        Compression::Xz => xz_decode(reader, &mut output),
        c => return Err(unsupported(c)),
    }
    .is_ok();
    if !ok {
        return Err(input.error.or(output.error).unwrap_or(Errno::EBADMSG));
    }
    if input.total == 0 {
        log_debug!("{compression} decompression failed: no data read");
        return Err(Errno::EBADMSG);
    }
    if output.sparse {
        // A hole at the end does not count to the size by itself.
        nix::unistd::ftruncate(fdt, position(fdt)?)?;
    }
    log_debug!(
        "{compression} decompression finished ({} -> {} bytes, {:.1}%)",
        input.total,
        output.total,
        percent(output.total, input.total)
    );
    Ok(())
}

fn copy(from: &mut dyn Read, to: &mut dyn Write) -> io::Result<()> {
    let mut buf = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
    loop {
        match from.read(&mut buf)? {
            0 => return Ok(()),
            n => to.write_all(&buf[..n])?,
        }
    }
}

fn zstd_decode(reader: impl BufRead, output: &mut dyn Write) -> io::Result<()> {
    copy(
        &mut zstd::stream::read::Decoder::with_buffer(reader)?,
        output,
    )
}

fn lz4_decode(reader: impl BufRead, output: &mut dyn Write) -> io::Result<()> {
    let mut decoder = FrameDecoder::new(Lz4Tracker::new(reader));
    loop {
        // This is one frame, or the rest of a truncated file.
        copy(&mut decoder, output)?;
        let tracker = decoder.get_mut();
        if tracker.r.fill_buf()?.is_empty() {
            let complete = tracker.between_frames();
            return if complete {
                Ok(())
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
    }
}

fn xz_decode(mut reader: impl BufRead, output: &mut Output<'_>) -> io::Result<()> {
    // The decoder keeps the whole result in memory anyway.
    let mut src = Vec::new();
    reader.read_to_end(&mut src)?;
    if src.is_empty() {
        return Ok(());
    }
    xz_decode_streams(&src, output).map_err(io::Error::other)
}

/// `EPROTONOSUPPORT` if the name does not tell the compression.
pub fn decompress_stream_by_filename(
    filename: &str,
    fdf: BorrowedFd<'_>,
    fdt: BorrowedFd<'_>,
    max_bytes: u64,
) -> Result {
    match compression_from_filename(filename) {
        Compression::None => Err(Errno::EPROTONOSUPPORT),
        c => decompress_stream(c, fdf, fdt, max_bytes),
    }
}

#[cfg(test)]
#[path = "tests/compress.rs"]
mod tests;
