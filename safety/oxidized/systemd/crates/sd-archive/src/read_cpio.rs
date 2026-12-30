//! `archive_read_support_format_cpio.c`: the binary formats, odc, newc and crc, whose sums are not looked at, and afio's.

use std::collections::HashMap;

use crate::entry::Entry;
use crate::input::Input;
use crate::read::{Context, Data, Format, Status, Step};
use crate::{limits, until_nul};

type Field = std::ops::Range<usize>;

/// The first header decides about all of them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Also afio's.
    Odc,
    Newc,
    BinaryBe,
    BinaryLe,
}

const BINARY_SIZE: usize = 26;
const ODC_SIZE: usize = 76;
const NEWC_SIZE: usize = 110;
const AFIO_SIZE: usize = 116;

const NAME_MAX: usize = 1 << 20;
const SYMLINK_MAX: i64 = 1 << 20;

struct Link {
    name: Vec<u8>,
    /// So many are still to come.
    left: u32,
}

pub(crate) struct Cpio {
    kind: Kind,
    remaining: i64,
    padding: i64,
    offset: i64,
    unconsumed: u64,
    /// Files with several links by device and inode.
    links: HashMap<(u64, u64), Link>,
    links_size: usize,
}

/// The part of a header that is not in the entry.
struct Parsed {
    name_size: usize,
    name_padding: usize,
    dev: u64,
    ino: u64,
    nlink: u32,
}

/// As far as there are digits, which is not checked for all fields before.
fn digits(field: &[u8], base: u32) -> u64 {
    let digit = |c: &u8| char::from(*c).to_digit(base);
    let digits = field.iter().map_while(digit);
    digits.fold(0, |n, d| n.wrapping_mul(base.into()) | u64::from(d))
}

fn is_octal(s: &[u8]) -> bool {
    s.iter().all(|c| (b'0'..=b'7').contains(c))
}

fn is_hex(s: &[u8]) -> bool {
    s.iter().all(u8::is_ascii_hexdigit)
}

fn is_newc(s: &[u8]) -> bool {
    (s.starts_with(b"070701") || s.starts_with(b"070702")) && is_hex(&s[..NEWC_SIZE])
}

fn is_odc(s: &[u8]) -> bool {
    s.starts_with(b"070707") && is_octal(&s[..ODC_SIZE])
}

fn is_afio(s: &[u8]) -> bool {
    if s.len() < AFIO_SIZE || !s.starts_with(b"070727") {
        return false;
    }
    let letters = [(30, b'm'), (85, b'n'), (98, b's'), (115, b':')];
    letters.iter().all(|(i, c)| s[*i] == *c)
        && [6..30, 31..85, 86..98, 99..115]
            .into_iter()
            .all(|f| is_hex(&s[f]))
}

fn rdev(dev: u64) -> Option<(u32, u32)> {
    Some((libc::major(dev), libc::minor(dev)))
}

impl Cpio {
    pub fn new(input: &mut Input) -> Option<Self> {
        let magic = input.ahead(6)?.first_chunk::<6>()?;
        let kind = match magic {
            b"070707" | b"070727" => Kind::Odc,
            b"070701" | b"070702" => Kind::Newc,
            [0x71, 0xC7, ..] => Kind::BinaryBe,
            [0xC7, 0x71, ..] => Kind::BinaryLe,
            _ => return None,
        };
        Some(Self {
            kind,
            remaining: 0,
            padding: 0,
            offset: 0,
            unconsumed: 0,
            links: HashMap::new(),
            links_size: 0,
        })
    }

    /// How sure it is.
    pub fn bid(&self) -> i32 {
        match self.kind {
            Kind::Odc | Kind::Newc => 48,
            Kind::BinaryBe | Kind::BinaryLe => 16,
        }
    }

