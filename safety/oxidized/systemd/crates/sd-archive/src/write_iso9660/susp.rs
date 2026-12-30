//! The System Use Sharing Protocol and its Rock Ridge extension: fields at the end of a directory record, which have what Unix knows
//! of a file. What does not fit goes into further blocks of the directory.

use super::{BLOCK, both32};

const RECORD_MAX: usize = 254;
/// Of the field that says where it goes on
const CE_SIZE: usize = 28;

pub const ER_IDENTIFIER: &[u8] = b"RRIP_1991A";
pub const ER_DESCRIPTOR: &[u8] =
    b"THE ROCK RIDGE INTERCHANGE PROTOCOL PROVIDES SUPPORT FOR POSIX FILE SYSTEM SEMANTICS";
pub const ER_SOURCE: &[u8] = b"PLEASE CONTACT DISC PUBLISHER FOR SPECIFICATION SOURCE.  \
    SEE PUBLISHER IDENTIFIER IN PRIMARY VOLUME DESCRIPTOR FOR CONTACT INFORMATION.";

/// "ER", which has a block of its own
pub fn extension_reference() -> Vec<u8> {
    let parts = [ER_IDENTIFIER, ER_DESCRIPTOR, ER_SOURCE];
    let [id, descriptor, source] = parts.map(|p| p.len() as u8);
    let size = 8 + id + descriptor + source;
    let mut field = vec![b'E', b'R', size, 1, id, descriptor, source, 1];
    field.extend(parts.concat());
    field
}

fn continuation(location: u32, offset: usize, size: usize) -> Vec<u8> {
    let mut field = vec![b'C', b'E', CE_SIZE as u8, 1];
    field.extend(both32(location));
    field.extend(both32(offset as u32));
    field.extend(both32(size as u32));
    field
}

/// Where fields are: in the record, or in one of the blocks behind the directory
#[derive(Clone, Copy)]
struct Place {
    block: Option<usize>,
    at: usize,
}

pub struct Fields<'a> {
    record: Vec<u8>,
    blocks: &'a mut Vec<Vec<u8>>,
    /// Where the first one of these is
    location: u32,
    /// Where the current part starts, and how large it is, and can be
    start: Place,
    size: usize,
    max: usize,
    /// Of the field that leads to it
    link: Option<Place>,
}

impl<'a> Fields<'a> {
    pub fn new(record: Vec<u8>, blocks: &'a mut Vec<Vec<u8>>, location: u32) -> Self {
        Self {
            size: record.len(),
            record,
            blocks,
            location,
            start: Place { block: None, at: 0 },
            max: RECORD_MAX - CE_SIZE,
            link: None,
        }
    }

    fn left(&self) -> usize {
        self.max.saturating_sub(self.size)
    }

    fn buffer(&mut self, block: Option<usize>) -> &mut Vec<u8> {
        match block {
            Some(i) => &mut self.blocks[i],
            None => &mut self.record,
        }
    }

    fn put(&mut self, data: &[u8]) {
        let block = self.start.block;
        self.buffer(block).extend_from_slice(data);
        self.size += data.len();
    }

    fn end_part(&mut self) {
        let Some(block) = self.start.block else {
            if !self.record.len().is_multiple_of(2) {
                self.record.push(0);
            }
            return;
        };
        if let Some(Place { block: b, at }) = self.link {
            let field = continuation(self.location + block as u32, self.start.at, self.size);
            self.buffer(b)[at..at + CE_SIZE].copy_from_slice(&field);
        }
    }

    /// Goes on in another part if there is no room for a field of this size.
    fn reserve(&mut self, size: usize) {
        while self.left() < size {
            let link = Place {
                block: self.start.block,
                at: self.start.at + self.size,
            };
            self.put(&[0; CE_SIZE]);
            self.end_part();
            if self.blocks.last().is_none_or(|b| b.len() + CE_SIZE > BLOCK) {
                self.blocks.push(Vec::new());
            }
            let block = self.blocks.len() - 1;
            let at = self.blocks[block].len();
            self.start = Place {
                block: Some(block),
                at,
            };
            self.size = 0;
            // An even number, for the padding
            self.max = (BLOCK - at - CE_SIZE) & !1;
            self.link = Some(link);
        }
    }

