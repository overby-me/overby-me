//! The format `.xz`, as described at <https://tukaani.org/xz/xz-file-format.txt>.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::thread;

use crate::check::{Check, Checker, crc32, size_of_check};
use crate::filter::{self, Filter};
use crate::input::{CORRUPT, Input, UNKNOWN, UNSUPPORTED, in_our_words, problem};

pub const HEADER_MAGIC: &[u8; 6] = b"\xfd7zXZ\x00";
const FOOTER_MAGIC: &[u8; 2] = b"YZ";
const BUFFER: usize = 1 << 16;
/// Of a number in the format.
const LARGEST: u64 = u64::MAX / 2;

/// The sizes of a block in the index: without padding, and unpacked.
pub type Sizes = (u64, u64);

#[derive(Debug, Clone, Default)]
pub struct Unpacking {
    pub ignores_check: bool,
    pub is_single_stream: bool,
    /// In bytes.
    pub memory_limit: Option<u64>,
}

/// Returns what the user should hear although all went well.
pub fn unpack<R: Read>(
    input: &Input<R>,
    output: &mut dyn Write,
    options: &Unpacking,
) -> io::Result<Option<&'static str>> {
    let mut warning = None;
    let mut is_first = true;
    loop {
        let flags = read_stream_header(input).map_err(|e| {
            // What follows a stream is in the format, or damaged.
            let is_unknown = e.to_string() == UNKNOWN;
            if is_unknown && !is_first {
                problem(CORRUPT)
            } else {
                e
            }
        })?;
        is_first = false;
        let check = Check::from_id(flags[1]);
        if check.is_none() && !options.ignores_check {
            warning = Some("Unsupported type of integrity check; not verifying file integrity");
        }
        let check = check.filter(|_| !options.ignores_check);
        let mut blocks = Vec::new();
        while let Some(sizes) = read_block(input, output, flags[1], check, options)? {
            blocks.push(sizes);
        }
        read_end(input, &blocks, flags)?;
        if options.is_single_stream {
            return Ok(warning);
        }
        // Zeros between streams, four at a time.
        loop {
            let next = input.peek(4)?;
            if next.is_empty() {
                return Ok(warning);
            }
            if next.iter().any(|byte| *byte != 0) {
                break;
            }
            if next.len() < 4 {
                return Err(problem(CORRUPT));
            }
            input.bytes::<4>()?;
        }
    }
}

fn read_stream_header<R: Read>(input: &Input<R>) -> io::Result<[u8; 2]> {
    let start = input.peek(HEADER_MAGIC.len())?;
    if !HEADER_MAGIC.starts_with(&start) {
        return Err(problem(UNKNOWN));
    }
    let header: [u8; 12] = input.bytes()?;
    let flags = [header[6], header[7]];
    if crc32(&flags).to_le_bytes() != header[8..] {
        return Err(problem(CORRUPT));
    }
    if flags[0] != 0 || flags[1] > 15 {
        return Err(problem(UNSUPPORTED));
    }
    Ok(flags)
}

/// Seven bits in each byte, and the eighth says that another one follows.
pub fn number(mut next: impl FnMut() -> io::Result<u8>) -> io::Result<u64> {
    let mut value = 0;
    for shift in (0..63).step_by(7) {
        let byte = next()?;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            // A zero at the end would only make it longer.
            return match byte {
                0 if shift > 0 => Err(problem(CORRUPT)),
                _ => Ok(value),
            };
        }
    }
    Err(problem(CORRUPT))
}

fn take<'a>(rest: &mut &'a [u8], length: usize) -> io::Result<&'a [u8]> {
    let (taken, left) = rest
        .split_at_checked(length)
        .ok_or_else(|| problem(CORRUPT))?;
    *rest = left;
    Ok(taken)
}

