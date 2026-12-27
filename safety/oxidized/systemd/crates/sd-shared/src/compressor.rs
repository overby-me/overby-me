//! The push interface of `src/basic/compress.c`, on the libraries that upstream loads at run time.
//!
//! `sd_journal::compress` has implementations of its own, whose output differs from that of these libraries. Images that
//! are exported have to be the same as upstream's.

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::{NonNull, null, null_mut};

use sd_basic::compress::compression_detect_from_magic;
pub use sd_basic::compress::{COMPRESS_PIPE_BUFFER_SIZE, Compression};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, dlsym_table, log_debug};

/// So much is needed to recognize a format.
pub const COMPRESSION_MAGIC_BYTES_MAX: usize = 6;

/// `lzma_stream`
#[repr(C)]
struct LzmaStream {
    next_in: *const u8,
    avail_in: usize,
    total_in: u64,
    next_out: *mut u8,
    avail_out: usize,
    total_out: u64,
    allocator: *const c_void,
    internal: *mut c_void,
    reserved_ptr: [*mut c_void; 4],
    seek_pos: u64,
    reserved_int: [u64; 3],
    reserved_enum: [c_int; 2],
}

const LZMA_OK: c_int = 0;
const LZMA_STREAM_END: c_int = 1;
const LZMA_RUN: c_int = 0;
const LZMA_FINISH: c_int = 3;
const LZMA_PRESET_DEFAULT: u32 = 6;
const LZMA_CHECK_CRC64: c_int = 4;
const LZMA_TELL_UNSUPPORTED_CHECK: u32 = 0x02;
const LZMA_CONCATENATED: u32 = 0x08;

dlsym_table! {
    struct Lzma("liblzma.so.5") {
        lzma_code: fn(*mut LzmaStream, c_int) -> c_int,
        lzma_easy_encoder: fn(*mut LzmaStream, u32, c_int) -> c_int,
        lzma_end: fn(*mut LzmaStream),
        lzma_stream_decoder: fn(*mut LzmaStream, u64, u32) -> c_int,
    }
}

/// `LZ4F_preferences_t`
#[repr(C)]
#[derive(Default)]
struct Lz4Preferences {
    block_size_id: c_uint,
    block_mode: c_uint,
    content_checksum_flag: c_uint,
    frame_type: c_uint,
    content_size: u64,
    dict_id: c_uint,
    block_checksum_flag: c_uint,
    compression_level: c_int,
    auto_flush: c_uint,
    favor_dec_speed: c_uint,
    reserved: [c_uint; 3],
}

const LZ4F_VERSION: c_uint = 100;
const LZ4F_MAX256KB: c_uint = 5;

dlsym_table! {
    #[allow(non_snake_case, reason = "the names of the library")]
    struct Lz4("liblz4.so.1") {
        LZ4F_compressBegin: fn(*mut c_void, *mut u8, usize, *const Lz4Preferences) -> usize,
        LZ4F_compressBound: fn(usize, *const Lz4Preferences) -> usize,
        LZ4F_compressEnd: fn(*mut c_void, *mut u8, usize, *const c_void) -> usize,
        LZ4F_compressUpdate: fn(*mut c_void, *mut u8, usize, *const u8, usize, *const c_void) -> usize,
        LZ4F_createCompressionContext: fn(*mut *mut c_void, c_uint) -> usize,
        LZ4F_createDecompressionContext: fn(*mut *mut c_void, c_uint) -> usize,
        LZ4F_decompress: fn(*mut c_void, *mut u8, *mut usize, *const u8, *mut usize, *const c_void) -> usize,
        LZ4F_freeCompressionContext: fn(*mut c_void) -> usize,
        LZ4F_freeDecompressionContext: fn(*mut c_void) -> usize,
        LZ4F_isError: fn(usize) -> c_uint,
    }
}

/// `ZSTD_inBuffer`
#[repr(C)]
struct ZstdIn {
    src: *const u8,
    size: usize,
    pos: usize,
}

/// `ZSTD_outBuffer`
#[repr(C)]
struct ZstdOut {
    dst: *mut u8,
    size: usize,
    pos: usize,
}

const ZSTD_C_COMPRESSION_LEVEL: c_int = 100;
const ZSTD_C_CHECKSUM_FLAG: c_int = 201;
const ZSTD_CLEVEL_DEFAULT: c_int = 3;
const ZSTD_E_CONTINUE: c_int = 0;
const ZSTD_E_END: c_int = 2;

dlsym_table! {
    #[allow(non_snake_case, reason = "the names of the library")]
    struct Zstd("libzstd.so.1") {
        ZSTD_CCtx_setParameter: fn(*mut c_void, c_int, c_int) -> usize,
        ZSTD_compressStream2: fn(*mut c_void, *mut ZstdOut, *mut ZstdIn, c_int) -> usize,
        ZSTD_createCCtx: fn() -> *mut c_void,
        ZSTD_createDCtx: fn() -> *mut c_void,
        ZSTD_decompressStream: fn(*mut c_void, *mut ZstdOut, *mut ZstdIn) -> usize,
        ZSTD_freeCCtx: fn(*mut c_void) -> usize,
        ZSTD_freeDCtx: fn(*mut c_void) -> usize,
        ZSTD_getErrorName: fn(usize) -> *const c_char,
        ZSTD_isError: fn(usize) -> c_uint,
    }
}

/// `z_stream`
#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: *const c_void,
    zfree: *const c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

