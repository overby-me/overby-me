//! `archive_entry.c`: what an archive says about a file, or shall say.

use crate::acl::{Acl, AclEntry, AclType};

pub(crate) const S_IFMT: u32 = libc::S_IFMT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Hard,
    Symbolic,
}

/// Names are bytes. What is `None` is not said.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub pathname: Option<Vec<u8>>,
    /// A long name can come before it is known what kind of link it is for.
    pub(crate) linkname: Option<Vec<u8>>,
    pub(crate) link: Option<LinkKind>,
    /// Type and permissions.
    pub mode: u32,
    pub(crate) mode_is_set: bool,
    pub uid: Option<i64>,
    pub gid: Option<i64>,
    pub(crate) size: Option<i64>,
    /// Seconds and nanoseconds.
    pub mtime: Option<(i64, u32)>,
    pub ctime: Option<(i64, u32)>,
    /// Only 7z and ISO 9660 have it here.
    pub atime: Option<(i64, u32)>,
    /// Major and minor number.
    pub rdev: Option<(u32, u32)>,
    /// `FS_*_FL` that are on, and those that are off.
    pub fflags: (u32, u32),
    /// Names and values. The last one comes first, as in C.
    pub(crate) xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) acl: Acl,
    /// Offset and length of the parts that have data, if there are holes.
    pub(crate) sparse: Vec<(i64, i64)>,
}

impl Entry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn filetype(&self) -> u32 {
        self.mode & S_IFMT
    }

    pub fn set_filetype(&mut self, mode: u32) {
        self.mode = self.mode & !S_IFMT | mode & S_IFMT;
    }

    pub fn set_perm(&mut self, mode: u32) {
        self.mode = self.mode & S_IFMT | mode & !S_IFMT;
        self.mode_is_set = true;
    }

    pub fn size(&self) -> i64 {
        self.size.unwrap_or(0)
    }

    pub fn set_size(&mut self, size: i64) {
        self.size = Some(size.max(0));
    }

    fn link(&self, kind: LinkKind) -> Option<&[u8]> {
        if self.link == Some(kind) {
            self.linkname.as_deref()
        } else {
            None
        }
    }

    /// Whether it is a hard link, also without a name.
    pub fn is_hardlink(&self) -> bool {
        self.link == Some(LinkKind::Hard)
    }

    pub fn hardlink(&self) -> Option<&[u8]> {
        self.link(LinkKind::Hard)
    }

    pub fn set_hardlink(&mut self, target: &[u8]) {
        self.linkname = Some(target.to_vec());
        self.link = Some(LinkKind::Hard);
    }

    pub fn symlink(&self) -> Option<&[u8]> {
        self.link(LinkKind::Symbolic)
    }

    pub fn set_symlink(&mut self, target: &[u8]) {
        self.linkname = Some(target.to_vec());
        self.link = Some(LinkKind::Symbolic);
    }

    /// `archive_entry_set_link()`
    pub(crate) fn set_link(&mut self, target: &[u8]) {
        self.linkname = Some(target.to_vec());
        self.link.get_or_insert(LinkKind::Hard);
    }

    /// Names and values, the last one of the archive first. One name may come several times.
    pub fn xattrs(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        let xattrs = self.xattrs.iter().rev();
        xattrs.map(|(n, v)| (n.as_slice(), v.as_slice()))
    }

    pub fn add_xattr(&mut self, name: &[u8], value: &[u8]) {
        self.xattrs.push((name.to_vec(), value.to_vec()));
    }

    /// All entries of an ACL, or `None` if it is nothing but the mode.
    pub fn acl(&self, type_: AclType) -> Option<Vec<AclEntry>> {
        self.acl.entries(self.mode, type_)
    }

    /// `false` if there are too many.
    #[must_use]
    pub fn add_acl(&mut self, type_: AclType, entry: AclEntry) -> bool {
        self.acl.add(&mut self.mode, type_, entry)
    }

    /// `archive_entry_sparse_add_entry()`: these parts have data. The size has to be set. What makes no sense is ignored.
    pub fn add_sparse(&mut self, offset: i64, length: i64) {
        let end = offset.checked_add(length);
        if offset < 0 || length < 0 || end.is_none_or(|end| end > self.size()) {
            return;
        }
        match self.sparse.last_mut() {
            Some((o, l)) if *o + *l == offset => *l += length,
            Some((o, l)) if *o + *l > offset => {}
            _ => self.sparse.push((offset, length)),
        }
    }

    /// `archive_entry_sparse_count()`: nothing if it is all of the file.
    pub(crate) fn sparse_count(&mut self) -> usize {
        if let [(0, length)] = self.sparse[..]
            && length >= self.size()
        {
            self.sparse.clear();
        }
        self.sparse.len()
    }
}

/// Names of file flags, all with the "no" in front that turns them off, or that belongs to them. Then those that the rest of the name
/// turns on, and those it turns off.
const FFLAGS: [(&str, u32, u32); 19] = [
    ("nosappnd", 0x20, 0),
    ("nosappend", 0x20, 0),
    ("noschg", 0x10, 0),
    ("noschange", 0x10, 0),
    ("nosimmutable", 0x10, 0),
    ("nodump", 0, 0x40),
    ("noundel", 0x2, 0),
    ("nocompress", 0x4, 0),
    ("noatime", 0, 0x80),
    ("nodirsync", 0x1_0000, 0),
    ("nojournal-data", 0x4000, 0),
    ("nojournal", 0x4000, 0),
    ("nosecdel", 0x1, 0),
    ("nosecuredeletion", 0x1, 0),
    ("nosync", 0x8, 0),
    ("notail", 0, 0x8000),
    ("notopdir", 0x2_0000, 0),
    ("nocow", 0, 0x80_0000),
    ("noprojinherit", 0x2000_0000, 0),
];

/// `ae_strtofflags()`: those that are on, and those that are off.
pub(crate) fn fflags_from_text(text: &[u8]) -> (u32, u32) {
    let (mut set, mut clear) = (0, 0);
    for word in text.split(|c| matches!(c, b'\t' | b' ' | b',')) {
        let found = FFLAGS.iter().find_map(|(name, on, off)| {
            if word.is_empty() {
                None
            } else if word == name.as_bytes() {
                Some((off, on))
            } else {
                (word == &name.as_bytes()[2..]).then_some((on, off))
            }
        });
        if let Some((on, off)) = found {
            set |= on;
            clear |= off;
        }
    }
    (set, clear)
}

/// `ae_fflagstostr()`
pub(crate) fn fflags_to_text((mut set, mut clear): (u32, u32)) -> String {
    let mut l = Vec::new();
    for (name, on, off) in FFLAGS {
        if set & on != 0 || clear & off != 0 {
            l.push(&name[2..]);
        } else if set & off != 0 || clear & on != 0 {
            l.push(name);
        } else {
            continue;
        }
        set &= !(on | off);
        clear &= !(on | off);
    }
    l.join(",")
}
