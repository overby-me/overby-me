//! The file format, <https://systemd.io/JOURNAL_FILE_FORMAT>. All integers are little endian.

use sd_basic::id128::Id128;

use crate::mmap_cache::Mapped;

/// Not to be made smaller than the largest coredump, `JOURNAL_SIZE_MAX` in coredump's configuration.
pub const ENTRY_SIZE_MAX: u64 = 1024 * 1024 * 770;
pub const ENTRY_SIZE_UNPRIV_MAX: u64 = 1024 * 1024 * 32;
pub const DATA_SIZE_MAX: u64 = 1024 * 1024 * 768;

/// The maximum number of fields in an entry
pub const ENTRY_FIELD_COUNT_MAX: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ObjectType {
    /// Also serves as "any type" or "additional category".
    Unused,
    Data,
    Field,
    Entry,
    DataHashTable,
    FieldHashTable,
    EntryArray,
    Tag,
}

pub const OBJECT_TYPE_MAX: usize = ObjectType::Tag as usize + 1;

impl ObjectType {
    pub fn from_u8(t: u8) -> Option<Self> {
        Some(match t {
            0 => Self::Unused,
            1 => Self::Data,
            2 => Self::Field,
            3 => Self::Entry,
            4 => Self::DataHashTable,
            5 => Self::FieldHashTable,
            6 => Self::EntryArray,
            7 => Self::Tag,
            _ => return None,
        })
    }
}

pub const OBJECT_COMPRESSED_XZ: u8 = 1 << 0;
pub const OBJECT_COMPRESSED_LZ4: u8 = 1 << 1;
pub const OBJECT_COMPRESSED_ZSTD: u8 = 1 << 2;
pub const OBJECT_COMPRESSED_MASK: u8 =
    OBJECT_COMPRESSED_XZ | OBJECT_COMPRESSED_LZ4 | OBJECT_COMPRESSED_ZSTD;

pub const OBJECT_HEADER_SIZE: u64 = 16;
pub const DATA_OBJECT_SIZE: u64 = 72;
pub const DATA_REGULAR_PAYLOAD: u64 = 64;
pub const DATA_COMPACT_PAYLOAD: u64 = 72;
pub const FIELD_OBJECT_SIZE: u64 = 40;
pub const ENTRY_OBJECT_SIZE: u64 = 64;
pub const HASH_TABLE_OBJECT_SIZE: u64 = 16;
pub const HASH_ITEM_SIZE: u64 = 16;
pub const ENTRY_ARRAY_OBJECT_SIZE: u64 = 24;
pub const TAG_OBJECT_SIZE: u64 = 64;
pub const TAG_LENGTH: usize = 256 / 8;

/// An object of a journal file: a handle, the object itself is in the file. It stays readable for as
/// long as the handle exists, there is no need for upstream's care about later calls that invalidate it.
#[derive(Clone, Debug)]
pub struct Object {
    pub map: Mapped,
    /// Where it is in the file.
    pub offset: u64,
    /// Whether the file is in compact mode.
    pub compact: bool,
}

macro_rules! object_fields {
    ($($get:ident $set:ident @ $at:expr;)*) => { impl Object { $(
        pub fn $get(&self) -> u64 { self.map.u64($at) }
        pub fn $set(&self, v: u64) { self.map.set_u64($at, v) }
    )* } };
}

object_fields! {
    size set_size @ 8;
    data_hash set_data_hash @ 16;
    data_next_hash_offset set_data_next_hash_offset @ 24;
    data_next_field_offset set_data_next_field_offset @ 32;
    data_entry_offset set_data_entry_offset @ 40;
    data_entry_array_offset set_data_entry_array_offset @ 48;
    data_n_entries set_data_n_entries @ 56;
    field_hash set_field_hash @ 16;
    field_next_hash_offset set_field_next_hash_offset @ 24;
    field_head_data_offset set_field_head_data_offset @ 32;
    entry_seqnum set_entry_seqnum @ 16;
    entry_realtime set_entry_realtime @ 24;
    entry_monotonic set_entry_monotonic @ 32;
    entry_xor_hash set_entry_xor_hash @ 56;
    entry_array_next_entry_array_offset set_entry_array_next_entry_array_offset @ 16;
    tag_seqnum set_tag_seqnum @ 16;
    tag_epoch set_tag_epoch @ 24;
}

impl Object {
    pub fn type_raw(&self) -> u8 {
        self.map.u8(0)
    }

