//! `src/boot/device-path-util.c`: chains of nodes that say where something is.
//!
//! A [`DevicePath`] is checked once, when it is made: every node lies in it, and the last one, and only that, is the end. What the firmware
//! has is copied right away.

use alloc::borrow::{Borrow, ToOwned};
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ops::Deref;
use core::{ptr, slice};

use crate::efi::*;
use crate::efi_string::{CStr16, CString16, hexdump, xstr16_to_ascii};
use crate::firmware::{handle_device_path, locate_protocol, take_pool_string};
use crate::proto::device_path::*;

/// `DEVICE_PATH_END_NODE`
pub const DEVICE_PATH_END_NODE: [u8; NODE_HEADER_SIZE] =
    [END_DEVICE_PATH_TYPE, END_ENTIRE_DEVICE_PATH_SUBTYPE, 4, 0];

/// Longer than anything that makes sense.
const DEVICE_PATH_MAX: usize = 1024 * 1024;

#[repr(transparent)]
#[derive(PartialEq, Eq)]
pub struct DevicePath([u8]);

#[derive(Clone, PartialEq, Eq)]
pub struct DevicePathBuf(Vec<u8>);

/// One node, with its header.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Node<'a> {
    /// Where it is in the path.
    pub offset: usize,
    pub bytes: &'a [u8],
}

impl<'a> Node<'a> {
    pub fn Type(self) -> u8 {
        self.bytes[0]
    }

    pub fn SubType(self) -> u8 {
        self.bytes[1]
    }

    pub fn is(self, kind: u8, sub_type: u8) -> bool {
        (self.Type(), self.SubType()) == (kind, sub_type)
    }

    /// What comes after the header.
    pub fn data(self) -> &'a [u8] {
        &self.bytes[NODE_HEADER_SIZE..]
    }

    /// A field of the data. None if the node is too short.
    pub fn field<const N: usize>(self, offset: usize) -> Option<[u8; N]> {
        self.data().get(offset..)?.first_chunk().copied()
    }
}

/// Makes a node.
pub fn node(kind: u8, sub_type: u8, data: &[u8]) -> Result<Vec<u8>> {
    // The length is a 16 bit number.
    let len = u16::try_from(NODE_HEADER_SIZE + data.len()).map_err(|_e| EFI_INVALID_PARAMETER)?;
    let mut node = Vec::with_capacity(usize::from(len));
    node.extend([kind, sub_type]);
    node.extend(len.to_le_bytes());
    node.extend(data);
    Ok(node)
}

impl DevicePath {
    /// `device_path_is_valid()`: the path that `bytes` begin with, if it is well-formed and has its end in there.
    pub fn from_bytes(bytes: &[u8]) -> Option<&Self> {
        let mut at = 0;
        loop {
            let header = bytes.get(at..)?.first_chunk::<NODE_HEADER_SIZE>()?;
            let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
            if len < NODE_HEADER_SIZE || bytes.len() - at < len {
                return None;
            }
            if header[..2] == DEVICE_PATH_END_NODE[..2] {
                let path = &bytes[..at + NODE_HEADER_SIZE];
                // SAFETY: the representation is the same.
                return Some(unsafe { &*(ptr::from_ref(path) as *const Self) });
            }
            at += len;
        }
    }

    /// None for NULL, and for something that is no path.
    ///
    /// # Safety
    ///
    /// `p` is NULL or a path of the firmware that stays as it is for `'a`.
    pub unsafe fn from_ptr<'a>(p: *const c_void) -> Option<&'a Self> {
        if p.is_null() {
            return None;
        }
        let p = p.cast::<u8>();
        let mut at = 0;
        loop {
            // SAFETY: there was no end before, so another node follows.
            let node = unsafe { p.add(at) };
            // SAFETY: as above, and bytes have no alignment.
            let header = unsafe { node.cast::<[u8; NODE_HEADER_SIZE]>().read() };
            let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
            let last = header[..2] == DEVICE_PATH_END_NODE[..2];
            if !last && len < NODE_HEADER_SIZE || at + len > DEVICE_PATH_MAX {
                return None;
            }
            if last {
                // SAFETY: just read.
                let bytes = unsafe { slice::from_raw_parts(p, at + NODE_HEADER_SIZE) };
                // SAFETY: the representation is the same, and every node was looked at.
                return Some(unsafe { &*(ptr::from_ref(bytes) as *const Self) });
            }
            at += len;
        }
    }

