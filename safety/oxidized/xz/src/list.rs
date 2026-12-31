//! `xz -l`: what the index at the end of each stream says about a file. Nothing is unpacked for it.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::check::{crc32, size_of_check};
use crate::cli::describe;
use crate::container::{BlockHeader, HEADER_MAGIC, footer, number};
use crate::filter::{Filter, Machine, memory_to_unpack};
use crate::input::{CORRUPT, UNKNOWN, problem};
use crate::names;
use crate::options::{Format, Options};

/// Of the header of a stream, and of its footer.
const HEADER_SIZE: u64 = 12;
/// The largest number that the format has.
const LARGEST: u64 = u64::MAX / 2;
/// Of the format, as the original writes it: 5.0.0, stable.
const FIRST_VERSION: u32 = 50_000_002;

#[derive(Debug, Clone, PartialEq)]
struct Block {
    offset: u64,
    /// With its header, its check and its padding.
    size: u64,
    unpadded: u64,
    unpacked_offset: u64,
    unpacked: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct Stream {
    offset: u64,
    size: u64,
    unpacked_offset: u64,
    unpacked: u64,
    check: u8,
    /// Zeros behind it.
    padding: u64,
    blocks: Vec<Block>,
}

/// What is only in the headers of the blocks.
#[derive(Debug, Clone, Copy)]
struct Needs {
    memory: u64,
    have_sizes: bool,
    version: u32,
}

impl Default for Needs {
    fn default() -> Self {
        Self {
            memory: 0,
            have_sizes: true,
            version: FIRST_VERSION,
        }
    }
}

impl Needs {
    fn add(&mut self, other: Self) {
        self.memory = self.memory.max(other.memory);
        self.have_sizes &= other.have_sizes;
        self.version = self.version.max(other.version);
    }
}

#[derive(Debug, Clone, Default)]
struct Summary {
    files: u64,
    streams: u64,
    blocks: u64,
    packed: u64,
    unpacked: u64,
    padding: u64,
    /// One bit for each kind of check.
    checks: u16,
    needs: Needs,
}

impl Summary {
    fn of(streams: &[Stream]) -> Self {
        let sum = |value: fn(&Stream) -> u64| streams.iter().map(value).sum();
        Self {
            files: 1,
            streams: streams.len() as u64,
            blocks: sum(|stream| stream.blocks.len() as u64),
            packed: sum(|stream| stream.size + stream.padding),
            unpacked: sum(|stream| stream.unpacked),
            padding: sum(|stream| stream.padding),
            checks: streams
                .iter()
                .fold(0, |checks, stream| checks | 1 << stream.check),
            needs: Needs::default(),
        }
    }

    /// None if there is no number for so much.
    fn add(&mut self, other: &Self) -> Option<()> {
        self.files += other.files;
        self.streams += other.streams;
        self.blocks += other.blocks;
        self.packed = self.packed.checked_add(other.packed)?;
        self.unpacked = self.unpacked.checked_add(other.unpacked)?;
        self.padding += other.padding;
        self.checks |= other.checks;
        self.needs.add(other.needs);
        Some(())
    }

