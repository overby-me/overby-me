//! `archive_read_support_format_tar.c`: tar in all its dialects.

use std::collections::VecDeque;

use crate::acl::{AclType, Parsed};
use crate::entry::{Entry, LinkKind, fflags_from_text};
use crate::input::Input;
use crate::read::{Context, Data, Format, Status, Step, status};
use crate::{limits, until_nul};

const RECORD: usize = 512;
type Header = [u8; RECORD];

// Fields of a header, those of ustar and those that GNU tar has in place of the prefix.
type Field = std::ops::Range<usize>;
const NAME: Field = 0..100;
const MODE: Field = 100..108;
const UID: Field = 108..116;
const GID: Field = 116..124;
const SIZE: Field = 124..136;
const MTIME: Field = 136..148;
const CHECKSUM: Field = 148..156;
const TYPE: usize = 156;
const LINKNAME: Field = 157..257;
const MAGIC: Field = 257..263;
const MAGIC_VERSION: Field = 257..265;
const RDEVMAJOR: Field = 329..337;
const RDEVMINOR: Field = 337..345;
const PREFIX: Field = 345..500;
const GNU_SPARSE: Field = 386..482;
const GNU_IS_EXTENDED: usize = 482;
const GNU_REALSIZE: Field = 483..495;

const USTAR: &[u8] = b"ustar\x0000";
const GNU: &[u8] = b"ustar  \0";

const GUNAME_MAX: usize = 65536;
const PATHNAME_MAX: usize = 1 << 20;
const SPARSE_MAP_MAX: usize = 8 << 20;
const XATTR_MAX: usize = 16 << 20;
const FFLAGS_MAX: usize = 512;
const ACL_MAX: usize = 128 << 10;
const ENTRY_MAX: i64 = 0xFFF_FFFF_FFFF_FFFF;
const PAX_MAX: i64 = 1 << 30;
const PAX_LINE_MAX: usize = 99_999_999;
/// So much of a pax record is read to find its length and name.
const PAX_HEAD: i64 = 512;

/// The family that the last header belongs to. Once there was a pax header, all that look like ustar are pax.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Dialect {
    #[default]
    Old,
    Gnu,
    Ustar,
    Pax,
}

struct Block {
    offset: i64,
    remaining: i64,
    hole: bool,
}

/// What pax headers say that can only be used when all of them are known.
#[derive(Default)]
struct Pending {
    pathname: Vec<u8>,
    /// The real name of a sparse file.
    pathname_override: Vec<u8>,
    uname: Vec<u8>,
    gname: Vec<u8>,
    linkpath: Vec<u8>,
    /// `hdrcharset=BINARY`
    binary: bool,
    is_sparse: bool,
    xattrs_size: usize,
}

/// Sizes of the file, of what the archive has of it, or of either, depending on the dialect.
#[derive(Default)]
struct Sizes {
    pax: Option<i64>,
    gnu_realsize: Option<i64>,
    gnu_size: Option<i64>,
    schily_realsize: Option<i64>,
}

#[derive(Default)]
pub(crate) struct Tar {
    pending: Pending,
    sizes: Sizes,
    dialect: Dialect,
    /// Type of the last header that was no extension.
    kind: u8,
    remaining: i64,
    padding: i64,
    disk_size: i64,
    /// Part of the contents that was handed out.
    unconsumed: u64,
    /// The same for headers.
    header_unconsumed: u64,
    blocks: VecDeque<Block>,
    // As in C these are not reset for each entry, and start with 0.
    sparse_offset: i64,
    sparse_numbytes: i64,
    sparse_major: i64,
    sparse_minor: i64,
}

fn padding(size: i64) -> i64 {
    size.wrapping_neg() & (RECORD as i64 - 1)
}

/// `validate_number_field()`: many programs write tar, and each fills these fields in its own way.
fn is_number_field(field: &[u8]) -> bool {
    if matches!(field[0], 128 | 255 | 0) {
        return true;
    }
    let rest = field.trim_ascii_start_of(b' ');
    let digits = rest
        .iter()
        .take_while(|c| (b'0'..=b'7').contains(c))
        .count();
    rest[digits..].iter().all(|c| matches!(c, b' ' | 0))
}

trait TrimStart {
    fn trim_ascii_start_of(&self, c: u8) -> &[u8];
}

impl TrimStart for [u8] {
    fn trim_ascii_start_of(&self, c: u8) -> &[u8] {
        let n = self.iter().take_while(|b| **b == c).count();
        &self[n..]
    }
}

/// `tar_atol_base_n()`: stops at the first character that is no digit, and at the limits of the type.
fn number(field: &[u8], base: i64) -> i64 {
    let n = field
        .iter()
        .take_while(|c| matches!(c, b' ' | b'\t'))
        .count();
    let mut digits = &field[n..];
    let mut sign = 1;
    if let [b'-', rest @ ..] = digits {
        sign = -1;
        digits = rest;
    }
    let mut n: i64 = 0;
    for c in digits {
        let digit = i64::from(c.wrapping_sub(b'0'));
        if digit >= base {
            break;
        }
        n = match n
            .checked_mul(base)
            .and_then(|n| n.checked_add(sign * digit))
        {
            Some(n) => n,
            None if sign < 0 => return i64::MIN,
            None => return i64::MAX,
        };
    }
    n
}

/// `tar_atol()`: octal, or binary with the first bit set.
fn header_number(field: &[u8]) -> i64 {
    if field[0] & 0x80 == 0 {
        return number(field, 8);
    }
    let negative = field[0] & 0x40 != 0;
    let (fill, limit) = if negative {
        (0xFF, i64::MIN)
    } else {
        (0, i64::MAX)
    };
    let mut bytes = field.to_vec();
    if negative {
        bytes[0] |= 0x80;
    } else {
        bytes[0] &= 0x7F;
    }
    let (high, low) = bytes.split_at(bytes.len().saturating_sub(8));
    if high.iter().any(|b| *b != fill) || (low[0] ^ fill) & 0x80 != 0 {
        return limit;
    }
    let start = if negative { u64::MAX } else { 0 };
    low.iter().fold(start, |n, b| n << 8 | u64::from(*b)) as i64
}

fn is_null(record: &[u8]) -> bool {
    record.iter().all(|b| *b == 0)
}