fn push_number(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

#[derive(Debug, PartialEq)]
pub struct BlockHeader {
    pub packed: Option<u64>,
    pub unpacked: Option<u64>,
    pub chain: Vec<Filter>,
}

impl BlockHeader {
    /// The first byte says how long it is, with that byte and the checksum at the end.
    pub fn length(first: u8) -> usize {
        (usize::from(first) + 1) * 4
    }

    pub fn parse(header: &[u8]) -> io::Result<Self> {
        let (header, checksum) = header
            .split_at_checked(header.len().wrapping_sub(4))
            .ok_or_else(|| problem(CORRUPT))?;
        if crc32(header).to_le_bytes() != checksum {
            return Err(problem(CORRUPT));
        }
        let (flags, mut rest) = (header[1], &header[2..]);
        if flags & 0b0011_1100 != 0 {
            return Err(problem(UNSUPPORTED));
        }
        let number = |rest: &mut &[u8]| number(|| Ok(take(rest, 1)?[0]));
        let packed = (flags & 0x40 != 0).then(|| number(&mut rest)).transpose()?;
        if packed == Some(0) {
            return Err(problem(CORRUPT));
        }
        let unpacked = (flags & 0x80 != 0).then(|| number(&mut rest)).transpose()?;
        let mut chain = Vec::new();
        for _ in 0..=flags & 3 {
            let id = number(&mut rest)?;
            let length = number(&mut rest)?;
            let properties = take(&mut rest, usize::try_from(length).unwrap_or(usize::MAX))?;
            chain.push(Filter::from_header(id, properties).ok_or_else(|| problem(UNSUPPORTED))?);
        }
        if rest.iter().any(|byte| *byte != 0) || !filter::check_chain(&chain) {
            return Err(problem(UNSUPPORTED));
        }
        Ok(Self {
            packed,
            unpacked,
            chain,
        })
    }

    fn bytes(&self) -> io::Result<Vec<u8>> {
        let sizes = u8::from(self.packed.is_some()) << 6 | u8::from(self.unpacked.is_some()) << 7;
        let mut bytes = vec![0, sizes | (self.chain.len() - 1) as u8];
        for size in [self.packed, self.unpacked].into_iter().flatten() {
            push_number(&mut bytes, size);
        }
        for filter in &self.chain {
            let (id, properties) = filter.to_header().ok_or_else(|| {
                io::Error::other("The filter chain is incompatible with the .xz format")
            })?;
            push_number(&mut bytes, id);
            push_number(&mut bytes, properties.len() as u64);
            bytes.extend(properties);
        }
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes[0] = (bytes.len() / 4) as u8;
        bytes.extend(crc32(&bytes).to_le_bytes());
        Ok(bytes)
    }
}

/// None if the index comes instead, whose first byte is read then.
fn read_block<R: Read>(
    input: &Input<R>,
    output: &mut dyn Write,
    check_id: u8,
    check: Option<Check>,
    options: &Unpacking,
) -> io::Result<Option<Sizes>> {
    let start = input.count();
    let [length] = input.bytes()?;
    if length == 0 {
        return Ok(None);
    }
    let mut header = vec![length; BlockHeader::length(length)];
    let mut reader = input;
    reader.read_exact(&mut header[1..]).map_err(in_our_words)?;
    let header = BlockHeader::parse(&header)?;
    if options
        .memory_limit
        .is_some_and(|limit| filter::memory_to_unpack(&header.chain) > limit)
    {
        return Err(io::Error::other("Memory usage limit reached"));
    }

    let data_start = input.count();
    let mut checker = Checker::new(check.unwrap_or(Check::None));
    let mut data = filter::reader(&header.chain, input)?;
    let mut buffer = vec![0; BUFFER];
    let mut unpacked = 0u64;
    loop {
        let length = data.read(&mut buffer).map_err(in_our_words)?;
        if length == 0 {
            break;
        }
        checker.update(&buffer[..length]);
        unpacked += length as u64;
        if header.unpacked.is_some_and(|expected| unpacked > expected) {
            return Err(problem(CORRUPT));
        }
        output.write_all(&buffer[..length])?;
    }
    drop(data);
    let packed = input.count() - data_start;
    let has_expected_size = |expected: Option<u64>, size| expected.is_none_or(|e| e == size);
    if !has_expected_size(header.packed, packed) || !has_expected_size(header.unpacked, unpacked) {
        return Err(problem(CORRUPT));
    }
    skip_padding(input, packed)?;
    let mut expected = vec![0; size_of_check(check_id)];
    let mut reader = input;
    reader.read_exact(&mut expected).map_err(in_our_words)?;
    if check.is_some() && checker.finish() != expected {
        return Err(problem(CORRUPT));
    }
    let without_padding = data_start - start + packed + expected.len() as u64;
    Ok(Some((without_padding, unpacked)))
}

/// Up to a multiple of four.
fn skip_padding<R: Read>(input: &Input<R>, length: u64) -> io::Result<()> {
    for _ in length..length.next_multiple_of(4) {
        if input.bytes()? != [0] {
            return Err(problem(CORRUPT));
        }
    }
    Ok(())
}

/// The index and the footer.
fn read_end<R: Read>(input: &Input<R>, blocks: &[Sizes], flags: [u8; 2]) -> io::Result<()> {
    let mut index = vec![0];
    let mut number = || {
        number(|| {
            let [byte] = input.bytes()?;
            index.push(byte);
            Ok(byte)
        })
    };
    let mut is_right = number()? == blocks.len() as u64;
    if is_right {
        for (packed, unpacked) in blocks {
            is_right &= number()? == *packed && number()? == *unpacked;
        }
    }
    if !is_right {
        return Err(problem(CORRUPT));
    }
    skip_padding(input, index.len() as u64)?;
    index.resize(index.len().next_multiple_of(4), 0);
    let checksum: [u8; 4] = input.bytes()?;
    if crc32(&index).to_le_bytes() != checksum {
        return Err(problem(CORRUPT));
    }
    let footer: [u8; 12] = input.bytes()?;
    if footer != self::footer(index.len() + checksum.len(), flags) {
        return Err(problem(CORRUPT));
    }
    Ok(())
}

pub fn footer(index_length: usize, flags: [u8; 2]) -> [u8; 12] {
    let mut footer = [0; 12];
    footer[4..8].copy_from_slice(&((index_length / 4 - 1) as u32).to_le_bytes());
    footer[8..10].copy_from_slice(&flags);
    let checksum = crc32(&footer[4..10]).to_le_bytes();
    footer[..4].copy_from_slice(&checksum);
    footer[10..].copy_from_slice(FOOTER_MAGIC);
    footer
}

#[derive(Debug, Clone)]
pub struct Packing {
    pub check: Check,
    /// For each block its filters and its size. The last one is for all blocks that are left.
    pub blocks: Vec<(Vec<Filter>, u64)>,
    /// Each has a block in memory, whose header has its sizes then. None for a single stream of data, with nothing in memory.
    pub threads: Option<usize>,
    /// Larger blocks are divided with several threads.
    pub largest_block: u64,
}

pub fn pack<R: Read>(
    input: &Input<R>,
    output: &mut dyn Write,
    options: &Packing,
) -> io::Result<()> {
    let flags = [0, options.check.id()];
    output.write_all(HEADER_MAGIC)?;
    output.write_all(&flags)?;
    output.write_all(&crc32(&flags).to_le_bytes())?;

    let sizes = match options.threads {
        None => pack_in_order(input, output, options)?,
        Some(threads) => pack_in_threads(input, output, threads.max(1), options)?,
    };

    let mut index = vec![0];
    push_number(&mut index, sizes.len() as u64);
    for (packed, unpacked) in sizes {
        push_number(&mut index, packed);
        push_number(&mut index, unpacked);
    }
    index.resize(index.len().next_multiple_of(4), 0);
    index.extend(crc32(&index).to_le_bytes());
    output.write_all(&index)?;
    output.write_all(&footer(index.len(), flags))
}

fn block(options: &Packing, number: usize) -> io::Result<&(Vec<Filter>, u64)> {
    let blocks = &options.blocks;
    let block = blocks.get(number).or(blocks.last());
    block.ok_or_else(|| io::Error::other("Unsupported filter chain or filter options"))
}

struct Counting<'a> {
    output: &'a mut dyn Write,
    count: u64,
}

