//! Compressed kernels, and what version a kernel has.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use sd_basic::Errno;
use sd_compress::{Compression, Decompressor, decompress_lzma_alone};

use crate::error::{Error, Kind, Result};
use crate::pe::{clip, strip_zeros};
use crate::python::{self, is_space, repr_bytes, shell_join};
use crate::tools::Tools;

/// The numbers in a PE file have 32 bits, so a kernel that is larger has no place there.
const DECOMPRESSED_MAX: usize = u32::MAX as usize;

fn damaged(class: &'static str) -> Error {
    Error::other(class, "The compressed data are damaged")
}

fn decompress(type_: Compression, data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut take = |piece: &[u8]| {
        if out.len() + piece.len() > DECOMPRESSED_MAX {
            return Err(Errno::EFBIG);
        }
        out.extend_from_slice(piece);
        Ok(())
    };
    let mut decompressor = Decompressor::new(type_);
    decompressor
        .push(data, &mut take)
        .and_then(|()| decompressor.push(&[], &mut take))
        .map_err(|e| {
            if e == Errno::EFBIG {
                return Error::os(e, None);
            }
            damaged(match type_ {
                Compression::Gzip => "gzip.BadGzipFile",
                Compression::Bzip2 => "OSError",
                Compression::Lz4 => "RuntimeError",
                _ => "compression.zstd.ZstdError",
            })
        })?;
    Ok(out)
}

fn decompress_lzma(data: &[u8]) -> Result<Vec<u8>> {
    decompress_lzma_alone(data, DECOMPRESSED_MAX).map_err(|_e| damaged("_lzma.LZMAError"))
}

/// What is compressed in a kernel for zboot: linux/drivers/firmware/efi/libstub/zboot-header.S
pub fn get_zboot_kernel(image: &[u8]) -> Result<Vec<u8>> {
    let number = |at: u64| {
        clip(image, at, 4)
            .first_chunk()
            .map(|b| i32::from_le_bytes(*b))
            .ok_or_else(|| Error::other("struct.error", "unpack requires a buffer of 4 bytes"))
    };
    let (start, size) = (number(8)?, number(12)?);
    let type_ = clip(image, 0x18, 6);
    let start = u64::try_from(start)
        .ok()
        .ok_or_else(|| Error::value(format!("negative seek value {start}")))?;
    let payload = || match u64::try_from(size) {
        Ok(size) => Ok(clip(image, start, size)),
        // All there is
        Err(_) if size == -1 => Ok(clip(image, start, u64::MAX)),
        Err(_) => Err(Error::value("read length must be non-negative or -1")),
    };

    if type_.starts_with(b"gzip") {
        decompress(Compression::Gzip, payload()?)
    } else if type_.starts_with(b"lz4") {
        decompress(Compression::Lz4, payload()?)
    } else if type_.starts_with(b"lzma") {
        decompress_lzma(payload()?)
    } else if type_.starts_with(b"lzo") {
        Err(Error::not_implemented("lzo decompression not implemented"))
    } else if type_.starts_with(b"xzkern") {
        Err(Error::not_implemented(
            "xzkern decompression not implemented",
        ))
    } else if type_.starts_with(b"zstd") {
        decompress(Compression::Zstd, payload()?)
    } else {
        Err(Error::not_implemented(format!(
            "unknown compressed type: {}",
            repr_bytes(type_)
        )))
    }
}

/// The contents of a file, decompressed if they are compressed.
pub fn maybe_decompress(data: Vec<u8>) -> Result<Vec<u8>> {
    match data.as_slice() {
        [0x7f, b'E', b'L', b'F', ..] => Ok(data),
        [b'M', b'Z', ..] if clip(&data, 4, 4) == b"zimg" => get_zboot_kernel(&data),
        // Not compressed, for AArch64 and RISC-V. Upstream loses the first eight bytes here.
        [b'M', b'Z', ..] => Ok(data),
        [0x1f, 0x8b, ..] => decompress(Compression::Gzip, &data),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => decompress(Compression::Zstd, &data),
        // The first format of lz4 for files. Upstream recognizes it as well, but its library does not know it.
        [0x02, 0x21, 0x4c, 0x18, ..] => Err(Error::other(
            "RuntimeError",
            "LZ4F_getFrameInfo failed with code: ERROR_frameType_unknown",
        )),
        [0x04, 0x22, 0x4d, 0x18, ..] => {
            eprintln!("Newer lz4 stream format detected! This may not boot!");
            decompress(Compression::Lz4, &data)
        }
        [0x89, b'L', b'Z', b'O', ..] => {
            Err(Error::not_implemented("lzo decompression not implemented"))
        }
        [b'B', b'Z', b'h', ..] => decompress(Compression::Bzip2, &data),
        [0x5d, 0, 0, ..] => decompress_lzma(&data),
        _ => Err(Error::not_implemented(format!(
            "unknown file format (starts with {})",
            repr_bytes(clip(&data, 0, 4))
        ))),
    }
}