/// Also takes the sum of signed bytes, which some old programs write.
fn checksum_is_good(h: &Header) -> bool {
    let field = &h[CHECKSUM];
    if !field.iter().all(|c| matches!(c, b' ' | 0 | b'0'..=b'7')) {
        return false;
    }
    let expected = header_number(field);
    let rest = || h[..CHECKSUM.start].iter().chain(&h[CHECKSUM.end..]);
    let blanks = 8 * i64::from(b' ');
    let unsigned: i64 = rest().map(|b| i64::from(*b)).sum();
    let signed: i64 = rest().map(|b| i64::from(*b as i8)).sum();
    expected == unsigned + blanks || expected == signed + blanks
}

/// `pax_time()`: seconds and nanoseconds.
fn pax_time(s: &[u8]) -> Option<(i64, u32)> {
    let (sign, s) = match s {
        [b'-', rest @ ..] => (-1, rest),
        _ => (1, s),
    };
    let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
    let mut seconds: i64 = 0;
    for c in &s[..n] {
        seconds = seconds.checked_mul(10)?.checked_add((c - b'0').into())?;
    }
    let fraction = match &s[n..] {
        [] => &[],
        [b'.', rest @ ..] if rest.iter().all(u8::is_ascii_digit) => rest,
        _ => return None,
    };
    let mut digits = fraction.iter().chain(std::iter::repeat(&b'0'));
    let nanoseconds = (0..9).fold(0, |n, _| {
        n * 10 + digits.next().map_or(0, |c| u32::from(c - b'0'))
    });
    Some((seconds * sign, nanoseconds))
}

/// `base64_decode()`, which takes almost everything.
fn base64_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3 + 3);
    let digits: Vec<u8> = s
        .iter()
        .take_while(|c| !matches!(c, b'=' | b'_'))
        .filter_map(|c| {
            Some(match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            })
        })
        .collect();
    for group in digits.chunks(4) {
        let v = group.iter().fold(0, |v, d| v << 6 | u32::from(*d)) << (6 * (4 - group.len()));
        let bytes = v.to_be_bytes();
        out.extend_from_slice(&bytes[1..1 + group.len() * 3 / 4]);
    }
    out
}

/// `url_decode()`
fn url_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = until_nul(s);
    let hex = |c: u8| char::from(c).to_digit(16);
    while let [c, after @ ..] = rest {
        if let [b'%', a, b, after @ ..] = rest
            && let (Some(a), Some(b)) = (hex(*a), hex(*b))
        {
            out.push((a << 4 | b) as u8);
            rest = after;
        } else {
            out.push(*c);
            rest = after;
        }
    }
    out
}

/// Length of a pax record, and where its name starts and ends. Else what is wrong with it.
fn pax_record_head(s: &[u8], left: i64) -> Result<(usize, std::ops::Range<usize>), String> {
    let mut length = 0;
    let mut i = 0;
    loop {
        match s.get(i) {
            None => {
                return Err(
                    "Ignoring malformed pax attributes: overlarge attribute size field".into(),
                );
            }
            Some(b' ') => break,
            Some(c @ b'0'..=b'9') => length = length * 10 + usize::from(c - b'0'),
            Some(_) => {
                return Err(
                    "Ignoring malformed pax attributes: malformed attribute size field".into(),
                );
            }
        }
        if length > PAX_LINE_MAX {
            return Err(format!(
                "Ignoring malformed pax attribute: size > {PAX_LINE_MAX}"
            ));
        }
        i += 1;
    }
    if length as i64 > left {
        return Err(format!(
            "Ignoring malformed pax attribute:  {length} > {left}"
        ));
    }
    let start = i + 1;
    let line = &s[..s.len().min(length)];
    if line.get(start).is_none_or(|c| *c == b'=') {
        return Err("Ignoring malformed pax attributes: empty name found".into());
    }
    match line[start..].iter().position(|c| *c == b'=') {
        Some(n) => Ok((length, start..start + n)),
        None => Err("Ignoring malformed pax attributes: overlarge attribute name".into()),
    }
}

/// A global header would have to apply these to all entries, which nothing here does. All others are ignored everywhere.
fn is_unsupported_global(key: &[u8]) -> bool {
    const EXACT: [&str; 26] = [
        "atime",
        "ctime",
        "gid",
        "gname",
        "hdrcharset",
        "linkpath",
        "mtime",
        "path",
        "size",
        "uid",
        "uname",
        "GNU.sparse",
        "LIBARCHIVE.creationtime",
        "LIBARCHIVE.symlinktype",
        "RHT.security.selinux",
        "SCHILY.acl.access",
        "SCHILY.acl.ace",
        "SCHILY.acl.default",
        "SCHILY.dev",
        "SCHILY.devmajor",
        "SCHILY.devminor",
        "SCHILY.fflags",
        "SCHILY.ino",
        "SCHILY.nlink",
        "SCHILY.realsize",
        "SUN.holesdata",
    ];
    const PREFIXES: [&str; 3] = ["GNU.sparse.", "LIBARCHIVE.xattr.", "SCHILY.xattr."];
    EXACT.iter().any(|e| e.as_bytes() == key)
        || PREFIXES
            .iter()
            .any(|p| key.len() > p.len() && key.starts_with(p.as_bytes()))
}

/// What is wrong with a list of blocks. Not all of it has a text.
type BlockError = Option<&'static str>;

impl Tar {
    /// How sure it is that this is tar. Below 1 it is not.
    pub fn bid(input: &mut Input) -> i32 {
        let Some(h) = input.ahead(RECORD).and_then(|h| h.first_chunk::<RECORD>()) else {
            return -1;
        };
        if is_null(h) {
            return 10;
        }
        let kind = h[TYPE];
        if !checksum_is_good(h) || kind != 0 && !kind.is_ascii_alphanumeric() {
            return 0;
        }
        let fields = [MODE, UID, GID, MTIME, SIZE, RDEVMAJOR, RDEVMINOR];
        if !fields.into_iter().all(|f| is_number_field(&h[f])) {
            return 0;
        }
        let known = &h[MAGIC_VERSION] == USTAR || &h[MAGIC_VERSION] == GNU;
        if known { 106 } else { 50 }
    }

    fn flush(&mut self, c: &mut Context) -> Step {
        c.consume(self.header_unconsumed)?;
        self.header_unconsumed = 0;
        Ok(())
    }

