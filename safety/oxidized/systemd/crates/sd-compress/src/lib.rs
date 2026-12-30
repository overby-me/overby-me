//! `src/basic/compress.c`: xz, LZ4, Zstandard, gzip and bzip2, without the libraries of these names.
//!
//! What compresses knows the levels that systemd uses for streams: 6 of xz, 3 of zstd, 6 of gzip, 9 of bzip2 and the default of LZ4.
//! Blobs can have other levels. With zstd these are 3 to 10, and with LZ4 3 to 8: others are like the nearest one of those, since they
//! save little more and take much longer. What decompresses takes all that the libraries do, but no dictionaries.
//!
//! - xz: ours, the encoder and its output are those of liblzma (0BSD).
//! - zstd: the encoder is a translation of libzstd's (BSD-3-Clause, see `zstd/LICENSE`), with the same output.
//! - LZ4: the crate `lz4_flex`, and for levels a translation of liblz4 (BSD-2-Clause, see `LICENSE-lz4`), with the same output.
//! - gzip and bzip2: the crates `zlib-rs` and `libbz2-rs-sys`.

use std::os::fd::BorrowedFd;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::stat::{SFlag, fstat};
use nix::unistd::{Whence, ftruncate, lseek, read};
use sd_basic::io_util::{loop_write, sparse_write};
use sd_basic::{Errno, Result, log_debug, string_table};

mod gzip_bzip2;
mod lz4;
mod lz4_hc;
mod window;
mod xz;
mod zstd;

pub use xz::crc32;
pub use xz::encoder::LzmaEncoder;

string_table! {
    /// The names are those importd uses, the variants have the numbers that the journal stores.
    #[derive(Default)]
    pub enum Compression {
        #[default]
        None = "uncompressed",
        Xz = "xz",
        Lz4 = "lz4",
        Zstd = "zstd",
        Gzip = "gzip",
        Bzip2 = "bzip2",
    }
}

/// What the reference is built with.
pub const DEFAULT_COMPRESSION: Compression = Compression::Zstd;

/// Buffer size used by streaming compression APIs and pipeline stages that feed into them. Sized to
/// match the typical Linux pipe buffer so that pipeline stages don't lose throughput.
pub const COMPRESS_PIPE_BUFFER_SIZE: usize = 128 * 1024;

/// So much is needed to recognize a format.
pub const COMPRESSION_MAGIC_BYTES_MAX: usize = 6;

const EXTENSIONS: [&str; Compression::COUNT] = ["", ".xz", ".lz4", ".zst", ".gz", ".bz2"];
/// `NONE` is for `$SYSTEMD_JOURNAL_COMPRESS`.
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

pub fn default_compression_extension() -> &'static str {
    compression_extension_to_string(DEFAULT_COMPRESSION)
}

/// For user input, where both "xz" and "XZ" have historically been accepted.
pub fn compression_from_string_harder(s: &str) -> Option<Compression> {
    Compression::from_string(s).or_else(|| compression_uppercase_from_string(s))
}

/// By extension, `None` if that is not one of a compression.
pub fn compression_from_filename(filename: &str) -> Compression {
    filename
        .rfind('.')
        .and_then(|i| compression_extension_from_string(&filename[i..]))
        .unwrap_or_default()
}

pub fn compression_supported_journal(c: Compression) -> bool {
    matches!(
        c,
        Compression::None | Compression::Xz | Compression::Lz4 | Compression::Zstd
    )
}

pub fn compression_detect_from_magic(data: &[u8]) -> Option<Compression> {
    Some(match data {
        [0x1f, 0x8b, ..] => Compression::Gzip,
        [0xfd, b'7', b'z', b'X', b'Z', 0x00, ..] => Compression::Xz,
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Compression::Zstd,
        [0x04, 0x22, 0x4d, 0x18, ..] => Compression::Lz4,
        [b'B', b'Z', b'h', ..] => Compression::Bzip2,
        _ => return None,
    })
}

/// What a decoder did in one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// More was decoded, see [`Decoder::output`].
    Output,
    /// The input is used up.
    NeedInput,
    /// A stream is complete. More input starts another one.
    StreamEnd,
}

