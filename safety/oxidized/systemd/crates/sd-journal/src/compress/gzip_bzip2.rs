use bzip2::Action;
use flate2::{FlushCompress, FlushDecompress, Status};
use sd_basic::{Errno, Result};

use super::{COMPRESS_PIPE_BUFFER_SIZE, Decoder, Encoder, Step};

const WBITS: u8 = 15;

enum Decompress {
    Gzip(flate2::Decompress),
    Bzip2(bzip2::Decompress),
}

impl Decompress {
    /// Returns how much was read and written, and whether the stream is complete.
    fn run(&mut self, input: &[u8], output: &mut [u8]) -> Result<(usize, usize, bool)> {
        let bad = Errno::EBADMSG;
        match self {
            Self::Gzip(s) => {
                let before = (s.total_in(), s.total_out());
                let end = s
                    .decompress(input, output, FlushDecompress::None)
                    .ok()
                    .ok_or(bad)?
                    == Status::StreamEnd;
                Ok((
                    (s.total_in() - before.0) as usize,
                    (s.total_out() - before.1) as usize,
                    end,
                ))
            }
            Self::Bzip2(s) => {
                let before = (s.total_in(), s.total_out());
                let end = s.decompress(input, output).ok().ok_or(bad)? == bzip2::Status::StreamEnd;
                Ok((
                    (s.total_in() - before.0) as usize,
                    (s.total_out() - before.1) as usize,
                    end,
                ))
            }
        }
    }

    fn renew(&mut self) {
        *self = match self {
            Self::Gzip(_) => Self::Gzip(flate2::Decompress::new_gzip(WBITS)),
            Self::Bzip2(_) => Self::Bzip2(bzip2::Decompress::new(false)),
        };
    }
}

#[derive(PartialEq, Eq)]
enum State {
    Running,
    /// Complete, but that was not reported yet.
    Ended,
    Done,
}

pub struct GzipBzip2 {
    stream: Decompress,
    state: State,
    out: Vec<u8>,
    len: usize,
}

impl GzipBzip2 {
    fn new(stream: Decompress) -> Self {
        Self {
            stream,
            state: State::Running,
            out: vec![0; COMPRESS_PIPE_BUFFER_SIZE],
            len: 0,
        }
    }

    pub fn gzip() -> Self {
        Self::new(Decompress::Gzip(flate2::Decompress::new_gzip(WBITS)))
    }

    pub fn bzip2() -> Self {
        Self::new(Decompress::Bzip2(bzip2::Decompress::new(false)))
    }
}

impl Decoder for GzipBzip2 {
    fn step(&mut self, input: &mut &[u8]) -> Result<Step> {
        if self.state == State::Done && !input.is_empty() {
            self.stream.renew();
            self.state = State::Running;
        }
        if self.state == State::Running {
            let (read, written, end) = self.stream.run(input, &mut self.out)?;
            *input = &input[read..];
            self.len = written;
            if end {
                self.state = State::Ended;
            }
            if written > 0 {
                return Ok(Step::Output);
            }
            if !end && read == 0 && !input.is_empty() {
                return Err(Errno::EBADMSG);
            }
        }
        if self.state == State::Ended {
            self.state = State::Done;
            return Ok(Step::StreamEnd);
        }
        Ok(Step::NeedInput)
    }

    fn output(&self) -> &[u8] {
        &self.out[..self.len]
    }
}

/// `wbits` as in zlib's inflateInit2(): negative for a raw stream, 8..15 for one with a zlib header, 16
/// more for one with a gzip header. `EBADMSG` unless there are exactly `dst_size` bytes in it.
pub fn decompress_zlib_raw(src: &[u8], dst_size: usize, wbits: i32) -> Result<Vec<u8>> {
    let mut stream = match wbits {
        -15..=-9 => flate2::Decompress::new_with_window_bits(false, -wbits as u8),
        // As zlib does it: 8 is not possible for a raw stream
        -8 => flate2::Decompress::new_with_window_bits(false, 9),
        9..=15 => flate2::Decompress::new_with_window_bits(true, wbits as u8),
        25..=31 => flate2::Decompress::new_gzip((wbits - 16) as u8),
        _ => return Err(Errno::EIO),
    };
    let mut dst = Vec::new();
    dst.try_reserve_exact(dst_size).ok().ok_or(Errno::ENOMEM)?;
    dst.resize(dst_size, 0);
    match stream.decompress(src, &mut dst, FlushDecompress::Finish) {
        Ok(Status::StreamEnd) if stream.total_out() == dst_size as u64 => Ok(dst),
        _ => Err(Errno::EBADMSG),
    }
}

enum Compress {
    Gzip(flate2::Compress),
    Bzip2(bzip2::Compress),
}

pub struct GzipBzip2Encoder(Compress);

impl GzipBzip2Encoder {
    pub fn gzip(level: Option<u32>) -> Result<Self> {
        let level = match level {
            None => flate2::Compression::default(),
            Some(l @ 0..=9) => flate2::Compression::new(l),
            Some(_) => return Err(Errno::ENOMEM),
        };
        Ok(Self(Compress::Gzip(flate2::Compress::new_gzip(
            level, WBITS,
        ))))
    }

    pub fn bzip2(level: Option<u32>) -> Result<Self> {
        match level.unwrap_or(9) {
            l @ 1..=9 => Ok(Self(Compress::Bzip2(bzip2::Compress::new(
                bzip2::Compression::new(l),
                0,
            )))),
            _ => Err(Errno::ENOMEM),
        }
    }

    fn run(&mut self, mut input: &[u8], finish: bool) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        while finish || !input.is_empty() {
            out.reserve(COMPRESS_PIPE_BUFFER_SIZE);
            let (read, end) = match &mut self.0 {
                Compress::Gzip(s) => {
                    let before = s.total_in();
                    let flush = if finish {
                        FlushCompress::Finish
                    } else {
                        FlushCompress::None
                    };
                    let status = s
                        .compress_vec(input, &mut out, flush)
                        .ok()
                        .ok_or(Errno::EIO)?;
                    (s.total_in() - before, status == Status::StreamEnd)
                }
                Compress::Bzip2(s) => {
                    let before = s.total_in();
                    let action = if finish { Action::Finish } else { Action::Run };
                    let status = s
                        .compress_vec(input, &mut out, action)
                        .ok()
                        .ok_or(Errno::EIO)?;
                    (s.total_in() - before, status == bzip2::Status::StreamEnd)
                }
            };
            input = &input[read as usize..];
            if end {
                break;
            }
        }
        Ok(out)
    }
}

impl Encoder for GzipBzip2Encoder {
    fn write(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.run(data, false)
    }

    fn finish(&mut self) -> Result<Vec<u8>> {
        self.run(&[], true)
    }
}

pub fn compress_blob_gzip(src: &[u8], level: i32) -> Result<Vec<u8>> {
    GzipBzip2Encoder::gzip(u32::try_from(level).ok())?.run(src, true)
}

pub fn compress_blob_bzip2(src: &[u8], level: i32) -> Result<Vec<u8>> {
    GzipBzip2Encoder::bzip2(u32::try_from(level).ok())?.run(src, true)
}