    /// `gnu_add_sparse_entry()`
    fn add_block(&mut self, offset: i64, remaining: i64, hole: bool) -> Result<(), BlockError> {
        if remaining == 0 {
            return Ok(());
        }
        if remaining < 0 || offset < 0 || offset.checked_add(remaining).is_none() {
            return Err(Some("Malformed sparse map data"));
        }
        if self.blocks.len() >= limits::SPARSE_BLOCKS {
            self.blocks.clear();
            return Err(Some("Too many parts in sparse file"));
        }
        self.blocks.push_back(Block {
            offset,
            remaining,
            hole,
        });
        Ok(())
    }

    fn add_block_or_fail(&mut self, c: &mut Context, offset: i64, remaining: i64) -> Step {
        self.add_block(offset, remaining, false).map_err(|e| {
            c.message = e.map(Into::into).or(c.message.take());
            Status::Fatal
        })
    }

    /// `archive_entry_sparse_count()` of the parts with data is as many as they are: they are in order, none touches another or
    /// goes beyond the end, and it is not a single one that is all of the file.
    fn blocks_make_sense(&self, size: i64) -> bool {
        let mut last: Option<(i64, i64)> = None;
        let mut n = 0;
        for b in self.blocks.iter().filter(|b| !b.hole) {
            let end = b.offset + b.remaining;
            if end > size || last.is_some_and(|l| l.1 >= b.offset) {
                return false;
            }
            last = Some((b.offset, end));
            n += 1;
        }
        !(n == 1 && last.is_some_and(|(start, end)| start == 0 && end >= size))
    }

    /// `tar_read_header()`: all headers of an entry. `Ok(false)` at the end of the archive.
    fn read_headers(&mut self, c: &mut Context, entry: &mut Entry) -> Step<bool> {
        self.pending = Pending::default();
        let mut worst = Status::Good;
        let mut seen: Vec<u8> = Vec::new();
        loop {
            // The label of a volume and a global header can be all there is.
            let within = seen.iter().any(|k| !matches!(k, b'V' | b'g'));
            let Some(h) = self.next_record(c, within)? else {
                return Ok(false);
            };
            let kind = h[TYPE];
            let again = match kind {
                b'A' | b'g' | b'K' | b'L' | b'V' => seen.contains(&kind),
                b'X' | b'x' => seen.contains(&b'x'),
                _ => {
                    let r = self.main_header(c, entry, &h);
                    worst = worst.min(status(r));
                    if worst < Status::Warn {
                        return Err(Status::Fatal);
                    }
                    self.read_sparse_map(c)?;
                    return if worst == Status::Good {
                        Ok(true)
                    } else {
                        Err(worst)
                    };
                }
            };
            if again {
                let (message, bad) = match kind {
                    b'A' => ("Redundant 'A' header", Status::Fatal),
                    b'g' => ("Redundant 'g' header", Status::Fatal),
                    b'X' => ("Redundant 'X'/'x' header", Status::Fatal),
                    b'x' => ("Redundant 'x' header", Status::Fatal),
                    b'K' => (
                        "Damaged archive: Redundant 'K' headers may cause linknames to be incorrect",
                        Status::Warn,
                    ),
                    b'L' => (
                        "Damaged archive: Redundant 'L' headers may cause filenames to be incorrect",
                        Status::Warn,
                    ),
                    _ => ("Redundant 'V' header", Status::Warn),
                };
                c.message = Some(message.into());
                if bad == Status::Fatal {
                    return Err(bad);
                }
                worst = worst.min(bad);
            } else {
                seen.push(if kind == b'X' { b'x' } else { kind });
            }
            self.dialect = match kind {
                b'K' | b'L' | b'V' => Dialect::Gnu,
                _ => Dialect::Pax,
            };
            let r = match kind {
                b'A' => self.header_solaris_acl(c, entry, &h),
                b'g' => self.header_pax(c, entry, &h, true),
                b'K' => self.read_body(c, &h).map(|l| entry.set_link(until_nul(&l))),
                b'L' => self
                    .read_body(c, &h)
                    .map(|l| entry.pathname = Some(until_nul(&l).to_vec())),
                b'V' => self.header_volume(&h),
                _ => self.header_pax(c, entry, &h, false),
            };
            worst = worst.min(status(r));
            if worst == Status::Fatal {
                return Err(worst);
            }
        }
    }

    /// `None` at the end, which may only be before the first header of an entry.
    fn next_record(&mut self, c: &mut Context, within: bool) -> Step<Option<Header>> {
        self.flush(c)?;
        let Some(h) = c
            .input
            .ahead(RECORD)
            .and_then(|h| h.first_chunk::<RECORD>())
        else {
            if !c.input.at_end() {
                return c.fail(
                    Status::Fatal,
                    "Truncated tar archive detected while reading next header",
                );
            }
            if within {
                return c.fail(
                    Status::Fatal,
                    "Damaged tar archive (end-of-archive within a sequence of headers)",
                );
            }
            return Ok(None);
        };
        let h = *h;
        self.header_unconsumed += RECORD as u64;
        if is_null(&h) {
            // There should be a second one, but not every program writes it.
            let _ = self.flush(c);
            if c.input.ahead(RECORD).is_some_and(|h| is_null(&h[..RECORD])) {
                let _ = c.consume(RECORD as u64);
            }
            c.message = None;
            return Ok(None);
        }
        if !checksum_is_good(&h) {
            self.flush(c)?;
            let bad = if within { Status::Fatal } else { Status::Retry };
            return c.fail(bad, "Damaged tar archive (bad header checksum)");
        }
        Ok(Some(h))
    }

    /// The header that is no extension.
    fn main_header(&mut self, c: &mut Context, entry: &mut Entry, h: &Header) -> Step {
        if &h[MAGIC_VERSION] == GNU {
            self.dialect = Dialect::Gnu;
            return self.header_gnu(c, entry, h);
        }
        let ustar = h[MAGIC].starts_with(b"ustar");
        if !ustar {
            self.dialect = Dialect::Old;
        } else if self.dialect != Dialect::Pax {
            self.dialect = Dialect::Ustar;
        }
        if entry.pathname.as_ref().is_none_or(Vec::is_empty) {
            let mut name = Vec::new();
            if ustar && h[PREFIX.start] != 0 {
                name.extend_from_slice(until_nul(&h[PREFIX]));
                if !name.ends_with(b"/") {
                    name.push(b'/');
                }
            }
            name.extend_from_slice(until_nul(&h[NAME]));
            entry.pathname = Some(name);
        }
        let r = self.header_common(c, entry, h);
        if r == Err(Status::Fatal) {
            return r;
        }
        if ustar {
            Self::header_rdev(entry, h);
        }
        self.padding = padding(self.remaining);
        r
    }

