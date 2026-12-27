//! Lists of data where each entry has its length in front.

use sd_basic::{Errno, Result};

/// The length takes `length_size` bytes: 1, 2 or 4. Entries without data are dropped.
pub fn iovec_split(mut buf: &[u8], length_size: usize) -> Result<Vec<Vec<u8>>> {
    let mut entries = Vec::new();
    while !buf.is_empty() {
        let (length, rest) = buf.split_at_checked(length_size).ok_or(Errno::EBADMSG)?;
        let length = length.iter().fold(0, |n, b| n << 8 | usize::from(*b));
        let (data, rest) = rest.split_at_checked(length).ok_or(Errno::EBADMSG)?;
        if !data.is_empty() {
            entries.push(data.to_vec());
        }
        buf = rest;
    }
    Ok(entries)
}

/// The inverse of [`iovec_split`]. `ERANGE` if an entry is too long for the size of the length.
pub fn iovw_merge<T: AsRef<[u8]>>(entries: &[T], length_size: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    for e in entries.iter().map(AsRef::as_ref).filter(|e| !e.is_empty()) {
        let length = u32::try_from(e.len())
            .ok()
            .ok_or(Errno::ERANGE)?
            .to_be_bytes();
        let (excess, length) = length.split_at(4 - length_size);
        if excess.iter().any(|b| *b != 0) {
            return Err(Errno::ERANGE);
        }
        buf.extend_from_slice(length);
        buf.extend_from_slice(e);
    }
    Ok(buf)
}
