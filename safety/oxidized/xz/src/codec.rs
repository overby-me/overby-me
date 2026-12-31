//! Packs and unpacks a stream in one of the formats.

use std::io::{self, Read, Write};

use crate::check::{Check, Checker};
use crate::container::{self, Packing, Unpacking};
use crate::filter::{self, Filter, Lzma};
use crate::input::{CORRUPT, Input, UNKNOWN, UNSUPPORTED, in_our_words, problem};
use crate::options::Format;

const XZ_MAGIC: &[u8] = b"\xfd7zXZ\x00";
const LZIP_MAGIC: &[u8] = b"LZIP";
const BUFFER: usize = 1 << 16;
/// Of the size in the header of `.lzma`.
const NOT_KNOWN: u64 = u64::MAX;

pub fn pack(
    input: impl Read,
    output: &mut dyn Write,
    format: Format,
    options: &Packing,
) -> io::Result<()> {
    let input = Input::new(input);
    let chain = options.blocks.first().map_or(&[][..], |(chain, _)| chain);
    let mut packer = match format {
        Format::Auto | Format::Xz => return container::pack(&input, output, options),
        Format::Raw => filter::writer(chain, output)?,
        Format::Lzma => match chain {
            [Filter::Lzma1(lzma) | Filter::Lzma2(lzma)] => filter::alone_writer(*lzma, output)?,
            _ => {
                return Err(io::Error::other(
                    "The .lzma format supports only the LZMA1 filter",
                ));
            }
        },
        Format::Lzip => {
            let message = "Compression of lzip files (.lz) is not supported";
            return Err(io::Error::new(io::ErrorKind::Unsupported, message));
        }
    };
    io::copy(&mut &input, &mut packer)?;
    packer.finish()
}

/// With `copies_unknown`, what is in no format is passed on as it is. Returns what the user should hear although all went well.
pub fn unpack(
    input: impl Read,
    output: &mut dyn Write,
    format: Format,
    raw_chain: &[Filter],
    copies_unknown: bool,
    options: &Unpacking,
) -> io::Result<Option<&'static str>> {
    let input = Input::new(input);
    let start = input.peek(13)?;
    let format = match format {
        Format::Auto if start.starts_with(XZ_MAGIC) => Format::Xz,
        Format::Auto if start.starts_with(LZIP_MAGIC) => Format::Lzip,
        Format::Auto if is_known(&start) => Format::Lzma,
        // Too short to be sure.
        Format::Auto if !start.is_empty() && XZ_MAGIC.starts_with(&start) => Format::Xz,
        Format::Auto if copies_unknown => {
            io::copy(&mut &input, output)?;
            return Ok(None);
        }
        Format::Auto => return Err(problem(UNKNOWN)),
        format => format,
    };
    match format {
        Format::Xz => return container::unpack(&input, output, options),
        Format::Lzip => unpack_lzip(&input, output, options)?,
        Format::Lzma => unpack_alone(&input, output)?,
        Format::Raw | Format::Auto => {
            let mut data = filter::reader(raw_chain, &input).map_err(in_our_words)?;
            copy(&mut data, &input, output, |_| {})?;
            drop(data);
            if !input.is_at_end()? {
                return Err(problem(CORRUPT));
            }
        }
    }
    Ok(None)
}

/// Whether a file with this start is in one of the formats. The one of LZMA_Alone has no mark, only a header of 13 bytes in which
/// not every number makes sense. The rules are those of xz.
pub fn is_known(start: &[u8]) -> bool {
    if start.starts_with(XZ_MAGIC) || start.starts_with(LZIP_MAGIC) {
        return true;
    }
    let Some(&[properties, d0, d1, d2, d3, ref size @ ..]) = start.first_chunk::<13>() else {
        return false;
    };
    let dictionary = u32::from_le_bytes([d0, d1, d2, d3]);
    let is_usual = dictionary == u32::MAX
        || dictionary.is_power_of_two()
        || dictionary % 3 == 0 && (dictionary / 3).is_power_of_two();
    let size = u64::from_le_bytes(*size);
    properties < 9 * 5 * 5 && is_usual && (size == NOT_KNOWN || size <= 1 << 38)
}

/// All that `data` has, with a look at each part.
fn copy<R: Read>(
    data: &mut dyn Read,
    input: &Input<R>,
    output: &mut dyn Write,
    mut look: impl FnMut(&[u8]),
) -> io::Result<()> {
    let mut buffer = vec![0; BUFFER];
    loop {
        let result = data.read(&mut buffer);
        input.check_end()?;
        let length = result.map_err(in_our_words)?;
        if length == 0 {
            return Ok(());
        }
        look(&buffer[..length]);
        output.write_all(&buffer[..length])?;
    }
}

