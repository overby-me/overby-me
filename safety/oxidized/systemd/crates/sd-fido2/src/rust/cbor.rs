//! `src/cbor.c`, and what it uses of libcbor: the data format of RFC 8949, as far as CTAP has it

/// How deep things may be nested, as in libcbor
const DEPTH_MAX: usize = 2048;

const UNSIGNED: u8 = 0;
const NEGATIVE: u8 = 1;
const BYTES: u8 = 2;
const TEXT: u8 = 3;
const ARRAY: u8 = 4;
const MAP: u8 = 5;
const TAG: u8 = 6;
const SIMPLE: u8 = 7;

/// Something to be sent. Whoever makes a map has to add the keys in the order that CTAP wants: shorter ones first, then by their bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Self>),
    Map(Vec<(Self, Self)>),
    Bool(bool),
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Self::Int(n)
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Text(s.to_owned())
    }
}

impl From<&[u8]> for Value {
    fn from(b: &[u8]) -> Self {
        Self::Bytes(b.to_vec())
    }
}

fn head(major: u8, n: u64, out: &mut Vec<u8>) {
    let major = major << 5;
    let bytes = n.to_be_bytes();
    match n {
        0..=23 => out.push(major | bytes[7]),
        24..=0xff => out.extend([major | 24, bytes[7]]),
        0x100..=0xffff => {
            out.push(major | 25);
            out.extend(&bytes[6..]);
        }
        0x1_0000..=0xffff_ffff => {
            out.push(major | 26);
            out.extend(&bytes[4..]);
        }
        _ => {
            out.push(major | 27);
            out.extend(bytes);
        }
    }
}

impl Value {
    /// From those entries that are there
    pub fn map<K: Into<Self>>(entries: impl IntoIterator<Item = (K, Option<Self>)>) -> Self {
        Self::Map(
            entries
                .into_iter()
                .filter_map(|(k, v)| Some((k.into(), v?)))
                .collect(),
        )
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Int(n) if *n < 0 => head(NEGATIVE, !n.cast_unsigned(), out),
            Self::Int(n) => head(UNSIGNED, n.cast_unsigned(), out),
            Self::Bytes(b) => {
                head(BYTES, b.len() as u64, out);
                out.extend(b);
            }
            Self::Text(s) => {
                head(TEXT, s.len() as u64, out);
                out.extend(s.as_bytes());
            }
            Self::Array(a) => {
                head(ARRAY, a.len() as u64, out);
                a.iter().for_each(|v| v.encode(out));
            }
            Self::Map(m) => {
                head(MAP, m.len() as u64, out);
                for (k, v) in m {
                    k.encode(out);
                    v.encode(out);
                }
            }
            Self::Bool(b) => out.push(SIMPLE << 5 | 20 | u8::from(*b)),
        }
    }
}

/// The first bytes of an item
#[derive(Clone, Copy, Debug)]
struct Head {
    major: u8,
    /// Where the number is: up to 23 it is this one, otherwise it has 1, 2, 4 or 8 bytes. 31 if there is none.
    info: u8,
    n: u64,
    size: usize,
}

impl Head {
    /// `None` for what is not assigned as well, as in libcbor.
    fn parse(data: &[u8]) -> Option<Self> {
        let first = *data.first()?;
        let (major, info) = (first >> 5, first & 31);
        let bytes = match info {
            0..=23 => 0,
            24..=27 => 1 << (info - 24),
            31 if !matches!(major, UNSIGNED | NEGATIVE | TAG) => 0,
            _ => return None,
        };
        let number = data.get(1..=bytes)?;
        let n = if bytes == 0 {
            info.into()
        } else {
            number.iter().fold(0, |n, b| n << 8 | u64::from(*b))
        };
        if major == SIMPLE && info < 25 && !(20..=23).contains(&info) {
            return None;
        }
        Some(Self {
            major,
            info,
            n,
            size: 1 + bytes,
        })
    }

    /// Whether it lasts until a "break"
    fn indefinite(self) -> bool {
        self.info == 31
    }
}

/// Something that has begun but not ended
enum Open {
    /// So many items to go
    Items(u64),
    Array,
    /// Whether the value to the last key is missing
    Map(bool),
    /// Consists of definite ones of the same type
    String(u8),
}

