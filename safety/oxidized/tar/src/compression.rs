//! The three compressors that are built in, and how to tell which one a file is from. For others tar starts a program.

use std::io::{self, BufWriter, Read, Write};
use std::num::NonZeroU64;
use std::thread;

use bzip2::read::MultiBzDecoder;
use bzip2::write::BzEncoder;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use lzma_rust2::{XzOptions, XzReader, XzWriterMt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    None,
    Gzip,
    Bzip2,
    Xz,
}

pub enum Compressor {
    BuiltIn(Compression),
    Program(&'static str),
}

impl Compressor {
    /// By the suffix, for `--auto-compress`.
    pub fn for_file(name: &str) -> Option<Self> {
        Some(match name.rsplit_once('.')?.1 {
            "gz" | "tgz" | "taz" => Self::BuiltIn(Compression::Gzip),
            "bz2" | "tbz" | "tbz2" | "tz2" => Self::BuiltIn(Compression::Bzip2),
            "xz" | "txz" => Self::BuiltIn(Compression::Xz),
            "Z" | "taZ" => Self::Program("compress"),
            "lz" => Self::Program("lzip"),
            "lzma" | "tlz" => Self::Program("lzma"),
            "lzo" => Self::Program("lzop"),
            "zst" | "tzst" => Self::Program("zstd"),
            _ => return None,
        })
    }

    /// By the first six bytes. None if it is not compressed.
    pub fn of_content(start: &[u8]) -> Option<Self> {
        Some(match start {
            [0x1f, 0x8b, ..] => Self::BuiltIn(Compression::Gzip),
            [b'B', b'Z', b'h', ..] => Self::BuiltIn(Compression::Bzip2),
            [0xFD, b'7', b'z', b'X', b'Z', 0] => Self::BuiltIn(Compression::Xz),
            [0x28, 0xB5, 0x2F, 0xFD, ..] => Self::Program("zstd"),
            [b'L', b'Z', b'I', b'P', ..] => Self::Program("lzip"),
            [0x5D, 0, 0, ..] => Self::Program("lzma"),
            _ => return None,
        })
    }
}

/// A file can have several compressed parts, one behind the other, as those of `pbzip2` do.
pub fn reader(compression: Compression, input: Box<dyn Read>) -> Box<dyn Read> {
    match compression {
        Compression::None => input,
        Compression::Gzip => Box::new(MultiGzDecoder::new(input)),
        Compression::Bzip2 => Box::new(MultiBzDecoder::new(input)),
        Compression::Xz => Box::new(XzReader::new(input, true)),
    }
}

/// Something that has to be told that nothing more comes. The end of an archive would be lost with a full disk otherwise.
pub trait Finish: Write {
    fn finish(self: Box<Self>) -> io::Result<()>;
}

pub fn writer<'a>(
    compression: Compression,
    output: impl Write + 'a,
) -> io::Result<Box<dyn Finish + 'a>> {
    const SIZE: usize = 1 << 16;
    let output = BufWriter::with_capacity(SIZE, output);
    Ok(match compression {
        Compression::None => Box::new(output),
        Compression::Gzip => Box::new(GzEncoder::new(output, flate2::Compression::default())),
        Compression::Bzip2 => Box::new(BzEncoder::new(output, bzip2::Compression::default())),
        Compression::Xz => {
            // As xz does it by itself. Each thread needs about 150 MB.
            const BLOCK: NonZeroU64 = NonZeroU64::new(24 << 20).unwrap();
            const MOST_THREADS: usize = 4;
            let threads = thread::available_parallelism().map_or(1, |threads| threads.get());
            let mut options = XzOptions::with_preset(6);
            options.set_block_size(Some(BLOCK));
            let threads = threads.min(MOST_THREADS) as u32;
            Box::new(XzWriterMt::new(output, options, threads)?)
        }
    })
}

impl<W: Write> Finish for BufWriter<W> {
    fn finish(mut self: Box<Self>) -> io::Result<()> {
        self.flush()
    }
}

impl<W: Write> Finish for GzEncoder<W> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        (*self).finish()?.flush()
    }
}

impl<W: Write> Finish for BzEncoder<W> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        (*self).finish()?.flush()
    }
}

impl<W: Write> Finish for XzWriterMt<W> {
    fn finish(self: Box<Self>) -> io::Result<()> {
        (*self).finish()?.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::{Compression, Compressor, reader, writer};
    use std::io::{Cursor, Read, Write};

    #[test]
    fn reads_all_parts() {
        for compression in [Compression::Gzip, Compression::Bzip2, Compression::Xz] {
            let mut file = Vec::new();
            for part in ["one", "two"] {
                let mut output = writer(compression, &mut file).unwrap();
                output.write_all(part.as_bytes()).unwrap();
                output.finish().unwrap();
            }
            let found = Compressor::of_content(&file[..6]);
            assert!(matches!(found, Some(Compressor::BuiltIn(found)) if found == compression));
            let mut text = String::new();
            let mut input = reader(compression, Box::new(Cursor::new(file)));
            input.read_to_string(&mut text).unwrap();
            assert_eq!(text, "onetwo");
        }
    }
}