    /// Of an object that journal_file_move_to_object() has checked, `Unused` else.
    pub fn type_(&self) -> ObjectType {
        ObjectType::from_u8(self.type_raw()).unwrap_or(ObjectType::Unused)
    }

    pub fn flags(&self) -> u8 {
        self.map.u8(1)
    }

    pub fn set_flags(&self, flags: u8) {
        self.map.set_u8(1, flags);
    }

    pub fn data_payload_offset(&self) -> u64 {
        if self.compact {
            DATA_COMPACT_PAYLOAD
        } else {
            DATA_REGULAR_PAYLOAD
        }
    }

    /// Of a data object, compressed if [`flags`](Self::flags) say so.
    pub fn data_payload(&self) -> &[u8] {
        let at = self.data_payload_offset() as usize;
        self.map.bytes(at, self.map.len().saturating_sub(at))
    }

    /// Of a data object in a file in compact mode.
    pub fn data_tail_entry_array_offset(&self) -> u32 {
        self.map.u32(64)
    }

    pub fn set_data_tail_entry_array_offset(&self, v: u32) {
        self.map.set_u32(64, v);
    }

    pub fn data_tail_entry_array_n_entries(&self) -> u32 {
        self.map.u32(68)
    }

    pub fn set_data_tail_entry_array_n_entries(&self, v: u32) {
        self.map.set_u32(68, v);
    }

    pub fn field_payload(&self) -> &[u8] {
        let at = FIELD_OBJECT_SIZE as usize;
        self.map.bytes(at, self.map.len().saturating_sub(at))
    }

    pub fn entry_boot_id(&self) -> Id128 {
        Id128::from_bytes(self.map.array(40))
    }

    pub fn set_entry_boot_id(&self, id: Id128) {
        self.map.write(40, &id.bytes);
    }

    pub fn entry_item_size(&self) -> u64 {
        if self.compact { 4 } else { 16 }
    }

    /// The number of items in an entry, 0 if this is not an entry.
    pub fn entry_n_items(&self) -> u64 {
        if self.type_() != ObjectType::Entry {
            return 0;
        }
        self.size().saturating_sub(ENTRY_OBJECT_SIZE) / self.entry_item_size()
    }

    pub fn entry_item_object_offset(&self, i: u64) -> u64 {
        let at = (ENTRY_OBJECT_SIZE + i * self.entry_item_size()) as usize;
        if self.compact {
            self.map.u32(at).into()
        } else {
            self.map.u64(at)
        }
    }

    /// Of an entry in a file that is not in compact mode.
    pub fn entry_item_hash(&self, i: u64) -> u64 {
        self.map.u64((ENTRY_OBJECT_SIZE + i * 16 + 8) as usize)
    }

    /// `hash` is not stored in compact mode.
    pub fn set_entry_item(&self, i: u64, object_offset: u64, hash: u64) {
        let at = (ENTRY_OBJECT_SIZE + i * self.entry_item_size()) as usize;
        if self.compact {
            self.map.set_u32(at, object_offset as u32);
        } else {
            self.map.set_u64(at, object_offset);
            self.map.set_u64(at + 8, hash);
        }
    }

    pub fn hash_table_n_items(&self) -> u64 {
        if !matches!(
            self.type_(),
            ObjectType::DataHashTable | ObjectType::FieldHashTable
        ) {
            return 0;
        }
        self.size().saturating_sub(HASH_TABLE_OBJECT_SIZE) / HASH_ITEM_SIZE
    }

    pub fn entry_array_item_size(&self) -> u64 {
        if self.compact { 4 } else { 8 }
    }

    /// The number of slots in an entry array, 0 if this is not an entry array.
    pub fn entry_array_n_items(&self) -> u64 {
        if self.type_() != ObjectType::EntryArray {
            return 0;
        }
        self.size().saturating_sub(ENTRY_ARRAY_OBJECT_SIZE) / self.entry_array_item_size()
    }

    pub fn entry_array_item(&self, i: u64) -> u64 {
        let at = (ENTRY_ARRAY_OBJECT_SIZE + i * self.entry_array_item_size()) as usize;
        if self.compact {
            self.map.u32(at).into()
        } else {
            self.map.u64(at)
        }
    }

    pub fn set_entry_array_item(&self, i: u64, v: u64) {
        let at = (ENTRY_ARRAY_OBJECT_SIZE + i * self.entry_array_item_size()) as usize;
        if self.compact {
            self.map.set_u32(at, v as u32)
        } else {
            self.map.set_u64(at, v)
        }
    }