    fn header_rdev(entry: &mut Entry, h: &Header) {
        if !matches!(h[TYPE], b'3' | b'4') {
            entry.rdev = Some((0, 0));
        } else if entry.rdev.is_none() {
            let number = |f: Field| header_number(&h[f]) as u32;
            entry.rdev = Some((number(RDEVMAJOR), number(RDEVMINOR)));
        }
    }

    fn header_gnu(&mut self, c: &mut Context, entry: &mut Entry, h: &Header) -> Step {
        if entry.pathname.as_ref().is_none_or(Vec::is_empty) {
            entry.pathname = Some(until_nul(&h[NAME]).to_vec());
        }
        Self::header_rdev(entry, h);
        if h[GNU_REALSIZE.start] != 0 {
            self.sizes.gnu_realsize = Some(header_number(&h[GNU_REALSIZE]));
        }
        if h[GNU_SPARSE.start] != 0 {
            self.read_gnu_blocks(c, &h[GNU_SPARSE])?;
            let mut extended = h[GNU_IS_EXTENDED] != 0;
            while extended {
                self.flush(c)?;
                let Some(e) = c.input.ahead(RECORD).map(|e| e[..RECORD].to_vec()) else {
                    return c.fail(
                        Status::Fatal,
                        "Truncated tar archive detected while reading sparse file data",
                    );
                };
                self.header_unconsumed = RECORD as u64;
                self.read_gnu_blocks(c, &e[..504])?;
                extended = e[504] != 0;
            }
        }
        let r = self.header_common(c, entry, h);
        if r != Err(Status::Fatal) {
            self.padding = padding(self.remaining);
        }
        r
    }

    /// `gnu_sparse_old_parse()`: offset and length, 12 bytes each.
    fn read_gnu_blocks(&mut self, c: &mut Context, blocks: &[u8]) -> Step {
        let (blocks, _) = blocks.as_chunks::<24>();
        for b in blocks.iter().take_while(|b| b[0] != 0) {
            let (offset, length) = b.split_at(12);
            self.add_block_or_fail(c, header_number(offset), header_number(length))?;
        }
        Ok(())
    }

    /// What all dialects have in common, reconciled with what the extensions said before.
    fn header_common(&mut self, c: &mut Context, entry: &mut Entry, h: &Header) -> Step {
        let mode = header_number(&h[MODE]) as u32;
        entry.set_filetype(mode);
        if !entry.mode_is_set {
            entry.set_perm(mode);
        }
        entry
            .uid
            .get_or_insert_with(|| header_number(&h[UID]).max(0));
        entry
            .gid
            .get_or_insert_with(|| header_number(&h[GID]).max(0));
        entry
            .mtime
            .get_or_insert_with(|| (header_number(&h[MTIME]), 0));

        let size = header_number(&h[SIZE]);
        let s = &self.sizes;
        self.disk_size = s
            .gnu_realsize
            .or(s.gnu_size.filter(|_| self.sparse_major == 0))
            .or(s.schily_realsize)
            .or(s.pax)
            .unwrap_or(size);
        if self.disk_size < 0 {
            return c.fail(Status::Fatal, "Tar entry has negative file size");
        }
        if self.disk_size > ENTRY_MAX {
            return c.fail(Status::Fatal, "Tar entry size overflow");
        }
        entry.set_size(self.disk_size);
        self.remaining = s
            .gnu_size
            .filter(|_| self.sparse_major == 1)
            .or(s.pax)
            .unwrap_or(size);
        if !(0..=ENTRY_MAX).contains(&self.remaining) {
            let negative = self.remaining < 0;
            self.remaining = 0;
            return c.fail(
                Status::Fatal,
                if negative {
                    "Tar entry has negative size"
                } else {
                    "Tar entry size overflow"
                },
            );
        }

        self.kind = h[TYPE];
        let filetype = match self.kind {
            b'1' => {
                self.header_hardlink(c, entry, h);
                return Ok(());
            }
            b'2' => {
                entry.link = Some(LinkKind::Symbolic);
                if entry.symlink().is_none_or(<[u8]>::is_empty) {
                    entry.set_symlink(until_nul(&h[LINKNAME]));
                }
                libc::S_IFLNK
            }
            b'3' => libc::S_IFCHR,
            b'4' => libc::S_IFBLK,
            b'5' => libc::S_IFDIR,
            b'6' => libc::S_IFIFO,
            // Of an incremental archive, with a list of files as contents.
            b'D' => {
                entry.set_filetype(libc::S_IFDIR);
                return Ok(());
            }
            // The rest of a file from another volume.
            b'M' => return Ok(()),
            _ => {
                entry.set_filetype(libc::S_IFREG);
                return Ok(());
            }
        };
        entry.set_filetype(filetype);
        entry.set_size(0);
        self.remaining = 0;
        Ok(())
    }

    fn header_hardlink(&mut self, c: &mut Context, entry: &mut Entry, h: &Header) {
        entry.link = Some(LinkKind::Hard);
        if entry.hardlink().is_none_or(<[u8]>::is_empty) {
            entry.set_hardlink(until_nul(&h[LINKNAME]));
        }
        if entry.size() == 0 {
            return;
        }
        entry.set_filetype(libc::S_IFREG);
        // Only pax has contents here, others may have a size nevertheless.
        let ignore = match self.dialect {
            Dialect::Pax => false,
            Dialect::Old | Dialect::Gnu => true,
            // What is looked at is this header again, not the next.
            Dialect::Ustar => Self::bid(&mut c.input) > 50,
        };
        if ignore {
            entry.set_size(0);
            self.remaining = 0;
        }
    }

    fn header_volume(&mut self, h: &Header) -> Step {
        let size = header_number(&h[SIZE]);
        if !(0..=PATHNAME_MAX as i64).contains(&size) {
            return Err(Status::Fatal);
        }
        self.header_unconsumed += (size + padding(size)) as u64;
        Ok(())
    }

    /// `read_bytes_to_string()`
    fn read_bytes(&mut self, c: &mut Context, n: usize) -> Step<Vec<u8>> {
        self.flush(c)?;
        let Some(s) = c.input.ahead(n).map(|s| s[..n].to_vec()) else {
            return c.fail(
                Status::Fatal,
                "Truncated archive detected while reading metadata",
            );
        };
        self.header_unconsumed += n as u64;
        Ok(s)
    }