impl Write for Counting<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let length = self.output.write(bytes)?;
        self.count += length as u64;
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// What comes behind the data of a block.
fn write_block_end(output: &mut dyn Write, packed: u64, checker: Checker) -> io::Result<u64> {
    let padding = packed.next_multiple_of(4) - packed;
    output.write_all(&[0; 3][..padding as usize])?;
    let checksum = checker.finish();
    output.write_all(&checksum)?;
    Ok(checksum.len() as u64)
}

fn pack_in_order<R: Read>(
    input: &Input<R>,
    output: &mut dyn Write,
    options: &Packing,
) -> io::Result<Vec<Sizes>> {
    let mut sizes = Vec::new();
    let mut buffer = vec![0; BUFFER];
    while !input.is_at_end()? {
        let (chain, size) = block(options, sizes.len())?;
        let header = BlockHeader {
            packed: None,
            unpacked: None,
            chain: chain.clone(),
        };
        let header = header.bytes()?;
        output.write_all(&header)?;
        let mut counting = Counting { output, count: 0 };
        let mut packer = filter::writer(chain, &mut counting)?;
        let mut checker = Checker::new(options.check);
        let mut data = input.take(*size);
        let mut unpacked = 0;
        loop {
            let length = data.read(&mut buffer)?;
            if length == 0 {
                break;
            }
            checker.update(&buffer[..length]);
            packer.write_all(&buffer[..length])?;
            unpacked += length as u64;
        }
        packer.finish()?;
        let packed = counting.count;
        let end = write_block_end(output, packed, checker)?;
        sizes.push((header.len() as u64 + packed + end, unpacked));
    }
    Ok(sizes)
}