/// Decodes unit by unit (block, chunk), so that nobody decodes more than he needs.
trait Decoder {
    /// Takes what it uses from the front of `input`, and keeps what is not a complete unit yet.
    fn step(&mut self, input: &mut &[u8]) -> Result<Step>;

    /// What the last step decoded.
    fn output(&self) -> &[u8];

    /// The error for input that ends too early.
    fn truncated(&self) -> Errno {
        Errno::EBADMSG
    }

    /// Whether the input can end here, although there was no `StreamEnd`.
    fn can_end(&self) -> bool {
        false
    }
}

/// Moves input to `buffer` until that has `n` bytes.
fn fill(buffer: &mut Vec<u8>, n: usize, input: &mut &[u8]) -> bool {
    let missing = n.saturating_sub(buffer.len()).min(input.len());
    buffer.extend_from_slice(&input[..missing]);
    *input = &input[missing..];
    buffer.len() >= n
}

/// How many bytes are equal at `a` and `b` in `buf`, at most `limit`. The first `len` are known to be.
#[inline(always)]
fn match_len(buf: &[u8], a: usize, b: usize, mut len: usize, limit: usize) -> usize {
    let word = |i: usize| buf.get(i..)?.first_chunk().map(|b| u64::from_le_bytes(*b));
    while len < limit {
        let (Some(x), Some(y)) = (word(a + len), word(b + len)) else {
            // At the end of the buffer
            let rest = (len..limit).take_while(|i| buf[a + i] == buf[b + i]);
            return len + rest.count();
        };
        if x != y {
            return limit.min(len + (x ^ y).trailing_zeros() as usize / 8);
        }
        len += 8;
    }
    limit
}

pub fn compress_blob_journal(
    c: Compression,
    src: &[u8],
    max_size: usize,
    level: i32,
) -> Result<Vec<u8>> {
    let v = match c {
        Compression::Xz => xz::compress_blob(src, max_size, level)?,
        Compression::Lz4 => lz4::compress_blob(src, level)?,
        Compression::Zstd => zstd::compress_blob(src, max_size, level)?,
        _ => return Err(Errno::EOPNOTSUPP),
    };
    if v.len() > max_size {
        Err(Errno::ENOBUFS)
    } else {
        Ok(v)
    }
}

/// `ENOBUFS` if the result would be longer than `max_size`. `level` -1 is the default. zstd has levels for up to 128 KiB.
pub fn compress_blob(c: Compression, src: &[u8], max_size: usize, level: i32) -> Result<Vec<u8>> {
    let v = match c {
        Compression::Gzip => gzip_bzip2::compress_blob_gzip(src, level)?,
        Compression::Bzip2 => gzip_bzip2::compress_blob_bzip2(src, level)?,
        _ => return compress_blob_journal(c, src, max_size, level),
    };
    if v.len() > max_size {
        Err(Errno::ENOBUFS)
    } else {
        Ok(v)
    }
}

/// At most `dst_max` bytes, 0 means all of them. What follows the end of the stream is ignored,
/// unless `concatenated`.
fn decompress_blob_with(
    d: &mut dyn Decoder,
    src: &[u8],
    dst_max: usize,
    concatenated: bool,
) -> Result<Vec<u8>> {
    let cap = if dst_max == 0 { usize::MAX } else { dst_max };
    let mut input = src;
    let mut dst = Vec::new();
    loop {
        match d.step(&mut input)? {
            Step::Output => {
                let o = d.output();
                let n = o.len().min(cap - dst.len());
                dst.try_reserve(n).ok().ok_or(Errno::ENOMEM)?;
                dst.extend_from_slice(&o[..n]);
                if dst.len() >= cap {
                    return Ok(dst);
                }
            }
            Step::NeedInput => return Err(d.truncated()),
            Step::StreamEnd if concatenated && !input.is_empty() => {}
            Step::StreamEnd => return Ok(dst),
        }
    }
}