const Z_NO_FLUSH: c_int = 0;
const Z_FINISH: c_int = 4;
const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_BUF_ERROR: c_int = -5;
const Z_DEFAULT_COMPRESSION: c_int = -1;
const Z_DEFLATED: c_int = 8;
const Z_DEFAULT_STRATEGY: c_int = 0;
const Z_STREAM_SIZE: c_int = size_of::<ZStream>() as c_int;
/// The library compares the first character only.
const ZLIB_VERSION: &CStr = c"1.3.1";
/// `MAX_WBITS`, and 16 for the header of gzip.
const ZLIB_WBITS_GZIP: c_int = 15 + 16;

dlsym_table! {
    #[allow(non_snake_case, reason = "the names of the library")]
    struct Zlib("libz.so.1") {
        deflateInit2_: fn(*mut ZStream, c_int, c_int, c_int, c_int, c_int, *const c_char, c_int) -> c_int,
        deflate: fn(*mut ZStream, c_int) -> c_int,
        deflateEnd: fn(*mut ZStream) -> c_int,
        inflateInit2_: fn(*mut ZStream, c_int, *const c_char, c_int) -> c_int,
        inflate: fn(*mut ZStream, c_int) -> c_int,
        inflateEnd: fn(*mut ZStream) -> c_int,
        inflateReset: fn(*mut ZStream) -> c_int,
    }
}

/// `bz_stream`
#[repr(C)]
struct BzStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: [c_uint; 2],
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: [c_uint; 2],
    state: *mut c_void,
    bzalloc: *const c_void,
    bzfree: *const c_void,
    opaque: *mut c_void,
}

const BZ_RUN: c_int = 0;
const BZ_FINISH: c_int = 2;
const BZ_OK: c_int = 0;
const BZ_RUN_OK: c_int = 1;
const BZ_FINISH_OK: c_int = 3;
const BZ_STREAM_END: c_int = 4;

dlsym_table! {
    #[allow(non_snake_case, reason = "the names of the library")]
    struct Bzip2("libbz2.so.1") {
        BZ2_bzCompressInit: fn(*mut BzStream, c_int, c_int, c_int) -> c_int,
        BZ2_bzCompress: fn(*mut BzStream, c_int) -> c_int,
        BZ2_bzCompressEnd: fn(*mut BzStream) -> c_int,
        BZ2_bzDecompressInit: fn(*mut BzStream, c_int, c_int) -> c_int,
        BZ2_bzDecompress: fn(*mut BzStream) -> c_int,
        BZ2_bzDecompressEnd: fn(*mut BzStream) -> c_int,
    }
}

/// Loads the library of a format, to find out early whether it is there.
pub fn dlopen_compress(c: Compression, log_level: i32) -> Result {
    match c {
        Compression::None => Ok(()),
        Compression::Xz => Lzma::get(log_level).map(drop),
        Compression::Lz4 => Lz4::get(log_level).map(drop),
        Compression::Zstd => Zstd::get(log_level).map(drop),
        Compression::Gzip => Zlib::get(log_level).map(drop),
        Compression::Bzip2 => Bzip2::get(log_level).map(drop),
    }
}

/// All that upstream can be built with, whether or not the library is installed.
pub fn compression_supported(_c: Compression) -> bool {
    true
}

/// A structure of a library that may point back to it, and so must not move.
struct Stream<T> {
    s: T,
    _pin: PhantomPinned,
}

type Pinned<T> = Pin<Box<Stream<T>>>;

/// # Safety
///
/// `T` has to be a structure for which all bytes zero are a valid value, and what the library expects.
unsafe fn zeroed<T>() -> Pinned<T> {
    Box::pin(Stream {
        // SAFETY: the caller's promise.
        s: unsafe { std::mem::zeroed() },
        _pin: PhantomPinned,
    })
}

fn stream<T>(p: &mut Pinned<T>) -> &mut T {
    // SAFETY: only the fields are written through the reference, nobody moves the structure out of it.
    &mut unsafe { p.as_mut().get_unchecked_mut() }.s
}

struct Lz4Encoder {
    ctx: NonNull<c_void>,
    /// Of the frame, for the first output.
    header: Vec<u8>,
}