    pub fn tag_tag(&self) -> [u8; TAG_LENGTH] {
        self.map.array(32)
    }

    pub fn set_tag_tag(&self, tag: &[u8; TAG_LENGTH]) {
        self.map.write(32, tag);
    }
}

/// The items of a hash table, without the header of its object.
#[derive(Clone, Debug)]
pub struct HashTable(pub Mapped);

impl HashTable {
    pub fn head_hash_offset(&self, i: u64) -> u64 {
        self.0.u64((i * HASH_ITEM_SIZE) as usize)
    }

    pub fn set_head_hash_offset(&self, i: u64, v: u64) {
        self.0.set_u64((i * HASH_ITEM_SIZE) as usize, v);
    }

    pub fn tail_hash_offset(&self, i: u64) -> u64 {
        self.0.u64((i * HASH_ITEM_SIZE + 8) as usize)
    }

    pub fn set_tail_hash_offset(&self, i: u64, v: u64) {
        self.0.set_u64((i * HASH_ITEM_SIZE + 8) as usize, v);
    }
}

pub const STATE_OFFLINE: u8 = 0;
pub const STATE_ONLINE: u8 = 1;
pub const STATE_ARCHIVED: u8 = 2;
pub const STATE_MAX: u8 = 3;

pub const HEADER_INCOMPATIBLE_COMPRESSED_XZ: u32 = 1 << 0;
pub const HEADER_INCOMPATIBLE_COMPRESSED_LZ4: u32 = 1 << 1;
pub const HEADER_INCOMPATIBLE_KEYED_HASH: u32 = 1 << 2;
pub const HEADER_INCOMPATIBLE_COMPRESSED_ZSTD: u32 = 1 << 3;
pub const HEADER_INCOMPATIBLE_COMPACT: u32 = 1 << 4;
pub const HEADER_INCOMPATIBLE_ANY: u32 = HEADER_INCOMPATIBLE_COMPRESSED_XZ
    | HEADER_INCOMPATIBLE_COMPRESSED_LZ4
    | HEADER_INCOMPATIBLE_KEYED_HASH
    | HEADER_INCOMPATIBLE_COMPRESSED_ZSTD
    | HEADER_INCOMPATIBLE_COMPACT;

pub const HEADER_COMPATIBLE_SEALED: u32 = 1 << 0;
/// The tail_entry_boot_id field of the header is only ever refreshed when an entry is appended.
pub const HEADER_COMPATIBLE_TAIL_ENTRY_BOOT_ID: u32 = 1 << 1;
pub const HEADER_COMPATIBLE_SEALED_CONTINUOUS: u32 = 1 << 2;
pub const HEADER_COMPATIBLE_ANY: u32 = HEADER_COMPATIBLE_SEALED
    | HEADER_COMPATIBLE_TAIL_ENTRY_BOOT_ID
    | HEADER_COMPATIBLE_SEALED_CONTINUOUS;

pub const HEADER_SIGNATURE: &[u8; 8] = b"LPKSHHRH";
pub const HEADER_SIZE: u64 = 272;

/// The header of a file. Fields that later versions added are only there if
/// [`contains`](Self::contains) says so.
#[derive(Clone, Debug)]
pub struct Header(pub Mapped);

macro_rules! header_fields {
    (u64 { $($get:ident $set:ident $end:ident @ $at:expr;)* } u32 { $($get32:ident $set32:ident $end32:ident @ $at32:expr;)* } id { $($get_id:ident $set_id:ident @ $at_id:expr;)* }) => { impl Header {
        $(
            pub const $end: u64 = $at + 8;
            pub fn $get(&self) -> u64 { self.0.u64($at) }
            pub fn $set(&self, v: u64) { self.0.set_u64($at, v) }
        )*
        $(
            pub const $end32: u64 = $at32 + 4;
            pub fn $get32(&self) -> u32 { self.0.u32($at32) }
            pub fn $set32(&self, v: u32) { self.0.set_u32($at32, v) }
        )*
        $(
            pub fn $get_id(&self) -> Id128 { Id128::from_bytes(self.0.array($at_id)) }
            pub fn $set_id(&self, id: Id128) { self.0.write($at_id, &id.bytes) }
        )*
    } };
}