/// At most `dst_max` bytes, 0 means all of them.
pub fn decompress_blob_journal(c: Compression, src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    match c {
        // Any failure of liblzma is reported like this.
        Compression::Xz => decompress_blob_with(&mut xz::Xz::new(false), src, dst_max, false)
            .ok()
            .ok_or(Errno::ENOMEM),
        Compression::Lz4 => lz4::decompress_blob(src, dst_max),
        Compression::Zstd => {
            let max_size = if dst_max == 0 {
                u64::MAX
            } else {
                dst_max as u64
            };
            decompress_blob_with(&mut zstd::Zstd::new(true, max_size), src, dst_max, true)
        }
        _ => Err(Errno::EPROTONOSUPPORT),
    }
}

/// [`decompress_blob()`] for a program that needs no other format, and would only get larger with all of them.
pub fn decompress_blob_gzip(src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    decompress_blob_with(&mut gzip_bzip2::GzipBzip2::gzip(), src, dst_max, false)
}

/// At most `dst_max` bytes, 0 means all of them.
pub fn decompress_blob(c: Compression, src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    match c {
        Compression::Gzip => decompress_blob_gzip(src, dst_max),
        Compression::Bzip2 => {
            decompress_blob_with(&mut gzip_bzip2::GzipBzip2::bzip2(), src, dst_max, false)
        }
        _ => decompress_blob_journal(c, src, dst_max),
    }
}

pub use gzip_bzip2::decompress_zlib_raw;
pub use xz::decompress_alone as decompress_lzma_alone;

/// Whether what `src` contains starts with `prefix`, followed by the byte `extra`.
fn decompress_startswith_with(
    d: &mut dyn Decoder,
    src: &[u8],
    prefix: &[u8],
    extra: u8,
) -> Result<bool> {
    let mut input = src;
    let mut n = 0;
    loop {
        match d.step(&mut input)? {
            Step::Output => {
                for b in d.output() {
                    match prefix.get(n) {
                        Some(p) if p != b => return Ok(false),
                        Some(_) => n += 1,
                        None => return Ok(*b == extra),
                    }
                }
            }
            Step::NeedInput => return Err(d.truncated()),
            Step::StreamEnd => return Ok(false),
        }
    }
}

/// Whether what `src` contains starts with `prefix`, followed by the byte `extra`.
pub fn decompress_startswith_journal(
    c: Compression,
    src: &[u8],
    prefix: &[u8],
    extra: u8,
) -> Result<bool> {
    match c {
        Compression::Xz => decompress_startswith_with(&mut xz::Xz::new(false), src, prefix, extra),
        Compression::Lz4 => lz4::decompress_startswith(src, prefix, extra),
        // Too short to have the prefix and the extra byte
        Compression::Zstd
            if zstd::frame_content_size(src)?.is_some_and(|n| n <= prefix.len() as u64) =>
        {
            Ok(false)
        }
        Compression::Zstd => {
            decompress_startswith_with(&mut zstd::Zstd::new(true, 0), src, prefix, extra)
        }
        _ => Err(Errno::EOPNOTSUPP),
    }
}

/// Whether what `src` contains starts with `prefix`, followed by the byte `extra`.
pub fn decompress_startswith(c: Compression, src: &[u8], prefix: &[u8], extra: u8) -> Result<bool> {
    match c {
        Compression::Gzip => {
            decompress_startswith_with(&mut gzip_bzip2::GzipBzip2::gzip(), src, prefix, extra)
        }
        Compression::Bzip2 => {
            decompress_startswith_with(&mut gzip_bzip2::GzipBzip2::bzip2(), src, prefix, extra)
        }
        _ => decompress_startswith_journal(c, src, prefix, extra),
    }
}

