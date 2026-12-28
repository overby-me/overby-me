//! `src/libsystemd/sd-hwdb/hwdb-internal.h`: the format of hwdb.bin, which is little endian on every architecture.

use sd_basic::config::UDEVLIBEXECDIR;
use sd_basic::const_concat;

pub const HWDB_BIN_PATHS: [&str; 4] = [
    "/etc/systemd/hwdb/hwdb.bin",
    "/etc/udev/hwdb.bin",
    "/usr/lib/systemd/hwdb/hwdb.bin",
    const_concat!(UDEVLIBEXECDIR, "/hwdb.bin"),
];

const HWDB_SIG: &[u8; 8] = b"KSLPHHRH";

pub const TRIE_HEADER_SIZE: usize = 80;
pub const TRIE_NODE_SIZE: usize = 24;
pub const TRIE_CHILD_ENTRY_SIZE: usize = 16;
/// The first version of the format knows only key and value.
pub const TRIE_VALUE_ENTRY_SIZE: usize = 16;
pub const TRIE_VALUE_ENTRY2_SIZE: usize = 32;

/// The sizes of the structures are there to allow them to grow. A node is followed by its child entries, which are
/// ordered by character, and those by the value entries.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrieHeader {
    pub tool_version: u64,
    pub file_size: u64,
    pub header_size: u64,
    pub node_size: u64,
    pub child_entry_size: u64,
    pub value_entry_size: u64,
    pub nodes_root_off: u64,
    pub nodes_len: u64,
    pub strings_len: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TrieValueEntry {
    pub key_off: u64,
    pub value_off: u64,
    pub filename_off: u64,
    pub line_number: u32,
    pub file_priority: u16,
}

pub fn read_le64(data: &[u8], off: usize) -> Option<u64> {
    data.get(off..)?
        .first_chunk()
        .map(|b| u64::from_le_bytes(*b))
}

impl TrieHeader {
    /// None if there is something else than a header.
    pub fn read(data: &[u8]) -> Option<Self> {
        let field = |i: usize| read_le64(data, i * 8);
        data.starts_with(HWDB_SIG).then_some(())?;
        Some(Self {
            tool_version: field(1)?,
            file_size: field(2)?,
            header_size: field(3)?,
            node_size: field(4)?,
            child_entry_size: field(5)?,
            value_entry_size: field(6)?,
            nodes_root_off: field(7)?,
            nodes_len: field(8)?,
            strings_len: field(9)?,
        })
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let fields = [
            self.tool_version,
            self.file_size,
            self.header_size,
            self.node_size,
            self.child_entry_size,
            self.value_entry_size,
            self.nodes_root_off,
            self.nodes_len,
            self.strings_len,
        ];
        HWDB_SIG
            .iter()
            .copied()
            .chain(fields.into_iter().flat_map(u64::to_le_bytes))
            .collect()
    }
}

pub fn write_node(out: &mut Vec<u8>, prefix_off: u64, children_count: u8, values_count: u64) {
    out.extend(prefix_off.to_le_bytes());
    out.extend(u64::from(children_count).to_le_bytes());
    out.extend(values_count.to_le_bytes());
}

pub fn write_child_entry(out: &mut Vec<u8>, c: u8, child_off: u64) {
    out.extend(u64::from(c).to_le_bytes());
    out.extend(child_off.to_le_bytes());
}

impl TrieValueEntry {
    /// None if the data ends too early.
    pub fn read(data: &[u8], off: usize, entry_size: u64) -> Option<Self> {
        let mut entry = Self {
            key_off: read_le64(data, off)?,
            value_off: read_le64(data, off + 8)?,
            ..Self::default()
        };
        if entry_size >= TRIE_VALUE_ENTRY2_SIZE as u64 {
            let origin = read_le64(data, off + 24)?;
            entry.filename_off = read_le64(data, off + 16)?;
            entry.line_number = origin as u32;
            entry.file_priority = (origin >> 32) as u16;
        }
        Some(entry)
    }

    pub fn write(&self, out: &mut Vec<u8>, compat: bool) {
        out.extend(self.key_off.to_le_bytes());
        out.extend(self.value_off.to_le_bytes());
        if !compat {
            out.extend(self.filename_off.to_le_bytes());
            out.extend(
                (u64::from(self.line_number) | u64::from(self.file_priority) << 32).to_le_bytes(),
            );
        }
    }
}