fn pack_in_threads<R: Read>(
    input: &Input<R>,
    output: &mut dyn Write,
    threads: usize,
    options: &Packing,
) -> io::Result<Vec<Sizes>> {
    let mut sizes = Vec::new();
    thread::scope(|scope| {
        let mut running = VecDeque::new();
        let mut started = 0;
        // Of the block in the list that was too large for one.
        let mut left = 0;
        loop {
            let is_at_end = input.is_at_end()?;
            if is_at_end && running.is_empty() {
                return io::Result::Ok(());
            }
            if is_at_end || running.len() == threads {
                let Some(oldest) = running.pop_front() else {
                    continue;
                };
                let oldest: thread::ScopedJoinHandle<io::Result<(Vec<u8>, Sizes)>> = oldest;
                let result = oldest.join();
                let (bytes, block) =
                    result.unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
                output.write_all(&bytes)?;
                sizes.push(block);
                continue;
            }
            if left == 0 {
                left = block(options, started)?.1;
                started += 1;
            }
            let chain = &block(options, started - 1)?.0;
            let size = left.min(options.largest_block);
            let mut data = Vec::new();
            input.take(size).read_to_end(&mut data)?;
            left -= if left > LARGEST { 0 } else { size };
            running.push_back(scope.spawn(|| pack_block(chain, data, options.check)));
        }
    })?;
    Ok(sizes)
}

fn pack_block(chain: &[Filter], data: Vec<u8>, check: Check) -> io::Result<(Vec<u8>, Sizes)> {
    let mut packed = Vec::with_capacity(data.len() / 4);
    let mut packer = filter::writer(chain, &mut packed)?;
    packer.write_all(&data)?;
    packer.finish()?;
    let mut checker = Checker::new(check);
    checker.update(&data);
    let header = BlockHeader {
        packed: Some(packed.len() as u64),
        unpacked: Some(data.len() as u64),
        chain: chain.to_vec(),
    };
    let mut bytes = header.bytes()?;
    let header_length = bytes.len();
    bytes.append(&mut packed);
    let packed = (bytes.len() - header_length) as u64;
    let end = write_block_end(&mut bytes, packed, checker)?;
    let without_padding = header_length as u64 + packed + end;
    Ok((bytes, (without_padding, data.len() as u64)))
}

#[cfg(test)]
mod tests {
    use super::{Packing, Unpacking, pack, unpack};
    use crate::check::Check;
    use crate::filter::parse_chain;
    use crate::input::Input;

    fn packed(data: &[u8], threads: Option<usize>, block: u64) -> Vec<u8> {
        let options = Packing {
            check: Check::Crc64,
            blocks: vec![(parse_chain("0").unwrap(), block)],
            threads,
            largest_block: 1 << 20,
        };
        let mut packed = Vec::new();
        pack(&Input::new(data), &mut packed, &options).unwrap();
        packed
    }

    #[test]
    fn unpacks_what_it_has_packed() {
        let data: Vec<u8> = (0..100_000u32)
            .flat_map(|n| (n / 3).to_le_bytes())
            .collect();
        for (threads, block) in [
            (None, u64::MAX),
            (None, 1000),
            (Some(1), u64::MAX),
            (Some(4), 70_000),
        ] {
            for data in [&data[..], b"x", b""] {
                let file = packed(data, threads, block);
                let mut unpacked = Vec::new();
                unpack(&Input::new(&file[..]), &mut unpacked, &Unpacking::default()).unwrap();
                assert!(unpacked == data, "{threads:?} {block} {}", data.len());
            }
        }
    }

    #[test]
    fn notices_each_changed_byte() {
        let file = packed(b"hello, hello, hello", Some(4), 7);
        for at in 0..file.len() {
            let mut damaged = file.clone();
            damaged[at] ^= 0x10;
            let result = unpack(
                &Input::new(&damaged[..]),
                &mut Vec::new(),
                &Unpacking::default(),
            );
            // A kind of check that is not known is no error.
            assert!(!matches!(result, Ok(None)), "{at}");
            let cut = unpack(
                &Input::new(&file[..at]),
                &mut Vec::new(),
                &Unpacking::default(),
            );
            assert!(cut.is_err(), "{at}");
        }
    }
}