    /// Goes ahead to something that looks like a header. A warning if that is not at once.
    fn find_header(&mut self, c: &mut Context) -> Step {
        let newc = self.kind == Kind::Newc;
        let is_header = |s: &[u8]| {
            if newc {
                is_newc(s)
            } else {
                is_odc(s) || is_afio(s)
            }
        };
        let mut skipped = 0;
        loop {
            let mut size = if newc { NEWC_SIZE } else { AFIO_SIZE };
            if c.input.ahead(size).is_none() {
                if newc || c.input.available() < ODC_SIZE {
                    return Err(Status::Fatal);
                }
                size = ODC_SIZE;
            }
            let s = c.input.ahead(size).ok_or(Status::Fatal)?;
            // As in C there is no warning if the end of the buffer was right in front of it.
            if is_header(s) {
                return Ok(());
            }
            let mut at = 0;
            let mut found = false;
            while at + size <= s.len() {
                if is_header(&s[at..]) {
                    found = true;
                    break;
                }
                // How far the next header is at least, by what would be the last digit of its magic.
                at += match s[at + 5] {
                    b'1' | b'2' if newc => 2,
                    b'7' if !newc => 2,
                    b'0' => 1,
                    _ => 6,
                };
            }
            skipped += at;
            c.consume(at as u64)?;
            if found {
                return c.fail(
                    Status::Warn,
                    format!("Skipped {skipped} bytes before finding valid header"),
                );
            }
        }
    }

    fn header_newc(&mut self, c: &mut Context, e: &mut Entry) -> Step<Parsed> {
        let h = c.input.ahead(NEWC_SIZE).ok_or(Status::Fatal)?;
        let hex = |i: usize| digits(&h[6 + i * 8..14 + i * 8], 16);
        e.mode = hex(1) as u32;
        e.uid = Some(hex(2) as i64);
        e.gid = Some(hex(3) as i64);
        e.mtime = Some((hex(5) as i64, 0));
        e.rdev = Some((hex(9) as u32, hex(10) as u32));
        let name_size = hex(11) as usize;
        let parsed = Parsed {
            name_size,
            name_padding: 2usize.wrapping_sub(name_size) & 3,
            dev: libc::makedev(hex(7) as u32, hex(8) as u32),
            ino: hex(0),
            nlink: hex(4) as u32,
        };
        self.remaining = hex(6) as i64;
        self.padding = self.remaining.wrapping_neg() & 3;
        c.consume(NEWC_SIZE as u64)?;
        Ok(parsed)
    }

    fn header_odc(&mut self, c: &mut Context, e: &mut Entry) -> Step<Parsed> {
        if c.input.ahead(6).is_some_and(|s| s.starts_with(b"070727")) {
            return self.header_afio(c, e);
        }
        let h = c.input.ahead(ODC_SIZE).ok_or(Status::Fatal)?;
        let octal = |f: Field| digits(&h[f], 8);
        e.mode = octal(18..24) as u32;
        e.uid = Some(octal(24..30) as i64);
        e.gid = Some(octal(30..36) as i64);
        e.rdev = rdev(octal(42..48));
        e.mtime = Some((octal(48..59) as i64, 0));
        let parsed = Parsed {
            name_size: octal(59..65) as usize,
            name_padding: 0,
            dev: octal(6..12),
            ino: octal(12..18),
            nlink: octal(36..42) as u32,
        };
        self.remaining = octal(65..76) as i64;
        self.padding = 0;
        c.consume(ODC_SIZE as u64)?;
        Ok(parsed)
    }

    /// afio's, for files that are too large for odc.
    fn header_afio(&mut self, c: &mut Context, e: &mut Entry) -> Step<Parsed> {
        let h = c.input.ahead(AFIO_SIZE).ok_or(Status::Fatal)?;
        let hex = |f: Field| digits(&h[f], 16);
        e.mode = digits(&h[31..37], 8) as u32;
        e.uid = Some(hex(37..45) as i64);
        e.gid = Some(hex(45..53) as i64);
        e.rdev = rdev(hex(61..69));
        e.mtime = Some((hex(69..85) as i64, 0));
        let parsed = Parsed {
            name_size: hex(86..90) as usize,
            name_padding: 0,
            dev: hex(6..14),
            ino: hex(14..30) & i64::MAX as u64,
            nlink: hex(53..61) as u32,
        };
        let size = hex(99..115) as i64;
        if size < 0 {
            return c.fail(Status::Fatal, "Nonsensical file size");
        }
        self.remaining = size;
        self.padding = 0;
        c.consume(AFIO_SIZE as u64)?;
        Ok(parsed)
    }

