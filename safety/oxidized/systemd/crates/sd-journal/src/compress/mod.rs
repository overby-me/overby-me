//! `src/basic/compress.c`, on pure Rust implementations of the formats.

use std::os::fd::BorrowedFd;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::stat::{SFlag, fstat};
use nix::unistd::{Whence, ftruncate, lseek, read};
use sd_basic::io_util::{loop_write, sparse_write};
use sd_basic::{Errno, Result, log_debug};

mod gzip_bzip2;
mod lz4;
mod xz;
mod zstd;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Compression {
    #[default]
    None,
    Xz,
    Lz4,
    Zstd,
    Gzip,
    Bzip2,
}

impl Compression {
    pub const ALL: [Self; 6] = [
        Self::None,
        Self::Xz,
        Self::Lz4,
        Self::Zstd,
        Self::Gzip,
        Self::Bzip2,
    ];
}

/// What the reference is built with.
pub const DEFAULT_COMPRESSION: Compression = Compression::Zstd;

/// Buffer size used by streaming compression APIs and pipeline stages that feed into them. Sized to
/// match the typical Linux pipe buffer so that pipeline stages don't lose throughput.
pub const COMPRESS_PIPE_BUFFER_SIZE: usize = 128 * 1024;

pub const COMPRESSION_MAGIC_BYTES_MAX: usize = 6;

pub fn compression_to_string(c: Compression) -> Option<&'static str> {
    Some(match c {
        // Backwards compatibility with importd
        Compression::None => "uncompressed",
        Compression::Xz => "xz",
        Compression::Lz4 => "lz4",
        Compression::Zstd => "zstd",
        Compression::Gzip => "gzip",
        Compression::Bzip2 => "bzip2",
    })
}

pub fn compression_from_string(s: &str) -> Option<Compression> {
    Compression::ALL
        .into_iter()
        .find(|c| compression_to_string(*c) == Some(s))
}

pub fn compression_uppercase_to_string(c: Compression) -> Option<&'static str> {
    Some(match c {
        // Backwards compatibility with SYSTEMD_JOURNAL_COMPRESS=NONE
        Compression::None => "NONE",
        Compression::Xz => "XZ",
        Compression::Lz4 => "LZ4",
        Compression::Zstd => "ZSTD",
        Compression::Gzip => "GZIP",
        Compression::Bzip2 => "BZIP2",
    })
}

pub fn compression_uppercase_from_string(s: &str) -> Option<Compression> {
    Compression::ALL
        .into_iter()
        .find(|c| compression_uppercase_to_string(*c) == Some(s))
}

pub fn compression_extension_to_string(c: Compression) -> Option<&'static str> {
    Some(match c {
        Compression::None => "",
        Compression::Xz => ".xz",
        Compression::Lz4 => ".lz4",
        Compression::Zstd => ".zst",
        Compression::Gzip => ".gz",
        Compression::Bzip2 => ".bz2",
    })
}

pub fn compression_extension_from_string(s: &str) -> Option<Compression> {
    Compression::ALL
        .into_iter()
        .find(|c| compression_extension_to_string(*c) == Some(s))
}

pub fn default_compression_extension() -> &'static str {
    compression_extension_to_string(DEFAULT_COMPRESSION).unwrap_or_default()
}