    fn put_field(&mut self, name: &[u8; 2], data: &[u8]) {
        let size = 4 + data.len();
        self.put(&[name[0], name[1], size as u8, 1]);
        self.put(data);
    }

    pub fn field(&mut self, name: &[u8; 2], data: &[u8]) {
        self.reserve(4 + data.len());
        self.put_field(name, data);
    }

    /// At the start of the first record, where there is always room
    pub fn start_of_protocol(&mut self) {
        self.put_field(b"SP", &[0xBE, 0xEF, 0]);
    }

    /// Where "ER" is
    pub fn reference(&mut self, location: u32) {
        self.put(&continuation(location, 0, extension_reference().len()));
    }

    pub fn name(&mut self, name: &[u8]) {
        const GOES_ON: u8 = 1;
        let mut rest = name;
        while !rest.is_empty() {
            self.reserve(6);
            let (part, others) = rest.split_at(rest.len().min(self.left().min(255) - 5));
            rest = others;
            let flags = if rest.is_empty() { 0 } else { GOES_ON };
            self.put_field(b"NM", &[&[flags], part].concat());
        }
    }

    pub fn symlink(&mut self, target: &[u8]) {
        let mut components = Components {
            rest: target,
            before: 0,
            is_inside: false,
        };
        loop {
            // With 11 the library would write to nowhere, instead of an empty field.
            self.reserve(12);
            let data = components.take(self.left().min(255) - 11);
            let goes_on = !components.rest.is_empty();
            self.put_field(b"SL", &[&[u8::from(goes_on)], &data[..]].concat());
            if !goes_on {
                break;
            }
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.end_part();
        self.record
    }
}

/// Those of the target of a symbolic link, each with flags and a length
struct Components<'a> {
    rest: &'a [u8],
    /// The byte before that, or 0 at the start
    before: u8,
    /// The last field ended within a component.
    is_inside: bool,
}

impl Components<'_> {
    /// As many as there is room for. Where the target goes on in another field a slash gets lost with the library. Not all readers know
    /// one between two fields, so the one ends within a component, and the other starts with the rest of it, which can be nothing.
    fn take(&mut self, max: usize) -> Vec<u8> {
        const GOES_ON: u8 = 1;
        const CURRENT: u8 = 2;
        const PARENT: u8 = 4;
        const ROOT: u8 = 8;
        let mut out = Vec::new();
        if self.is_inside && self.rest.starts_with(b"/") {
            out.extend([0, 0]);
        }
        let mut last = 0;
        // Of the component that the next byte belongs to
        let mut length = None;
        while let [c, ..] = *self.rest
            && out.len() < max
        {
            let after = |prefix: &[u8]| {
                let rest = self.rest.strip_prefix(prefix)?;
                (rest.is_empty() || rest[0] == b'/').then_some(rest)
            };
            let is_start = matches!(self.before, 0 | b'/');
            let special = if self.before == 0 && c == b'/' {
                Some((ROOT, &self.rest[1..], b'/'))
            } else if let Some(r) = after(b"..").filter(|_| is_start).or_else(|| after(b"/..")) {
                Some((PARENT, r, b'.'))
            } else {
                let r = after(b".").filter(|_| is_start).or_else(|| after(b"/."));
                r.map(|r| (CURRENT, r, b'.'))
            };
            if let Some((flags, rest, byte)) = special {
                last = out.len();
                out.extend([flags, 0]);
                (self.rest, self.before) = (rest, byte);
                length = None;
                continue;
            }
            let at = match length {
                Some(at) if c != b'/' => at,
                _ => {
                    last = out.len();
                    out.extend([0, 0]);
                    last + 1
                }
            };
            length = Some(at);
            if c != b'/' {
                out.push(c);
                out[at] += 1;
            }
            self.rest = &self.rest[1..];
            self.before = c;
        }

        // There is nothing in the special ones, so another one starts behind the slash.
        if matches!(out.get(last), Some(&(CURRENT | PARENT)))
            && let Some(rest) = self.rest.strip_prefix(b"/")
        {
            last = out.len();
            out.extend([0, 0]);
            (self.rest, self.before) = (rest, b'/');
        }
        self.is_inside = !self.rest.is_empty() && out.get(last) == Some(&0);
        if self.is_inside {
            out[last] |= GOES_ON;
        }
        out
    }
}
