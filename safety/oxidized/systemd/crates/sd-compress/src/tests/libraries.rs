//! Upstream's `src/basic/compress.c` on the C libraries that it loads, for comparisons. `$COMPRESSION_LIBRARIES` has their
//! directories, with colons in between.

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::{NonNull, null, null_mut};

use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_ERR;
use sd_basic::{Errno, Result, dlsym_table};

use crate::{COMPRESS_PIPE_BUFFER_SIZE, Compression};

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

/// `lzma_options_lzma`, of which only the library knows the contents
type LzmaOptions = [u64; 32];

/// `lzma_filter`
#[repr(C)]
struct LzmaFilter {
    id: u64,
    options: *const LzmaOptions,
}

dlsym_table! {
    struct Lzma("liblzma.so.5", without note) {
        lzma_alone_decoder: fn(*mut LzmaStream, u64) -> c_int,
        lzma_code: fn(*mut LzmaStream, c_int) -> c_int,
        lzma_easy_encoder: fn(*mut LzmaStream, u32, c_int) -> c_int,
        lzma_end: fn(*mut LzmaStream),
        lzma_lzma_preset: fn(*mut LzmaOptions, u32) -> u8,
        lzma_raw_encoder: fn(*mut LzmaStream, *const LzmaFilter) -> c_int,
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
    struct Lz4("liblz4.so.1", without note) {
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
        LZ4_compress_HC: fn(*const u8, *mut u8, c_int, c_int, c_int) -> c_int,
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
    struct Zstd("libzstd.so.1", without note) {
        ZSTD_CCtx_setParameter: fn(*mut c_void, c_int, c_int) -> usize,
        ZSTD_compress: fn(*mut u8, usize, *const u8, usize, c_int) -> usize,
        ZSTD_compressStream2: fn(*mut c_void, *mut ZstdOut, *mut ZstdIn, c_int) -> usize,
        ZSTD_createCCtx: fn() -> *mut c_void,
        ZSTD_createDCtx: fn() -> *mut c_void,
        ZSTD_decompressStream: fn(*mut c_void, *mut ZstdOut, *mut ZstdIn) -> usize,
        ZSTD_freeCCtx: fn(*mut c_void) -> usize,
        ZSTD_freeDCtx: fn(*mut c_void) -> usize,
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
    struct Zlib("libz.so.1", without note) {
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
    struct Bzip2("libbz2.so.1", without note) {
        BZ2_bzCompressInit: fn(*mut BzStream, c_int, c_int, c_int) -> c_int,
        BZ2_bzCompress: fn(*mut BzStream, c_int) -> c_int,
        BZ2_bzCompressEnd: fn(*mut BzStream) -> c_int,
        BZ2_bzDecompressInit: fn(*mut BzStream, c_int, c_int) -> c_int,
        BZ2_bzDecompress: fn(*mut BzStream) -> c_int,
        BZ2_bzDecompressEnd: fn(*mut BzStream) -> c_int,
    }
}

/// The tables find what is loaded already by its soname.
pub fn load() {
    let path = std::env::var("COMPRESSION_LIBRARIES").expect("COMPRESSION_LIBRARIES is not set");
    for library in [
        "liblzma.so.5",
        "liblz4.so.1",
        "libzstd.so.1",
        "libz.so.1",
        "libbz2.so.1",
    ] {
        let found = path
            .split(':')
            .any(|dir| Library::open(&format!("{dir}/{library}")).is_ok());
        assert!(found, "{library} is not in $COMPRESSION_LIBRARIES");
    }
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

pub fn decompressor_new(type_: Compression) -> Result<Decompressor> {
    let codec = match type_ {
        Compression::None => Codec::None,
        Compression::Xz => {
            let lib = Lzma::get(LOG_ERR)?;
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
            let lib = Lz4::get(LOG_ERR)?;
            let mut ctx = null_mut();
            // SAFETY: fills in the pointer.
            let r = unsafe { (lib.LZ4F_createDecompressionContext)(&mut ctx, LZ4F_VERSION) };
            lz4_check(lib, r, Errno::ENOMEM)?;
            Codec::Lz4Decoder(lib, NonNull::new(ctx).ok_or(Errno::ENOMEM)?)
        }
        Compression::Zstd => {
            let lib = Zstd::get(LOG_ERR)?;
            // SAFETY: takes no arguments.
            let ctx = unsafe { (lib.ZSTD_createDCtx)() };
            Codec::ZstdDecoder(lib, NonNull::new(ctx).ok_or(Errno::ENOMEM)?)
        }
        Compression::Gzip => {
            let lib = Zlib::get(LOG_ERR)?;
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
            let lib = Bzip2::get(LOG_ERR)?;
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

/// Without a header, as libarchive has it in 7-Zip
pub fn compressor_new_lzma1() -> Result<Compressor> {
    const LZMA_FILTER_LZMA1: u64 = 0x4000_0000_0000_0001;
    let lib = Lzma::get(LOG_ERR)?;
    let mut options = [0; 32];
    // SAFETY: the structure is smaller than the array.
    assert_eq!(
        unsafe { (lib.lzma_lzma_preset)(&mut options, LZMA_PRESET_DEFAULT) },
        0
    );
    let filters = [(LZMA_FILTER_LZMA1, &raw const options), (u64::MAX, null())]
        .map(|(id, options)| LzmaFilter { id, options });
    // SAFETY: LZMA_STREAM_INIT is zero.
    let mut s = unsafe { zeroed::<LzmaStream>() };
    // SAFETY: the structure is initialized as documented, and the filters are only read in this call.
    let r = unsafe { (lib.lzma_raw_encoder)(stream(&mut s), filters.as_ptr()) };
    if r != LZMA_OK {
        return Err(Errno::EIO);
    }
    Ok(Compressor {
        codec: Codec::Xz(lib, s),
        encoding: true,
        finished: false,
    })
}

pub fn compressor_new(type_: Compression) -> Result<Compressor> {
    let codec = match type_ {
        Compression::None => Codec::None,
        Compression::Xz => {
            let lib = Lzma::get(LOG_ERR)?;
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
            let lib = Lz4::get(LOG_ERR)?;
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
            let lib = Zstd::get(LOG_ERR)?;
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
            zstd_check(lib, r, Errno::EIO)?;
            return Ok(c);
        }
        Compression::Gzip => {
            let lib = Zlib::get(LOG_ERR)?;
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
            let lib = Bzip2::get(LOG_ERR)?;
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

pub fn decompress_zlib_raw(src: &[u8], dst: &mut [u8], wbits: i32) -> Result {
    let lib = Zlib::get(LOG_ERR)?;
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

/// `.lzma` as a whole. What follows the end is ignored.
pub fn decompress_lzma_alone(src: &[u8], max: usize) -> Result<Vec<u8>> {
    let lib = Lzma::get(LOG_ERR)?;
    let mut dst = vec![0; max];
    // SAFETY: that is how the library wants it.
    let mut s = unsafe { zeroed::<LzmaStream>() };
    let z = stream(&mut s);
    // SAFETY: the structure is initialized.
    assert_eq!(unsafe { (lib.lzma_alone_decoder)(z, u64::MAX) }, LZMA_OK);
    z.next_in = src.as_ptr();
    z.avail_in = src.len();
    z.next_out = dst.as_mut_ptr();
    z.avail_out = dst.len();
    // SAFETY: both buffers have the given sizes.
    let r = unsafe { (lib.lzma_code)(z, LZMA_FINISH) };
    let n = z.total_out as usize;
    // SAFETY: the stream is initialized, and not used again.
    unsafe { (lib.lzma_end)(z) };
    if r != LZMA_STREAM_END {
        return Err(Errno::EBADMSG);
    }
    dst.truncate(n);
    Ok(dst)
}

/// What upstream does for blobs with a level
pub fn compress_blob_with_level(c: Compression, src: &[u8], level: i32) -> Vec<u8> {
    let mut dst = vec![0; 2 * src.len() + 1024];
    let size = dst.len();
    let n = if c == Compression::Lz4 {
        let lib = Lz4::get(LOG_ERR).unwrap();
        // SAFETY: both buffers have the given sizes.
        let n = unsafe {
            let (src_size, size) = (src.len() as c_int, size as c_int);
            (lib.LZ4_compress_HC)(src.as_ptr(), dst.as_mut_ptr(), src_size, size, level)
        };
        assert!(n > 0);
        n as usize
    } else {
        let lib = Zstd::get(LOG_ERR).unwrap();
        // SAFETY: as above.
        let n =
            unsafe { (lib.ZSTD_compress)(dst.as_mut_ptr(), size, src.as_ptr(), src.len(), level) };
        assert!(n <= size);
        n
    };
    dst.truncate(n);
    if c == Compression::Lz4 {
        return [&(src.len() as u64).to_le_bytes()[..], &dst].concat();
    }
    dst
}