fn unpack_alone<R: Read>(input: &Input<R>, output: &mut dyn Write) -> io::Result<()> {
    let header: [u8; 13] = input.bytes()?;
    if !is_known(&header) {
        return Err(problem(UNKNOWN));
    }
    let properties = u32::from(header[0]);
    let size = u64::from_le_bytes(header[5..].try_into().unwrap_or_default());
    let lzma = Lzma {
        dictionary: u32::from_le_bytes([header[1], header[2], header[3], header[4]]),
        lc: properties % 9,
        lp: properties / 9 % 5,
        pb: properties / 45,
        ..Lzma::preset(6, false)
    };
    if lzma.lc + lzma.lp > 4 {
        return Err(problem(UNSUPPORTED));
    }
    let mut data = filter::reader(&[Filter::Lzma1(lzma)], input).map_err(in_our_words)?;
    if size == NOT_KNOWN {
        copy(&mut data, input, output, |_| {})?;
    } else {
        let mut left = size;
        copy(&mut data.by_ref().take(size), input, output, |part| {
            left -= part.len() as u64
        })?;
        // The mark for the end can be there too. If not, a decoder that goes on with zeros makes nothing but zeros of them.
        input.add_zeros();
        let mut more = [0; 1 << 12];
        let is_whole = left == 0
            && match data.read(&mut more) {
                Ok(0) => true,
                Ok(length) => length == more.len() && more.iter().all(|byte| *byte == 0),
                Err(_) => false,
            };
        if !is_whole {
            return Err(problem(CORRUPT));
        }
    }
    drop(data);
    match input.is_at_end()? {
        true => Ok(()),
        false => Err(problem(CORRUPT)),
    }
}

/// Members, one behind the other. Whatever does not start like one ends the file.
fn unpack_lzip<R: Read>(
    input: &Input<R>,
    output: &mut dyn Write,
    options: &Unpacking,
) -> io::Result<()> {
    if input.peek(LZIP_MAGIC.len())? != LZIP_MAGIC {
        return Err(problem(UNKNOWN));
    }
    while input.peek(LZIP_MAGIC.len())? == LZIP_MAGIC {
        let start = input.count();
        let [.., version, bits]: [u8; 6] = input.bytes()?;
        if version > 1 {
            return Err(problem(UNSUPPORTED));
        }
        let dictionary = 1u32.checked_shl(u32::from(bits & 0x1f)).unwrap_or(0);
        let dictionary = dictionary - dictionary / 16 * u32::from(bits >> 5);
        if !(1 << 12..=1 << 29).contains(&dictionary) {
            return Err(problem(CORRUPT));
        }
        let lzma = Lzma {
            dictionary,
            ..Lzma::preset(6, false)
        };
        let mut data = filter::reader(&[Filter::Lzma1(lzma)], input).map_err(in_our_words)?;
        let mut checker = Checker::new(Check::Crc32);
        let mut size = 0u64;
        copy(&mut data, input, output, |part| {
            checker.update(part);
            size += part.len() as u64;
        })?;
        drop(data);
        let end: [u8; 12] = input.bytes()?;
        let has_right_check = options.ignores_check || end[..4] == checker.finish();
        let mut is_right = has_right_check && end[4..] == size.to_le_bytes();
        if version == 1 {
            let member: [u8; 8] = input.bytes()?;
            is_right &= u64::from_le_bytes(member) == input.count() - start;
        }
        if !is_right {
            return Err(problem(CORRUPT));
        }
        if options.is_single_stream {
            break;
        }
    }
    Ok(())
}

/// Of a whole file in memory, for tests.
pub fn unpack_all(file: &[u8]) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    unpack(
        file,
        &mut output,
        Format::Auto,
        &[],
        false,
        &Unpacking::default(),
    )?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{pack, unpack, unpack_all};
    use crate::check::Check;
    use crate::container::{Packing, Unpacking};
    use crate::filter::parse_chain;
    use crate::options::Format;

    fn packed(data: &[u8], format: Format, chain: &str) -> Vec<u8> {
        let options = Packing {
            check: Check::Sha256,
            blocks: vec![(parse_chain(chain).unwrap(), u64::MAX)],
            threads: None,
            largest_block: u64::MAX,
        };
        let mut file = Vec::new();
        pack(data, &mut file, format, &options).unwrap();
        file
    }

    #[test]
    fn knows_the_formats_by_themselves() {
        let data: Vec<u8> = (0..20_000u32).flat_map(|n| (n * 7).to_le_bytes()).collect();
        for data in [&data[..], b"hello, world\n", b""] {
            for (format, chain) in [
                (Format::Xz, "6"),
                (Format::Lzma, "lzma1"),
                (Format::Xz, "x86 delta:dist=4 lzma2"),
            ] {
                let file = packed(data, format, chain);
                assert!(unpack_all(&file).unwrap() == data, "{chain}");
                assert!(unpack_all(&file[..file.len() - 1]).is_err());
                let with_more = [&file[..], b"x"].concat();
                assert!(unpack_all(&with_more).is_err());
            }
        }
    }

    #[test]
    fn needs_the_chain_of_raw_data() {
        for chain in ["lzma1:preset=1", "arm64 lzma2:dict=64KiB"] {
            let file = packed(b"raw, raw, raw", Format::Raw, chain);
            let chain = parse_chain(chain).unwrap();
            let mut output = Vec::new();
            unpack(
                &file[..],
                &mut output,
                Format::Raw,
                &chain,
                false,
                &Unpacking::default(),
            )
            .unwrap();
            assert_eq!(output, b"raw, raw, raw");
        }
    }

    #[test]
    fn passes_on_what_it_does_not_know() {
        let text = b"not packed at all";
        assert!(unpack_all(text).is_err());
        let mut output = Vec::new();
        unpack(
            &text[..],
            &mut output,
            Format::Auto,
            &[],
            true,
            &Unpacking::default(),
        )
        .unwrap();
        assert_eq!(output, text);
    }

    #[test]
    fn reads_the_size_in_the_header_of_lzma() {
        let mut file = packed(b"hello, hello", Format::Lzma, "0");
        for (size, is_right) in [(12u64, true), (13, false), (11, false), (0, false)] {
            file[5..13].copy_from_slice(&size.to_le_bytes());
            assert_eq!(unpack_all(&file).is_ok(), is_right, "{size}");
        }
    }
}