    /// `read_body_to_string()`: the contents of an extension.
    fn read_body(&mut self, c: &mut Context, h: &Header) -> Step<Vec<u8>> {
        let size = header_number(&h[SIZE]);
        if !(0..=ENTRY_MAX).contains(&size) {
            return c.fail(
                Status::Fatal,
                format!("Special header has invalid size: {size}"),
            );
        }
        if size > PATHNAME_MAX as i64 {
            c.consume((size + padding(size)) as u64)?;
            return c.fail(
                Status::Warn,
                format!("Special header too large: {size} > 1MiB"),
            );
        }
        let s = self.read_bytes(c, size as usize);
        self.header_unconsumed += padding(size) as u64;
        s
    }

    fn header_solaris_acl(&mut self, c: &mut Context, entry: &mut Entry, h: &Header) -> Step {
        let malformed = |c: &mut Context, what: &str| {
            c.fail(
                Status::Warn,
                format!("Malformed Solaris ACL attribute ({what})"),
            )
        };
        let body = self.read_body(c, h)?;
        let n = until_nul(&body).len();
        // An octal number, whose upper digits are the type.
        let mut type_: u64 = 0;
        for digit in &body[..n] {
            if !(b'0'..=b'7').contains(digit) {
                return malformed(c, "invalid digit");
            }
            type_ = type_ << 3 | u64::from(digit - b'0');
            if type_ > 0o77_777_777 {
                return malformed(c, "count too large");
            }
        }
        let kind = type_ & !0o777_777;
        if !matches!(kind, 0o1_000_000 | 0o3_000_000) {
            return malformed(c, &format!("unsupported type {type_}"));
        }
        let Some(text) = body.get(n + 1..).filter(|t| !t.is_empty()) else {
            return malformed(c, "body overflow");
        };
        let text = until_nul(text);
        let parsed = if kind == 0o1_000_000 {
            let mode = &mut entry.mode;
            entry.acl.parse(mode, text, AclType::Access, &c.charset)
        } else {
            entry.acl.parse_nfs4(text, &c.charset)
        };
        entry.mode_is_set = true;
        match parsed {
            Parsed::All => Ok(()),
            Parsed::Some => malformed(c, "unparsable"),
            Parsed::Refused => {
                let _: Step = malformed(c, "unparsable");
                Err(Status::Failed)
            }
        }
    }

    /// `header_pax_records()`
    fn header_pax(&mut self, c: &mut Context, entry: &mut Entry, h: &Header, global: bool) -> Step {
        let mut left = header_number(&h[SIZE]);
        if left > ENTRY_MAX {
            return Err(Status::Fatal);
        }
        if left < 0 {
            return c.fail(
                Status::Fatal,
                format!("pax extension header has invalid size: {left}"),
            );
        }
        if left == 0 {
            return c.fail(
                Status::Fatal,
                if global {
                    "Invalid empty pax global extended header"
                } else {
                    "Invalid empty pax extended header"
                },
            );
        }
        let padded = left + padding(left);
        if left > PAX_MAX {
            c.consume(padded as u64)?;
            return c.fail(
                Status::Warn,
                format!("Ignoring oversized pax extensions: {left} > {PAX_MAX}"),
            );
        }
        self.flush(c)?;
        let pad = padding(left);
        let mut worst = Status::Good;
        while left > 0 {
            let r = self.pax_record(c, entry, &mut left, global);
            match r {
                Ok(()) => {}
                // This record only
                Err((s, false)) if s >= Status::Warn => worst = worst.min(s),
                Err((s, _)) => {
                    if left >= 0 {
                        self.header_unconsumed += (left + pad) as u64;
                    }
                    return Err(s);
                }
            }
        }
        self.header_unconsumed += pad as u64;
        worst = worst.min(self.use_pending(c, entry));
        self.padding = padding(self.remaining);
        if worst == Status::Good {
            Ok(())
        } else {
            Err(worst)
        }
    }

    /// One record. `left` goes down by what was read, and is -1 if nothing can be read any more. An error comes with whether it ends
    /// the header.
    fn pax_record(
        &mut self,
        c: &mut Context,
        entry: &mut Entry,
        left: &mut i64,
        global: bool,
    ) -> Result<(), (Status, bool)> {
        let truncated = |c: &mut Context, left: &mut i64, what: &str| {
            *left = -1;
            c.message = Some(format!("Truncated tar archive detected while {what}"));
            Err((Status::Fatal, true))
        };
        let Some(s) = c.input.ahead(PAX_HEAD.min(*left) as usize) else {
            return truncated(c, left, "reading pax attribute name");
        };
        let s = &s[..s.len().min(*left as usize)];
        let (length, name) = match pax_record_head(s, *left) {
            Ok(r) => r,
            Err(message) => {
                c.message = Some(message);
                return Err((Status::Warn, true));
            }
        };
        // In C it is a string.
        let key = until_nul(&s[name.clone()]).to_vec();
        let head = name.end + 1;
        *left -= head as i64;
        self.header_unconsumed += head as u64;
        let end = |left: &mut i64| {
            *left = -1;
            (Status::Fatal, true)
        };
        self.flush(c).map_err(|_e| end(left))?;
        let malformed = |c: &mut Context| {
            c.message = Some("Malformed pax attributes".into());
            Err((Status::Warn, true))
        };
        // Without the line break
        let Some(n) = (length - head).checked_sub(1) else {
            return malformed(c);
        };
        let r = if !global {
            self.pax_attribute(c, entry, &key, n)
        } else if is_unsupported_global(&key) {
            let name = String::from_utf8_lossy(&key);
            c.message = Some(format!(
                "Unsupported pax global extended header attribute '{name}'"
            ));
            return Err((Status::Fatal, true));
        } else {
            let _ = c.consume(n as u64);
            Ok(())
        };
        *left -= n as i64;
        let s = status(r);
        if s < Status::Warn {
            return Err((s, true));
        }
        self.flush(c).map_err(|_e| end(left))?;
        match c.input.ahead(1).and_then(<[u8]>::first) {
            None => return truncated(c, left, "completing pax attribute"),
            Some(b'\n') => {}
            Some(_) => return malformed(c),
        }
        *left -= 1;
        self.header_unconsumed += 1;
        self.flush(c).map_err(|_e| end(left))?;
        if s == Status::Good {
            Ok(())
        } else {
            Err((s, false))
        }
    }

