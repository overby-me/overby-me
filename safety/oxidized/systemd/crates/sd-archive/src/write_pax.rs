//! `archive_write_set_format_pax.c` and `archive_write_set_format_ustar.c`: ustar, with a pax header in front where that is not enough.

use std::collections::VecDeque;

use crate::acl::AclType;
use crate::charset::Charset;
use crate::entry::{Entry, fflags_to_text};
use crate::output::Output;
use crate::write::unsupported;
use crate::{Error, Result};

const RECORD: u64 = 512;
/// What fits into the name of a ustar header.
const NAME_MAX: usize = 100;
const PREFIX_MAX: usize = 155;
/// The first ID that does not fit.
const ID_LIMIT: i64 = 1 << 18;
const SIZE_LIMIT: i64 = 1 << 33;
const MTIME_MAX: i64 = 0x1_FFFF_FFFF;

struct Part {
    hole: bool,
    left: u64,
}

/// The state is about the contents of one entry.
#[derive(Default)]
pub(crate) struct Pax {
    /// Only writes a pax header if there is no other way, as bsdtar does: not for fractions of a second.
    restricted: bool,
    /// Where data is, which comes before the contents of a sparse file.
    map: Vec<u8>,
    parts: VecDeque<Part>,
    padding: u64,
}

fn padding(size: u64) -> u64 {
    size.wrapping_neg() & (RECORD - 1)
}

/// `add_pax_attr_binary()`: a record starts with its own length, that of the length included.
fn add(header: &mut Vec<u8>, key: &str, value: &[u8]) {
    let length = 1 + key.len() + 1 + value.len() + 1;
    let digits = |n: usize| n.to_string().len();
    let mut total = length + digits(length);
    if digits(total) > digits(length) {
        total += 1;
    }
    header.extend_from_slice(format!("{total} {key}=").as_bytes());
    header.extend_from_slice(value);
    header.push(b'\n');
}

fn add_number(header: &mut Vec<u8>, key: &str, n: i64) {
    add(header, key, n.to_string().as_bytes());
}

fn add_time(header: &mut Vec<u8>, key: &str, (seconds, nanoseconds): (i64, u32)) {
    let mut s = seconds.to_string();
    if nanoseconds != 0 {
        s += &format!(".{nanoseconds:09}");
        s.truncate(s.trim_end_matches('0').len());
    }
    add(header, key, s.as_bytes());
}

fn url_encode(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name {
        match c {
            b'%' | b'=' | 0..=32 | 127.. => out += &format!("%{c:02X}"),
            _ => out.push(char::from(*c)),
        }
    }
    out
}

/// Without padding at the end.
fn base64_encode(data: &[u8]) -> Vec<u8> {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(data.len().div_ceil(3) * 4);
    for group in data.chunks(3) {
        let byte = |i: usize| group.get(i).map_or(0, |b| u32::from(*b));
        let v = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..=group.len() {
            out.push(DIGITS[(v >> (18 - 6 * i) & 0x3F) as usize]);
        }
    }
    out
}

/// Without slashes, and "/." or parts of it, at the end.
fn prune(name: &[u8]) -> &[u8] {
    let mut s = name;
    while s.ends_with(b"/") || s.ends_with(b"/.") {
        s = &s[..s.len() - 1];
    }
    s
}

/// `build_ustar_entry_name()`: the start of the directory, `insert`, and the start of the file name, in such a way that it can be divided
/// into the two fields of the header.
fn ustar_name(name: &[u8], insert: Option<&str>) -> Vec<u8> {
    if name.len() < NAME_MAX && insert.is_none() {
        return name.to_vec();
    }
    let mut end = name.len();
    let mut slash = false;
    loop {
        if name[..end].ends_with(b"/") {
            end -= 1;
        } else if name[..end].ends_with(b"/.") {
            end -= 2;
        } else {
            break;
        }
        slash = true;
    }
    if end == 0 {
        let mut out = insert.unwrap_or_default().as_bytes().to_vec();
        out.push(b'/');
        return out;
    }

    // One for the slash at the end, two for those around what is inserted.
    let mut room = NAME_MAX - 2 - usize::from(slash);
    room -= insert.map_or(0, |i| i.len() + 2);
    let file = name[..end]
        .iter()
        .rposition(|c| *c == b'/')
        .map_or(0, |i| i + 1);
    let end = end.min(file + room);
    room -= end - file;

    // A directory of at most `n` bytes that starts at `from`, with its slash.
    let directory = |from: usize, n: usize| {
        let mut to = file.min(from + n);
        while to > from && name[to] != b'/' {
            to -= 1;
        }
        if to < file && name[to] == b'/' {
            to += 1;
        }
        to
    };
    let prefix = directory(0, PREFIX_MAX - 1);
    let suffix = directory(prefix, room);

    let mut out = name[..suffix].to_vec();
    if let Some(insert) = insert {
        out.extend_from_slice(insert.as_bytes());
        out.push(b'/');
    }
    out.extend_from_slice(&name[file..end]);
    if slash {
        out.push(b'/');
    }
    out
}