    fn check_names(&self, separator: &str) -> String {
        let used = (0..16).filter(|id| self.checks & (1 << id) != 0);
        used.map(check_name).collect::<Vec<_>>().join(separator)
    }
}

fn check_name(id: u8) -> String {
    match id {
        0 => "None".to_string(),
        1 => "CRC32".to_string(),
        4 => "CRC64".to_string(),
        10 => "SHA-256".to_string(),
        id => format!("Unknown-{id}"),
    }
}

fn ratio(packed: u64, unpacked: u64) -> String {
    let ratio = packed as f64 / unpacked as f64;
    if unpacked == 0 || ratio > 9.999 {
        return "---".to_string();
    }
    format!("{ratio:.3}")
}

/// With at most five digits, such as `1234.5 KiB`.
fn size(bytes: u64) -> String {
    if bytes < 10_000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut units = ["KiB", "MiB", "GiB", "TiB"].into_iter().peekable();
    loop {
        let unit = units.next().unwrap_or_default();
        if value <= 9999.9 || units.peek().is_none() {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
}

fn read_at<R: Read + Seek>(file: &mut R, position: u64, length: u64) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(position))?;
    let mut bytes = Vec::new();
    file.take(length).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != length {
        return Err(problem(CORRUPT));
    }
    Ok(bytes)
}

/// The sizes of the blocks, without padding and unpacked.
fn read_index(index: &[u8]) -> io::Result<Vec<(u64, u64)>> {
    let corrupt = || problem(CORRUPT);
    let (content, checksum) = index
        .split_at_checked(index.len().wrapping_sub(4))
        .ok_or_else(corrupt)?;
    if content.first() != Some(&0) || crc32(content).to_le_bytes() != checksum {
        return Err(corrupt());
    }
    let mut rest = content[1..].iter();
    let mut number = || number(|| rest.next().copied().ok_or_else(corrupt));
    let count = number()?;
    let mut blocks = Vec::new();
    for _ in 0..count {
        let sizes = (number()?, number()?);
        if sizes.0 < 5 {
            return Err(corrupt());
        }
        blocks.push(sizes);
    }
    if rest.len() > 3 || rest.any(|byte| *byte != 0) {
        return Err(corrupt());
    }
    Ok(blocks)
}

fn read_streams<R: Read + Seek>(file: &mut R) -> io::Result<Vec<Stream>> {
    let corrupt = || problem(CORRUPT);
    let length = file.seek(SeekFrom::End(0))?;
    match length {
        0 => return Err(problem("File is empty")),
        1..24 => return Err(problem("Too small to be a valid .xz file")),
        _ if read_at(file, 0, 6)? != HEADER_MAGIC => return Err(problem(UNKNOWN)),
        _ => {}
    }
    let mut streams = Vec::new();
    // From the end to the start, since the size of the index is after it.
    let (mut end, mut padding) = (length, 0);
    while end > 0 {
        if end % 4 != 0 || end < 2 * HEADER_SIZE {
            return Err(corrupt());
        }
        let found = read_at(file, end - HEADER_SIZE, HEADER_SIZE)?;
        if found[8..] == [0; 4] {
            // Zeros between and after streams, four at a time.
            end -= 4;
            padding += 4;
            continue;
        }
        let stored = u32::from_le_bytes([found[4], found[5], found[6], found[7]]);
        let index_size = (u64::from(stored) + 1) * 4;
        let flags = [found[8], found[9]];
        if found != footer(index_size as usize, flags) || flags[0] != 0 || flags[1] > 15 {
            return Err(corrupt());
        }
        let index_start = (end - HEADER_SIZE)
            .checked_sub(index_size)
            .ok_or_else(corrupt)?;
        let sizes = read_index(&read_at(file, index_start, index_size)?)?;
        let add = |sum: u64, more: u64| {
            sum.checked_add(more)
                .filter(|sum| *sum <= LARGEST)
                .ok_or_else(corrupt)
        };
        let mut blocks = Vec::new();
        let (mut offset, mut unpacked_offset) = (0, 0);
        for (unpadded, unpacked) in sizes {
            let size = unpadded.next_multiple_of(4);
            blocks.push(Block {
                offset,
                size,
                unpadded,
                unpacked_offset,
                unpacked,
            });
            offset = add(offset, size)?;
            unpacked_offset = add(unpacked_offset, unpacked)?;
        }
        let start = index_start
            .checked_sub(offset)
            .and_then(|at| at.checked_sub(HEADER_SIZE));
        let start = start.ok_or_else(corrupt)?;
        let header = read_at(file, start, HEADER_SIZE)?;
        let checksum = crc32(&flags).to_le_bytes();
        if header != [&HEADER_MAGIC[..], &flags, &checksum].concat() {
            return Err(corrupt());
        }
        streams.push(Stream {
            offset: start,
            size: end - start,
            unpacked_offset: 0,
            unpacked: unpacked_offset,
            check: flags[1],
            padding,
            blocks,
        });
        (end, padding) = (start, 0);
    }
    streams.reverse();
    let mut before = 0;
    for stream in &mut streams {
        stream.unpacked_offset = before;
        for block in &mut stream.blocks {
            block.offset += stream.offset + HEADER_SIZE;
            block.unpacked_offset += before;
        }
        before = before
            .checked_add(stream.unpacked)
            .filter(|sum| *sum <= LARGEST)
            .ok_or_else(corrupt)?;
    }
    Ok(streams)
}

/// What the file itself says about a block, for `-vv`.
struct Details {
    check: String,
    header_size: usize,
    flags: String,
    packed: u64,
    memory: u64,
    chain: String,
    needs: Needs,
}

fn read_details<R: Read + Seek>(file: &mut R, block: &Block, check: u8) -> io::Result<Details> {
    let first = read_at(file, block.offset, 1)?[0];
    let header_size = BlockHeader::length(first);
    let check_size = size_of_check(check) as u64;
    let packed = block.unpadded.checked_sub(header_size as u64 + check_size);
    let packed = packed
        .filter(|_| first != 0)
        .ok_or_else(|| problem(CORRUPT))?;
    let header = BlockHeader::parse(&read_at(file, block.offset, header_size as u64)?)?;
    let is_right = header.packed.is_none_or(|size| size == packed)
        && header.unpacked.is_none_or(|size| size == block.unpacked);
    if !is_right {
        return Err(problem(CORRUPT));
    }
    let mut check_value = read_at(file, block.offset + block.size - check_size, check_size)?;
    // Numbers are written with the lowest byte first.
    if check_size <= 8 {
        check_value.reverse();
    }
    let has = |machine| {
        let is_it = |filter: &Filter| matches!(filter, Filter::Branch(own, _) if *own == machine);
        header.chain.iter().any(is_it)
    };
    let version = match () {
        () if has(Machine::RiscV) => 50_060_002,
        () if has(Machine::Arm64) => 50_040_002,
        () if block.unpacked == 0 => 50_000_022,
        () => FIRST_VERSION,
    };
    let memory = memory_to_unpack(&header.chain);
    let flag = |size: Option<u64>, letter| if size.is_some() { letter } else { '-' };
    let chain: Vec<String> = header.chain.iter().map(Filter::to_string).collect();
    Ok(Details {
        check: match check_value.is_empty() {
            true => "---".to_string(),
            false => check_value
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        },
        header_size,
        flags: String::from_iter([flag(header.packed, 'c'), flag(header.unpacked, 'u')]),
        packed,
        memory,
        chain: chain.join(" "),
        needs: Needs {
            memory,
            have_sizes: header.packed.is_some() && header.unpacked.is_some(),
            version,
        },
    })
}

/// Whether all of them could be read. Prints to `out`, and what is wrong to standard error.
pub fn list_files(options: &Options, out: &mut impl Write) -> io::Result<bool> {
    let report = |name: &str, message: &str| {
        if options.quiet < 2 {
            eprintln!("xz: {name}{message}");
        }
    };
    if !matches!(options.format, Format::Auto | Format::Xz) {
        report(
            "",
            "--list works only on .xz files (--format=xz or --format=auto)",
        );
        return Ok(false);
    }
    if options.files.is_empty() {
        report(
            "(stdin): ",
            "--list does not support reading from standard input",
        );
        return Ok(false);
    }
    let verbose = options.verbose.saturating_sub(options.quiet);
    let mut all_fine = true;
    let mut total = Summary::default();
    for (index, path) in options.files.iter().enumerate() {
        let name = names::printable(path);
        let read = || {
            let mut file = File::open(names::to_path(path))?;
            let streams = read_streams(&mut file)?;
            let mut details = Vec::new();
            if verbose > 1 {
                for stream in &streams {
                    for block in &stream.blocks {
                        details.push(read_details(&mut file, block, stream.check)?);
                    }
                }
            }
            Ok((streams, details))
        };
        let (streams, details) = match read() {
            Ok(found) => found,
            Err(e) => {
                let e: io::Error = e;
                report(&format!("{name}: "), &describe(&e));
                all_fine = false;
                continue;
            }
        };
        let mut summary = Summary::of(&streams);
        details
            .iter()
            .for_each(|details| summary.needs.add(details.needs));
        if options.robot {
            print_for_programs(out, &name, &summary, &streams, &details, verbose)?;
        } else if verbose > 0 {
            if total.files > 0 {
                writeln!(out)?;
            }
            writeln!(out, "{name} ({}/{})", index + 1, options.files.len())?;
            print_summary(out, &summary)?;
            print_streams(out, &streams, &details)?;
            print_needs(out, &summary, verbose)?;
        } else {
            if total.files == 0 {
                writeln!(
                    out,
                    "Strms  Blocks   Compressed Uncompressed  Ratio  Check   Filename"
                )?;
            }
            writeln!(out, "{} {name}", row(&summary))?;
        }
        if total.add(&summary).is_none() {
            report("", "The total size of the files is too large");
            return Ok(false);
        }
    }
    if options.robot {
        let Summary {
            files,
            streams,
            blocks,
            packed,
            unpacked,
            padding,
            ..
        } = total;
        let (ratio, checks) = (ratio(packed, unpacked), total.check_names(","));
        write!(
            out,
            "totals\t{streams}\t{blocks}\t{packed}\t{unpacked}\t{ratio}\t{checks}\t{padding}\t{files}"
        )?;
        if verbose > 1 {
            write!(out, "\t{}", needs_for_programs(total.needs))?;
        }
        writeln!(out)?;
    } else if total.files > 1 && verbose > 0 {
        writeln!(out, "\nTotals:\n  Number of files:   {}", total.files)?;
        print_summary(out, &total)?;
        print_needs(out, &total, verbose)?;
    } else if total.files > 1 {
        writeln!(
            out,
            "{}\n{} {} files",
            "-".repeat(79),
            row(&total),
            total.files
        )?;
    }
    Ok(all_fine)
}

fn row(summary: &Summary) -> String {
    format!(
        "{:>5} {:>7}  {:>11}  {:>11}  {:>5}  {:<7}",
        summary.streams,
        summary.blocks,
        size(summary.packed),
        size(summary.unpacked),
        ratio(summary.packed, summary.unpacked),
        summary.check_names(","),
    )
}

fn print_summary(out: &mut impl Write, summary: &Summary) -> io::Result<()> {
    let both = |bytes: u64| match bytes {
        0..10_000 => size(bytes),
        _ => format!("{} ({bytes} B)", size(bytes)),
    };
    writeln!(out, "  Streams:           {}", summary.streams)?;
    writeln!(out, "  Blocks:            {}", summary.blocks)?;
    writeln!(out, "  Compressed size:   {}", both(summary.packed))?;
    writeln!(out, "  Uncompressed size: {}", both(summary.unpacked))?;
    writeln!(
        out,
        "  Ratio:             {}",
        ratio(summary.packed, summary.unpacked)
    )?;
    writeln!(out, "  Check:             {}", summary.check_names(", "))?;
    writeln!(out, "  Stream Padding:    {}", both(summary.padding))
}

fn print_streams(out: &mut impl Write, streams: &[Stream], details: &[Details]) -> io::Result<()> {
    writeln!(out, "  Streams:")?;
    writeln!(
        out,
        "    Stream    Blocks      CompOffset    UncompOffset        CompSize      UncompSize  Ratio  Check      Padding"
    )?;
    for (number, stream) in (1..).zip(streams) {
        writeln!(
            out,
            "    {number:>6} {:>9} {:>15} {:>15} {:>15} {:>15}  {:>5}  {:<10} {:>7}",
            stream.blocks.len(),
            stream.offset,
            stream.unpacked_offset,
            stream.size,
            stream.unpacked,
            ratio(stream.size, stream.unpacked),
            check_name(stream.check),
            stream.padding,
        )?;
    }
    if streams.iter().all(|stream| stream.blocks.is_empty()) {
        return Ok(());
    }
    let width = details.iter().map(|more| more.check.len()).max();
    let width = width.unwrap_or(0).max("CheckVal".len());
    writeln!(out, "  Blocks:")?;
    write!(
        out,
        "    Stream     Block      CompOffset    UncompOffset       TotalSize      UncompSize  Ratio  Check"
    )?;
    if !details.is_empty() {
        write!(
            out,
            "      {:<width$}  Header  Flags        CompSize    MemUsage  Filters",
            "CheckVal"
        )?;
    }
    writeln!(out)?;
    let mut details = details.iter();
    for (stream_number, stream) in (1..).zip(streams) {
        for (number, block) in (1..).zip(&stream.blocks) {
            write!(
                out,
                "    {stream_number:>6} {number:>9} {:>15} {:>15} {:>15} {:>15}  {:>5}  ",
                block.offset,
                block.unpacked_offset,
                block.size,
                block.unpacked,
                ratio(block.size, block.unpacked),
            )?;
            let check = check_name(stream.check);
            match details.next() {
                Some(more) => writeln!(
                    out,
                    "{check:<10} {:<width$}  {:>6}  {:<5} {:>15} {:>7} MiB  {}",
                    more.check,
                    more.header_size,
                    more.flags,
                    more.packed,
                    more.memory.div_ceil(1 << 20),
                    more.chain,
                )?,
                None => writeln!(out, "{check}")?,
            }
        }
    }
    Ok(())
}

fn print_needs(out: &mut impl Write, summary: &Summary, verbose: u8) -> io::Result<()> {
    if verbose < 2 {
        return Ok(());
    }
    let Needs {
        memory,
        have_sizes,
        version,
    } = summary.needs;
    writeln!(out, "  Memory needed:     {} MiB", memory.div_ceil(1 << 20))?;
    writeln!(
        out,
        "  Sizes in headers:  {}",
        if have_sizes { "Yes" } else { "No" }
    )?;
    let version = [
        version / 10_000_000,
        version / 10_000 % 1000,
        version / 10 % 1000,
    ];
    writeln!(
        out,
        "  Minimum XZ Utils version: {}.{}.{}",
        version[0], version[1], version[2]
    )
}

fn needs_for_programs(needs: Needs) -> String {
    let have_sizes = if needs.have_sizes { "yes" } else { "no" };
    format!("{}\t{have_sizes}\t{}", needs.memory, needs.version)
}

fn print_for_programs(
    out: &mut impl Write,
    name: &str,
    summary: &Summary,
    streams: &[Stream],
    details: &[Details],
    verbose: u8,
) -> io::Result<()> {
    let line = |fields: &[&dyn std::fmt::Display]| {
        let fields: Vec<String> = fields.iter().map(|field| field.to_string()).collect();
        fields.join("\t") + "\n"
    };
    let ratio_of = |packed, unpacked| ratio(packed, unpacked);
    write!(out, "{}", line(&[&"name", &name]))?;
    write!(
        out,
        "{}",
        line(&[
            &"file",
            &summary.streams,
            &summary.blocks,
            &summary.packed,
            &summary.unpacked,
            &ratio_of(summary.packed, summary.unpacked),
            &summary.check_names(","),
            &summary.padding,
        ])
    )?;
    if verbose == 0 {
        return Ok(());
    }
    for (number, stream) in (1u64..).zip(streams) {
        write!(
            out,
            "{}",
            line(&[
                &"stream",
                &number,
                &stream.blocks.len(),
                &stream.offset,
                &stream.unpacked_offset,
                &stream.size,
                &stream.unpacked,
                &ratio_of(stream.size, stream.unpacked),
                &check_name(stream.check),
                &stream.padding,
            ])
        )?;
    }
    let blocks = (1u64..).zip(streams).flat_map(|(number, stream)| {
        let blocks = (1u64..).zip(&stream.blocks);
        blocks.map(move |(in_stream, block)| (number, stream, in_stream, block))
    });
    for (index, (stream_number, stream, number, block)) in blocks.enumerate() {
        let mut fields = line(&[
            &"block",
            &stream_number,
            &number,
            &(index + 1),
            &block.offset,
            &block.unpacked_offset,
            &block.size,
            &block.unpacked,
            &ratio_of(block.size, block.unpacked),
            &check_name(stream.check),
        ]);
        if let Some(more) = details.get(index) {
            fields.pop();
            let Details {
                check,
                header_size,
                flags,
                packed,
                memory,
                chain,
                ..
            } = more;
            fields += "\t";
            fields += &line(&[check, header_size, flags, packed, memory, chain]);
        }
        write!(out, "{fields}")?;
    }
    if verbose > 1 {
        writeln!(out, "summary\t{}", needs_for_programs(summary.needs))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Stream, read_streams, size};
    use crate::codec;
    use crate::options::{Format, Options, Threads};
    use std::io::{self, Cursor};

    fn packed(content: &[u8]) -> Vec<u8> {
        let mut options = Options::defaults_for("xz");
        options.threads = Threads::None;
        let mut packed = Vec::new();
        codec::pack(
            content,
            &mut packed,
            Format::Xz,
            &options.packing().unwrap(),
        )
        .unwrap();
        packed
    }

    fn streams(file: &[u8]) -> io::Result<Vec<Stream>> {
        read_streams(&mut Cursor::new(file))
    }

    #[test]
    fn finds_streams_with_zeros_between_them() {
        let mut file = packed(b"AAA");
        let first = file.len() as u64;
        file.extend([0; 8]);
        file.extend(packed(b"BBBB"));
        let found = streams(&file).unwrap();
        let places = found
            .iter()
            .map(|s| (s.offset, s.size, s.padding, s.unpacked_offset, s.unpacked));
        let second = file.len() as u64 - first - 8;
        assert_eq!(
            places.collect::<Vec<_>>(),
            [(0, first, 8, 0, 3), (first + 8, second, 0, 3, 4)]
        );
        assert_eq!(found[1].blocks[0].offset, first + 8 + 12);
    }

    #[test]
    fn refuses_what_is_damaged() {
        let whole = packed(b"hello");
        for end in 0..whole.len() {
            assert!(streams(&whole[..end]).is_err(), "{end}");
        }
        // The blocks themselves are not read.
        let index = whole.len() - 20;
        for at in (0..12).chain(index..whole.len()) {
            let mut damaged = whole.clone();
            damaged[at] ^= 1;
            assert!(streams(&damaged).is_err(), "{at}");
        }
    }

    #[test]
    fn writes_sizes_like_xz() {
        for (bytes, text) in [
            (0, "0 B"),
            (9999, "9999 B"),
            (10_000, "9.8 KiB"),
            (10 << 20, "10.0 MiB"),
            (9999 << 20, "9999.0 MiB"),
            (6_148_914_691_236_517_206, "5592405.3 TiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }
}
