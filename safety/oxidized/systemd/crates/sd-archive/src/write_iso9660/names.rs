//! Paths, and what becomes of names: eight letters and an extension of three in ISO 9660, 64 characters of UTF-16 in Joliet.

use std::collections::btree_map::{BTreeMap, Entry};

/// Three digits of base 36
const NUMBERS: usize = 36 * 36 * 36;

/// Without leading and trailing slashes, and without "." and "..". A "/.." at the end does not remove what is before it, as with the
/// library.
pub fn clean_path(path: &[u8]) -> Vec<u8> {
    let mut path = path;
    loop {
        path = match path {
            [b'.'] | [b'.', b'.'] => &[],
            [b'/', rest @ ..] | [b'.', b'/', rest @ ..] | [b'.', b'.', b'/', rest @ ..] => rest,
            _ => break,
        };
    }
    let mut p = path.to_vec();
    loop {
        let before = p.len();
        for end in ["/", "/.", "/.."] {
            if p.ends_with(end.as_bytes()) {
                p.truncate(p.len() - end.len());
            }
        }
        if p.len() == before {
            break;
        }
    }

    let mut i = 0;
    while i < p.len() {
        let rest = &p[i..];
        let slashes_at = |n: usize| rest[n..].iter().take_while(|c| **c == b'/').count();
        if rest.starts_with(b"//") {
            p.remove(i);
        } else if rest.starts_with(b"/./") {
            p.drain(i..i + 2);
        } else if rest.starts_with(b"/../") {
            let end = i + 4 + slashes_at(4);
            i = p[..i].iter().rposition(|c| *c == b'/').unwrap_or(0);
            p.drain(if i > 0 { i + 1 } else { 0 }..end);
        } else if i == 0 && rest.starts_with(b"../") {
            let end = 3 + slashes_at(3);
            p.drain(..end);
        } else {
            i += 1;
        }
    }
    p
}

/// The last component of a path in UTF-16. Unlike the path itself it is not cleaned up.
pub fn base_name(path: &[u16]) -> Vec<u8> {
    let slash = u16::from(b'/');
    let end = path.iter().rposition(|c| *c != slash).map_or(0, |i| i + 1);
    let path = &path[..end];
    let start = path.iter().rposition(|c| *c == slash).map_or(0, |i| i + 1);
    path[start..].iter().flat_map(|c| c.to_be_bytes()).collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identifier {
    pub bytes: Vec<u8>,
    /// Where the extension starts, with its dot
    pub extension: usize,
    /// Where a number goes if another file has the same one
    number: usize,
}

impl Identifier {
    /// Level 1 of ISO 9660
    pub fn iso9660(name: &[u8]) -> Self {
        // A dot at the start is none.
        let dot = name.iter().rposition(|c| *c == b'.').filter(|i| *i > 0);
        let mut bytes: Vec<u8> = name
            .iter()
            .map(|c| match c.to_ascii_uppercase() {
                c @ (b'A'..=b'Z' | b'0'..=b'9') => c,
                _ => b'_',
            })
            .collect();
        let mut end = Vec::new();
        if let Some(dot) = dot {
            end = bytes.split_off(dot);
            end[0] = b'.';
            end.truncate(4);
        }
        bytes.truncate(8);
        let extension = bytes.len();
        bytes.append(&mut end);
        Self {
            bytes,
            extension,
            number: extension.min(5),
        }
    }

    /// `name` is in UTF-16, big endian.
    pub fn joliet(name: &[u8]) -> Self {
        const MAX: usize = 128;
        let mut bytes = name[..name.len().min(MAX)].to_vec();
        let mut extension = bytes.len();
        for (i, c) in bytes.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            match u16::from_be_bytes(*c) {
                0..0x20 => *c = [0, b'_'],
                0x2a | 0x2f | 0x3a | 0x3b | 0x3f | 0x5c => *c = [0, b'_'],
                0x2e => extension = 2 * i,
                _ => {}
            }
        }
        // The number has six bytes, for which there may be no room.
        let missing = (bytes.len() + 6).saturating_sub(MAX);
        Self {
            number: extension.saturating_sub(missing),
            bytes,
            extension,
        }
    }

    fn set_number(&mut self, n: usize, is_joliet: bool) {
        let mut end = self.bytes.split_off(self.extension);
        self.bytes.truncate(self.number);
        for n in [n / 36 / 36, n / 36, n] {
            let digit = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"[n % 36];
            if is_joliet {
                self.bytes.push(0);
            }
            self.bytes.push(digit);
        }
        self.extension = self.bytes.len();
        self.bytes.append(&mut end);
    }

    /// Two files whose keys are the same cannot be told apart. Those of a directory are in this order.
    fn key(&self, is_joliet: bool) -> (Vec<u8>, Vec<u8>) {
        let (name, extension) = self.bytes.split_at(self.extension);
        // All names get a dot if they have none. The library does not think of this, and has two that are the same then.
        let is_nothing = !is_joliet && extension == b".";
        (
            name.into(),
            if is_nothing { vec![] } else { extension.into() },
        )
    }
}

/// Changes those that are there already, and returns the order of all, or nothing if there are too many of the same.
pub fn make_unique(ids: &mut [&mut Identifier], is_joliet: bool) -> Option<Vec<usize>> {
    let mut order = BTreeMap::new();
    let mut again = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        match order.entry(id.key(is_joliet)) {
            Entry::Vacant(e) => {
                e.insert(i);
            }
            Entry::Occupied(e) => again.push((i, *e.get())),
        }
    }
    // By the first one that had the name
    let mut numbers = BTreeMap::new();
    for (i, first) in again {
        let number = numbers.entry(first).or_insert(0);
        loop {
            if *number >= NUMBERS {
                return None;
            }
            ids[i].set_number(*number, is_joliet);
            *number += 1;
            if let Entry::Vacant(e) = order.entry(ids[i].key(is_joliet)) {
                e.insert(i);
                break;
            }
        }
    }
    Some(order.into_values().collect())
}