header_fields! {
    u64 {
    header_size set_header_size HEADER_SIZE @ 88;
    arena_size set_arena_size ARENA_SIZE @ 96;
    data_hash_table_offset set_data_hash_table_offset DATA_HASH_TABLE_OFFSET @ 104;
    data_hash_table_size set_data_hash_table_size DATA_HASH_TABLE_SIZE @ 112;
    field_hash_table_offset set_field_hash_table_offset FIELD_HASH_TABLE_OFFSET @ 120;
    field_hash_table_size set_field_hash_table_size FIELD_HASH_TABLE_SIZE @ 128;
    tail_object_offset set_tail_object_offset TAIL_OBJECT_OFFSET @ 136;
    n_objects set_n_objects N_OBJECTS @ 144;
    n_entries set_n_entries N_ENTRIES @ 152;
    tail_entry_seqnum set_tail_entry_seqnum TAIL_ENTRY_SEQNUM @ 160;
    head_entry_seqnum set_head_entry_seqnum HEAD_ENTRY_SEQNUM @ 168;
    entry_array_offset set_entry_array_offset ENTRY_ARRAY_OFFSET @ 176;
    head_entry_realtime set_head_entry_realtime HEAD_ENTRY_REALTIME @ 184;
    tail_entry_realtime set_tail_entry_realtime TAIL_ENTRY_REALTIME @ 192;
    tail_entry_monotonic set_tail_entry_monotonic TAIL_ENTRY_MONOTONIC @ 200;
    n_data set_n_data N_DATA @ 208;
    n_fields set_n_fields N_FIELDS @ 216;
    n_tags set_n_tags N_TAGS @ 224;
    n_entry_arrays set_n_entry_arrays N_ENTRY_ARRAYS @ 232;
    data_hash_chain_depth set_data_hash_chain_depth DATA_HASH_CHAIN_DEPTH @ 240;
    field_hash_chain_depth set_field_hash_chain_depth FIELD_HASH_CHAIN_DEPTH @ 248;
    tail_entry_offset set_tail_entry_offset TAIL_ENTRY_OFFSET @ 264;
    }
    u32 {
    compatible_flags set_compatible_flags COMPATIBLE_FLAGS @ 8;
    incompatible_flags set_incompatible_flags INCOMPATIBLE_FLAGS @ 12;
    tail_entry_array_offset set_tail_entry_array_offset TAIL_ENTRY_ARRAY_OFFSET @ 256;
    tail_entry_array_n_entries set_tail_entry_array_n_entries TAIL_ENTRY_ARRAY_N_ENTRIES @ 260;
    }
    id {
    file_id set_file_id @ 24;
    machine_id set_machine_id @ 40;
    tail_entry_boot_id set_tail_entry_boot_id @ 56;
    seqnum_id set_seqnum_id @ 72;
    }
}

impl Header {
    /// `JOURNAL_HEADER_CONTAINS()`: whether the file has a field, given as e.g. [`Header::N_DATA`].
    pub fn contains(&self, end: u64) -> bool {
        self.header_size() >= end
    }

    pub fn signature(&self) -> [u8; 8] {
        self.0.array(0)
    }

    pub const STATE: usize = 16;

    pub fn state(&self) -> u8 {
        self.0.u8(Self::STATE)
    }

    pub fn set_state(&self, state: u8) {
        self.0.set_u8(Self::STATE, state);
    }

    pub fn sealed(&self) -> bool {
        self.compatible_flags() & HEADER_COMPATIBLE_SEALED != 0
    }

    pub fn sealed_continuous(&self) -> bool {
        self.compatible_flags() & HEADER_COMPATIBLE_SEALED_CONTINUOUS != 0
    }

    /// `JOURNAL_HEADER_TAIL_ENTRY_BOOT_ID()`
    pub fn has_tail_entry_boot_id(&self) -> bool {
        self.compatible_flags() & HEADER_COMPATIBLE_TAIL_ENTRY_BOOT_ID != 0
    }

    pub fn compressed_xz(&self) -> bool {
        self.incompatible_flags() & HEADER_INCOMPATIBLE_COMPRESSED_XZ != 0
    }

    pub fn compressed_lz4(&self) -> bool {
        self.incompatible_flags() & HEADER_INCOMPATIBLE_COMPRESSED_LZ4 != 0
    }

    pub fn compressed_zstd(&self) -> bool {
        self.incompatible_flags() & HEADER_INCOMPATIBLE_COMPRESSED_ZSTD != 0
    }

    pub fn keyed_hash(&self) -> bool {
        self.incompatible_flags() & HEADER_INCOMPATIBLE_KEYED_HASH != 0
    }

    pub fn compact(&self) -> bool {
        self.incompatible_flags() & HEADER_INCOMPATIBLE_COMPACT != 0
    }
}
