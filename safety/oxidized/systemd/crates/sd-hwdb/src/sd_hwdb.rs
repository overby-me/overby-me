//! `src/libsystemd/sd-hwdb/sd-hwdb.c`

use std::ffi::{CStr, CString, c_char, c_void};
use std::num::NonZeroUsize;
use std::os::fd::OwnedFd;
use std::ptr::NonNull;

use indexmap::IndexMap;
use nix::fcntl::{OFlag, open};
use nix::sys::mman::{MapFlags, ProtFlags, mmap, munmap};
use nix::sys::stat::{FileStat, Mode, fstat};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::path_to_bytes;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_shared::log_full_synthetic;

use crate::hwdb_internal::{
    HWDB_BIN_PATHS, TRIE_CHILD_ENTRY_SIZE, TRIE_HEADER_SIZE, TRIE_NODE_SIZE, TRIE_VALUE_ENTRY_SIZE,
    TRIE_VALUE_ENTRY2_SIZE, TrieHeader, TrieValueEntry, read_le64,
};

const LINE_MAX: usize = 2048;

/// The longest legitimate key is much shorter, but the children in a corrupt file may form a cycle.
const HWDB_RECURSION_MAX: usize = 2048;

/// The match string that leads to the node being looked at.
#[derive(Default)]
struct LineBuf(Vec<u8>);

impl LineBuf {
    /// Returns whether it fits.
    fn add(&mut self, s: &[u8]) -> bool {
        let fits = self.0.len() + s.len() < LINE_MAX;
        if fits {
            self.0.extend_from_slice(s);
        }
        fits
    }

    fn rem(&mut self, count: usize) {
        self.0.truncate(self.0.len().saturating_sub(count));
    }

    /// Uses the line as pattern. None if it is too long.
    fn fnmatch(&mut self, s: &CStr) -> Option<bool> {
        if self.0.len() + 1 >= LINE_MAX {
            return None;
        }
        self.0.push(0);
        // SAFETY: both strings end with NUL.
        let r = unsafe { libc::fnmatch(self.0.as_ptr().cast::<c_char>(), s.as_ptr(), 0) };
        self.0.pop();
        Some(r == 0)
    }
}

struct Map {
    addr: NonNull<c_void>,
    len: NonZeroUsize,
}

impl Map {
    fn data(&self) -> &[u8] {
        // SAFETY: the mapping has this length and exists as long as we do. Nobody writes to a hwdb.bin, it is replaced.
        unsafe { std::slice::from_raw_parts(self.addr.as_ptr().cast(), self.len.get()) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: nothing borrows from the mapping any more.
        let _ = unsafe { munmap(self.addr, self.len.get()) };
    }
}

struct Node {
    off: usize,
    prefix_off: u64,
    children_count: usize,
    values_count: usize,
}

/// The file as it is on disk. Nothing in it is trusted, what refers to a place outside of it reads as None.
struct Trie {
    map: Map,
    head: TrieHeader,
}

impl Trie {
    fn node_from_off(&self, off: u64) -> Option<Node> {
        let head = &self.head;
        if head.node_size < TRIE_NODE_SIZE as u64
            || head.child_entry_size < TRIE_CHILD_ENTRY_SIZE as u64
            || head.value_entry_size < TRIE_VALUE_ENTRY_SIZE as u64
        {
            return None;
        }

        let data = self.map.data();
        let at = usize::try_from(off).ok()?;
        let prefix_off = read_le64(data, at)?;
        let children_count = *data.get(at + 8)?;
        let values_count = read_le64(data, at + 16)?;

        let end = off
            .checked_add(head.node_size)?
            .checked_add(u64::from(children_count).checked_mul(head.child_entry_size)?)?
            .checked_add(values_count.checked_mul(head.value_entry_size)?)?;
        (end <= data.len() as u64).then_some(Node {
            off: at,
            prefix_off,
            children_count: children_count.into(),
            values_count: values_count as usize,
        })
    }