/// For user input, where both "xz" and "XZ" have historically been accepted.
pub fn compression_from_string_harder(s: &str) -> Option<Compression> {
    compression_from_string(s).or_else(|| compression_uppercase_from_string(s))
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

pub fn compression_supported(_c: Compression) -> bool {
    true
}

pub fn compression_detect_from_magic(
    data: &[u8; COMPRESSION_MAGIC_BYTES_MAX],
) -> Option<Compression> {
    Some(match data {
        [0x1f, 0x8b, ..] => Compression::Gzip,
        [0xfd, b'7', b'z', b'X', b'Z', 0x00] => Compression::Xz,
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
        Compression::Lz4 => lz4::compress_blob(src)?,
        Compression::Zstd => zstd::compress_blob(src, max_size)?,
        _ => return Err(Errno::EOPNOTSUPP),
    };
    if v.len() > max_size {
        Err(Errno::ENOBUFS)
    } else {
        Ok(v)
    }
}

/// `ENOBUFS` if the result would be longer than `max_size`. `level` -1 is the default.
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

/// At most `dst_max` bytes, 0 means all of them.
pub fn decompress_blob(c: Compression, src: &[u8], dst_max: usize) -> Result<Vec<u8>> {
    match c {
        Compression::Gzip => {
            decompress_blob_with(&mut gzip_bzip2::GzipBzip2::gzip(), src, dst_max, false)
        }
        Compression::Bzip2 => {
            decompress_blob_with(&mut gzip_bzip2::GzipBzip2::bzip2(), src, dst_max, false)
        }
        _ => decompress_blob_journal(c, src, dst_max),
    }
}

pub use gzip_bzip2::decompress_zlib_raw;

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
    let mut compressor = compressor_new(c)?;
    let mut input = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
    let (mut total_in, mut total_out) = (0u64, 0u64);

    loop {
        let m = (COMPRESS_PIPE_BUFFER_SIZE as u64).min(max_bytes) as usize;
        let n = read(fdf, &mut input[..m])?;
        let buf = if n == 0 {
            compressor_finish(&mut compressor)?
        } else {
            total_in += n as u64;
            if max_bytes != u64::MAX {
                max_bytes -= n as u64;
            }
            compressor_start(&mut compressor, &input[..n])?
        };
        loop_write(fdt, &buf)?;
        total_out += buf.len() as u64;
        if n == 0 {
            break;
        }
    }

    let name = compression_to_string(c).unwrap_or_default();
    if total_in == 0 {
        log_debug!("{name} compression finished (no input data)");
    } else {
        log_debug!(
            "{name} compression finished ({total_in} -> {total_out} bytes, {:.1}%)",
            crate::percentage(total_out, total_in)
        );
    }
    Ok(total_in)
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
    let mut decompressor = decompressor_new(c);
    let sparse = should_sparse(fdt).unwrap_or(false);
    let (mut total_in, mut total_out) = (0u64, 0u64);
    let mut buf = vec![0; COMPRESS_PIPE_BUFFER_SIZE];

    loop {
        let n = read(fdf, &mut buf)?;
        total_in += n as u64;
        decompressor_push(&mut decompressor, &buf[..n], &mut |data| {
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

    let name = compression_to_string(c).unwrap_or_default();
    if total_in == 0 {
        return Err(crate::log_debug_synthetic!(
            Errno::EBADMSG,
            "{name} decompression failed: no data read"
        ));
    }
    if sparse {
        finalize_sparse(fdt)?;
    }
    log_debug!(
        "{name} decompression finished ({total_in} -> {total_out} bytes, {:.1}%)",
        crate::percentage(total_out, total_in)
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

pub fn decompressor_new(type_: Compression) -> Decompressor {
    let decoder: Option<Box<dyn Decoder>> = match type_ {
        Compression::None => None,
        Compression::Xz => Some(Box::new(xz::Xz::new(true))),
        Compression::Lz4 => Some(Box::new(lz4::Lz4::new())),
        Compression::Zstd => Some(Box::new(zstd::Zstd::new(false, 0))),
        Compression::Gzip => Some(Box::new(gzip_bzip2::GzipBzip2::gzip())),
        Compression::Bzip2 => Some(Box::new(gzip_bzip2::GzipBzip2::bzip2())),
    };
    Decompressor {
        type_,
        decoder,
        finished: false,
    }
}

pub fn decompressor_type(d: &Decompressor) -> Compression {
    d.type_
}

/// Creates the decompressor for what starts with `data`, false if that is not enough to tell.
pub fn decompressor_detect(decompressor: &mut Option<Decompressor>, data: &[u8]) -> bool {
    if decompressor.is_some() {
        return true;
    }
    let Some(magic) = data.first_chunk() else {
        return false;
    };
    let type_ = compression_detect_from_magic(magic).unwrap_or_default();
    log_debug!(
        "Detected compression type: {}",
        compression_to_string(type_).unwrap_or_default()
    );
    *decompressor = Some(decompressor_new(type_));
    true
}

pub fn decompressor_force_off(decompressor: &mut Option<Decompressor>) {
    *decompressor = Some(decompressor_new(Compression::None));
}

/// Passes what `data` decompresses to on to `callback`. Empty `data` signals that no further input will
/// be provided, which fails with `EBADMSG` if the compressed data was truncated.
pub fn decompressor_push(
    d: &mut Decompressor,
    data: &[u8],
    callback: &mut dyn FnMut(&[u8]) -> Result,
) -> Result {
    if d.finished && data.is_empty() {
        // The previous stream was correctly finished, and it was the last one.
        return Ok(());
    }

    let Some(decoder) = &mut d.decoder else {
        if d.finished {
            return Err(Errno::EBADMSG);
        }
        if data.is_empty() {
            d.finished = true;
            return Ok(());
        }
        return callback(data);
    };

    if d.finished && d.type_ == Compression::Xz {
        return Err(Errno::EBADMSG);
    }
    d.finished = false;

    let mut input = data;
    loop {
        // Out of memory is all that can go wrong apart from the data.
        match decoder.step(&mut input).ok().ok_or(Errno::EBADMSG)? {
            Step::Output => callback(decoder.output())?,
            Step::StreamEnd => {
                d.finished = input.is_empty();
                if d.finished {
                    return Ok(());
                }
            }
            Step::NeedInput => {
                if data.is_empty() {
                    d.finished = decoder.can_end();
                    return if d.finished {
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

/// Compresses a stream piece by piece.
pub struct Compressor {
    type_: Compression,
    encoder: Option<Box<dyn Encoder>>,
}

trait Encoder {
    fn write(&mut self, data: &[u8]) -> Result<Vec<u8>>;
    fn finish(&mut self) -> Result<Vec<u8>>;
}

pub fn compressor_new(type_: Compression) -> Result<Compressor> {
    let encoder: Option<Box<dyn Encoder>> = match type_ {
        Compression::None => None,
        Compression::Xz => Some(Box::new(xz::XzEncoder::new()?)),
        Compression::Lz4 => Some(Box::new(lz4::Lz4Encoder::new())),
        Compression::Zstd => Some(Box::new(zstd::ZstdEncoder::new())),
        Compression::Gzip => Some(Box::new(gzip_bzip2::GzipBzip2Encoder::gzip(None)?)),
        Compression::Bzip2 => Some(Box::new(gzip_bzip2::GzipBzip2Encoder::bzip2(None)?)),
    };
    Ok(Compressor { type_, encoder })
}

pub fn compressor_type(c: &Compressor) -> Compression {
    c.type_
}

/// Compresses more data. Returns the output that is ready, which may well be nothing.
pub fn compressor_start(c: &mut Compressor, data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    match &mut c.encoder {
        Some(e) => e.write(data),
        None => Ok(data.to_vec()),
    }
}

/// Returns the rest of the output.
pub fn compressor_finish(c: &mut Compressor) -> Result<Vec<u8>> {
    match &mut c.encoder {
        Some(e) => e.finish(),
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
#[path = "../tests/compress.rs"]
mod tests;