/// `build_pax_attribute_name()`: programs that do not know pax extract the header under this name.
fn pax_header_name(name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return b"PaxHeader/blank".to_vec();
    }
    match prune(name) {
        b"" => b"/PaxHeader/rootdir".to_vec(),
        b"." => b"PaxHeader/currentdir".to_vec(),
        name => ustar_name(name, Some("PaxHeader")),
    }
}

/// `build_gnu_sparse_name()`
fn sparse_file_name(name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return b"GNUSparseFile/blank".to_vec();
    }
    match prune(name) {
        b"" => b"/GNUSparseFile.0/rootdir".to_vec(),
        name => ustar_name(name, Some("GNUSparseFile.0")),
    }
}

/// Where a name of more than 100 bytes can be divided into the two fields of a header.
fn split_name(name: &[u8]) -> Option<usize> {
    let find = |from: usize| {
        let i = name[from..].iter().position(|c| *c == b'/')?;
        Some(from + i)
    };
    let i = match find(name.len() - NAME_MAX - 1)? {
        0 => find(1)?,
        i => i,
    };
    (i + 1 < name.len() && i <= PREFIX_MAX).then_some(i)
}

/// What a ustar header has.
struct Ustar<'a> {
    name: &'a [u8],
    linkname: &'a [u8],
    mode: u32,
    uid: i64,
    gid: i64,
    size: i64,
    mtime: i64,
    kind: u8,
    rdev: (u32, u32),
}

/// `format_number()`: in octal with zeros in front, and if there is not enough room, first over the end of the field, and then binary.
fn put_number(field: &mut [u8], width: usize, n: i64) {
    let digits = format!("{n:0width$o}");
    if n >= 0 && digits.len() <= field.len() {
        field[..digits.len()].copy_from_slice(digits.as_bytes());
        return;
    }
    let bytes = i128::from(n).to_be_bytes();
    let start = bytes.len() - field.len();
    field.copy_from_slice(&bytes[start..]);
    field[0] |= 0x80;
}

impl Ustar<'_> {
    /// `__archive_write_format_header_ustar()`
    fn header(&self) -> [u8; RECORD as usize] {
        let mut h = [0; RECORD as usize];
        if self.name.len() <= NAME_MAX {
            h[..self.name.len()].copy_from_slice(self.name);
        } else if let Some(i) = split_name(self.name) {
            let name = &self.name[i + 1..];
            h[..name.len()].copy_from_slice(name);
            h[345..345 + i].copy_from_slice(&self.name[..i]);
        }
        for field in [100, 108, 116, 329, 337] {
            h[field..field + 8].copy_from_slice(b"000000 \0");
        }
        for field in [124, 136] {
            h[field..field + 12].copy_from_slice(b"00000000000 ");
        }
        put_number(&mut h[100..108], 6, (self.mode & 0o7777).into());
        put_number(&mut h[108..116], 6, self.uid);
        put_number(&mut h[116..124], 6, self.gid);
        put_number(&mut h[124..136], 11, self.size);
        put_number(&mut h[136..147], 11, self.mtime);
        h[156] = self.kind;
        let n = self.linkname.len().min(NAME_MAX);
        h[157..157 + n].copy_from_slice(&self.linkname[..n]);
        h[257..265].copy_from_slice(b"ustar\x0000");
        put_number(&mut h[329..337], 6, self.rdev.0.into());
        put_number(&mut h[337..345], 6, self.rdev.1.into());

        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        h
    }
}

/// An entry as it gets into its header, after what does not fit there went into the pax header.
struct Main {
    name: Vec<u8>,
    /// The one that the name of the pax header is made of. A sparse file has another one in its own header.
    name_before: Vec<u8>,
    linkname: Vec<u8>,
    pax: Vec<u8>,
    /// Bytes that come after the headers, without padding.
    size: i64,
}

impl Pax {
    pub fn new(restricted: bool) -> Self {
        Self {
            restricted,
            ..Self::default()
        }
    }