    /// Names can only be converted when it is known from what.
    fn use_pending(&mut self, c: &mut Context, entry: &mut Entry) -> Status {
        let mut worst = Status::Good;
        let p = &self.pending;
        let mut name = |c: &mut Context, s: &[u8], what: &str| {
            if s.is_empty() {
                return None;
            }
            if p.binary {
                return Some(until_nul(s).to_vec());
            }
            c.charset.decode(s).or_else(|| {
                c.message = Some(format!(
                    "{what} can't be converted from UTF-8 to current locale"
                ));
                worst = Status::Warn;
                Some(until_nul(s).to_vec())
            })
        };
        let path = if p.pathname_override.is_empty() {
            &p.pathname
        } else {
            &p.pathname_override
        };
        if let Some(path) = name(c, path, "Pathname") {
            entry.pathname = Some(path);
        }
        name(c, &p.uname, "Uname");
        name(c, &p.gname, "Gname");
        if let Some(path) = name(c, &p.linkpath, "Linkpath") {
            entry.set_link(&path);
        }
        worst
    }

    /// `pax_attribute_read_number()`
    fn pax_number(&mut self, c: &mut Context, n: usize) -> Step<i64> {
        if n > 64 {
            let _ = c.consume(n as u64);
            return Err(Status::Fatal);
        }
        let s = self.read_bytes(c, n)?;
        self.flush(c)?;
        let n = number(&s, 10);
        if n < 0 || n == i64::MAX {
            return Err(Status::Warn);
        }
        Ok(n)
    }

    fn pax_time(&mut self, c: &mut Context, n: usize, what: &str) -> Step<(i64, u32)> {
        let time = if n > 128 {
            let _ = c.consume(n as u64);
            Err(Status::Fatal)
        } else {
            self.read_bytes(c, n)
                .and_then(|s| pax_time(&s).ok_or(Status::Warn))
        };
        time.or_else(|e| c.fail(e, format!("Ignoring malformed pax {what}")))
    }

    /// A name that is needed at the end of the header, `None` if it is too long.
    fn pax_name(&mut self, c: &mut Context, n: usize, max: usize) -> Step<Vec<u8>> {
        if n > max {
            self.header_unconsumed += n as u64;
            return Err(Status::Warn);
        }
        self.read_bytes(c, n)
    }

    /// Hands the value to `f`, whose result decides, and uses it up.
    fn with_value(
        c: &mut Context,
        n: usize,
        what: &str,
        f: impl FnOnce(&[u8], &crate::charset::Charset) -> Result<(), (Status, Option<String>)>,
    ) -> Step {
        let Some(value) = c.input.ahead(n) else {
            return c.fail(Status::Fatal, format!("Truncated {what}"));
        };
        let r = f(&value[..n], &c.charset);
        let _ = c.consume(n as u64);
        r.map_err(|(s, message)| {
            c.message = message.or(c.message.take());
            s
        })
    }

    fn too_large(c: &mut Context, n: usize, status: Status, what: &str, max: usize) -> Step {
        let _ = c.consume(n as u64);
        c.fail(status, format!("{what}: {n} > {max}"))
    }

    /// `pax_attribute()`: a value of `n` bytes, which is next in the input, and is used up in any case.
    fn pax_attribute(&mut self, c: &mut Context, entry: &mut Entry, key: &[u8], n: usize) -> Step {
        match key {
            b"path" => self.pending.pathname = self.pax_name(c, n, PATHNAME_MAX)?,
            b"linkpath" => self.pending.linkpath = self.pax_name(c, n, PATHNAME_MAX)?,
            b"uname" => self.pending.uname = self.pax_name(c, n, GUNAME_MAX)?,
            b"gname" => self.pending.gname = self.pax_name(c, n, GUNAME_MAX)?,
            b"mtime" => entry.mtime = Some(self.pax_time(c, n, "mtime")?),
            b"atime" => drop(self.pax_time(c, n, "atime")?),
            b"ctime" => drop(self.pax_time(c, n, "ctime")?),
            b"LIBARCHIVE.creationtime" => drop(self.pax_time(c, n, "creationtime")?),
            b"uid" => entry.uid = Some(self.pax_number(c, n)?),
            b"gid" => entry.gid = Some(self.pax_number(c, n)?),
            b"size" => match self.pax_number(c, n) {
                Ok(size) => self.sizes.pax = Some(size),
                Err(Status::Warn) => {
                    self.remaining = 0;
                    return c.fail(Status::Fatal, "Tar size attribute overflow");
                }
                Err(e) => return Err(e),
            },
            b"SCHILY.devmajor" => {
                let major = self.pax_number(c, n)? as u32;
                entry.rdev = Some((major, entry.rdev.unwrap_or_default().1));
            }
            b"SCHILY.devminor" => {
                let minor = self.pax_number(c, n)? as u32;
                entry.rdev = Some((entry.rdev.unwrap_or_default().0, minor));
            }
            b"SCHILY.realsize" => self.sizes.schily_realsize = Some(self.pax_number(c, n)?),
            b"SCHILY.dev" | b"SCHILY.ino" | b"SCHILY.nlink" => {
                self.pax_number(c, n)?;
            }
            b"SCHILY.fflags" => {
                if n >= FFLAGS_MAX {
                    let _ = c.consume(n as u64);
                    return Err(Status::Warn);
                }
                let what = "archive detected while reading SCHILY.fflags";
                return Self::with_value(c, n, what, |v, _| {
                    entry.fflags = fflags_from_text(v);
                    Ok(())
                });
            }
            b"SCHILY.acl.access" => return Self::pax_acl(c, entry, n, "access"),
            b"SCHILY.acl.default" => return Self::pax_acl(c, entry, n, "default"),
            b"SCHILY.acl.ace" => return Self::pax_acl(c, entry, n, "ace"),
            b"hdrcharset" => return self.pax_charset(c, n),
            b"LIBARCHIVE.symlinktype" => return Self::pax_symlinktype(c, n),
            b"RHT.security.selinux" => {
                if n > XATTR_MAX {
                    let what = "Ignoring unreasonably large security.selinux attribute";
                    return Self::too_large(c, n, Status::Warn, what, XATTR_MAX);
                }
                let what = "archive detected while reading selinux data";
                return self.pax_xattr(c, entry, n, what, |v| {
                    Some((b"security.selinux".to_vec(), v.to_vec()))
                });
            }
            b"SUN.holesdata" => return self.pax_holes(c, n),
            b"GNU.sparse" => {
                self.pending.is_sparse = true;
                let _ = c.consume(n as u64);
            }
            _ => return self.pax_other(c, entry, key, n),
        }
        Ok(())
    }