    /// The character and the offset of a child.
    fn node_child(&self, node: &Node, idx: usize) -> Option<(u8, u64)> {
        let off =
            node.off + self.head.node_size as usize + idx * self.head.child_entry_size as usize;
        Some((
            *self.map.data().get(off)?,
            read_le64(self.map.data(), off + 8)?,
        ))
    }

    fn node_value(&self, node: &Node, idx: usize) -> Option<TrieValueEntry> {
        let off = node.off
            + self.head.node_size as usize
            + node.children_count * self.head.child_entry_size as usize
            + idx * self.head.value_entry_size as usize;
        TrieValueEntry::read(self.map.data(), off, self.head.value_entry_size)
    }

    /// Treats corrupt children like missing ones.
    fn node_lookup(&self, node: &Node, c: u8) -> Option<Node> {
        let (mut left, mut right) = (0, node.children_count);
        while left < right {
            let middle = (left + right) / 2;
            let (child, off) = self.node_child(node, middle)?;
            match c.cmp(&child) {
                std::cmp::Ordering::Less => right = middle,
                std::cmp::Ordering::Greater => left = middle + 1,
                std::cmp::Ordering::Equal => return self.node_from_off(off),
            }
        }
        None
    }

    fn cstr(&self, off: u64) -> Option<&CStr> {
        let data = self.map.data().get(usize::try_from(off).ok()?..)?;
        CStr::from_bytes_until_nul(data).ok()
    }