    /// For the firmware.
    pub fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr().cast()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Without the end.
    pub fn nodes(&self) -> impl Iterator<Item = Node<'_>> + Clone {
        let mut offset = 0;
        core::iter::from_fn(move || {
            let rest = &self.0[offset..];
            if rest.len() <= NODE_HEADER_SIZE {
                return None;
            }
            let len = usize::from(u16::from_le_bytes([rest[2], rest[3]]));
            let node = Node {
                offset,
                bytes: &rest[..len],
            };
            offset += len;
            Some(node)
        })
    }

    /// The path from the node at `offset` on.
    pub fn tail(&self, offset: usize) -> Option<&Self> {
        Self::from_bytes(self.0.get(offset..)?)
    }
}

impl ToOwned for DevicePath {
    type Owned = DevicePathBuf;

    /// `device_path_dup()`
    fn to_owned(&self) -> DevicePathBuf {
        DevicePathBuf(self.0.to_vec())
    }
}

impl Deref for DevicePathBuf {
    type Target = DevicePath;

    fn deref(&self) -> &DevicePath {
        // SAFETY: the representation is the same, and it was made from nodes.
        unsafe { &*(ptr::from_ref(self.0.as_slice()) as *const DevicePath) }
    }
}

impl Borrow<DevicePath> for DevicePathBuf {
    fn borrow(&self) -> &DevicePath {
        self
    }
}

impl DevicePathBuf {
    /// A path of nodes made by [`node`].
    pub fn from_nodes(nodes: &[&[u8]]) -> Result<Self> {
        let bytes = [&nodes.concat()[..], &DEVICE_PATH_END_NODE].concat();
        match DevicePath::from_bytes(&bytes) {
            Some(path) if path.0.len() == bytes.len() => Ok(path.to_owned()),
            _ => Err(EFI_INVALID_PARAMETER),
        }
    }
}

/// The path of a file on a device.
pub fn make_file_device_path(device: EFI_HANDLE, file: &CStr16) -> Result<DevicePathBuf> {
    let path = handle_device_path(device)?;
    let node = node(
        MEDIA_DEVICE_PATH,
        MEDIA_FILEPATH_DP,
        file.as_bytes_with_nul(),
    )?;
    Ok(device_path_replace_node(&path, None, Some(&node)))
}

/// A path with nothing but a URL.
pub fn make_url_device_path(url: &CStr16) -> Result<DevicePathBuf> {
    let url = xstr16_to_ascii(url).ok_or(EFI_INVALID_PARAMETER)?;
    DevicePathBuf::from_nodes(&[&node(MESSAGING_DEVICE_PATH, MSG_URI_DP, &url)?])
}

/// Without help of the firmware, only names of files look nice.
fn device_path_to_str_internal(dp: &DevicePath) -> CString16 {
    let mut s = CString16::new();
    for node in dp.nodes() {
        // Like in C, not "is it empty": a file with an empty name counts.
        let first = node.offset == 0;
        if node.is(END_DEVICE_PATH_TYPE, END_INSTANCE_DEVICE_PATH_SUBTYPE) {
            s = concat16!(s, if first { "" } else { "\\" }, ",");
        } else if node.is(MEDIA_DEVICE_PATH, MEDIA_FILEPATH_DP) {
            let name: Vec<u16> = node
                .data()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect();
            s = concat16!(s, if first { "" } else { "\\" }, name.as_slice());
        } else {
            let data = node.data();
            s = concat16!(
                s,
                if first { "" } else { "/" },
                format_args!(
                    "Path({},{}{}{})",
                    node.Type(),
                    node.SubType(),
                    if data.is_empty() { "" } else { "," },
                    hexdump(data)
                )
            );
        }
    }
    s
}

pub fn device_path_to_str(dp: &DevicePath) -> Result<CString16> {
    let Ok(to_text) = locate_protocol::<EFI_DEVICE_PATH_TO_TEXT_PROTOCOL>() else {
        return Ok(device_path_to_str_internal(dp));
    };
    // SAFETY: the path has an end.
    let s = unsafe { (to_text.ConvertDevicePathToText)(dp.as_ptr(), false.into(), false.into()) };
    // SAFETY: the specification says that we have to free it.
    unsafe { take_pool_string(s) }.ok_or(EFI_OUT_OF_RESOURCES)
}

pub fn device_path_startswith(dp: &DevicePath, start: &DevicePath) -> bool {
    dp.0.starts_with(&start.0[..start.0.len() - NODE_HEADER_SIZE])
}

/// A copy of `path` up to the node at `offset`, or all of it. A new node comes behind that if there is one.
pub fn device_path_replace_node(
    path: &DevicePath,
    offset: Option<usize>,
    new_node: Option<&[u8]>,
) -> DevicePathBuf {
    let end = path.0.len() - NODE_HEADER_SIZE;
    let mut new = path.0[..offset.unwrap_or(end).min(end)].to_vec();
    new.extend(new_node.unwrap_or_default());
    new.extend(DEVICE_PATH_END_NODE);
    DevicePathBuf(new)
}

#[cfg(test)]
#[path = "tests/device_path_util.rs"]
mod tests;