    /// Keys that begin with something, and those that nobody knows.
    fn pax_other(&mut self, c: &mut Context, entry: &mut Entry, key: &[u8], n: usize) -> Step {
        let after = |prefix: &str| {
            let rest = key.strip_prefix(prefix.as_bytes());
            rest.filter(|r| !r.is_empty())
        };
        if let Some(key) = after("GNU.sparse.") {
            self.pending.is_sparse = true;
            return self.pax_gnu_sparse(c, key, n);
        }
        if let Some(name) = after("LIBARCHIVE.xattr.") {
            if n > XATTR_MAX {
                let _ = c.consume(n as u64);
                return Err(Status::Warn);
            }
            let what = "archive detected while reading xattr information";
            return self.pax_xattr(c, entry, n, what, |v| {
                Some((url_decode(name), base64_decode(v)))
            });
        }
        if let Some(name) = after("SCHILY.xattr.") {
            if n >= XATTR_MAX {
                let what = "Unreasonably large xattr";
                return Self::too_large(c, n, Status::Warn, what, XATTR_MAX);
            }
            let what = "archive detected while reading SCHILY.xattr";
            return self.pax_xattr(c, entry, n, what, |v| {
                (name.len() <= 128).then(|| (name.to_vec(), v.to_vec()))
            });
        }
        let _ = c.consume(n as u64);
        Ok(())
    }

    fn pax_xattr(
        &mut self,
        c: &mut Context,
        entry: &mut Entry,
        n: usize,
        what: &str,
        f: impl FnOnce(&[u8]) -> Option<(Vec<u8>, Vec<u8>)>,
    ) -> Step {
        let total = &mut self.pending.xattrs_size;
        Self::with_value(c, n, what, |v, _| {
            let (name, value) = f(v).ok_or((Status::Warn, None))?;
            let name = until_nul(&name).to_vec();
            *total += name.len() + value.len() + limits::ITEM;
            if *total > limits::XATTRS {
                let message = "Extended attributes too large".into();
                return Err((Status::Fatal, Some(message)));
            }
            entry.xattrs.push((name, value));
            Ok(())
        })
    }

    fn pax_acl(c: &mut Context, entry: &mut Entry, n: usize, kind: &str) -> Step {
        if n > ACL_MAX {
            return Self::too_large(c, n, Status::Warn, "Unreasonably large ACL", ACL_MAX);
        }
        let what = "tar archive detected while reading ACL data";
        Self::with_value(c, n, what, |v, charset| {
            let mode = &mut entry.mode;
            let parsed = match kind {
                "access" => entry.acl.parse(mode, v, AclType::Access, charset),
                "default" => entry.acl.parse(mode, v, AclType::Default, charset),
                _ => entry.acl.parse_nfs4(v, charset),
            };
            entry.mode_is_set = true;
            let bad = |s| Err((s, Some(format!("Parse error: SCHILY.acl.{kind}"))));
            match parsed {
                Parsed::All => Ok(()),
                Parsed::Some => bad(Status::Warn),
                Parsed::Refused => bad(Status::Failed),
            }
        })
    }

    fn pax_charset(&mut self, c: &mut Context, n: usize) -> Step {
        if n >= 64 {
            let _ = c.consume(n as u64);
            return c.fail(
                Status::Warn,
                format!("hdrcharset attribute is unreasonably large ({n} bytes)"),
            );
        }
        let what = "tar archive detected while reading hdrcharset attribute";
        Self::with_value(c, n, what, |v, _| {
            self.pending.binary = match v {
                b"BINARY" => true,
                b"ISO-IR 10646 2000 UTF-8" => false,
                _ => return Err((Status::Warn, None)),
            };
            Ok(())
        })
    }

    fn pax_symlinktype(c: &mut Context, n: usize) -> Step {
        if n >= 16 {
            let _ = c.consume(n as u64);
            return c.fail(
                Status::Warn,
                format!(
                    "symlink type is very long(longest recognized value is 4 bytes, this is {n})"
                ),
            );
        }
        let what = "tar archive detected while reading `symlinktype` attribute";
        Self::with_value(c, n, what, |v, _| match v {
            b"file" | b"dir" => Ok(()),
            _ => Err((Status::Warn, Some("Unrecognized symlink type".into()))),
        })
    }

    /// `pax_attribute_SUN_holesdata()`: offsets where a hole or data starts, in turns. The archive has the holes as well.
    fn pax_holes(&mut self, c: &mut Context, n: usize) -> Step {
        if n >= SPARSE_MAP_MAX {
            let what = "Unreasonably large sparse map";
            return Self::too_large(c, n, Status::Failed, what, SPARSE_MAP_MAX);
        }
        let what = "archive detected while reading SUN.holesdata";
        Self::with_value(c, n, what, |v, _| {
            let bad = |s| Err((s, Some("Parse error: SUN.holesdata".into())));
            let Some(v) = v.strip_prefix(b" ") else {
                return bad(Status::Warn);
            };
            let mut end = 0;
            let mut hole = true;
            for word in v.split(|c| *c == b' ') {
                if !word.iter().all(u8::is_ascii_digit) {
                    return bad(Status::Warn);
                }
                let start = end;
                end = number(word, 10);
                if start < end && self.add_block(start, end - start, hole).is_err() {
                    return bad(Status::Fatal);
                }
                hole = !hole;
            }
            Ok(())
        })
    }

