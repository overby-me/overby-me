//! Sequences of tag, length and value, as DHCP has them for options and what is nested in them.

use std::collections::BTreeMap;

use sd_basic::{Errno, Result};
use sd_varlink::json::{self, DispatchFlags, Value, VariantType};

pub const TLV_TAG_PAD: u32 = 0;
pub const TLV_TAG_END: u32 = 0xff;

const TLV_MAX_ENTRIES: usize = 4096;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct TlvFlags: u32 {
        const TAG_U8 = 1 << 0;
        const TAG_U16 = 1 << 1;
        const TAG_U32 = 1 << 2;
        const LENGTH_U8 = 1 << 3;
        const LENGTH_U16 = 1 << 4;
        const LENGTH_U32 = 1 << 5;
        /// The tag 0 is padding, and has no length.
        const PAD = 1 << 6;
        /// The tag 0xff ends the sequence.
        const END = 1 << 7;
        /// `build()` puts such a tag at the end.
        const APPEND_END = 1 << 8;
        /// `get_alloc()` joins the entries of a tag, and `append()` splits what is too long for one.
        const MERGE = 1 << 9;

        /// The options of DHCPv4.
        const DHCP4 = Self::TAG_U8.bits() | Self::LENGTH_U8.bits() | Self::PAD.bits() | Self::END.bits()
            | Self::APPEND_END.bits() | Self::MERGE.bits();
        /// What the options 43 and 82 of DHCPv4 contain, and those within 125. Neither padding nor an end belongs there, but
        /// some implementations send them.
        const DHCP4_SUBOPTION = Self::TAG_U8.bits() | Self::LENGTH_U8.bits() | Self::PAD.bits() | Self::END.bits();
        /// The options 124 and 125 of DHCPv4, whose tag is an enterprise number.
        const DHCP4_VENDOR_IDENTIFYING_OPTION = Self::TAG_U32.bits() | Self::LENGTH_U8.bits() | Self::MERGE.bits();
    }
}

impl TlvFlags {
    fn tag_size(self) -> usize {
        if self.contains(Self::TAG_U8) {
            1
        } else if self.contains(Self::TAG_U16) {
            2
        } else {
            4
        }
    }

    fn length_size(self) -> usize {
        if self.contains(Self::LENGTH_U8) {
            1
        } else if self.contains(Self::LENGTH_U16) {
            2
        } else {
            4
        }
    }

    fn is_special(self, tag: u32) -> bool {
        (self.contains(Self::PAD) && tag == TLV_TAG_PAD)
            || (self.contains(Self::END) && tag == TLV_TAG_END)
    }
}

fn max_of_size(size: usize) -> usize {
    match size {
        1 => u8::MAX.into(),
        2 => u16::MAX.into(),
        _ => u32::MAX as usize,
    }
}

/// Takes a number of `size` bytes, at most 4.
fn take_be(buf: &mut &[u8], size: usize) -> Result<u32> {
    let (n, rest) = buf.split_at_checked(size).ok_or(Errno::EBADMSG)?;
    *buf = rest;
    Ok(n.iter().fold(0, |n, b| n << 8 | u32::from(*b)))
}

fn push_be(buf: &mut Vec<u8>, size: usize, n: u32) {
    buf.extend(n.to_be_bytes().iter().skip(4 - size));
}

/// `TLV`. The entries of a tag keep their order, the tags are sorted.
#[derive(Clone, Debug)]
pub struct Tlv {
    flags: TlvFlags,
    n_entries: usize,
    entries: BTreeMap<u32, Vec<Vec<u8>>>,
}

