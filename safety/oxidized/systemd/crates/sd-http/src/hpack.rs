//! How HTTP/2 packs headers: RFC 7541. We read all of it, and write only its simplest form.

use std::collections::VecDeque;
use std::sync::OnceLock;

/// Appendix A. The first one has the number 1.
const STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// How many bits each byte has in the code of appendix B. The code is canonical, so there is nothing more to know about it.
const LENGTHS: [u8; 256] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, 5, 5,
    5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6,
    6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22,
    23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, 22,
    21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, 23, 22, 23, 23, 20,
    22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, 19,
    21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22,
    22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26,
];
const LONGEST: usize = 30;

/// The bytes in the order of their code, and for each length the first code, and where its bytes begin.
struct Code {
    bytes: Vec<u8>,
    first: [(u32, u32); LONGEST + 2],
}

fn code() -> &'static Code {
    static CODE: OnceLock<Code> = OnceLock::new();
    CODE.get_or_init(|| {
        let mut bytes: Vec<u8> = (0..=255).collect();
        bytes.sort_by_key(|b| (LENGTHS[usize::from(*b)], *b));
        let mut first = [(0, 0); LONGEST + 2];
        let (mut next, mut index) = (0, 0);
        for (length, f) in first.iter_mut().enumerate().skip(1) {
            next <<= 1;
            *f = (next, index);
            let n = LENGTHS
                .iter()
                .filter(|l| usize::from(**l) == length)
                .count() as u32;
            (next, index) = (next + n, index + n);
        }
        Code { bytes, first }
    })
}

/// `None` if it does not end with less than 8 bits that are all set.
fn huffman_decode(data: &[u8]) -> Option<Vec<u8>> {
    let Code { bytes, first } = code();
    let mut out = Vec::with_capacity(data.len() * 8 / 5);
    let (mut value, mut length) = (0u32, 0usize);
    for bit in data
        .iter()
        .flat_map(|b| (0..8).rev().map(move |i| b >> i & 1))
    {
        value = value << 1 | u32::from(bit);
        length += 1;
        if length > LONGEST {
            return None;
        }
        let ((start, index), end) = (first[length], first[length + 1].1);
        if value >= start && value - start < end - index {
            out.push(bytes[(index + value - start) as usize]);
            (value, length) = (0, 0);
        }
    }
    (length < 8 && value == (1 << length) - 1).then_some(out)
}

pub type Header = (Vec<u8>, Vec<u8>);

/// What has to be remembered between the header blocks of a connection.
#[derive(Default)]
pub struct Decoder {
    /// The latest first.
    dynamic: VecDeque<Header>,
    size: usize,
    /// How much of `TABLE_SIZE` the peer uses.
    limit: Option<usize>,
}

/// `SETTINGS_HEADER_TABLE_SIZE`, the default
const TABLE_SIZE: usize = 4096;

/// A number of which the first byte has `bits` bits.
fn integer(data: &mut &[u8], bits: u32) -> Option<usize> {
    let (first, rest) = data.split_first()?;
    *data = rest;
    let mask = (1u32 << bits) - 1;
    let mut n = u32::from(*first) & mask;
    if n < mask {
        return Some(n as usize);
    }
    for shift in (0..28).step_by(7) {
        let (b, rest) = data.split_first()?;
        *data = rest;
        n = n.checked_add(u32::from(b & 0x7f) << shift)?;
        if b & 0x80 == 0 {
            return Some(n as usize);
        }
    }
    None
}

fn string(data: &mut &[u8]) -> Option<Vec<u8>> {
    let huffman = data.first()? & 0x80 != 0;
    let n = integer(data, 7)?;
    let (s, rest) = data.split_at_checked(n)?;
    *data = rest;
    if huffman {
        huffman_decode(s)
    } else {
        Some(s.to_vec())
    }
}

impl Decoder {
    fn get(&self, index: usize) -> Option<Header> {
        match index.checked_sub(1)? {
            i @ 0..61 => Some((STATIC[i].0.into(), STATIC[i].1.into())),
            i => self.dynamic.get(i - 61).cloned(),
        }
    }

    fn evict(&mut self, limit: usize) {
        while self.size > limit
            && let Some((name, value)) = self.dynamic.pop_back()
        {
            self.size -= name.len() + value.len() + 32;
        }
    }

    fn insert(&mut self, h: &Header) {
        let size = h.0.len() + h.1.len() + 32;
        let limit = self.limit.unwrap_or(TABLE_SIZE);
        self.evict(limit.saturating_sub(size));
        if size <= limit {
            self.dynamic.push_front(h.clone());
            self.size += size;
        }
    }

    /// A whole block, whose headers go to `take`, since a few bytes can stand for many. `None` if it makes no sense. If `take`
    /// refuses one the connection is of no use anymore.
    pub fn decode<E>(
        &mut self,
        mut data: &[u8],
        mut take: impl FnMut(Header) -> Result<(), E>,
    ) -> Option<Result<(), E>> {
        let mut is_first = true;
        while let Some(first) = data.first() {
            let h = match first {
                0x80.. => self.get(integer(&mut data, 7)?)?,
                0x20..0x40 => {
                    let limit = integer(&mut data, 5)?;
                    // Only at the beginning, and not more than we have said.
                    if !is_first || limit > TABLE_SIZE {
                        return None;
                    }
                    self.limit = Some(limit);
                    self.evict(limit);
                    continue;
                }
                _ => {
                    let indexed = first & 0x40 != 0;
                    let name = match integer(&mut data, if indexed { 6 } else { 4 })? {
                        0 => string(&mut data)?,
                        i => self.get(i)?.0,
                    };
                    let h = (name, string(&mut data)?);
                    if indexed {
                        self.insert(&h);
                    }
                    h
                }
            };
            is_first = false;
            if let Err(e) = take(h) {
                return Some(Err(e));
            }
        }
        Some(Ok(()))
    }
}

fn put_integer(out: &mut Vec<u8>, first: u8, bits: u32, mut n: usize) {
    let mask = (1usize << bits) - 1;
    if n < mask {
        out.push(first | n as u8);
        return;
    }
    out.push(first | mask as u8);
    n -= mask;
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Nothing for the peer to remember, so there is no state.
pub fn encode(out: &mut Vec<u8>, name: &str, value: &str) {
    if let Some(i) = STATIC.iter().position(|h| *h == (name, value)) {
        return put_integer(out, 0x80, 7, i + 1);
    }
    // "Never indexed" asks proxies not to remember it either.
    let secret = matches!(name, "authorization" | "proxy-authorization" | "cookie");
    let kind = if secret { 0x10 } else { 0 };
    match STATIC.iter().position(|(n, _)| *n == name) {
        Some(i) => put_integer(out, kind, 4, i + 1),
        None => {
            out.push(kind);
            put_integer(out, 0, 7, name.len());
            out.extend_from_slice(name.as_bytes());
        }
    }
    put_integer(out, 0, 7, value.len());
    out.extend_from_slice(value.as_bytes());
}

#[cfg(test)]
#[path = "tests/hpack.rs"]
mod tests;