    pub fn write_header(&mut self, out: &mut Output, charset: &Charset, entry: &Entry) -> Result {
        let Some(path) = &entry.pathname else {
            return Err("Can't record entry in tar file without pathname".into());
        };
        let is_link = entry.hardlink().is_some();
        let filetype = entry.filetype();
        let mut path = path.clone();
        let kind = match filetype {
            _ if is_link => b'1',
            libc::S_IFREG => b'0',
            libc::S_IFLNK => b'2',
            libc::S_IFCHR => b'3',
            libc::S_IFBLK => b'4',
            libc::S_IFDIR => b'5',
            libc::S_IFIFO => b'6',
            _ => return unsupported(entry, "pax"),
        };
        if kind == b'5' && !path.is_empty() && !path.ends_with(b"/") {
            path.push(b'/');
        }
        let has_data = kind == b'0';

        let size = if has_data { entry.size() } else { 0 };
        self.map.clear();
        self.parts.clear();
        let main = self.main_header(charset, entry, &path, size)?;

        let mtime = entry.mtime.map_or(0, |t| t.0);
        let (uid, gid) = (entry.uid.unwrap_or(0), entry.gid.unwrap_or(0));
        let is_device = matches!(kind, b'3' | b'4');
        let ustar = Ustar {
            name: &main.name,
            linkname: &main.linkname,
            mode: entry.mode,
            uid,
            gid,
            size: main.size,
            mtime,
            kind,
            rdev: entry.rdev.filter(|_| is_device).unwrap_or_default(),
        };
        if !main.pax.is_empty() {
            let n = main.pax.len() as u64;
            let header = Ustar {
                name: &pax_header_name(&main.name_before),
                linkname: b"",
                mode: entry.mode & 0o777,
                uid: uid.min(ID_LIMIT - 1),
                gid: gid.min(ID_LIMIT - 1),
                size: n as i64,
                mtime: mtime.clamp(0, MTIME_MAX),
                kind: b'x',
                rdev: (0, 0),
            };
            out.write(&header.header())?;
            out.write(&main.pax)?;
            out.write_zeros(padding(n))?;
        }
        out.write(&ustar.header())?;
        if self.parts.is_empty() && size > 0 {
            self.add_part(false, size as u64);
        }
        self.padding = padding(self.data_left());
        Ok(())
    }

    fn add_part(&mut self, hole: bool, left: u64) {
        self.parts.push_back(Part { hole, left });
    }

    /// Without the holes.
    fn data_left(&self) -> u64 {
        self.parts.iter().filter(|p| !p.hole).map(|p| p.left).sum()
    }

