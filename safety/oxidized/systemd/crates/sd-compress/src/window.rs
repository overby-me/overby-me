//! What a decoder has written last, which is what matches copy from.

use std::ops::Range;

/// Copies are made in pieces of this size, and may write so much behind their end.
const PIECE: usize = 16;
pub const SLACK: usize = 2 * PIECE;

/// A buffer that is written from the beginning again when it is full. What was written before that stays readable at its end, as far
/// as the window reaches.
pub struct Window {
    /// Grows up to `capacity`, but only as far as it is used: what the header of a file promises may never come.
    buf: Vec<u8>,
    capacity: usize,
    /// How far back a match can reach.
    size: usize,
    /// Where the next byte goes.
    at: usize,
    /// Where the previous round ended. 0 in the first one.
    old_end: usize,
}

/// For what is at least `PIECE` bytes away. There is always room behind the end of a block.
#[inline(always)]
fn copy_piece(buf: &mut [u8], from: usize, to: usize) {
    buf.copy_within(from..from + PIECE, to);
}

impl Window {
    pub const fn new() -> Self {
        Self {
            buf: Vec::new(),
            capacity: 0,
            size: 0,
            at: 0,
            old_end: 0,
        }
    }

    /// Starts over with a window of `size` bytes, for blocks of at most `block` bytes. If `total` bytes are all that comes, no more
    /// memory than that is needed.
    pub fn reset(&mut self, size: usize, block: usize, total: Option<u64>) {
        let capacity = size.saturating_add(2 * (block + SLACK));
        let capacity = total
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|n| n.checked_add(SLACK))
            .map_or(capacity, |n| n.min(capacity));
        self.capacity = capacity;
        self.size = size;
        self.at = 0;
        self.old_end = 0;
    }

    /// How much of `n` bytes there is room for.
    pub fn room(&self, n: usize) -> usize {
        let rest = self.capacity.saturating_sub(self.at + SLACK);
        if self.at >= self.size.saturating_add(n + SLACK) {
            n
        } else {
            n.min(rest)
        }
    }

    /// Room for a block of at most `n` bytes. `None` if there is none, which means that there is more data than was announced, or no
    /// memory.
    pub fn block(&mut self, n: usize) -> Option<Block<'_>> {
        if self.capacity.saturating_sub(self.at) < n + SLACK {
            // Else what is written next would be in the window still.
            if self.at < self.size.saturating_add(n + SLACK) {
                return None;
            }
            self.old_end = self.at;
            self.at = 0;
        }
        let end = self.at + n + SLACK;
        if self.buf.len() < end {
            let len = (2 * self.buf.len()).clamp(end, self.capacity);
            self.buf.try_reserve_exact(len - self.buf.len()).ok()?;
            self.buf.resize(len, 0);
        }
        Some(Block {
            start: self.at,
            limit: self.at + n,
            at: self.at,
            old_end: self.old_end,
            size: self.size,
            buf: &mut self.buf,
        })
    }

    /// What was written to the block becomes a part of the window.
    pub fn commit(&mut self, block: Range<usize>) {
        self.at = block.end;
    }

    pub fn get(&self, block: Range<usize>) -> &[u8] {
        &self.buf[block]
    }
}

/// A block that is being written. All functions return `None` if there is no room for something, or nothing to copy.
pub struct Block<'a> {
    buf: &'a mut [u8],
    start: usize,
    at: usize,
    limit: usize,
    old_end: usize,
    size: usize,
}

