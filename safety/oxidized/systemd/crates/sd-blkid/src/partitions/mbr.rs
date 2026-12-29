//! `pt-mbr.h`: the boot sector of a PC, whose table has four entries. Many others use the same.

use crate::bytes::Fields;

pub(super) const TABLE_AT: usize = 446;

pub(super) const FREEBSD: i32 = 0xa5;
pub(super) const OPENBSD: i32 = 0xa6;
pub(super) const NETBSD: i32 = 0xa9;
pub(super) const UNIXWARE: i32 = 0x63;
pub(super) const SOLARIS_X86: i32 = 0x82;
pub(super) const MINIX: i32 = 0x81;
pub(super) const GPT: u8 = 0xee;

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub boot_indicator: u8,
    pub kind: u8,
    /// In sectors of the device, like the size
    pub start: u32,
    pub size: u32,
}

impl Entry {
    pub fn is_extended(self) -> bool {
        matches!(
            i32::from(self.kind),
            super::EXTENDED_DOS | super::EXTENDED_W95 | super::EXTENDED_LINUX
        )
    }
}

pub(super) fn entries(sector: &[u8]) -> [Entry; 4] {
    std::array::from_fn(|i| {
        let entry = &sector[TABLE_AT + i * 16..][..16];
        Entry {
            boot_indicator: entry[0],
            kind: entry[4],
            start: entry.le32(8),
            size: entry.le32(12),
        }
    })
}

pub(super) fn has_signature(sector: &[u8]) -> bool {
    sector[510..512] == [0x55, 0xaa]
}