enum Codec {
    None,
    Xz(&'static Lzma, Pinned<LzmaStream>),
    Lz4Encoder(&'static Lz4, Lz4Encoder),
    Lz4Decoder(&'static Lz4, NonNull<c_void>),
    ZstdEncoder(&'static Zstd, NonNull<c_void>),
    ZstdDecoder(&'static Zstd, NonNull<c_void>),
    Gzip(&'static Zlib, Pinned<ZStream>),
    Bzip2(&'static Bzip2, Pinned<BzStream>),
}

/// Compresses if made by [`compressor_new()`], decompresses otherwise.
pub struct Compressor {
    codec: Codec,
    encoding: bool,
    finished: bool,
}

pub type Decompressor = Compressor;

impl Drop for Compressor {
    fn drop(&mut self) {
        match &mut self.codec {
            Codec::None => {}
            Codec::Xz(lib, s) => {
                // SAFETY: it was initialized by the library, or is zero, which is fine too.
                unsafe { (lib.lzma_end)(stream(s)) };
            }
            Codec::Lz4Encoder(lib, e) => {
                // SAFETY: made by the library, and not used again.
                unsafe { (lib.LZ4F_freeCompressionContext)(e.ctx.as_ptr()) };
            }
            Codec::Lz4Decoder(lib, ctx) => {
                // SAFETY: as above.
                unsafe { (lib.LZ4F_freeDecompressionContext)(ctx.as_ptr()) };
            }
            Codec::ZstdEncoder(lib, ctx) => {
                // SAFETY: as above.
                unsafe { (lib.ZSTD_freeCCtx)(ctx.as_ptr()) };
            }
            Codec::ZstdDecoder(lib, ctx) => {
                // SAFETY: as above.
                unsafe { (lib.ZSTD_freeDCtx)(ctx.as_ptr()) };
            }
            Codec::Gzip(lib, s) => {
                let end = if self.encoding {
                    lib.deflateEnd
                } else {
                    lib.inflateEnd
                };
                // SAFETY: the counterpart of the function that initialized it.
                unsafe { end(stream(s)) };
            }
            Codec::Bzip2(lib, s) => {
                let end = if self.encoding {
                    lib.BZ2_bzCompressEnd
                } else {
                    lib.BZ2_bzDecompressEnd
                };
                // SAFETY: as above.
                unsafe { end(stream(s)) };
            }
        }
    }
}

fn lz4_preferences() -> Lz4Preferences {
    Lz4Preferences {
        block_size_id: LZ4F_MAX256KB,
        ..Default::default()
    }
}

fn lz4_check(lib: &Lz4, r: usize, e: Errno) -> Result<usize> {
    // SAFETY: a pure function.
    if unsafe { (lib.LZ4F_isError)(r) } != 0 {
        return Err(e);
    }
    Ok(r)
}

fn zstd_check(lib: &Zstd, r: usize, e: Errno) -> Result<usize> {
    // SAFETY: a pure function.
    if unsafe { (lib.ZSTD_isError)(r) } != 0 {
        return Err(e);
    }
    Ok(r)
}

fn decompressor_new(type_: Compression) -> Result<Decompressor> {
    let codec = match type_ {
        Compression::None => Codec::None,
        Compression::Xz => {
            let lib = Lzma::get(LOG_DEBUG)?;
            // SAFETY: LZMA_STREAM_INIT is zero.
            let mut s = unsafe { zeroed::<LzmaStream>() };
            let flags = LZMA_TELL_UNSUPPORTED_CHECK | LZMA_CONCATENATED;
            // SAFETY: the structure is initialized as documented.
            if unsafe { (lib.lzma_stream_decoder)(stream(&mut s), u64::MAX, flags) } != LZMA_OK {
                return Err(Errno::EIO);
            }
            Codec::Xz(lib, s)
        }
        Compression::Lz4 => {
            let lib = Lz4::get(LOG_DEBUG)?;
            let mut ctx = null_mut();
            // SAFETY: fills in the pointer.
            let r = unsafe { (lib.LZ4F_createDecompressionContext)(&mut ctx, LZ4F_VERSION) };
            lz4_check(lib, r, Errno::ENOMEM)?;
            Codec::Lz4Decoder(lib, NonNull::new(ctx).ok_or(Errno::ENOMEM)?)
        }
        Compression::Zstd => {
            let lib = Zstd::get(LOG_DEBUG)?;
            // SAFETY: takes no arguments.
            let ctx = unsafe { (lib.ZSTD_createDCtx)() };
            Codec::ZstdDecoder(lib, NonNull::new(ctx).ok_or(Errno::ENOMEM)?)
        }
        Compression::Gzip => {
            let lib = Zlib::get(LOG_DEBUG)?;
            // SAFETY: zero is documented for all fields that have to be set before.
            let mut s = unsafe { zeroed::<ZStream>() };
            let version = ZLIB_VERSION.as_ptr();
            // SAFETY: the structure is initialized, and version and size describe it.
            let r = unsafe {
                (lib.inflateInit2_)(stream(&mut s), ZLIB_WBITS_GZIP, version, Z_STREAM_SIZE)
            };
            if r != Z_OK {
                return Err(Errno::EIO);
            }
            Codec::Gzip(lib, s)
        }
        Compression::Bzip2 => {
            let lib = Bzip2::get(LOG_DEBUG)?;
            // SAFETY: zero is documented for all fields that have to be set before.
            let mut s = unsafe { zeroed::<BzStream>() };
            // SAFETY: the structure is initialized.
            if unsafe { (lib.BZ2_bzDecompressInit)(stream(&mut s), 0, 0) } != BZ_OK {
                return Err(Errno::EIO);
            }
            Codec::Bzip2(lib, s)
        }
    };
    Ok(Compressor {
        codec,
        encoding: false,
        finished: false,
    })
}

/// False if `data` is too short to tell the format, then call it again with more from the start.
pub fn decompressor_detect(decompressor: &mut Option<Decompressor>, data: &[u8]) -> Result<bool> {
    if decompressor.is_some() {
        return Ok(true);
    }
    if data.len() < COMPRESSION_MAGIC_BYTES_MAX {
        return Ok(false);
    }
    let type_ = compression_detect_from_magic(data).unwrap_or(Compression::None);
    log_debug!("Detected compression type: {type_}");
    *decompressor = Some(decompressor_new(type_)?);
    Ok(true)
}

/// Passes on what follows as it is.
pub fn decompressor_force_off(decompressor: &mut Option<Decompressor>) {
    *decompressor = Some(Compressor {
        codec: Codec::None,
        encoding: false,
        finished: false,
    });
}

pub fn compressor_new(type_: Compression) -> Result<Compressor> {
    let codec = match type_ {
        Compression::None => Codec::None,
        Compression::Xz => {
            let lib = Lzma::get(LOG_DEBUG)?;
            // SAFETY: LZMA_STREAM_INIT is zero.
            let mut s = unsafe { zeroed::<LzmaStream>() };
            // SAFETY: the structure is initialized as documented.
            let r = unsafe {
                (lib.lzma_easy_encoder)(stream(&mut s), LZMA_PRESET_DEFAULT, LZMA_CHECK_CRC64)
            };
            if r != LZMA_OK {
                return Err(Errno::EIO);
            }
            Codec::Xz(lib, s)
        }
        Compression::Lz4 => {
            let lib = Lz4::get(LOG_DEBUG)?;
            let mut ctx = null_mut();
            // SAFETY: fills in the pointer.
            let r = unsafe { (lib.LZ4F_createCompressionContext)(&mut ctx, LZ4F_VERSION) };
            lz4_check(lib, r, Errno::ENOMEM)?;
            let mut encoder = Lz4Encoder {
                ctx: NonNull::new(ctx).ok_or(Errno::ENOMEM)?,
                header: Vec::new(),
            };
            let preferences = lz4_preferences();
            // SAFETY: a pure function on a valid structure.
            let bound = unsafe { (lib.LZ4F_compressBound)(0, &preferences) };
            encoder.header.resize(bound, 0);
            let header = encoder.header.as_mut_ptr();
            // SAFETY: the context is valid, and the buffer has the given size.
            let n = unsafe { (lib.LZ4F_compressBegin)(ctx, header, bound, &preferences) };
            let n = lz4_check(lib, n, Errno::EINVAL);
            encoder.header.truncate(n.unwrap_or(0));
            // From here on the destructor frees the context, on errors, too.
            let codec = Codec::Lz4Encoder(lib, encoder);
            if let Err(e) = n {
                drop(Compressor {
                    codec,
                    encoding: true,
                    finished: false,
                });
                return Err(e);
            }
            codec
        }
        Compression::Zstd => {
            let lib = Zstd::get(LOG_DEBUG)?;
            // SAFETY: takes no arguments.
            let ctx = NonNull::new(unsafe { (lib.ZSTD_createCCtx)() }).ok_or(Errno::ENOMEM)?;
            let c = Compressor {
                codec: Codec::ZstdEncoder(lib, ctx),
                encoding: true,
                finished: false,
            };
            let set = |parameter, value| {
                // SAFETY: the context is valid.
                unsafe { (lib.ZSTD_CCtx_setParameter)(ctx.as_ptr(), parameter, value) }
            };
            zstd_check(
                lib,
                set(ZSTD_C_COMPRESSION_LEVEL, ZSTD_CLEVEL_DEFAULT),
                Errno::EIO,
            )?;
            let r = set(ZSTD_C_CHECKSUM_FLAG, 1);
            if zstd_check(lib, r, Errno::EIO).is_err() {
                // SAFETY: a pure function.
                let name = unsafe { (lib.ZSTD_getErrorName)(r) };
                // SAFETY: always a constant string.
                let name = unsafe { CStr::from_ptr(name) };
                log_debug!(
                    "Failed to enable ZSTD checksum, ignoring: {}",
                    name.to_string_lossy()
                );
            }
            return Ok(c);
        }
        Compression::Gzip => {
            let lib = Zlib::get(LOG_DEBUG)?;
            // SAFETY: zero is documented for all fields that have to be set before.
            let mut s = unsafe { zeroed::<ZStream>() };
            let version = ZLIB_VERSION.as_ptr();
            // SAFETY: the structure is initialized, and version and size describe it.
            let r = unsafe {
                (lib.deflateInit2_)(
                    stream(&mut s),
                    Z_DEFAULT_COMPRESSION,
                    Z_DEFLATED,
                    ZLIB_WBITS_GZIP,
                    8,
                    Z_DEFAULT_STRATEGY,
                    version,
                    Z_STREAM_SIZE,
                )
            };
            if r != Z_OK {
                return Err(Errno::EIO);
            }
            Codec::Gzip(lib, s)
        }
        Compression::Bzip2 => {
            let lib = Bzip2::get(LOG_DEBUG)?;
            // SAFETY: zero is documented for all fields that have to be set before.
            let mut s = unsafe { zeroed::<BzStream>() };
            // SAFETY: the structure is initialized.
            if unsafe { (lib.BZ2_bzCompressInit)(stream(&mut s), 9, 0, 0) } != BZ_OK {
                return Err(Errno::EIO);
            }
            Codec::Bzip2(lib, s)
        }
    };
    Ok(Compressor {
        codec,
        encoding: true,
        finished: false,
    })
}

/// The free part of the buffer, which has at least one byte more than now, and at least `need` in all.
fn enlarge_buffer(buffer: &mut Vec<u8>, need: usize) -> (*mut u8, usize) {
    let need = need.max(buffer.len() + 1).max(COMPRESS_PIPE_BUFFER_SIZE);
    if buffer.capacity() < need {
        buffer.reserve(need - buffer.len());
    }
    let free = buffer.spare_capacity_mut();
    (free.as_mut_ptr().cast(), free.len())
}

/// # Safety
///
/// A library has filled in the first `n` bytes of what [`enlarge_buffer()`] returned.
unsafe fn advance_buffer(buffer: &mut Vec<u8>, n: usize) {
    debug_assert!(buffer.len() + n <= buffer.capacity(), "more than fits");
    // SAFETY: the caller's promise.
    unsafe { buffer.set_len(buffer.len() + n) };
}

fn uint(n: usize) -> Result<c_uint> {
    c_uint::try_from(n).map_err(|_e| Errno::EFBIG)
}

impl Compressor {
    /// `compressor_type()`
    pub fn compression(&self) -> Compression {
        match self.codec {
            Codec::None => Compression::None,
            Codec::Xz(..) => Compression::Xz,
            Codec::Lz4Encoder(..) | Codec::Lz4Decoder(..) => Compression::Lz4,
            Codec::ZstdEncoder(..) | Codec::ZstdDecoder(..) => Compression::Zstd,
            Codec::Gzip(..) => Compression::Gzip,
            Codec::Bzip2(..) => Compression::Bzip2,
        }
    }

    /// `compressor_start()`: compresses a piece. What comes out replaces the contents of `buffer`, unless `data` is empty,
    /// and it may be nothing.
    pub fn start(&mut self, data: &[u8], buffer: &mut Vec<u8>) -> Result {
        if !self.encoding {
            return Err(Errno::EINVAL);
        }
        if data.is_empty() {
            return Ok(());
        }
        buffer.clear();
        match &mut self.codec {
            Codec::None => buffer.extend_from_slice(data),
            Codec::Xz(lib, s) => {
                let s = stream(s);
                s.next_in = data.as_ptr();
                s.avail_in = data.len();
                while s.avail_in > 0 {
                    let (p, n) = enlarge_buffer(buffer, 0);
                    s.next_out = p;
                    s.avail_out = n;
                    // SAFETY: both buffers have the given sizes.
                    if unsafe { (lib.lzma_code)(s, LZMA_RUN) } != LZMA_OK {
                        return Err(Errno::EIO);
                    }
                    // SAFETY: that is what the library has written.
                    unsafe { advance_buffer(buffer, n - s.avail_out) };
                }
            }
            Codec::Lz4Encoder(lib, e) => {
                buffer.append(&mut e.header);
                // SAFETY: a pure function on a valid structure.
                let bound = unsafe { (lib.LZ4F_compressBound)(data.len(), &lz4_preferences()) };
                let (p, n) = enlarge_buffer(buffer, buffer.len() + bound);
                let ctx = e.ctx.as_ptr();
                // SAFETY: both buffers have the given sizes, and the context is valid.
                let n = unsafe {
                    (lib.LZ4F_compressUpdate)(ctx, p, n, data.as_ptr(), data.len(), null())
                };
                let n = lz4_check(lib, n, Errno::EIO)?;
                // SAFETY: that is what the library has written.
                unsafe { advance_buffer(buffer, n) };
            }
            Codec::ZstdEncoder(lib, ctx) => {
                let mut input = ZstdIn {
                    src: data.as_ptr(),
                    size: data.len(),
                    pos: 0,
                };
                while input.pos < input.size {
                    zstd_compress(lib, *ctx, &mut input, buffer, ZSTD_E_CONTINUE)?;
                }
            }
            Codec::Gzip(lib, s) => {
                let s = stream(s);
                s.next_in = data.as_ptr();
                s.avail_in = uint(data.len())?;
                while s.avail_in > 0 {
                    if deflate(lib, s, buffer, Z_NO_FLUSH) != Z_OK {
                        return Err(Errno::EIO);
                    }
                }
            }
            Codec::Bzip2(lib, s) => {
                let s = stream(s);
                s.next_in = data.as_ptr();
                s.avail_in = uint(data.len())?;
                while s.avail_in > 0 {
                    if bz_compress(lib, s, buffer, BZ_RUN) != BZ_RUN_OK {
                        return Err(Errno::EIO);
                    }
                }
            }
            Codec::Lz4Decoder(..) | Codec::ZstdDecoder(..) => return Err(Errno::EOPNOTSUPP),
        }
        Ok(())
    }

    /// `compressor_finish()`: what is still in the library and the end of the stream. It replaces the contents of `buffer`.
    pub fn finish(&mut self, buffer: &mut Vec<u8>) -> Result {
        if !self.encoding {
            return Err(Errno::EINVAL);
        }
        buffer.clear();
        match &mut self.codec {
            Codec::None => {}
            Codec::Xz(lib, s) => {
                let s = stream(s);
                s.avail_in = 0;
                loop {
                    let (p, n) = enlarge_buffer(buffer, 0);
                    s.next_out = p;
                    s.avail_out = n;
                    // SAFETY: there is no input, and the output has the given size.
                    let r = unsafe { (lib.lzma_code)(s, LZMA_FINISH) };
                    if !matches!(r, LZMA_OK | LZMA_STREAM_END) {
                        return Err(Errno::EIO);
                    }
                    // SAFETY: that is what the library has written.
                    unsafe { advance_buffer(buffer, n - s.avail_out) };
                    if r == LZMA_STREAM_END {
                        break;
                    }
                }
            }
            Codec::Lz4Encoder(lib, e) => {
                // SAFETY: a pure function on a valid structure.
                let bound = unsafe { (lib.LZ4F_compressBound)(0, &lz4_preferences()) };
                let (p, n) = enlarge_buffer(buffer, bound);
                // SAFETY: the buffer has the given size, and the context is valid.
                let n = unsafe { (lib.LZ4F_compressEnd)(e.ctx.as_ptr(), p, n, null()) };
                let n = lz4_check(lib, n, Errno::EIO)?;
                // SAFETY: that is what the library has written.
                unsafe { advance_buffer(buffer, n) };
            }
            Codec::ZstdEncoder(lib, ctx) => {
                let mut input = ZstdIn {
                    src: null(),
                    size: 0,
                    pos: 0,
                };
                while zstd_compress(lib, *ctx, &mut input, buffer, ZSTD_E_END)? != 0 {}
            }
            Codec::Gzip(lib, s) => {
                let s = stream(s);
                s.avail_in = 0;
                loop {
                    match deflate(lib, s, buffer, Z_FINISH) {
                        Z_OK => {}
                        Z_STREAM_END => break,
                        _ => return Err(Errno::EIO),
                    }
                }
            }
            Codec::Bzip2(lib, s) => {
                let s = stream(s);
                s.avail_in = 0;
                loop {
                    match bz_compress(lib, s, buffer, BZ_FINISH) {
                        BZ_FINISH_OK => {}
                        BZ_STREAM_END => break,
                        _ => return Err(Errno::EIO),
                    }
                }
            }
            Codec::Lz4Decoder(..) | Codec::ZstdDecoder(..) => return Err(Errno::EOPNOTSUPP),
        }
        Ok(())
    }

    /// `decompressor_push()`: decompresses a piece and hands the result to `callback`, in several calls or none. Without
    /// data the stream ends, which is `EBADMSG` if it is not complete.
    #[expect(clippy::too_many_lines, reason = "as in C, with one arm per library")]
    pub fn push(&mut self, data: &[u8], callback: &mut dyn FnMut(&[u8]) -> Result) -> Result {
        if self.encoding {
            return Err(Errno::EINVAL);
        }
        if self.finished && data.is_empty() {
            return Ok(());
        }
        let last = data.is_empty();
        match &mut self.codec {
            Codec::None => {
                if self.finished {
                    return Err(Errno::EBADMSG);
                }
                if last {
                    self.finished = true;
                    return Ok(());
                }
                callback(data)
            }
            Codec::Xz(lib, s) => {
                if self.finished {
                    return Err(Errno::EBADMSG);
                }
                let s = stream(s);
                s.next_in = data.as_ptr();
                s.avail_in = data.len();
                let mut buffer = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
                loop {
                    s.next_out = buffer.as_mut_ptr();
                    s.avail_out = buffer.len();
                    let action = if last { LZMA_FINISH } else { LZMA_RUN };
                    // SAFETY: both buffers have the given sizes.
                    let r = unsafe { (lib.lzma_code)(s, action) };
                    if !matches!(r, LZMA_OK | LZMA_STREAM_END) {
                        return Err(Errno::EBADMSG);
                    }
                    let produced = buffer.len().checked_sub(s.avail_out).ok_or(Errno::EIO)?;
                    if produced > 0 {
                        callback(&buffer[..produced])?;
                    }
                    if r == LZMA_STREAM_END {
                        if s.avail_in > 0 {
                            return Err(Errno::EBADMSG);
                        }
                        self.finished = true;
                        return Ok(());
                    }
                    if s.avail_in == 0 && s.avail_out > 0 {
                        return truncated(last);
                    }
                }
            }
            Codec::Lz4Decoder(lib, ctx) => {
                let mut src = data;
                let mut buffer = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
                self.finished = false;
                loop {
                    let mut produced = buffer.len();
                    let mut consumed = src.len();
                    // SAFETY: both buffers have the given sizes, and the context is valid.
                    let r = unsafe {
                        (lib.LZ4F_decompress)(
                            ctx.as_ptr(),
                            buffer.as_mut_ptr(),
                            &mut produced,
                            src.as_ptr(),
                            &mut consumed,
                            null(),
                        )
                    };
                    let r = lz4_check(lib, r, Errno::EBADMSG)?;
                    src = src.get(consumed..).ok_or(Errno::EIO)?;
                    let output = buffer.get(..produced).ok_or(Errno::EIO)?;
                    if !output.is_empty() {
                        callback(output)?;
                    }
                    if src.is_empty() {
                        if r == 0 {
                            self.finished = true;
                            return Ok(());
                        }
                        // A full buffer means that there may be more in the library.
                        if produced < buffer.len() {
                            return truncated(last);
                        }
                    }
                }
            }
            Codec::ZstdDecoder(lib, ctx) => {
                let mut input = ZstdIn {
                    src: data.as_ptr(),
                    size: data.len(),
                    pos: 0,
                };
                let mut buffer = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
                self.finished = false;
                loop {
                    let mut output = ZstdOut {
                        dst: buffer.as_mut_ptr(),
                        size: buffer.len(),
                        pos: 0,
                    };
                    // SAFETY: both buffers have the given sizes, and the context is valid.
                    let r = unsafe {
                        (lib.ZSTD_decompressStream)(ctx.as_ptr(), &mut output, &mut input)
                    };
                    let r = zstd_check(lib, r, Errno::EBADMSG)?;
                    let produced = output.pos;
                    if input.pos > input.size {
                        return Err(Errno::EIO);
                    }
                    let output = buffer.get(..produced).ok_or(Errno::EIO)?;
                    if !output.is_empty() {
                        callback(output)?;
                    }
                    if input.pos == input.size {
                        if r == 0 {
                            self.finished = true;
                            return Ok(());
                        }
                        if produced < buffer.len() {
                            return truncated(last);
                        }
                    }
                }
            }
            Codec::Gzip(lib, s) => {
                let s = stream(s);
                s.avail_in = uint(data.len())?;
                s.next_in = data.as_ptr();
                let mut buffer = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
                loop {
                    if self.finished {
                        // SAFETY: the stream is initialized.
                        if unsafe { (lib.inflateReset)(s) } != Z_OK {
                            return Err(Errno::EIO);
                        }
                        self.finished = false;
                    }
                    s.next_out = buffer.as_mut_ptr();
                    s.avail_out = COMPRESS_PIPE_BUFFER_SIZE as c_uint;
                    // SAFETY: both buffers have the given sizes.
                    let r = unsafe { (lib.inflate)(s, Z_NO_FLUSH) };
                    // Z_BUF_ERROR means that there was nothing to do, since the last round has used up all input and
                    // filled the buffer. With input left it would go on forever.
                    if !matches!(r, Z_OK | Z_STREAM_END) && !(r == Z_BUF_ERROR && s.avail_in == 0) {
                        return Err(Errno::EBADMSG);
                    }
                    let left = s.avail_out as usize;
                    let produced = buffer.len().checked_sub(left).ok_or(Errno::EIO)?;
                    if produced > 0 {
                        callback(&buffer[..produced])?;
                    }
                    if r == Z_STREAM_END {
                        self.finished = true;
                        if s.avail_in > 0 {
                            continue;
                        }
                        return Ok(());
                    }
                    if s.avail_in == 0 && s.avail_out > 0 {
                        return truncated(last);
                    }
                }
            }
            Codec::Bzip2(lib, s) => {
                let s = stream(s);
                s.avail_in = uint(data.len())?;
                s.next_in = data.as_ptr();
                let mut buffer = vec![0; COMPRESS_PIPE_BUFFER_SIZE];
                loop {
                    if self.finished {
                        // SAFETY: the stream is initialized.
                        unsafe { (lib.BZ2_bzDecompressEnd)(s) };
                        // SAFETY: it may be initialized again after that.
                        if unsafe { (lib.BZ2_bzDecompressInit)(s, 0, 0) } != BZ_OK {
                            return Err(Errno::EIO);
                        }
                        self.finished = false;
                    }
                    s.next_out = buffer.as_mut_ptr();
                    s.avail_out = COMPRESS_PIPE_BUFFER_SIZE as c_uint;
                    // SAFETY: both buffers have the given sizes.
                    let r = unsafe { (lib.BZ2_bzDecompress)(s) };
                    if !matches!(r, BZ_OK | BZ_STREAM_END) {
                        return Err(Errno::EBADMSG);
                    }
                    let left = s.avail_out as usize;
                    let produced = buffer.len().checked_sub(left).ok_or(Errno::EIO)?;
                    if produced > 0 {
                        callback(&buffer[..produced])?;
                    }
                    if r == BZ_STREAM_END {
                        self.finished = true;
                        if s.avail_in > 0 {
                            continue;
                        }
                        return Ok(());
                    }
                    if s.avail_in == 0 && s.avail_out > 0 {
                        return truncated(last);
                    }
                }
            }
            Codec::Lz4Encoder(..) | Codec::ZstdEncoder(..) => Err(Errno::EINVAL),
        }
    }
}

/// No progress is possible with the input so far, which is an error if there is no more.
fn truncated(last: bool) -> Result {
    if last {
        return Err(Errno::EBADMSG);
    }
    Ok(())
}

fn zstd_compress(
    lib: &Zstd,
    ctx: NonNull<c_void>,
    input: &mut ZstdIn,
    buffer: &mut Vec<u8>,
    op: c_int,
) -> Result<usize> {
    let (dst, size) = enlarge_buffer(buffer, 0);
    let mut output = ZstdOut { dst, size, pos: 0 };
    // SAFETY: both buffers have the given sizes, and the context is valid.
    let r = unsafe { (lib.ZSTD_compressStream2)(ctx.as_ptr(), &mut output, input, op) };
    let r = zstd_check(lib, r, Errno::EIO)?;
    // SAFETY: that is what the library has written.
    unsafe { advance_buffer(buffer, output.pos) };
    Ok(r)
}

fn deflate(lib: &Zlib, s: &mut ZStream, buffer: &mut Vec<u8>, flush: c_int) -> c_int {
    let (p, n) = enlarge_buffer(buffer, 0);
    let avail = c_uint::try_from(n).unwrap_or(c_uint::MAX);
    s.next_out = p;
    s.avail_out = avail;
    // SAFETY: both buffers have the given sizes.
    let r = unsafe { (lib.deflate)(s, flush) };
    // SAFETY: that is what the library has written.
    unsafe { advance_buffer(buffer, (avail - s.avail_out) as usize) };
    r
}

fn bz_compress(lib: &Bzip2, s: &mut BzStream, buffer: &mut Vec<u8>, action: c_int) -> c_int {
    let (p, n) = enlarge_buffer(buffer, 0);
    let avail = c_uint::try_from(n).unwrap_or(c_uint::MAX);
    s.next_out = p;
    s.avail_out = avail;
    // SAFETY: both buffers have the given sizes.
    let r = unsafe { (lib.BZ2_bzCompress)(s, action) };
    // SAFETY: that is what the library has written.
    unsafe { advance_buffer(buffer, (avail - s.avail_out) as usize) };
    r
}

/// Without a header, in one piece, and `EBADMSG` unless the result fills `dst`.
pub fn decompress_zlib_raw(src: &[u8], dst: &mut [u8], wbits: i32) -> Result {
    let lib = Zlib::get(LOG_DEBUG)?;
    let avail_in = uint(src.len())?;
    let avail_out = uint(dst.len())?;
    // SAFETY: zero is documented for all fields that have to be set before.
    let mut s = unsafe { zeroed::<ZStream>() };
    let z = stream(&mut s);
    z.next_in = src.as_ptr();
    z.avail_in = avail_in;
    z.next_out = dst.as_mut_ptr();
    z.avail_out = avail_out;
    // SAFETY: the structure is initialized, and version and size describe it.
    if unsafe { (lib.inflateInit2_)(z, wbits, ZLIB_VERSION.as_ptr(), Z_STREAM_SIZE) } != Z_OK {
        return Err(Errno::EIO);
    }
    // SAFETY: both buffers have the given sizes.
    let r = unsafe { (lib.inflate)(z, Z_FINISH) };
    let complete = z.avail_out == 0;
    // SAFETY: the stream is initialized, and not used again.
    unsafe { (lib.inflateEnd)(z) };
    if r != Z_STREAM_END || !complete {
        return Err(Errno::EBADMSG);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress(c: Compression, pieces: &[&[u8]]) -> Vec<u8> {
        let mut compressor = compressor_new(c).unwrap();
        assert_eq!(compressor.compression(), c);
        let (mut all, mut buffer) = (Vec::new(), Vec::new());
        for piece in pieces {
            compressor.start(piece, &mut buffer).unwrap();
            all.append(&mut buffer);
        }
        compressor.finish(&mut buffer).unwrap();
        all.append(&mut buffer);
        all
    }

    fn decompress(pieces: &[&[u8]]) -> Result<Vec<u8>> {
        let mut d = None;
        assert_eq!(decompressor_detect(&mut d, pieces[0]), Ok(true));
        let mut d = d.unwrap();
        let mut out = Vec::new();
        let mut callback = |p: &[u8]| {
            out.extend_from_slice(p);
            Ok(())
        };
        for piece in pieces {
            d.push(piece, &mut callback)?;
        }
        d.push(&[], &mut callback)?;
        Ok(out)
    }

    /// Those whose library is found, which is not the case on every machine that runs the tests.
    fn available() -> impl Iterator<Item = Compression> {
        Compression::ALL
            .iter()
            .copied()
            .filter(|c| match dlopen_compress(*c, LOG_DEBUG) {
                Ok(()) => true,
                Err(_) => {
                    eprintln!("no library for {c}, skipping");
                    false
                }
            })
    }

    #[test]
    fn push_api() {
        let text = b"foofoofoofoo AAAA aaaaaaaaa ghost busters barbarbar FFF\0";
        for c in available() {
            let compressed = compress(c, &[text]);
            assert_eq!(decompress(&[&compressed]).unwrap(), text, "{c}");
            // Byte by byte, after the magic.
            let mut pieces = vec![&compressed[..8]];
            pieces.extend(compressed[8..].chunks(1));
            assert_eq!(decompress(&pieces).unwrap(), text, "{c}");
        }
    }

    #[test]
    fn detect() {
        let mut d = None;
        assert_eq!(decompressor_detect(&mut d, b"x"), Ok(false));
        assert!(d.is_none(), "too short to tell");
        assert_eq!(decompressor_detect(&mut d, b"xxxxxx"), Ok(true));
        assert_eq!(d.as_ref().unwrap().compression(), Compression::None);
        decompressor_force_off(&mut d);
        assert_eq!(d.as_ref().unwrap().compression(), Compression::None);
        assert_eq!(d.unwrap().start(b"x", &mut Vec::new()), Err(Errno::EINVAL));
    }

    /// Upstream's decompressor_push_output_buffer_boundary: the end of the input and a full output buffer coincide.
    #[test]
    fn output_buffer_boundary() {
        let src: Vec<u8> = (0..4 * COMPRESS_PIPE_BUFFER_SIZE)
            .map(|i| (i / 64) as u8)
            .collect();
        for c in available() {
            let full = compress(c, &src.chunks(100_000).collect::<Vec<_>>());
            for split in [6, full.len() / 3, full.len() / 2, full.len() - 1] {
                let split = split.max(6);
                let (a, b) = full.split_at(split);
                assert_eq!(decompress(&[a, b]).unwrap(), src, "{c} {split}");
            }
        }
    }

    #[test]
    fn concatenated_and_broken() {
        for c in available().filter(|c| *c != Compression::None) {
            let one = compress(c, &[b"hello ".repeat(1000).as_slice()]);
            let two = [one.as_slice(), &one].concat();
            assert_eq!(decompress(&[&two]).unwrap().len(), 12000, "{c}");
            let short = &one[..one.len() - 1];
            assert_eq!(decompress(&[short]), Err(Errno::EBADMSG), "{c}");
            let garbage = [one.as_slice(), b"garbage"].concat();
            assert_eq!(decompress(&[&garbage]), Err(Errno::EBADMSG), "{c}");
        }
    }

    #[test]
    fn zlib_raw() {
        if dlopen_compress(Compression::Gzip, LOG_DEBUG).is_err() {
            eprintln!("no zlib, skipping");
            return;
        }
        // The deflate stream within gzip: 10 bytes of header and 8 at the end.
        let gz = compress(Compression::Gzip, &[b"hello hello hello"]);
        let raw = &gz[10..gz.len() - 8];
        let mut out = [0; 17];
        assert_eq!(decompress_zlib_raw(raw, &mut out, -15), Ok(()));
        assert_eq!(&out, b"hello hello hello");
        assert_eq!(
            decompress_zlib_raw(raw, &mut [0; 18], -15),
            Err(Errno::EBADMSG)
        );
        assert_eq!(
            decompress_zlib_raw(raw, &mut [0; 16], -15),
            Err(Errno::EBADMSG)
        );
    }
}