impl<'a> Block<'a> {
    /// A buffer for nothing but this block, with `SLACK` more bytes than there is room for.
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self {
            start: 0,
            at: 0,
            limit: buf.len().saturating_sub(SLACK),
            old_end: 0,
            size: 0,
            buf,
        }
    }

    /// The same in variables of the caller, which the compiler keeps in registers, unlike those of a parameter.
    #[inline(always)]
    pub fn into_registers(self) -> Self {
        let Self {
            buf,
            start,
            at,
            limit,
            old_end,
            size,
        } = self;
        Self {
            buf,
            start,
            at,
            limit,
            old_end,
            size,
        }
    }

    pub fn written(&self) -> Range<usize> {
        self.start..self.at
    }

    /// How many bytes more can be written.
    #[inline(always)]
    pub fn room(&self) -> usize {
        self.limit - self.at
    }

    fn free(&mut self) -> &mut [u8] {
        &mut self.buf[self.at..self.limit]
    }

    pub fn fill(&mut self, byte: u8, n: usize) -> Option<()> {
        self.free().get_mut(..n)?.fill(byte);
        self.at += n;
        Some(())
    }

    pub fn append(&mut self, data: &[u8]) -> Option<()> {
        self.free().get_mut(..data.len())?.copy_from_slice(data);
        self.at += data.len();
        Some(())
    }

    /// Appends `n` bytes at the beginning of `data`, where some more may follow, which makes it faster.
    #[inline(always)]
    pub fn append_start(&mut self, data: &[u8], n: usize) -> Option<()> {
        if n > self.room() {
            return None;
        }
        let (Some(from), Some(to)) = (
            data.first_chunk::<PIECE>(),
            self.buf
                .get_mut(self.at..)
                .and_then(|b| b.first_chunk_mut()),
        ) else {
            return self.append(data.get(..n)?);
        };
        *to = *from;
        if n > PIECE {
            self.buf[self.at + PIECE..self.at + n].copy_from_slice(data.get(PIECE..n)?);
        }
        self.at += n;
        Some(())
    }

    /// The same for at most 16 bytes, for which the caller has made sure that there is room.
    #[inline(always)]
    pub fn append_short<const N: usize>(&mut self, data: &[u8; N], n: usize) {
        const { assert!(N >= PIECE, "a whole piece is copied") }
        let to = self
            .buf
            .get_mut(self.at..)
            .and_then(|b| b.first_chunk_mut::<PIECE>());
        if let (Some(to), Some(from)) = (to, data.first_chunk()) {
            *to = *from;
        }
        self.at += n;
    }

    /// As `copy()`, for at most 32 bytes, for which the caller has made sure that there is room.
    #[inline(always)]
    pub fn copy_short(&mut self, offset: usize, n: usize) -> Option<()> {
        if offset > self.at || offset < PIECE {
            copy_special(self.buf, self.at, (self.old_end, self.size), offset, n)?;
        } else {
            copy_piece(self.buf, self.at - offset, self.at);
            copy_piece(self.buf, self.at - offset + PIECE, self.at + PIECE);
        }
        self.at += n;
        Some(())
    }

    /// Appends `n` bytes that begin `offset` bytes before the end.
    #[inline(always)]
    pub fn copy(&mut self, offset: usize, n: usize) -> Option<()> {
        if n > self.room() {
            return None;
        }
        let end = self.at + n;
        if offset > self.at || offset < PIECE {
            copy_special(self.buf, self.at, (self.old_end, self.size), offset, n)?;
        } else {
            let mut to = self.at;
            loop {
                copy_piece(self.buf, to - offset, to);
                to += PIECE;
                if to >= end {
                    break;
                }
            }
        }
        self.at = end;
        Some(())
    }
}

/// If source and destination overlap, or the source is of the previous round. The caller has made sure that there is room.
#[inline(never)]
fn copy_special(
    buf: &mut [u8],
    mut at: usize,
    (old_end, size): (usize, usize),
    offset: usize,
    mut n: usize,
) -> Option<()> {
    if offset > at {
        let back = offset - at;
        if offset > size || back > old_end {
            return None;
        }
        let from = old_end - back;
        let old = n.min(back);
        buf.copy_within(from..from + old, at);
        at += old;
        n -= old;
        if n == 0 {
            return Some(());
        }
        // What is left begins at the start of this round.
    }
    if offset == 0 {
        return None;
    }
    if offset >= PIECE {
        while n > 0 {
            let k = n.min(offset);
            buf.copy_within(at - offset..at - offset + k, at);
            at += k;
            n -= k;
        }
        return Some(());
    }
    let part = buf.get_mut(at - offset..at + PIECE)?;
    for i in 0..PIECE {
        part[i + offset] = part[i];
    }
    // The same again at a distance where nothing overlaps.
    let offset = offset * PIECE.div_ceil(offset);
    let end = at + n;
    let mut to = at + PIECE;
    while to < end {
        copy_piece(buf, to - offset, to);
        to += PIECE;
    }
    Some(())
}

#[cfg(test)]
#[path = "tests/window.rs"]
mod tests;