/// How many bytes the first item has, with all that is in it. `None` if it is not complete, or no CBOR.
fn size(data: &[u8]) -> Option<usize> {
    let mut open: Vec<Open> = Vec::new();
    let mut pos = 0;
    loop {
        let h = Head::parse(data.get(pos..)?)?;
        pos += h.size;
        let begins = match h.major {
            SIMPLE if h.indefinite() => {
                match open.pop()? {
                    Open::Items(_) | Open::Map(true) => return None,
                    Open::Array | Open::Map(false) | Open::String(_) => {}
                }
                None
            }
            BYTES | TEXT if h.indefinite() => Some(Open::String(h.major)),
            BYTES | TEXT => {
                pos = pos
                    .checked_add(h.n.try_into().ok()?)
                    .filter(|p| *p <= data.len())?;
                if matches!(open.last(), Some(Open::String(m)) if *m == h.major) {
                    continue;
                }
                None
            }
            ARRAY if h.indefinite() => Some(Open::Array),
            MAP if h.indefinite() => Some(Open::Map(false)),
            ARRAY if h.n > 0 => Some(Open::Items(h.n)),
            MAP if h.n > 0 => Some(Open::Items(h.n.checked_mul(2)?)),
            TAG => Some(Open::Items(1)),
            _ => None,
        };
        if let Some(o) = begins {
            if open.len() == DEPTH_MAX {
                return None;
            }
            open.push(o);
            continue;
        }
        // An item is complete, and with it maybe some that it is in.
        loop {
            match open.last_mut() {
                None => return Some(pos),
                Some(Open::Items(1)) => {
                    open.pop();
                }
                Some(Open::Items(n)) => {
                    *n -= 1;
                    break;
                }
                Some(Open::Array) => break,
                Some(Open::Map(odd)) => {
                    *odd = !*odd;
                    break;
                }
                Some(Open::String(_)) => return None,
            }
        }
    }
}

/// Something that we received. It is well-formed, but what it is remains to be asked.
#[derive(Clone, Copy, Debug)]
pub struct Item<'a> {
    head: Head,
    /// What comes after the head
    content: &'a [u8],
}

impl<'a> Item<'a> {
    /// The first item, and what comes after it
    pub fn parse(data: &'a [u8]) -> Option<(Self, &'a [u8])> {
        let (item, rest) = data.split_at_checked(size(data)?)?;
        let head = Head::parse(item)?;
        let content = item.get(head.size..)?;
        Some((Self { head, content }, rest))
    }

    pub fn unsigned(self) -> Option<u64> {
        (self.head.major == UNSIGNED).then_some(self.head.n)
    }

    /// What is -1 - n
    pub fn negative(self) -> Option<u64> {
        (self.head.major == NEGATIVE).then_some(self.head.n)
    }

    /// Whether it is a number that has at most one byte. A larger one is not compared, even if its value is small.
    fn is_small(self) -> bool {
        self.head.info <= 24
    }

    /// The number of a parameter
    pub fn key(self) -> Option<u64> {
        self.unsigned().filter(|_| self.is_small())
    }

    /// The number of a parameter of a COSE key, where some are negative
    pub fn negative_key(self) -> Option<u64> {
        self.negative().filter(|_| self.is_small())
    }

    pub fn bytes(self) -> Option<&'a [u8]> {
        (self.head.major == BYTES && !self.head.indefinite()).then_some(self.content)
    }

    /// Up to a NUL if there is one, since C compares it that way
    pub fn text(self) -> Option<&'a [u8]> {
        (self.head.major == TEXT && !self.head.indefinite()).then(|| {
            self.content
                .split(|b| *b == 0)
                .next()
                .unwrap_or(self.content)
        })
    }

    pub fn bool(self) -> Option<bool> {
        (self.head.major == SIMPLE && matches!(self.head.info, 20 | 21))
            .then_some(self.head.info == 21)
    }

    fn children(self) -> Vec<Self> {
        let mut children = Vec::new();
        let mut rest = self.content;
        while let Some((item, r)) = Self::parse(rest) {
            children.push(item);
            rest = r;
        }
        children
    }

    pub fn array(self) -> Option<Vec<Self>> {
        (self.head.major == ARRAY && !self.head.indefinite()).then(|| self.children())
    }

    /// Whether `other` may come after this in a map: canonical CBOR as in CTAP 2.0, without duplicates
    fn is_key_before(self, other: Self) -> bool {
        let (a, b) = (self.head, other.head);
        let width = |h: Head| h.info.max(24);
        // Something without a certain length has none for libcbor.
        let string = |i: Self| if i.head.indefinite() { &[] } else { i.content };
        match (a.major, b.major) {
            (UNSIGNED, UNSIGNED) | (NEGATIVE, NEGATIVE) => width(b) >= width(a) && b.n > a.n,
            (TEXT, TEXT) => {
                let (a, b) = (string(self), string(other));
                (a.len(), a) < (b.len(), b)
            }
            (UNSIGNED | NEGATIVE | TEXT, UNSIGNED | NEGATIVE | TEXT) => a.major < b.major,
            _ => false,
        }
    }

    /// `None` as well if the keys are not in order.
    pub fn map(self) -> Option<Vec<(Self, Self)>> {
        if self.head.major != MAP || self.head.indefinite() {
            return None;
        }
        let entries: Vec<_> = self
            .children()
            .as_chunks()
            .0
            .iter()
            .map(|[k, v]| (*k, *v))
            .collect();
        entries
            .windows(2)
            .all(|w| w[0].0.is_key_before(w[1].0))
            .then_some(entries)
    }
}

#[cfg(test)]
#[path = "../tests/cbor.rs"]
mod tests;