    fn main_header(
        &mut self,
        charset: &Charset,
        entry: &Entry,
        path: &[u8],
        size: i64,
    ) -> Result<Main> {
        let is_link = entry.hardlink().is_some();
        let link = entry.hardlink().or_else(|| entry.symlink());
        // In the order of C, for the message.
        let names = [
            ("linkname", link.filter(|_| is_link)),
            ("pathname", Some(path)),
            ("linkname", link),
        ];
        let failed = names.into_iter().find_map(|(what, name)| {
            let name = name.filter(|n| charset.encode(n).is_none())?;
            let name = String::from_utf8_lossy(name);
            Some(Error(format!("Can't translate {what} '{name}' to UTF-8")))
        });
        let mut pax = Vec::new();
        let is_binary = failed.is_some();
        if let Some(e) = failed {
            // C writes such an entry as well. That is a warning, which nobody accepts, but forgotten if there is an ACL.
            if entry.acl.is_empty() {
                return Err(e);
            }
            add(&mut pax, "hdrcharset", b"BINARY");
        }
        let encode = |s: &[u8]| {
            let utf8 = charset.encode(s).filter(|_| !is_binary);
            utf8.unwrap_or_else(|| s.to_vec())
        };
        let path = encode(path);
        let link = link.map(encode);

        let mut need = false;
        let mut name = path.clone();
        if !path.is_ascii() || path.len() > NAME_MAX && split_name(&path).is_none() {
            add(&mut pax, "path", &path);
            name = ustar_name(&path, None);
            need = true;
        }
        let mut linkname = link.unwrap_or_default();
        if linkname.len() > NAME_MAX || !linkname.is_ascii() {
            add(&mut pax, "linkpath", &linkname);
            if linkname.len() > NAME_MAX {
                linkname = if is_link {
                    b"././@LongHardLink".to_vec()
                } else {
                    b"././@LongSymLink".to_vec()
                };
            }
            need = true;
        }
        need |= size >= SIZE_LIMIT;
        let is_device = matches!(entry.filetype(), libc::S_IFBLK | libc::S_IFCHR);
        let (major, minor) = entry.rdev.filter(|_| is_device).unwrap_or_default();
        for (key, id) in [
            ("gid", entry.gid.unwrap_or(0)),
            ("uid", entry.uid.unwrap_or(0)),
            ("SCHILY.devmajor", (major as i32).into()),
            ("SCHILY.devminor", (minor as i32).into()),
        ] {
            if id >= ID_LIMIT {
                add_number(&mut pax, key, id);
                need = true;
            }
        }

        let mut sparse = entry.clone();
        let mut sparse_count = if is_link || entry.filetype() != libc::S_IFREG {
            0
        } else {
            sparse.sparse_count()
        };
        if sparse_count > 0 {
            // Says how large the file is.
            if sparse.sparse.last().is_some_and(|(o, l)| o + l < size) {
                sparse.add_sparse(size, 0);
            }
            sparse_count = sparse.sparse_count();
        }

        let mtime = entry.mtime.unwrap_or_default();
        let fflags = fflags_to_text(entry.fflags);
        let odd_mtime = !(0..MTIME_MAX).contains(&mtime.0);
        need |= odd_mtime
            || !fflags.is_empty()
            || !entry.xattrs.is_empty()
            || sparse_count > 0
            || !entry.acl.is_empty();

        if !self.restricted
            && let Some(ctime) = entry.ctime.filter(|t| *t != (0, 0))
        {
            add_time(&mut pax, "ctime", ctime);
        }
        let name_before = name.clone();
        let mut stored = size;
        if !self.restricted || need {
            if odd_mtime || mtime.1 != 0 {
                add_time(&mut pax, "mtime", mtime);
            }
            if !fflags.is_empty() {
                add(&mut pax, "SCHILY.fflags", fflags.as_bytes());
            }
            for (key, type_) in [
                ("SCHILY.acl.access", AclType::Access),
                ("SCHILY.acl.default", AclType::Default),
            ] {
                if entry.acl.has(type_) {
                    let text = entry.acl.to_text(entry.mode, type_);
                    add(&mut pax, key, text.as_bytes());
                }
            }
            if sparse_count > 0 {
                stored = self.add_sparse(&mut pax, &path, size, &sparse.sparse);
                name = sparse_file_name(&name);
            }
            for (name, value) in entry.xattrs() {
                let name = url_encode(name);
                let key = format!("LIBARCHIVE.xattr.{name}");
                add(&mut pax, &key, &base64_encode(value));
                add(&mut pax, &format!("SCHILY.xattr.{name}"), value);
            }
        }
        if stored >= SIZE_LIMIT {
            add_number(&mut pax, "size", stored);
        }
        Ok(Main {
            name,
            name_before,
            linkname,
            pax,
            size: stored,
        })
    }

    /// Returns how much is stored of the file, with the map.
    fn add_sparse(
        &mut self,
        pax: &mut Vec<u8>,
        path: &[u8],
        size: i64,
        data: &[(i64, i64)],
    ) -> i64 {
        add_number(pax, "GNU.sparse.major", 1);
        add_number(pax, "GNU.sparse.minor", 0);
        add(pax, "GNU.sparse.name", path);
        add_number(pax, "GNU.sparse.realsize", size);

        let mut map = format!("{}\n", data.len());
        let mut end = 0;
        for (offset, length) in data {
            map += &format!("{offset}\n{length}\n");
            if end < *offset {
                self.add_part(true, (offset - end) as u64);
            }
            self.add_part(false, *length as u64);
            end = offset + length;
        }
        self.map = map.into_bytes();
        let n = self.map.len();
        self.map.resize(n + padding(n as u64) as usize, 0);
        (self.map.len() as u64 + self.data_left()) as i64
    }

    fn write_map(&mut self, out: &mut Output) -> Result {
        let map = std::mem::take(&mut self.map);
        out.write(&map)
    }

    pub fn write_data(&mut self, out: &mut Output, mut data: &[u8]) -> Result {
        self.write_map(out)?;
        while !data.is_empty()
            && let Some(part) = self.parts.front_mut()
        {
            let n = part.left.min(data.len() as u64);
            let (now, rest) = data.split_at(n as usize);
            part.left -= n;
            data = rest;
            let hole = part.hole;
            if part.left == 0 {
                self.parts.pop_front();
            }
            if !hole {
                out.write(now)?;
            }
        }
        Ok(())
    }

    /// Zeros for a file that has become shorter since its size was read.
    pub fn finish_entry(&mut self, out: &mut Output) -> Result {
        // Which C forgets if there was no data at all.
        self.write_map(out)?;
        let missing = self.data_left();
        self.parts.clear();
        out.write_zeros(missing + std::mem::take(&mut self.padding))
    }
}

#[cfg(test)]
#[path = "tests/write_pax.rs"]
mod tests;
