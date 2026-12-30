//! `archive_write_set_format_iso9660.c`: an image of level 1 with Joliet and Rock Ridge, which nobody can boot from.
//!
//! There are two trees of directories for the same files: one with short names, to whose records Rock Ridge adds what Unix knows of a
//! file, and one with names in UTF-16. As with the library, all files can be read by everybody and written by nobody. Hard links are
//! empty files, since systemd does not say how many links a file has.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::time::{SystemTime, UNIX_EPOCH};

use names::Identifier;
use nix::unistd::{getgid, getuid};
use susp::Fields;

use crate::charset::Charset;
use crate::entry::Entry;
use crate::output::{Output, Temporary};
use crate::{Error, Result, until_nul};

mod names;
mod susp;

const BLOCK: usize = 2048;
/// In front of all, for whoever boots from it
const SYSTEM_AREA: usize = 16 * BLOCK;
const PATH_TABLE_MULTIPLE: usize = 2 * BLOCK;
const PADDING: usize = 150 * BLOCK;
/// Of the tree with short names. Directories that are deeper move to one of this name.
const DEPTH_MAX: usize = 8;
const MOVED: &[u8] = b"rr_moved";
const DIRECTORIES_MAX: usize = 0xffff;
/// Sizes have 32 bits, and what is larger would need several records.
const FILE_SIZE_MAX: u64 = 1 << 32;
const JOLIET_PATH_MAX: usize = 240;
/// What the library calls itself
const APPLICATION: &str = "libarchive 3.8.10";

fn both16(n: u16) -> [u8; 4] {
    let ([a, b], [c, d]) = (n.to_le_bytes(), n.to_be_bytes());
    [a, b, c, d]
}

fn both32(n: u32) -> [u8; 8] {
    let ([a, b, c, d], [e, f, g, h]) = (n.to_le_bytes(), n.to_be_bytes());
    [a, b, c, d, e, f, g, h]
}

fn local_time(t: i64) -> libc::tm {
    // SAFETY: the structure is plain data.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both have the right type. If it fails the structure stays as it is.
    unsafe { libc::localtime_r(&t, &mut tm) };
    tm
}

/// In quarters of an hour
fn zone(tm: &libc::tm) -> u8 {
    (tm.tm_gmtoff / (15 * 60)) as u8
}

/// Of a file
fn short_time(t: i64) -> [u8; 7] {
    let tm = local_time(t);
    let [year, month, day] = [tm.tm_year, tm.tm_mon + 1, tm.tm_mday].map(|n| n as u8);
    let [hour, minute, second] = [tm.tm_hour, tm.tm_min, tm.tm_sec].map(|n| n as u8);
    [year, month, day, hour, minute, second, zone(&tm)]
}

/// Of the image
fn long_time(t: i64) -> Vec<u8> {
    let tm = local_time(t);
    let date = format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}00",
        (tm.tm_year + 1900) % 10000,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let mut date = date.into_bytes();
    date.push(zone(&tm));
    date
}

type File = usize;
type Node = usize;

#[derive(Default)]
struct FileData {
    /// As it came, for messages
    path: Vec<u8>,
    directory: Vec<u8>,
    name: Vec<u8>,
    /// In big endian
    name_utf16: Vec<u8>,
    symlink: Vec<u8>,
    mode: u32,
    links: u32,
    uid: u32,
    gid: u32,
    rdev: u64,
    mtime: Option<i64>,
    atime: Option<i64>,
    ctime: Option<i64>,
    /// Where its contents are in the temporary file, and in the image
    offset: u64,
    location: u32,
    size: u64,
    /// Whether these are in the image: another entry can have taken its place
    is_stored: bool,
}

impl FileData {
    fn filetype(&self) -> u32 {
        self.mode & libc::S_IFMT
    }

    fn blocks(&self) -> u64 {
        self.size.div_ceil(BLOCK as u64)
    }

    /// Everybody can read it.
    fn useful_mode(&self) -> u32 {
        let mode = self.mode & !0o7222 | 0o444;
        if mode & 0o111 != 0 {
            mode | 0o111
        } else {
            mode
        }
    }
}