/// The version in `VERSION (BUILDER) #NUMBER...`
fn parse_version(text: &str) -> Option<&str> {
    let end = text.find(' ')?;
    let (version, rest) = text.split_at(end);
    let valid = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._+-".contains(c);
    let builder = rest.strip_prefix(" (")?;
    let (builder, rest) = builder.split_at(builder.find([' ', ')'])?);
    (!version.is_empty()
        && version.chars().all(valid)
        && !builder.is_empty()
        && rest.starts_with(") #"))
    .then_some(version)
}

/// From the header of the kernel for the real mode: <https://docs.kernel.org/arch/x86/boot.html#the-real-mode-kernel-header>
fn scrape_x86(image: &[u8]) -> Result<String> {
    if clip(image, 0x202, 4) != b"HdrS" {
        return Err(Error::value("Real-Mode Kernel Header magic not found"));
    }
    let Some(offset) = clip(image, 0x20e, 2).first_chunk() else {
        return Err(Error::other("IndexError", "index out of range"));
    };
    let text = clip(image, 0x200 + u64::from(u16::from_le_bytes(*offset)), 128);
    let text = text.split(|b| *b == 0).next().unwrap_or_default();
    parse_version(python::decode(text)?)
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            Error::value(format!(
                "Cannot parse version-host-release uname string: {}",
                repr_bytes(text)
            ))
        })
}

/// The first note that readelf prints like this, and in it the description:
///
/// ```text
///   Linux  0x00000008  OPEN
///    description data: 36 2e 38 00
/// ```
fn parse_notes(notes: &str) -> Option<String> {
    let lines: Vec<&str> = notes.split('\n').collect();
    let is_header = |line: &str| {
        let words: Vec<&str> = python::split(line).collect();
        let [name, size, kind] = words[..] else {
            return false;
        };
        let hex = |c: u8| matches!(c, b'0'..=b'9' | b'a'..=b'f');
        line.starts_with(is_space)
            && !line.ends_with(is_space)
            && name == "Linux"
            && kind == "OPEN"
            && size
                .strip_prefix("0x")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(hex))
    };
    let description = |line: &str| {
        let line = line.strip_prefix(is_space)?.trim_start_matches(is_space);
        let bytes = python::rstrip(line.strip_prefix("description data: ")?);
        let bytes: Option<Vec<u8>> = bytes
            .split(' ')
            .filter(|b| !b.is_empty())
            .map(|b| u8::from_str_radix(b, 16).ok())
            .collect();
        bytes
    };
    let pair = lines
        .iter()
        .zip(lines.iter().skip(1))
        .filter(|(header, _)| is_header(header))
        .find_map(|(_, next)| description(next))?;
    Some(
        strip_zeros(&pair)
            .iter()
            .map(|b| char::from(*b))
            .collect::<String>(),
    )
}

fn scrape_elf(filename: &Path, tools: &Tools) -> Result<String> {
    let cmd: [OsString; 3] = [
        tools.find("readelf", None, None)?,
        "--notes".into(),
        filename.into(),
    ];
    eprintln!("+ {}", shell_join(&cmd));
    let output = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::inherit())
        .output()
        .map_err(|e| Error::io(&e, Path::new(&cmd[0])))?;
    if !output.status.success() {
        return Err(Error::value(python::strip(python::decode(&output.stderr)?)));
    }
    parse_notes(python::decode(&output.stdout)?)
        .ok_or_else(|| Error::value("Cannot find Linux version note"))
}

/// `Linux version 6.0.8-300.fc37.ppc64le (mockbuild@...` anywhere in the kernel
fn find_version(image: &[u8]) -> Option<&[u8]> {
    const START: &[u8] = b"Linux version ";
    let mut rest = image;
    loop {
        let at = rest.windows(START.len()).position(|w| w == START)?;
        rest = &rest[at + START.len()..];
        let end = rest
            .iter()
            .position(|b| matches!(b, b' ' | b'\t'..=b'\r'))
            .unwrap_or(rest.len());
        let (version, after) = rest.split_at(end);
        if let [digit, b'.', _, ..] = version
            && digit.is_ascii_digit()
            && after.starts_with(b" (")
        {
            return Some(version);
        }
    }
}

fn scrape_generic(filename: &Path) -> Result<String> {
    let image = maybe_decompress(python::read_bytes(filename)?)?;
    let version = find_version(&image).ok_or_else(|| {
        Error::value(format!(
            "Cannot find b'Linux version (?P<version>\\\\d\\\\.\\\\S+) \\\\(' in {}",
            filename.display()
        ))
    })?;
    Ok(python::decode(version)?.to_owned())
}

/// What `uname -r` will say. None if nobody knows.
pub fn scrape_uname(filename: &Path, tools: &Tools) -> Result<Option<String>> {
    let x86 = || {
        // Kernels are read more than once, but then in parts only.
        let image = python::read_bytes(filename)?;
        scrape_x86(&image)
    };
    for found in [
        &x86 as &dyn Fn() -> Result<String>,
        &|| scrape_elf(filename, tools),
        &|| scrape_generic(filename),
    ] {
        match found() {
            Ok(version) => {
                eprintln!("Found uname version: {version}");
                return Ok(Some(version));
            }
            Err(e) if e.kind == Kind::Value => eprintln!("{}", e.message),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "tests/kernel.rs"]
mod tests;
