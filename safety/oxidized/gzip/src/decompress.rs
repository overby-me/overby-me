use flate2::{Crc, Decompress, FlushDecompress, Status};
use std::io::{self, Read, Write};

use crate::unlzw;
use crate::unpack;

#[derive(Debug, Default)]
pub struct Decompressed {
    pub members: u64,
    /// Whether something else follows. Zeros do not count, they fill the last block of a tape.
    pub has_garbage: bool,
}

/// What has been read and not used yet.
struct Input<R> {
    reader: R,
    buffer: Vec<u8>,
    used: usize,
}

impl<R: Read> Input<R> {
    /// All there is in the buffer, which is less than `length` only at the end.
    fn peek(&mut self, length: usize) -> io::Result<&[u8]> {
        while self.buffer.len() - self.used < length {
            self.buffer.drain(..self.used);
            self.used = 0;
            let old = self.buffer.len();
            self.buffer.resize(old + (1 << 16), 0);
            let read = self.reader.read(&mut self.buffer[old..]);
            self.buffer
                .truncate(old + read.as_ref().map_or(0, |length| *length));
            if read? == 0 {
                break;
            }
        }
        Ok(&self.buffer[self.used..])
    }

    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        let bytes = self.peek(N)?.first_chunk().copied();
        self.used += N;
        bytes.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected end of file"))
    }

    fn rest(&mut self) -> io::Result<Vec<u8>> {
        let mut rest = self.peek(0)?.to_vec();
        self.used = self.buffer.len();
        self.reader.read_to_end(&mut rest)?;
        Ok(rest)
    }
}

/// All members of a file, or one in the formats of `pack` and `compress`. With `pass_through` what is in no such format is copied.
pub fn decompress_stream<R: Read, W: Write>(
    reader: R,
    mut writer: W,
    pass_through: bool,
) -> io::Result<Decompressed> {
    let mut input = Input {
        reader,
        buffer: Vec::new(),
        used: 0,
    };
    let mut decompressed = Decompressed::default();
    loop {
        match input.peek(3)? {
            [] if decompressed.members == 0 && !pass_through => {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            [] => break,
            // GNU gzip wants two bytes to see what they are.
            [1..=u8::MAX] if decompressed.members > 0 && !pass_through => {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            [0x1f, 0x8b, ..] => decode_gzip_member(&mut input, &mut writer)?,
            [0x1f, 0x1e, ..] => {
                unpack::decompress_pack(&input.rest()?[2..], &mut writer)?;
            }
            [0x1f, 0x9d, _, ..] => {
                unlzw::decompress_lzw(&input.rest()?[2..], &mut writer)?;
            }
            _ if pass_through => {
                writer.write_all(input.peek(0)?)?;
                io::copy(&mut input.reader, &mut writer)?;
                break;
            }
            _ if decompressed.members > 0 => {
                while let start @ [_, ..] = input.peek(1)? {
                    if start.iter().any(|byte| *byte != 0) {
                        decompressed.has_garbage = true;
                        break;
                    }
                    input.used = input.buffer.len();
                }
                break;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not in gzip format",
                ));
            }
        }
        decompressed.members += 1;
    }
    writer.flush()?;
    Ok(decompressed)
}

fn decode_gzip_member<R: Read, W: Write>(input: &mut Input<R>, writer: &mut W) -> io::Result<()> {
    let invalid = |message| Err(io::Error::new(io::ErrorKind::InvalidData, message));
    skip_header(input)?;
    let mut decomp = Decompress::new(false);
    let mut crc = Crc::new();
    let mut out_buf = vec![0u8; 65536];
    loop {
        let in_before = decomp.total_in();
        let out_before = decomp.total_out();
        let status = decomp
            .decompress(input.peek(1)?, &mut out_buf, FlushDecompress::None)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let consumed = (decomp.total_in() - in_before) as usize;
        let produced = (decomp.total_out() - out_before) as usize;
        input.used += consumed;
        crc.update(&out_buf[..produced]);
        writer.write_all(&out_buf[..produced])?;
        if matches!(status, Status::StreamEnd) {
            break;
        }
        if consumed == 0 && produced == 0 {
            // zlib only says that it needs more. GNU gzip finds that the tables make no sense, and says this.
            return invalid("invalid compressed data--format violated");
        }
    }
    if input.take()? != crc.sum().to_le_bytes() {
        return invalid("invalid compressed data--crc error");
    }
    if input.take()? != (decomp.total_out() as u32).to_le_bytes() {
        return invalid("invalid compressed data--length error");
    }
    Ok(())
}

fn skip_header<R: Read>(input: &mut Input<R>) -> io::Result<()> {
    let [_, _, method, flags, ..]: [u8; 10] = input.take()?;
    if method != 8 {
        let message = "not in gzip format";
        return Err(io::Error::new(io::ErrorKind::InvalidData, message));
    }
    if flags & 4 != 0 {
        for _ in 0..u16::from_le_bytes(input.take()?) {
            input.take::<1>()?;
        }
    }
    // A name and a comment, each up to a zero byte.
    for flag in [8, 16] {
        while flags & flag != 0 && input.take()? != [0] {}
    }
    if flags & 2 != 0 {
        input.take::<2>()?;
    }
    Ok(())
}

/// Map flate2’s deflate/gzip error strings to GNU gzip’s canonical wording
/// so upstream tests (hufts, helin-segv, trailing-nul, ...) can compare
/// stderr byte-for-byte.
pub fn canonical_decode_error(e: &io::Error) -> String {
    let s = e.to_string();
    let l = s.to_ascii_lowercase();
    if l.contains("unexpected eof") || l.contains("unexpected end of file") {
        "unexpected end of file".to_string()
    } else if l.contains("invalid gzip header")
        || l.contains("not in gzip")
        || l.contains("invalid magic")
    {
        "not in gzip format".to_string()
    } else if l.contains("corrupt")
        || l.contains("invalid block")
        || l.contains("invalid distance")
        || l.contains("invalid literal")
        || l.contains("invalid deflate")
        || l.contains("format violated")
        || l.contains("deflate decompression")
        || l.contains("decompress")
    {
        "invalid compressed data--format violated".to_string()
    } else if l.contains("crc") {
        "invalid compressed data--crc error".to_string()
    } else if l.contains("length error") {
        "invalid compressed data--length error".to_string()
    } else {
        s
    }
}