    fn string(&self, off: u64) -> Option<&[u8]> {
        self.cstr(off).map(CStr::to_bytes)
    }
}

/// A compiled database, and the properties of what was looked up last.
pub struct Hwdb {
    trie: Trie,
    pub(crate) st: FileStat,
    /// In the order in which they were found.
    properties: IndexMap<Vec<u8>, TrieValueEntry>,
    properties_iterator: usize,
    properties_modified: bool,
}

fn open_bin(path: &str) -> Result<OwnedFd> {
    log_debug!("Trying to open \"{path}\"...");
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    open(&*path_to_bytes(path), flags, Mode::empty())
}

impl Hwdb {
    /// Opens the database of the system.
    pub fn new() -> Result<Self> {
        for path in HWDB_BIN_PATHS {
            match open_bin(path) {
                Ok(fd) => return Self::from_fd(&fd, path),
                Err(Errno::ENOENT) => {}
                Err(e) => return Err(log_debug_errno!(e, "Failed to open {path}")),
            }
        }
        Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::ENOENT,
            "hwdb.bin does not exist, please run 'systemd-hwdb update'."
        ))
    }

    /// The path may come from `path_from_bytes()`.
    pub fn new_from_path(path: &str) -> Result<Self> {
        if path.is_empty() {
            return Err(Errno::EINVAL);
        }
        let fd = open_bin(path).map_err(|e| log_debug_errno!(e, "Failed to open {path}"))?;
        Self::from_fd(&fd, path)
    }

    fn from_fd(fd: &OwnedFd, path: &str) -> Result<Self> {
        let st = fstat(fd).map_err(|e| log_debug_errno!(e, "Failed to stat {path}"))?;
        if st.st_size < TRIE_HEADER_SIZE as libc::off_t {
            return Err(log_full_synthetic!(
                LOG_DEBUG,
                Errno::EIO,
                "File {path} is too short."
            ));
        }
        let len = usize::try_from(st.st_size)
            .ok()
            .and_then(NonZeroUsize::new)
            .ok_or_else(|| {
                log_full_synthetic!(LOG_DEBUG, Errno::EFBIG, "File {path} is too long.")
            })?;

        // SAFETY: a new mapping, where the kernel sees fit.
        let addr = unsafe { mmap(None, len, ProtFlags::PROT_READ, MapFlags::MAP_SHARED, fd, 0) }
            .map_err(|e| log_debug_errno!(e, "Failed to map {path}"))?;
        let map = Map { addr, len };

        let head = TrieHeader::read(map.data())
            .filter(|h| h.file_size == len.get() as u64)
            .ok_or_else(|| {
                log_full_synthetic!(
                    LOG_DEBUG,
                    Errno::EINVAL,
                    "Failed to recognize the format of {path}."
                )
            })?;

        log_debug!("=== trie on-disk ===");
        log_debug!("tool version:          {}", head.tool_version);
        log_debug!("file size:        {:8} bytes", st.st_size);
        log_debug!("header size       {:8} bytes", head.header_size);
        log_debug!("strings           {:8} bytes", head.strings_len);
        log_debug!("nodes             {:8} bytes", head.nodes_len);

        Ok(Self {
            trie: Trie { map, head },
            st,
            properties: IndexMap::new(),
            properties_iterator: 0,
            properties_modified: false,
        })
    }

    fn add_properties(&mut self, node: &Node) -> Result {
        for i in 0..node.values_count {
            let entry = self.trie.node_value(node, i).ok_or(Errno::EBADMSG)?;
            self.add_property(entry)?;
        }
        Ok(())
    }

    fn add_property(&mut self, entry: TrieValueEntry) -> Result {
        let key = self.trie.string(entry.key_off).ok_or(Errno::EBADMSG)?;

        // Future extensions might use other prefixes.
        let Some(key) = key.strip_prefix(b" ") else {
            return Ok(());
        };

        if self.trie.head.value_entry_size >= TRIE_VALUE_ENTRY2_SIZE as u64
            && let Some(old) = self.properties.get(key)
        {
            // Without priorities, i.e. in version 2 of the format, the best guess is that files were added in the order
            // of priority. The paths say nothing, /usr/lib would sort after /etc.
            let lower = if entry.file_priority == 0 {
                (entry.filename_off, entry.line_number) < (old.filename_off, old.line_number)
            } else {
                (entry.file_priority, entry.line_number) < (old.file_priority, old.line_number)
            };
            if lower {
                return Ok(());
            }
        }

        self.properties.insert(key.to_vec(), entry);
        self.properties_modified = true;
        Ok(())
    }

    /// Adds the properties of all patterns below `node` that match. The first `p` characters of its prefix are part
    /// of `buf` or were compared already.
    fn trie_fnmatch(
        &mut self,
        node: &Node,
        p: usize,
        buf: &mut LineBuf,
        search: &CStr,
        depth: usize,
    ) -> Result {
        if depth >= HWDB_RECURSION_MAX {
            return Err(Errno::EBADMSG);
        }

        let prefix = self
            .trie
            .string(node.prefix_off)
            .and_then(|s| s.get(p..))
            .ok_or(Errno::EBADMSG)?;
        let len = prefix.len();
        if !buf.add(prefix) {
            return Err(Errno::EINVAL);
        }

        for i in 0..node.children_count {
            let (c, off) = self.trie.node_child(node, i).ok_or(Errno::EBADMSG)?;
            buf.add(&[c]);
            let child = self.trie.node_from_off(off).ok_or(Errno::EBADMSG)?;
            self.trie_fnmatch(&child, 0, buf, search, depth + 1)?;
            buf.rem(1);
        }

        if node.values_count != 0 && buf.fnmatch(search).ok_or(Errno::EBADMSG)? {
            self.add_properties(node)?;
        }

        buf.rem(len);
        Ok(())
    }

    fn trie_search(&mut self, search: &CStr) -> Result {
        let at = |i: usize| search.to_bytes_with_nul()[i];
        let tail = |i: usize| &search[i..];
        let mut buf = LineBuf::default();
        let mut i = 0;

        let mut node = self
            .trie
            .node_from_off(self.trie.head.nodes_root_off)
            .ok_or(Errno::EBADMSG)?;
        loop {
            if node.prefix_off != 0 {
                let prefix = self.trie.string(node.prefix_off).ok_or(Errno::EBADMSG)?;
                for (p, c) in prefix.iter().enumerate() {
                    if b"*?[".contains(c) {
                        return self.trie_fnmatch(&node, p, &mut buf, tail(i + p), 0);
                    }
                    if *c != at(i + p) {
                        return Ok(());
                    }
                }
                i += prefix.len();
            }

            for c in *b"*?[" {
                if let Some(child) = self.trie.node_lookup(&node, c) {
                    buf.add(&[c]);
                    self.trie_fnmatch(&child, 0, &mut buf, tail(i), 0)?;
                    buf.rem(1);
                }
            }

            if at(i) == 0 {
                return self.add_properties(&node);
            }
            match self.trie.node_lookup(&node, at(i)) {
                Some(child) => node = child,
                None => return Ok(()),
            }
            i += 1;
        }
    }

    fn properties_prepare(&mut self, modalias: &[u8]) -> Result {
        let modalias = CString::new(modalias).ok().ok_or(Errno::EINVAL)?;
        self.properties.clear();
        self.properties_modified = true;
        self.trie_search(&modalias)
    }

    /// The value of one property, `ENOENT` if there is none.
    pub fn get(&mut self, modalias: impl AsRef<[u8]>, key: impl AsRef<[u8]>) -> Result<&[u8]> {
        self.get_cstr(modalias, key).map(CStr::to_bytes)
    }

    /// Like [`Hwdb::get`]. The string is in the mapped file, so it stays where it is until the database is closed.
    pub fn get_cstr(&mut self, modalias: impl AsRef<[u8]>, key: impl AsRef<[u8]>) -> Result<&CStr> {
        self.properties_prepare(modalias.as_ref())?;
        let entry = self.properties.get(key.as_ref()).ok_or(Errno::ENOENT)?;
        self.trie.cstr(entry.value_off).ok_or(Errno::EBADMSG)
    }

    /// Looks up the properties that [`Hwdb::enumerate`] returns.
    pub fn seek(&mut self, modalias: impl AsRef<[u8]>) -> Result {
        self.properties_prepare(modalias.as_ref())?;
        self.properties_modified = false;
        self.properties_iterator = 0;
        Ok(())
    }

    /// The next key and value, `None` after the last one, `EAGAIN` without a [`Hwdb::seek`].
    pub fn enumerate(&mut self) -> Result<Option<(&[u8], &[u8])>> {
        let property = self.enumerate_cstr()?;
        Ok(property.map(|(key, value)| (key.to_bytes(), value.to_bytes())))
    }

    /// Like [`Hwdb::enumerate`]. The strings are in the mapped file, so they stay where they are until the database is closed.
    pub fn enumerate_cstr(&mut self) -> Result<Option<(&CStr, &CStr)>> {
        if self.properties_modified {
            return Err(Errno::EAGAIN);
        }
        let Some((_, entry)) = self.properties.get_index(self.properties_iterator) else {
            return Ok(None);
        };
        self.properties_iterator += 1;
        // There is a space in front of the key, see add_property().
        let key = self.trie.cstr(entry.key_off + 1).ok_or(Errno::EBADMSG)?;
        let value = self.trie.cstr(entry.value_off).ok_or(Errno::EBADMSG)?;
        Ok(Some((key, value)))
    }

    /// `SD_HWDB_FOREACH_PROPERTY()`: keys and values as text, as far as the database can be read.
    pub fn properties(&mut self, modalias: impl AsRef<[u8]>) -> Vec<(String, String)> {
        let text = |s: &[u8]| String::from_utf8_lossy(s).into_owned();
        let mut properties = Vec::new();
        if self.seek(modalias).is_ok() {
            while let Ok(Some((key, value))) = self.enumerate() {
                properties.push((text(key), text(value)));
            }
        }
        properties
    }
}

#[cfg(test)]
#[path = "tests/sd_hwdb.rs"]
mod tests;