    fn header_binary(&mut self, c: &mut Context, e: &mut Entry) -> Step<Parsed> {
        let be = self.kind == Kind::BinaryBe;
        let Some(h) = c.input.ahead(BINARY_SIZE) else {
            return c.fail(Status::Fatal, "End of file trying to read next cpio header");
        };
        let word = |i: usize| {
            let b = [h[i * 2], h[i * 2 + 1]];
            u32::from(if be {
                u16::from_be_bytes(b)
            } else {
                u16::from_le_bytes(b)
            })
        };
        // The upper half comes first in both.
        let long = |i: usize| i64::from(word(i) << 16 | word(i + 1));
        e.mode = word(3);
        e.uid = Some(word(4).into());
        e.gid = Some(word(5).into());
        e.rdev = rdev(word(7).into());
        e.mtime = Some((long(8), 0));
        let name_size = word(10) as usize;
        let parsed = Parsed {
            name_size,
            name_padding: name_size & 1,
            dev: word(1).into(),
            ino: word(2).into(),
            nlink: word(6),
        };
        self.remaining = long(11);
        self.padding = self.remaining & 1;
        c.consume(BINARY_SIZE as u64)?;
        Ok(parsed)
    }

    /// `record_hardlink()`: the second and further ones of a file become links to the first.
    fn record_link(&mut self, c: &mut Context, p: &Parsed, entry: &mut Entry) -> Step {
        if p.nlink <= 1 {
            return Ok(());
        }
        let key = (p.dev, p.ino);
        if let Some(link) = self.links.get_mut(&key) {
            entry.set_hardlink(&link.name);
            link.left -= 1;
            if link.left == 0 {
                self.links_size -= link.name.len() + limits::ITEM;
                self.links.remove(&key);
            }
            return Ok(());
        }
        let name = entry.pathname.clone().unwrap_or_default();
        self.links_size += name.len() + limits::ITEM;
        if self.links_size > limits::CPIO_LINKS {
            return c.fail(Status::Fatal, "Out of memory adding file to list");
        }
        let left = p.nlink - 1;
        self.links.insert(key, Link { name, left });
        Ok(())
    }
}

impl Format for Cpio {
    fn read_header(&mut self, c: &mut Context, entry: &mut Entry) -> Step<bool> {
        let found = match self.kind {
            Kind::Odc | Kind::Newc => self.find_header(c),
            Kind::BinaryBe | Kind::BinaryLe => Ok(()),
        };
        if found == Err(Status::Fatal) {
            return Err(Status::Fatal);
        }
        let p = match self.kind {
            Kind::Odc => self.header_odc(c, entry)?,
            Kind::Newc => self.header_newc(c, entry)?,
            Kind::BinaryBe | Kind::BinaryLe => self.header_binary(c, entry)?,
        };
        entry.mode_is_set = true;
        entry.set_size(self.remaining);

        if p.name_size > NAME_MAX {
            return c.fail(
                Status::Fatal,
                "Rejecting malformed cpio archive: pathname exceeds 1 megabyte",
            );
        }
        let name = c.input.ahead(p.name_size).ok_or(Status::Fatal)?;
        let name = &name[..p.name_size];
        entry.pathname = Some(until_nul(name).to_vec());
        let is_trailer = name.len() == 11 && name.starts_with(b"TRAILER!!!");
        self.offset = 0;
        let _ = c.consume(p.name_size as u64);
        let _ = c.consume(p.name_padding as u64);

        if entry.filetype() == libc::S_IFLNK {
            if self.remaining > SYMLINK_MAX {
                return c.fail(
                    Status::Fatal,
                    "Rejecting malformed cpio archive: symlink contents exceed 1 megabyte",
                );
            }
            let n = self.remaining as usize;
            let target = c.input.ahead(n).ok_or(Status::Fatal)?;
            entry.set_symlink(until_nul(&target[..n]));
            let _ = c.consume(n as u64);
            self.remaining = 0;
        }
        if is_trailer {
            c.message = None;
            return Ok(false);
        }
        self.record_link(c, &p, entry)?;
        found.map(|()| true)
    }

    fn read_data(&mut self, c: &mut Context) -> Step<Data> {
        let _ = c.consume(std::mem::take(&mut self.unconsumed));
        if self.remaining == 0 {
            c.consume(self.padding as u64)?;
            self.padding = 0;
            return Ok(Data::End(self.offset));
        }
        let n = c.input.ahead(1).ok_or(Status::Fatal)?.len();
        let n = (n as i64).min(self.remaining);
        let offset = self.offset;
        self.unconsumed = n as u64;
        self.offset += n;
        self.remaining -= n;
        Ok(Data::Piece(offset, n as usize))
    }

    fn skip(&mut self, c: &mut Context) -> Step {
        let n = (self.remaining + self.padding) as u64 + self.unconsumed;
        c.consume(n)?;
        self.remaining = 0;
        self.padding = 0;
        self.unconsumed = 0;
        Ok(())
    }
}