/// A place in one of the trees
#[derive(Default)]
struct NodeData {
    file: File,
    parent: Node,
    is_dir: bool,
    /// Somebody has a file in it, but no entry said what it is.
    is_virtual: bool,
    children: Vec<Node>,
    directories: Vec<Node>,
    by_name: BTreeMap<Vec<u8>, Node>,
    /// The children by their identifiers
    sorted: Vec<Node>,
    identifier: Identifier,
    /// Of the whole name in Joliet, as the file system has it
    name_length: usize,
    /// In the table of paths
    number: u16,
    location: u32,
    blocks: u32,
    /// Where it was before, or is now, if it was too deep
    moved_from: Option<Node>,
    moved_to: Option<Node>,
}

struct Tree {
    root: Node,
    is_joliet: bool,
    depth_max: usize,
    /// The directories by their depth
    table: Vec<Vec<Node>>,
    table_size: usize,
    /// For little and big endian
    table_locations: [u32; 2],
}

impl Tree {
    fn new(root: Node, is_joliet: bool, depth_max: usize) -> Self {
        Self {
            root,
            is_joliet,
            depth_max,
            table: vec![Vec::new(); depth_max],
            table_size: 0,
            table_locations: [0; 2],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordKind {
    /// In the descriptor of the volume, without fields
    Volume,
    Itself,
    Parent,
    Child,
}

pub(crate) struct Iso9660 {
    files: Vec<FileData>,
    nodes: Vec<NodeData>,
    root: Node,
    /// The one that the last entry was in
    directory: (Vec<u8>, Node),
    depth_max: usize,
    /// Those with contents, in the order of the temporary file
    stored: Vec<File>,
    current: Option<File>,
    /// So much of the current file may still come.
    left: u64,
    temporary: Temporary,
    /// Of the image
    time: i64,
    er_location: u32,
}

impl Default for Iso9660 {
    fn default() -> Self {
        let mut this = Self {
            files: Vec::new(),
            nodes: Vec::new(),
            root: 0,
            directory: (Vec::new(), 0),
            depth_max: 1,
            stored: Vec::new(),
            current: None,
            left: 0,
            temporary: Temporary::default(),
            time: 0,
            er_location: 0,
        };
        this.root = this.add_virtual(&[]);
        this
    }
}

impl Iso9660 {
    fn add_node(&mut self, file: File) -> Node {
        let node = self.nodes.len();
        self.nodes.push(NodeData {
            file,
            parent: node,
            is_dir: self.files[file].filetype() == libc::S_IFDIR,
            ..NodeData::default()
        });
        node
    }

    /// `path` comes from another one, and is clean already.
    fn add_virtual(&mut self, path: &[u8]) -> Node {
        let slash = path.iter().rposition(|c| *c == b'/');
        let name = &path[slash.map_or(0, |i| i + 1)..];
        let text = String::from_utf8_lossy(name);
        self.files.push(FileData {
            path: path.into(),
            directory: path[..slash.unwrap_or(0)].into(),
            name: name.into(),
            name_utf16: text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            mode: libc::S_IFDIR | 0o555,
            links: 2,
            uid: getuid().as_raw(),
            gid: getgid().as_raw(),
            ..FileData::default()
        });
        let node = self.add_node(self.files.len() - 1);
        self.nodes[node].is_virtual = true;
        node
    }

    /// `false` if there is one of that name already.
    fn add_child(&mut self, parent: Node, child: Node, is_first: bool) -> bool {
        let name = self.files[self.nodes[child].file].name.clone();
        let is_dir = self.nodes[child].is_dir;
        let p = &mut self.nodes[parent];
        if p.by_name.contains_key(&name) {
            return false;
        }
        p.by_name.insert(name, child);
        for (is_one, list) in [(true, &mut p.children), (is_dir, &mut p.directories)] {
            if is_one {
                list.insert(if is_first { 0 } else { list.len() }, child);
            }
        }
        self.nodes[child].parent = parent;
        true
    }

    /// The node of a directory. Those on the way that are not there yet are created.
    fn find_directory(&mut self, path: &[u8], wanted_by: &[u8]) -> Result<Node> {
        let mut node = self.root;
        let mut end = 0;
        for name in path.split(|c| *c == b'/') {
            if name.is_empty() {
                end += 1;
                continue;
            }
            if name.len() > libc::NAME_MAX as usize {
                return Err("A name buffer is too small".into());
            }
            end += name.len();
            node = match self.nodes[node].by_name.get(name) {
                Some(n) if self.nodes[*n].is_dir => *n,
                Some(n) => {
                    let other = &self.files[self.nodes[*n].file].path;
                    return Err(Error(format!(
                        "`{}' is not directory, we cannot insert `{}' ",
                        String::from_utf8_lossy(other),
                        String::from_utf8_lossy(wanted_by)
                    )));
                }
                None => {
                    let depth = path[..end].iter().filter(|c| **c == b'/').count();
                    self.depth_max = self.depth_max.max(if depth > 0 { depth + 1 } else { 0 });
                    let new = self.add_virtual(&path[..end]);
                    self.add_child(node, new, false);
                    new
                }
            };
            end += 1;
        }
        Ok(node)
    }

    fn insert(&mut self, file: FileData) -> Result<File> {
        if self.directory.0 != file.directory {
            let node = self.find_directory(&file.directory, &file.path)?;
            self.directory = (file.directory.clone(), node);
        }
        let parent = self.directory.1;
        let name = file.name.clone();
        self.files.push(file);
        let new = self.files.len() - 1;
        let Some(node) = self.nodes[parent].by_name.get(&name).copied() else {
            let node = self.add_node(new);
            self.add_child(parent, node, false);
            return Ok(new);
        };
        // The last one of the same name counts.
        let other = &self.files[self.nodes[node].file];
        if other.filetype() != self.files[new].filetype() {
            return Err(Error(format!(
                "Found duplicate entries `{}' and its file type is different",
                String::from_utf8_lossy(&other.path)
            )));
        }
        self.nodes[node].file = new;
        self.nodes[node].is_virtual = false;
        Ok(new)
    }

    pub fn write_header(&mut self, charset: &Charset, entry: &Entry) -> Result {
        self.current = None;
        self.left = 0;
        let type_ = entry.filetype();
        let size = entry.size() as u64;
        if type_ == libc::S_IFREG && size >= FILE_SIZE_MAX {
            return Err(Error(format!(
                "Ignore over {FILE_SIZE_MAX} bytes file. This file too large"
            )));
        }
        let path = until_nul(entry.pathname.as_deref().unwrap_or_default());
        let utf16 = charset.encode_utf16(path);
        let clean = names::clean_path(path);
        let slash = clean.iter().rposition(|c| *c == b'/');
        let (major, minor) = entry.rdev.unwrap_or_default();
        let time = |t: Option<(i64, u32)>| t.map(|t| t.0);
        let mut file = FileData {
            path: path.into(),
            directory: clean[..slash.unwrap_or(0)].into(),
            name: clean[slash.map_or(0, |i| i + 1)..].into(),
            name_utf16: names::base_name(utf16.as_deref().unwrap_or_default()),
            mode: entry.mode,
            uid: entry.uid.unwrap_or(0) as u32,
            gid: entry.gid.unwrap_or(0) as u32,
            rdev: libc::makedev(major, minor),
            mtime: time(entry.mtime),
            atime: time(entry.atime),
            ctime: time(entry.ctime),
            offset: self.temporary.size,
            ..FileData::default()
        };
        if type_ == libc::S_IFLNK {
            file.symlink = until_nul(entry.symlink().unwrap_or_default()).into();
        }
        let converted = utf16.map(|_| ()).ok_or_else(|| {
            "A filename cannot be converted to UTF-16BE;You should disable making Joliet extension"
                .into()
        });
        // There is a root directory already.
        if file.name.is_empty() && file.directory.is_empty() {
            return converted;
        }
        let depth = clean.iter().filter(|c| **c == b'/').count();
        let is_dir = type_ == libc::S_IFDIR && depth > 0;
        self.depth_max = self.depth_max.max(depth + usize::from(is_dir));
        let file = self.insert(file)?;
        if type_ == libc::S_IFREG {
            self.current = Some(file);
            self.left = size;
        }
        converted
    }

    pub fn write_data(&mut self, data: &[u8]) -> Result {
        let data = &data[..self.left.min(data.len() as u64) as usize];
        if let Some(file) = self.current {
            self.temporary.write(data)?;
            self.files[file].size += data.len() as u64;
            self.left -= data.len() as u64;
        }
        Ok(())
    }

    /// A file that nothing was written to is empty, whatever its size was.
    pub fn finish_entry(&mut self) -> Result {
        const ZEROS: [u8; BLOCK] = [0; BLOCK];
        let Some(file) = self.current.filter(|f| self.files[*f].size > 0) else {
            return Ok(());
        };
        while self.left > 0 {
            self.write_data(&ZEROS)?;
        }
        let missing = self.temporary.size.next_multiple_of(BLOCK as u64) - self.temporary.size;
        self.temporary.write(&ZEROS[..missing as usize])?;
        self.stored.push(file);
        self.current = None;
        Ok(())
    }

    /// All directories from `from` on, each one before those in it, with their depth
    fn directories(&self, tree: &Tree, from: Node, depth: usize) -> Vec<(Node, usize)> {
        let mut todo = vec![(from, depth)];
        let mut found = Vec::new();
        while let Some((node, depth)) = todo.pop() {
            found.push((node, depth));
            if depth + 1 < tree.depth_max {
                let children = self.nodes[node].directories.iter().rev();
                todo.extend(children.map(|n| (*n, depth + 1)));
            }
        }
        found
    }

    fn collect(&self, tree: &mut Tree, from: Node, depth: usize) {
        for (node, depth) in self.directories(tree, from, depth) {
            tree.table[depth].push(node);
        }
    }

    /// The same files once more
    fn clone_tree(&mut self, root: Node) -> Node {
        let new_root = self.add_node(self.nodes[root].file);
        let mut todo = vec![(root, new_root)];
        while let Some((node, new)) = todo.pop() {
            for child in self.nodes[node].children.clone() {
                let new_child = self.add_node(self.nodes[child].file);
                self.nodes[new_child].parent = new;
                self.nodes[new].children.push(new_child);
                if self.nodes[child].is_dir {
                    self.nodes[new].directories.push(new_child);
                    todo.push((child, new_child));
                }
            }
        }
        new_root
    }

    /// The directory for others that are too deep has to be the first one in the root directory. `None` if it is not there yet.
    fn existing_for_moved(&mut self) -> Result<Option<Node>> {
        let Some(node) = self.nodes[self.root].by_name.get(MOVED).copied() else {
            return Ok(None);
        };
        if !self.nodes[node].is_dir {
            return Err("Unable to relocate directories into rr_moved: \
                        the existing entry is not a directory"
                .into());
        }
        let root = &mut self.nodes[self.root];
        root.children.retain(|n| *n != node);
        root.directories.retain(|n| *n != node);
        root.by_name.remove(MOVED);
        self.add_child(self.root, node, true);
        Ok(Some(node))
    }

    fn new_for_moved(&mut self, tree: &mut Tree) -> Node {
        let node = self.add_virtual(MOVED);
        tree.table[1].push(node);
        let root = self.nodes[self.root].file;
        self.files[root].links += 1;
        self.add_child(self.root, node, true);
        node
    }

    /// Moves a directory. A file stays in its place, which says where it is.
    fn move_directory(&mut self, node: Node, to: Node) -> Result<Node> {
        let old = &mut self.nodes[node];
        let moved = NodeData {
            file: old.file,
            is_dir: true,
            children: std::mem::take(&mut old.children),
            directories: std::mem::take(&mut old.directories),
            moved_from: Some(old.parent),
            ..NodeData::default()
        };
        let new = self.nodes.len();
        for child in &moved.children {
            self.nodes[*child].parent = new;
        }
        self.nodes.push(moved);
        self.nodes[node].is_dir = false;
        self.nodes[node].moved_to = Some(new);
        if !self.add_child(to, new, false) {
            return Err("Unable to insert rr_moved entry".into());
        }
        let file = self.nodes[to].file;
        self.files[file].links += 1;
        Ok(new)
    }

    /// `isoent_rr_move()`
    fn move_deep_directories(&mut self, tree: &mut Tree) -> Result {
        let deepest = DEPTH_MAX - 1;
        if tree.table[deepest].is_empty() {
            return Ok(());
        }
        let mut moved = self.existing_for_moved()?;
        // What is moved can be too deep in its new place as well. The library then tries to move it twice, and fails.
        let mut i = 0;
        while let Some(node) = tree.table[deepest].get(i).copied() {
            i += 1;
            for directory in self.nodes[node].directories.clone() {
                let to = *moved.get_or_insert_with(|| self.new_for_moved(tree));
                let new = self.move_directory(directory, to)?;
                self.collect(tree, new, 2);
            }
        }
        Ok(())
    }

    /// Gives the files their identifiers, and sorts them.
    fn identify(&mut self, tree: &Tree, charset: &Charset) -> Result {
        for (node, _) in self.directories(tree, tree.root, 0) {
            let file = &mut self.files[self.nodes[node].file];
            if self.nodes[node].is_virtual && file.mtime.is_none() {
                let time = Some(self.time);
                (file.mtime, file.atime, file.ctime) = (time, time, time);
            }
            let children = self.nodes[node].children.clone();
            let mut ids = Vec::with_capacity(children.len());
            if tree.is_joliet {
                self.check_joliet_lengths(node, &children, charset)?;
            }
            for child in &children {
                let file = &self.files[self.nodes[*child].file];
                ids.push(if tree.is_joliet {
                    Identifier::joliet(&file.name_utf16)
                } else {
                    Identifier::iso9660(&file.name)
                });
            }
            let mut all: Vec<_> = ids.iter_mut().collect();
            let order = names::make_unique(&mut all, tree.is_joliet)
                .ok_or("Too many duplicated identifiers")?;
            self.nodes[node].sorted = order.into_iter().map(|i| children[i]).collect();
            for (child, mut id) in children.into_iter().zip(ids) {
                let child = &mut self.nodes[child];
                if !tree.is_joliet && !child.is_dir && child.moved_to.is_none() {
                    if id.bytes.len() == id.extension {
                        id.bytes.push(b'.');
                    }
                    id.bytes.extend(b";1");
                }
                child.identifier = id;
            }
        }
        Ok(())
    }

    fn check_joliet_lengths(
        &mut self,
        directory: Node,
        children: &[Node],
        charset: &Charset,
    ) -> Result {
        let mut parent = 1;
        let mut node = directory;
        while self.nodes[node].parent != node {
            parent += self.nodes[node].name_length + 1;
            node = self.nodes[node].parent;
        }
        for child in children {
            let file = &self.files[self.nodes[*child].file];
            let id = Identifier::joliet(&file.name_utf16);
            let length = if id.bytes.len() < file.name_utf16.len() {
                let utf16: Vec<_> = id.bytes.as_chunks::<2>().0.to_vec();
                let utf16 = utf16.into_iter().map(u16::from_be_bytes);
                let name: String = char::decode_utf16(utf16)
                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect();
                charset
                    .decode(name.as_bytes())
                    .map_or(name.len(), |n| n.len())
            } else {
                file.name.len()
            };
            if parent + length > JOLIET_PATH_MAX {
                return Err(Error(format!(
                    "The regulation of Joliet extensions; A length of a full-pathname of `{}' is \
                     longer than 240 bytes, (p={parent}, b={length})",
                    String::from_utf8_lossy(&file.path)
                )));
            }
            self.nodes[*child].name_length = length;
        }
        Ok(())
    }

    /// Sorts the table of paths and numbers its directories. Returns how many there are.
    fn number(&mut self, tree: &mut Tree) -> usize {
        let mut n = 0;
        for level in &mut tree.table {
            level.sort_by_cached_key(|node| {
                let node = &self.nodes[*node];
                let id = &node.identifier;
                let name = id.bytes[..id.extension].to_vec();
                (self.nodes[node.parent].number, name)
            });
            for node in level {
                n += 1;
                self.nodes[*node].number = n as u16;
            }
        }
        n
    }

    fn path_table(&self, tree: &Tree, is_big_endian: bool) -> Vec<u8> {
        let mut table = Vec::new();
        for node in tree.table.iter().flatten() {
            let node = &self.nodes[*node];
            let parent = self.nodes[node.parent].number;
            let id = match node.identifier.bytes.as_slice() {
                [] => &[0],
                id => id,
            };
            table.extend([id.len() as u8, 0]);
            if is_big_endian {
                table.extend(node.location.to_be_bytes());
                table.extend(parent.to_be_bytes());
            } else {
                table.extend(node.location.to_le_bytes());
                table.extend(parent.to_le_bytes());
            }
            table.extend(id);
            if !id.len().is_multiple_of(2) {
                table.push(0);
            }
        }
        table
    }

    /// The record of `node`, or what its parent directory has for itself and its own parent. `fields` are those blocks of the directory
    /// that the record is in.
    fn record(
        &self,
        tree: &Tree,
        node: Node,
        kind: RecordKind,
        fields: &mut Vec<Vec<u8>>,
        fields_location: u32,
    ) -> Vec<u8> {
        let n = &self.nodes[node];
        let (subject, id) = match kind {
            RecordKind::Volume | RecordKind::Itself => (n, &[0][..]),
            RecordKind::Parent => (&self.nodes[n.parent], &[1][..]),
            RecordKind::Child => (n, n.identifier.bytes.as_slice()),
        };
        let file = &self.files[subject.file];
        let (location, size) = if subject.is_dir {
            (subject.location, subject.blocks.wrapping_mul(BLOCK as u32))
        } else {
            (file.location, file.size as u32)
        };
        let mut r = vec![0, 0];
        r.extend(both32(location));
        r.extend(both32(size));
        r.extend(short_time(file.mtime.unwrap_or(0)));
        r.extend([u8::from(subject.is_dir) << 1, 0, 0]);
        r.extend(both16(1));
        r.push(id.len() as u8);
        r.extend(id);
        if !r.len().is_multiple_of(2) {
            r.push(0);
        }
        if kind != RecordKind::Volume && !tree.is_joliet {
            let mut fields = Fields::new(r, fields, fields_location);
            self.add_fields(&mut fields, node, kind);
            r = fields.finish();
        }
        r[0] = r.len() as u8;
        r
    }

    /// Rock Ridge
    fn add_fields(&self, fields: &mut Fields, node: Node, kind: RecordKind) {
        const PX: u8 = 0x01;
        const DEVICE: u8 = 0x02;
        const SL: u8 = 0x04;
        const NM: u8 = 0x08;
        const CL: u8 = 0x10;
        const PL: u8 = 0x20;
        const RE: u8 = 0x40;
        const TF: u8 = 0x80;
        let n = &self.nodes[node];
        // What is in a place is not always what is said about it.
        let (place, subject) = match kind {
            RecordKind::Parent => (n.parent, n.moved_from.unwrap_or(n.parent)),
            _ => (node, node),
        };
        let subject = &self.nodes[subject];
        let place = &self.nodes[place];
        let file = &self.files[subject.file];
        let is_child = kind == RecordKind::Child;
        let is_top = kind == RecordKind::Itself && n.parent == node;
        let is_symlink = is_child && file.filetype() == libc::S_IFLNK;
        let is_device = is_child && matches!(file.filetype(), libc::S_IFCHR | libc::S_IFBLK);
        let moved_from = n.moved_from;
        let moved_to = n.moved_to.filter(|_| is_child);
        let old_parent = moved_from.filter(|_| kind == RecordKind::Parent);
        let is_moved = is_child && moved_from.is_some();

        if is_top {
            fields.start_of_protocol();
        }
        let flags = [
            (PX | TF, true),
            (NM, is_child),
            (SL, is_symlink),
            (RE, is_moved),
            (CL, moved_to.is_some()),
            (PL, old_parent.is_some()),
            (DEVICE, is_device),
        ];
        let flags = flags.iter().filter(|f| f.1).fold(0, |a, f| a | f.0);
        fields.field(b"RR", &[flags]);
        if is_child {
            fields.name(&file.name);
        }

        let serial = if place.is_dir {
            place.location
        } else {
            file.location
        };
        let px = [file.useful_mode(), file.links, file.uid, file.gid, serial].map(both32);
        fields.field(b"PX", px.as_flattened());
        if is_symlink {
            fields.symlink(&file.symlink);
        }
        let mut times = vec![0];
        for (bit, time) in [(0x02, file.mtime), (0x04, file.atime), (0x08, file.ctime)] {
            if let Some(t) = time {
                times[0] |= bit;
                times.extend(short_time(t));
            }
        }
        fields.field(b"TF", &times);
        if is_moved {
            fields.field(b"RE", &[]);
        }
        for (name, to) in [(b"PL", old_parent), (b"CL", moved_to)] {
            if let Some(to) = to {
                fields.field(name, &both32(self.nodes[to].location));
            }
        }
        if is_device {
            let dev = [(file.rdev >> 32) as u32, file.rdev as u32].map(both32);
            fields.field(&[b'P', b'N'], dev.as_flattened());
        }
        if is_top {
            fields.reference(self.er_location);
        }
    }

    /// The blocks of a directory, and those with further fields
    fn directory(&self, tree: &Tree, node: Node) -> (Vec<u8>, Vec<Vec<u8>>) {
        let n = &self.nodes[node];
        let mut out = Vec::new();
        let mut fields = Vec::new();
        let special = [(node, RecordKind::Itself), (node, RecordKind::Parent)];
        let children = n.sorted.iter().map(|c| (*c, RecordKind::Child));
        for (node, kind) in special.into_iter().chain(children) {
            let r = self.record(tree, node, kind, &mut fields, n.location + n.blocks);
            // None goes over the end of a block.
            if out.len() % BLOCK + r.len() > BLOCK {
                out.resize(out.len().next_multiple_of(BLOCK), 0);
            }
            out.extend(r);
        }
        out.resize(out.len().next_multiple_of(BLOCK), 0);
        (out, fields)
    }

    fn place_directories(&mut self, tree: &Tree, location: &mut u32) -> Result {
        for (node, _) in self.directories(tree, tree.root, 0) {
            let (blocks, fields) = self.directory(tree, node);
            let blocks = (blocks.len() / BLOCK) as u32;
            self.nodes[node].blocks = blocks;
            self.nodes[node].location = *location;
            *location = add_blocks(*location, u64::from(blocks) + fields.len() as u64)?;
        }
        Ok(())
    }

    fn place_files(&mut self, tree: &Tree, location: &mut u32) -> Result {
        // Files without contents have places of their own, where nothing is.
        let mut nowhere = -16i32;
        for (node, _) in self.directories(tree, tree.root, 0) {
            for child in &self.nodes[node].sorted {
                let child = &self.nodes[*child];
                let file = &mut self.files[child.file];
                if child.is_dir {
                    continue;
                }
                file.is_stored = file.size > 0;
                if !file.is_stored {
                    file.location = nowhere as u32;
                    nowhere = nowhere.wrapping_sub(1);
                }
            }
        }
        for file in &self.stored {
            let file = &mut self.files[*file];
            if file.is_stored {
                file.location = *location;
                *location = add_blocks(*location, file.blocks())?;
            }
        }
        Ok(())
    }

    fn volume_descriptor(&self, tree: &Tree, blocks: u32) -> Vec<u8> {
        let mut d = vec![0; BLOCK];
        let mut put = |at: usize, data: &[u8]| d[at..at + data.len()].copy_from_slice(data);
        let text = |size: usize, s: &str| {
            let mut text = Vec::new();
            if tree.is_joliet {
                let s = s.encode_utf16().chain(std::iter::repeat(0x20));
                text.extend(s.take(size / 2).flat_map(u16::to_be_bytes));
                text.resize(size, 0);
            } else {
                text.extend(s.to_ascii_uppercase().bytes());
                text.resize(size, b' ');
            }
            text
        };
        put(0, &[if tree.is_joliet { 2 } else { 1 }]);
        put(1, b"CD001\x01");
        put(8, &text(32, "Linux"));
        put(40, &text(32, "CDROM"));
        put(80, &both32(blocks));
        if tree.is_joliet {
            // UCS-2, level 3
            put(88, b"%/E");
        }
        // One volume, of which this is the first
        put(120, &both16(1));
        put(124, &both16(1));
        put(128, &both16(BLOCK as u16));
        put(132, &both32(tree.table_size as u32));
        put(140, &tree.table_locations[0].to_le_bytes());
        put(148, &tree.table_locations[1].to_be_bytes());
        let root = self.record(tree, tree.root, RecordKind::Volume, &mut Vec::new(), 0);
        put(156, &root);
        // Set of volumes, publisher, who prepared it, and with what
        for (at, s) in [(190, ""), (318, ""), (446, ""), (574, APPLICATION)] {
            put(at, &text(128, s));
        }
        // Files with a copyright, an abstract, and a bibliography
        for at in [702, 739, 776] {
            put(at, &text(37, ""));
        }
        // Created, modified, not to be used any more (never), and to be used from
        let time = long_time(self.time);
        put(813, &time);
        put(830, &time);
        put(847, b"0000000000000000\0");
        put(864, &time);
        put(881, &[1]);
        put(883, &[b' '; 512]);
        d
    }

    /// Who made it, in words
    fn information(&self) -> Vec<u8> {
        let mut time = [0; 64];
        // SAFETY: the buffer is much larger than the 26 bytes that are needed, also for years with more than four digits.
        let r = unsafe { libc::ctime_r(&self.time, time.as_mut_ptr()) };
        let time = if r.is_null() {
            c""
        } else {
            // SAFETY: it did not fail, so there is a string in it.
            unsafe { CStr::from_ptr(time.as_ptr()) }
        };
        [b"INFO ", time.to_bytes(), APPLICATION.as_bytes()].concat()
    }

    pub fn finish(&mut self, out: &mut Output, charset: &Charset) -> Result {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        self.time = now.map_or(0, |t| t.as_secs() as i64);
        let joliet_root = self.clone_tree(self.root);
        let mut trees = [
            Tree::new(self.root, false, DEPTH_MAX),
            Tree::new(joliet_root, true, self.depth_max + 1),
        ];
        for tree in &mut trees {
            self.collect(tree, tree.root, 0);
        }
        self.move_deep_directories(&mut trees[0])?;
        for tree in &trees {
            self.identify(tree, charset)?;
        }
        let mut n = 0;
        for tree in &mut trees {
            n = self.number(tree);
        }
        if n >= DIRECTORIES_MAX {
            return Err(Error(format!(
                "Too many directories({}) over {DIRECTORIES_MAX}",
                n + 1
            )));
        }

        // Two descriptors, one that says that there are no more, and the information
        let mut location = (SYSTEM_AREA / BLOCK + 4) as u32;
        for tree in &mut trees {
            tree.table_size = self.path_table(tree, false).len();
            let blocks = tree.table_size.next_multiple_of(PATH_TABLE_MULTIPLE) / BLOCK;
            for at in &mut tree.table_locations {
                *at = location;
                location = add_blocks(location, blocks as u64)?;
            }
        }
        for tree in &trees {
            self.place_directories(tree, &mut location)?;
        }
        self.er_location = location;
        location += 1;
        self.place_files(&trees[0], &mut location)?;
        let blocks = add_blocks(location, (PADDING / BLOCK) as u64)?;

        out.write_zeros(SYSTEM_AREA as u64)?;
        for tree in &trees {
            out.write(&self.volume_descriptor(tree, blocks))?;
        }
        write_padded(out, b"\xffCD001\x01", BLOCK)?;
        write_padded(out, &self.information(), BLOCK)?;
        for tree in &trees {
            for is_big_endian in [false, true] {
                let table = self.path_table(tree, is_big_endian);
                write_padded(out, &table, PATH_TABLE_MULTIPLE)?;
            }
        }
        for tree in &trees {
            for (node, _) in self.directories(tree, tree.root, 0) {
                let (blocks, fields) = self.directory(tree, node);
                out.write(&blocks)?;
                for f in fields {
                    write_padded(out, &f, BLOCK)?;
                }
            }
        }
        write_padded(out, &susp::extension_reference(), BLOCK)?;
        for file in &self.stored {
            let file = &self.files[*file];
            if file.is_stored {
                let size = file.blocks() * BLOCK as u64;
                self.temporary.copy(file.offset, size, out)?;
            }
        }
        out.write_zeros(PADDING as u64)
    }
}

/// The library does not notice if there are too many.
fn add_blocks(location: u32, n: u64) -> Result<u32> {
    u32::try_from(u64::from(location) + n).map_err(|_e| "Image too large".into())
}

fn write_padded(out: &mut Output, data: &[u8], multiple: usize) -> Result {
    out.write(data)?;
    out.write_zeros((data.len().next_multiple_of(multiple) - data.len()) as u64)
}

#[cfg(test)]
#[path = "../tests/iso9660.rs"]
mod tests;