/// Compresses from `fdf` to `fdt`, at most `max_bytes` (`u64::MAX`: all). Returns how much was read.
pub fn compress_stream(
    c: Compression,
    fdf: BorrowedFd<'_>,
    fdt: BorrowedFd<'_>,
    mut max_bytes: u64,
) -> Result<u64> {
    let mut compressor = Compressor::new(c)?;
    let mut input = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
    let mut output = Vec::new();
    let (mut total_in, mut total_out) = (0u64, 0u64);

    loop {
        let m = (COMPRESS_PIPE_BUFFER_SIZE as u64).min(max_bytes) as usize;
        let n = read(fdf, &mut input[..m])?;
        output.clear();
        if n == 0 {
            compressor.finish(&mut output)?;
        } else {
            total_in += n as u64;
            if max_bytes != u64::MAX {
                max_bytes -= n as u64;
            }
            compressor.write(&input[..n], &mut output)?;
        }
        loop_write(fdt, &output)?;
        total_out += output.len() as u64;
        if n == 0 {
            break;
        }
    }

    if total_in == 0 {
        log_debug!("{c} compression finished (no input data)");
    } else {
        log_debug!(
            "{c} compression finished ({total_in} -> {total_out} bytes, {:.1}%)",
            percentage(total_out, total_in)
        );
    }
    Ok(total_in)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "for people, who do not see the difference"
)]
fn percentage(n: u64, all: u64) -> f64 {
    100.0 * n as f64 / all as f64
}

/// Sparse writes are only safe on regular files without O_APPEND, and only when starting at or beyond
/// the current end of the file, else the skipped ranges would overlap data that is there already.
fn should_sparse(fd: BorrowedFd<'_>) -> Result<bool> {
    let st = fstat(fd)?;
    if st.st_mode & SFlag::S_IFMT.bits() != SFlag::S_IFREG.bits() {
        return Ok(false);
    }
    if OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?).contains(OFlag::O_APPEND) {
        return Ok(false);
    }
    Ok(lseek(fd, 0, Whence::SeekCur)? >= st.st_size)
}

/// Accounts for trailing holes, which sparse_write() leaves without extending the file.
fn finalize_sparse(fd: BorrowedFd<'_>) -> Result {
    let pos = lseek(fd, 0, Whence::SeekCur)?;
    ftruncate(fd, pos)
}

/// Decompresses from `fdf` to `fdt`, `EFBIG` if that is more than `max_bytes`.
pub fn decompress_stream(
    c: Compression,
    fdf: BorrowedFd<'_>,
    fdt: BorrowedFd<'_>,
    mut max_bytes: u64,
) -> Result {
    if c == Compression::None {
        return Err(Errno::EOPNOTSUPP);
    }
    let mut decompressor = Decompressor::new(c);
    let sparse = should_sparse(fdt).unwrap_or(false);
    let (mut total_in, mut total_out) = (0u64, 0u64);
    let mut buf = vec![0; COMPRESS_PIPE_BUFFER_SIZE];

    loop {
        let n = read(fdf, &mut buf)?;
        total_in += n as u64;
        decompressor.push(&buf[..n], &mut |data| {
            let size = data.len() as u64;
            if max_bytes != u64::MAX {
                max_bytes = max_bytes.checked_sub(size).ok_or(Errno::EFBIG)?;
            }
            total_out += size;
            if sparse {
                sparse_write(fdt, data, 64).map(|_| ())
            } else {
                loop_write(fdt, data)
            }
        })?;
        if n == 0 {
            break;
        }
    }

    if total_in == 0 {
        log_debug!("{c} decompression failed: no data read");
        return Err(Errno::EBADMSG);
    }
    if sparse {
        finalize_sparse(fdt)?;
    }
    log_debug!(
        "{c} decompression finished ({total_in} -> {total_out} bytes, {:.1}%)",
        percentage(total_out, total_in)
    );
    Ok(())
}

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

/// Decompresses a stream piece by piece.
pub struct Decompressor {
    type_: Compression,
    decoder: Option<Box<dyn Decoder>>,
    finished: bool,
}

impl Decompressor {
    /// With `Compression::None` the data is passed on as it is.
    pub fn new(type_: Compression) -> Self {
        let decoder: Option<Box<dyn Decoder>> = match type_ {
            Compression::None => None,
            Compression::Xz => Some(Box::new(xz::Xz::new(true))),
            Compression::Lz4 => Some(Box::new(lz4::Lz4::new())),
            Compression::Zstd => Some(Box::new(zstd::Zstd::new(false, 0))),
            Compression::Gzip => Some(Box::new(gzip_bzip2::GzipBzip2::gzip())),
            Compression::Bzip2 => Some(Box::new(gzip_bzip2::GzipBzip2::bzip2())),
        };
        Self {
            type_,
            decoder,
            finished: false,
        }
    }

