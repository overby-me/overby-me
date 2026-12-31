//! `tar --delete`: the blocks of an archive without those of some members. What stays, stays byte for byte.

use std::io::{self, Read, Write};

use tar::{EntryType, Header, PaxExtensions};

use crate::names;

const BLOCK: u64 = 512;

/// Copies the archive without the members for which `is_deleted` is true, and returns its new length.
pub fn copy_without(
    input: &mut impl Read,
    output: &mut impl Write,
    record_size: u64,
    mut is_deleted: impl FnMut(&str) -> bool,
) -> io::Result<u64> {
    let mut written = 0;
    // Headers, and what says more about the member that comes after it.
    let mut start = Vec::new();
    let (mut name, mut size) = (None, None);
    while let Some(block) = read_header(input)? {
        let header = Header::from_byte_slice(&block);
        start.extend_from_slice(&block);
        let own_size = match header.entry_type() {
            // GNU tar can write one there, but no content comes after it.
            EntryType::Link => 0,
            _ => header.entry_size()?,
        };
        let is_more = match header.entry_type() {
            EntryType::GNULongName | EntryType::GNULongLink | EntryType::XHeader => true,
            // It counts for all that follow.
            EntryType::XGlobalHeader => {
                start.extend(read_data(input, own_size)?);
                output.write_all(&start)?;
                written += start.len() as u64;
                start.clear();
                continue;
            }
            _ => false,
        };
        if is_more {
            let data = read_data(input, own_size)?;
            let content = &data[..own_size as usize];
            if header.entry_type() == EntryType::GNULongName {
                name = content.split(|byte| *byte == 0).next().map(<[u8]>::to_vec);
            }
            if header.entry_type() == EntryType::XHeader {
                for record in PaxExtensions::new(content).flatten() {
                    match record.key() {
                        Ok("path" | "GNU.sparse.name") => {
                            name = Some(record.value_bytes().to_vec())
                        }
                        Ok("size") => size = record.value().ok().and_then(|size| size.parse().ok()),
                        _ => {}
                    }
                }
            }
            start.extend(data);
            continue;
        }
        if let Some(sparse) = header
            .as_gnu()
            .filter(|_| header.entry_type() == EntryType::GNUSparse)
        {
            let mut is_extended = sparse.is_extended();
            while is_extended {
                let block = read_data(input, BLOCK)?;
                is_extended = block[504] != 0;
                start.extend(block);
            }
        }
        let name = name
            .take()
            .unwrap_or_else(|| header.path_bytes().into_owned());
        let size: u64 = size.take().unwrap_or(own_size).next_multiple_of(BLOCK);
        let mut data = input.by_ref().take(size);
        let copied = if is_deleted(&names::decode(&name)) {
            io::copy(&mut data, &mut io::sink())?
        } else {
            output.write_all(&start)?;
            written += start.len() as u64 + size;
            io::copy(&mut data, output)?
        };
        if copied != size {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        start.clear();
    }
    let end = (written + 2 * BLOCK).next_multiple_of(record_size);
    io::copy(&mut io::repeat(0).take(end - written), output)?;
    output.flush()?;
    Ok(end)
}

/// None at the end of the archive.
fn read_header(input: &mut impl Read) -> io::Result<Option<[u8; BLOCK as usize]>> {
    let mut block = [0; BLOCK as usize];
    match input.read_exact(&mut block) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    if block.iter().all(|byte| *byte == 0) {
        return Ok(None);
    }
    let sum: u32 = block.iter().map(|byte| u32::from(*byte)).sum();
    let field: u32 = block[148..156].iter().map(|byte| u32::from(*byte)).sum();
    // The sum counts its own field as eight spaces.
    if Header::from_byte_slice(&block).cksum()? != sum - field + 8 * u32::from(b' ') {
        return Err(io::Error::other("This does not look like a tar archive"));
    }
    Ok(Some(block))
}

fn read_data(input: &mut impl Read, size: u64) -> io::Result<Vec<u8>> {
    let size = size.next_multiple_of(BLOCK);
    let mut data = Vec::new();
    input.take(size).read_to_end(&mut data)?;
    if data.len() as u64 != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(data)
}