    /// The three ways in which GNU tar describes sparse files in pax headers.
    fn pax_gnu_sparse(&mut self, c: &mut Context, key: &[u8], n: usize) -> Step {
        match key {
            b"numblocks" => {
                (self.sparse_offset, self.sparse_numbytes) = (-1, -1);
                (self.sparse_major, self.sparse_minor) = (0, 0);
                let _ = c.consume(n as u64);
            }
            b"offset" | b"numbytes" => {
                let v = self.pax_number(c, n)?;
                let other = if key == b"offset" {
                    self.sparse_offset = v;
                    self.sparse_numbytes
                } else {
                    self.sparse_numbytes = v;
                    self.sparse_offset
                };
                if other != -1 {
                    self.add_block_or_fail(c, self.sparse_offset, self.sparse_numbytes)?;
                    (self.sparse_offset, self.sparse_numbytes) = (-1, -1);
                }
            }
            b"size" => self.sizes.gnu_size = Some(self.pax_number(c, n)?),
            b"realsize" => self.sizes.gnu_realsize = Some(self.pax_number(c, n)?),
            b"major" => {
                let v = self.pax_number(c, n)?;
                if v <= 10 {
                    self.sparse_major = v;
                }
            }
            b"minor" => {
                let v = self.pax_number(c, n)?;
                if v <= 10 {
                    self.sparse_minor = v;
                }
            }
            b"name" => self.pending.pathname_override = self.pax_name(c, n, PATHNAME_MAX)?,
            b"map" => return self.pax_gnu_map(c, n),
            _ => {
                let _ = c.consume(n as u64);
            }
        }
        Ok(())
    }

    fn pax_gnu_map(&mut self, c: &mut Context, n: usize) -> Step {
        (self.sparse_major, self.sparse_minor) = (0, 1);
        if n > SPARSE_MAP_MAX {
            let what = "Unreasonably large sparse map";
            return Self::too_large(c, n, Status::Failed, what, SPARSE_MAP_MAX);
        }
        let what = "archive detected while reading GNU sparse data";
        Self::with_value(c, n, what, |v, _| {
            let mut offset = None;
            for word in v.split(|c| *c == b',') {
                if !word.iter().all(u8::is_ascii_digit) {
                    return Err((Status::Warn, None));
                }
                let n = number(word, 10);
                match offset.take() {
                    None => offset = Some(n),
                    Some(offset) => self
                        .add_block(offset, n, false)
                        .map_err(|e| (Status::Warn, e.map(Into::into)))?,
                }
            }
            Ok(())
        })
    }

    /// `gnu_sparse_10_atol()`: a number in a line of its own. `left` goes down by what was read.
    fn read_map_number(c: &mut Context, left: &mut i64) -> Step<i64> {
        loop {
            let max = (*left).min(100) as usize;
            let mut line = Vec::new();
            while !line.ends_with(b"\n") {
                let Some(s) = c.input.ahead(1) else {
                    return Err(Status::Fatal);
                };
                let n = s
                    .iter()
                    .position(|c| *c == b'\n')
                    .map_or(s.len(), |n| n + 1);
                if line.len() + n > max {
                    return c.fail(Status::Fatal, "Line too long");
                }
                line.extend_from_slice(&s[..n]);
                c.consume(n as u64)?;
            }
            *left -= line.len() as i64;
            if line[0] == b'#' {
                continue;
            }
            let digits = &line[..line.len() - 1];
            if !digits.iter().all(u8::is_ascii_digit) {
                return Err(Status::Fatal);
            }
            return Ok(number(digits, 10));
        }
    }

    /// `gnu_sparse_10_read()` and what belongs to it: the third way has the list in front of the contents.
    fn read_sparse_map(&mut self, c: &mut Context) -> Step {
        if !self.pending.is_sparse {
            return Ok(());
        }
        if !matches!(self.kind, b'S' | b'0') {
            return c.fail(Status::Warn, "Non-regular file cannot be sparse");
        }
        match (self.sparse_major, self.sparse_minor) {
            (0, 0 | 1) => return Ok(()),
            (1, 0) => {}
            _ => return c.fail(Status::Warn, "Unrecognized GNU sparse file format"),
        }
        self.blocks.clear();
        self.flush(c)?;
        let mut left = self.remaining;
        for _ in 0..Self::read_map_number(c, &mut left)? {
            let offset = Self::read_map_number(c, &mut left)?;
            let length = Self::read_map_number(c, &mut left)?;
            self.add_block_or_fail(c, offset, length)?;
        }
        let pad = padding(self.remaining - left);
        if pad > left {
            return Err(Status::Fatal);
        }
        c.consume(pad as u64)?;
        self.remaining = left - pad;
        Ok(())
    }
}

impl Format for Tar {
    fn read_header(&mut self, c: &mut Context, entry: &mut Entry) -> Step<bool> {
        self.blocks.clear();
        self.sizes = Sizes::default();
        let r = self.read_headers(c, entry);
        let _ = self.flush(c);

        if self.blocks.is_empty() {
            let size = self.remaining;
            self.add_block_or_fail(c, 0, size)?;
        } else if !self.blocks_make_sense(entry.size()) {
            return c.fail(Status::Fatal, "Malformed sparse map data");
        }
        // Old programs, and some bad new ones, only have the slash.
        let is_dir = entry.pathname.as_ref().is_some_and(|p| p.ends_with(b"/"));
        if r == Ok(true) && entry.filetype() == libc::S_IFREG && is_dir {
            entry.set_filetype(libc::S_IFDIR);
            self.remaining = 0;
            self.padding = 0;
        }
        r
    }

    fn read_data(&mut self, c: &mut Context) -> Step<Data> {
        loop {
            while self.blocks.front().is_some_and(|b| b.remaining == 0) {
                self.blocks.pop_front();
            }
            let _ = c.consume(std::mem::take(&mut self.unconsumed));
            let Some(block) = self.blocks.front_mut().filter(|_| self.remaining != 0) else {
                // Only more than nothing if the list of parts leaves something out. C then skips it again before the next header, and so
                // finds none.
                c.consume((self.remaining + self.padding) as u64)?;
                self.padding = 0;
                return Ok(Data::End(self.disk_size));
            };
            let Some(n) = c.input.ahead(1).map(<[u8]>::len) else {
                return c.fail(
                    Status::Fatal,
                    "Truncated tar archive detected while reading data",
                );
            };
            let n = (n as i64).min(self.remaining).min(block.remaining);
            let offset = block.offset;
            block.remaining -= n;
            block.offset += n;
            self.remaining -= n;
            self.unconsumed = n as u64;
            if !block.hole {
                return Ok(Data::Piece(offset, n as usize));
            }
        }
    }

    fn skip(&mut self, c: &mut Context) -> Step {
        let n = (self.remaining + self.padding) as u64 + self.unconsumed;
        c.consume(n)?;
        self.remaining = 0;
        self.padding = 0;
        self.unconsumed = 0;
        self.blocks.clear();
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/read_tar.rs"]
mod tests;