    /// `decompressor_detect()`: the one for what begins with `data`. `None` if that is too short to tell, call it again with more from
    /// the start then.
    pub fn detect(data: &[u8]) -> Option<Self> {
        if data.len() < COMPRESSION_MAGIC_BYTES_MAX {
            return None;
        }
        let type_ = compression_detect_from_magic(data).unwrap_or_default();
        log_debug!("Detected compression type: {type_}");
        Some(Self::new(type_))
    }

    /// `compressor_type()`
    pub fn compression(&self) -> Compression {
        self.type_
    }

    /// Decompresses a piece and hands the result to `callback`, in several calls or none. Empty `data` signals that no further
    /// input will be provided, which fails with `EBADMSG` if the compressed data was truncated.
    pub fn push(&mut self, data: &[u8], callback: &mut dyn FnMut(&[u8]) -> Result) -> Result {
        if self.finished && data.is_empty() {
            // The previous stream was correctly finished, and it was the last one.
            return Ok(());
        }

        let Some(decoder) = &mut self.decoder else {
            if self.finished {
                return Err(Errno::EBADMSG);
            }
            if data.is_empty() {
                self.finished = true;
                return Ok(());
            }
            return callback(data);
        };

        if self.finished && self.type_ == Compression::Xz {
            return Err(Errno::EBADMSG);
        }
        self.finished = false;

        let mut input = data;
        loop {
            // Out of memory is all that can go wrong apart from the data.
            match decoder.step(&mut input).ok().ok_or(Errno::EBADMSG)? {
                Step::Output => callback(decoder.output())?,
                Step::StreamEnd => {
                    self.finished = input.is_empty();
                    if self.finished {
                        return Ok(());
                    }
                }
                Step::NeedInput => {
                    if data.is_empty() {
                        self.finished = decoder.can_end();
                        return if self.finished {
                            Ok(())
                        } else {
                            Err(Errno::EBADMSG)
                        };
                    }
                    return Ok(());
                }
            }
        }
    }
}

/// Compresses a stream piece by piece.
pub struct Compressor {
    type_: Compression,
    encoder: Option<Box<dyn Encoder>>,
}

trait Encoder {
    /// Appends what is ready to `out`.
    fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result;
    /// Appends the rest.
    fn finish(&mut self, out: &mut Vec<u8>) -> Result;
}

impl Compressor {
    /// With `Compression::None` the data is passed on as it is.
    pub fn new(type_: Compression) -> Result<Self> {
        let encoder: Option<Box<dyn Encoder>> = match type_ {
            Compression::None => None,
            Compression::Xz => Some(Box::new(xz::XzEncoder::new()?)),
            Compression::Lz4 => Some(Box::new(lz4::Lz4Encoder::new())),
            Compression::Zstd => Some(Box::new(zstd::ZstdEncoder::new())),
            Compression::Gzip => Some(Box::new(gzip_bzip2::GzipBzip2Encoder::gzip(None)?)),
            Compression::Bzip2 => Some(Box::new(gzip_bzip2::GzipBzip2Encoder::bzip2(None)?)),
        };
        Ok(Self { type_, encoder })
    }

    /// `compressor_type()`
    pub fn compression(&self) -> Compression {
        self.type_
    }

    /// `compressor_start()`: compresses a piece, and appends the output that is ready to `out`, which may well be nothing.
    pub fn write(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result {
        if data.is_empty() {
            return Ok(());
        }
        match &mut self.encoder {
            Some(e) => e.write(data, out),
            None => {
                out.extend_from_slice(data);
                Ok(())
            }
        }
    }

    /// Appends the rest of the output. Nothing can be written after that.
    pub fn finish(&mut self, out: &mut Vec<u8>) -> Result {
        match &mut self.encoder {
            Some(e) => e.finish(out),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "tests/oracle.rs"]
mod oracle;