impl Tlv {
    /// The flags need one size for the tag and one for the length.
    pub fn new(flags: TlvFlags) -> Self {
        let tag = flags & (TlvFlags::TAG_U8 | TlvFlags::TAG_U16 | TlvFlags::TAG_U32);
        let length = flags & (TlvFlags::LENGTH_U8 | TlvFlags::LENGTH_U16 | TlvFlags::LENGTH_U32);
        debug_assert!(
            tag.bits().is_power_of_two() && length.bits().is_power_of_two(),
            "one size for the tag and one for the length"
        );
        debug_assert!(
            !flags.intersects(TlvFlags::PAD | TlvFlags::END) || tag == TlvFlags::TAG_U8,
            "padding and the end are tags of one byte"
        );
        debug_assert!(
            !flags.contains(TlvFlags::APPEND_END) || flags.contains(TlvFlags::END),
            "an end can only be appended if there is such a tag"
        );
        Self {
            flags,
            n_entries: 0,
            entries: BTreeMap::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `tlv_done()`
    pub fn clear(&mut self) {
        self.entries.clear();
        self.n_entries = 0;
    }

    /// All tags with their entries, in the order of the tags.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &[Vec<u8>])> {
        self.entries
            .iter()
            .map(|(tag, entries)| (*tag, entries.as_slice()))
    }

    pub fn get_all(&self, tag: u32) -> Option<&[Vec<u8>]> {
        self.entries.get(&tag).map(Vec::as_slice)
    }

    pub fn contains(&self, tag: u32) -> bool {
        self.entries.contains_key(&tag)
    }

    /// The first entry of that length.
    pub fn get_full(&self, tag: u32, length: usize) -> Result<&[u8]> {
        let mut entries = self.get_all(tag).unwrap_or_default().iter();
        entries
            .find(|e| e.len() == length)
            .map(Vec::as_slice)
            .ok_or(Errno::ENODATA)
    }

    /// The first entry.
    pub fn get(&self, tag: u32) -> Result<&[u8]> {
        self.get_all(tag)
            .and_then(|e| e.first())
            .map(Vec::as_slice)
            .ok_or(Errno::ENODATA)
    }

    /// All entries joined with [`TlvFlags::MERGE`], otherwise the first one.
    pub fn get_alloc(&self, tag: u32) -> Result<Vec<u8>> {
        if self.flags.contains(TlvFlags::MERGE) {
            self.get_all(tag).map(<[_]>::concat).ok_or(Errno::ENODATA)
        } else {
            self.get(tag).map(<[_]>::to_vec)
        }
    }

    pub fn remove(&mut self, tag: u32) {
        if let Some(entries) = self.entries.remove(&tag) {
            self.n_entries -= entries.len();
        }
    }

    fn append_impl(&mut self, tag: u32, data: &[u8]) -> Result {
        if self.n_entries >= TLV_MAX_ENTRIES {
            return Err(Errno::E2BIG);
        }
        self.entries.entry(tag).or_default().push(data.to_vec());
        self.n_entries += 1;
        Ok(())
    }

    /// If this fails for data that has to be split, some of it may have been added.
    pub fn append(&mut self, tag: u32, data: &[u8]) -> Result {
        if tag as usize > max_of_size(self.flags.tag_size()) || self.flags.is_special(tag) {
            return Err(Errno::EINVAL);
        }
        let max_length = max_of_size(self.flags.length_size());
        if data.len() <= max_length {
            return self.append_impl(tag, data);
        }
        if !self.flags.contains(TlvFlags::MERGE) {
            return Err(Errno::EINVAL);
        }
        data.chunks(max_length)
            .try_for_each(|chunk| self.append_impl(tag, chunk))
    }

    /// If this fails, some of the entries may have been added.
    pub fn append_tlv(&mut self, source: &Tlv) -> Result {
        source
            .iter()
            .try_for_each(|(tag, entries)| entries.iter().try_for_each(|e| self.append(tag, e)))
    }

    /// Adds to what is there. If this fails, some of the entries may have been added.
    pub fn parse(&mut self, mut buf: &[u8]) -> Result {
        while !buf.is_empty() {
            let tag = take_be(&mut buf, self.flags.tag_size())?;
            if self.flags.contains(TlvFlags::PAD) && tag == TLV_TAG_PAD {
                continue;
            }
            if self.flags.contains(TlvFlags::END) && tag == TLV_TAG_END {
                break;
            }
            let length = take_be(&mut buf, self.flags.length_size())?;
            let (data, rest) = buf
                .split_at_checked(length as usize)
                .ok_or(Errno::EBADMSG)?;
            self.append_impl(tag, data)?;
            buf = rest;
        }
        Ok(())
    }

    /// How long the result of `build()` is.
    pub fn size(&self) -> usize {
        let header = self.flags.tag_size() + self.flags.length_size();
        let entries: usize = self
            .entries
            .values()
            .flatten()
            .map(|e| header + e.len())
            .sum();
        entries + usize::from(self.flags.contains(TlvFlags::APPEND_END))
    }

    pub fn build(&self) -> Result<Vec<u8>> {
        let (tag_size, length_size) = (self.flags.tag_size(), self.flags.length_size());
        let mut buf = Vec::with_capacity(self.size());
        for (tag, entries) in self.iter() {
            for e in entries {
                if e.len() > max_of_size(length_size) {
                    return Err(Errno::EINVAL);
                }
                push_be(&mut buf, tag_size, tag);
                push_be(&mut buf, length_size, e.len() as u32);
                buf.extend_from_slice(e);
            }
        }
        if self.flags.contains(TlvFlags::APPEND_END) {
            buf.push(TLV_TAG_END as u8);
        }
        Ok(buf)
    }

    /// An array of objects, or null if there is nothing.
    pub fn build_json(&self) -> Value {
        if self.is_empty() {
            return Value::Null;
        }
        self.iter()
            .flat_map(|(tag, entries)| entries.iter().map(move |e| (tag, e)))
            .map(|(tag, e)| {
                json::Builder::new()
                    .unsigned("tag", tag)
                    .hex("data", e)
                    .build()
            })
            .collect()
    }

    /// Adds to what is there, as `parse()`.
    pub fn parse_json(&mut self, v: &Value) -> Result {
        #[derive(Default)]
        struct Param {
            tag: u32,
            data: Vec<u8>,
        }
        static TABLE: &[json::DispatchField<Param>] = sd_varlink::dispatch_table! { Param;
            "tag",  _,                   json::dispatch_uint32, tag,  json::MANDATORY;
            "data", VariantType::String, json::dispatch_unhex,  data, json::MANDATORY;
        };
        for e in v.as_array().into_iter().flatten() {
            let mut p = Param::default();
            json::dispatch(e, TABLE, DispatchFlags::ALLOW_EXTENSIONS, &mut p)?;
            self.append(p.tag, &p.data)?;
        }
        Ok(())
    }
}
