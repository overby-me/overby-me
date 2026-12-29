//! `src/boot/hii.c`

use alloc::vec;
use core::ptr;

use crate::efi::*;
use crate::efi_string::CString16;
use crate::firmware::locate_protocol;
use crate::proto::hii_database::EFI_HII_DATABASE_PROTOCOL;

/// `EFI_HII_KEYBOARD_LAYOUT` without its keys: a length, a GUID, the offset of the descriptions, the number of keys.
const LAYOUT_HEADER_SIZE: usize = 2 + 16 + 4 + 1;

/// The language of the keyboard that the firmware uses, for example "de-DE". None if it does not say.
pub fn hii_query_keyboard_layout_language() -> Option<CString16> {
    let hii_db = locate_protocol::<EFI_HII_DATABASE_PROTOCOL>()
        .map_err(|err| log_debug_status!(err, "HII database protocol not available, ignoring"))
        .ok()?;

    let mut length = 0;
    // SAFETY: there is a place for the length, and none for the layout.
    let status = unsafe {
        (hii_db.GetKeyboardLayout)(
            hii_db.as_ptr(),
            ptr::null(),
            &raw mut length,
            ptr::null_mut(),
        )
    };
    if status != EFI_BUFFER_TOO_SMALL {
        log_debug_status!(
            status,
            "Initial GetKeyboardLayout did not report required buffer size, ignoring"
        );
        return None;
    }
    if usize::from(length) < LAYOUT_HEADER_SIZE {
        log_debug!("Reported keyboard layout size {length} is smaller than the header, ignoring.");
        return None;
    }

    let mut layout = vec![0; length.into()];
    // SAFETY: the buffer has this size.
    unsafe {
        (hii_db.GetKeyboardLayout)(
            hii_db.as_ptr(),
            ptr::null(),
            &raw mut length,
            layout.as_mut_ptr().cast(),
        )
    }
    .ok()
    .map_err(|err| log_debug_status!(err, "Failed to retrieve current keyboard layout, ignoring"))
    .ok()?;
    if usize::from(length) < LAYOUT_HEADER_SIZE {
        log_debug!("Reported keyboard layout size {length} shrank below the header, ignoring.");
        return None;
    }
    layout.truncate(length.into());
    layout_language(&layout)
}

fn layout_language(layout: &[u8]) -> Option<CString16> {
    let length = layout.len();
    let u16_at = |at: usize| Some(u16::from_le_bytes(*layout.get(at..)?.first_chunk()?));
    let layout_length = u16_at(0)?;
    if usize::from(layout_length) != length {
        log_debug!(
            "Keyboard layout reports inconsistent LayoutLength {layout_length} vs {length}, ignoring."
        );
        return None;
    }

    let off = u32::from(u16_at(18)?) | u32::from(u16_at(20)?) << 16;
    let Some(count) = usize::try_from(off).ok().and_then(u16_at) else {
        log_debug!(
            "Keyboard layout descriptor string offset {off} out of bounds (length {length}), ignoring."
        );
        return None;
    };
    if count == 0 {
        log_debug!("Keyboard layout has no description strings, ignoring.");
        return None;
    }

    // Each is a language, a space, a text and a NUL. The first is enough.
    let mut units = layout[off as usize + 2..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|u| u16::from_le_bytes(*u));
    let mut found = false;
    let language: alloc::vec::Vec<u16> = units
        .by_ref()
        .take_while(|u| {
            found = *u == u16::from(b' ');
            !found
        })
        .collect();
    if !found {
        log_debug!("Keyboard layout language tag is not terminated by a space, ignoring.");
        return None;
    }
    if language.is_empty() {
        log_debug!("Keyboard layout language tag is empty, ignoring.");
        return None;
    }
    Some(CString16::from_units(&language))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(strings: &str, count: u16) -> vec::Vec<u8> {
        let units: vec::Vec<u8> = strings.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = u16::try_from(23 + 12 + 2 + units.len()).unwrap();
        let mut v = vec![0; 35];
        v[..2].copy_from_slice(&len.to_le_bytes());
        v[18..22].copy_from_slice(&35u32.to_le_bytes());
        v.extend(count.to_le_bytes());
        v.extend(units);
        v
    }

    #[test]
    fn language() {
        let good = layout("de-DE German\0", 1);
        assert_eq!(layout_language(&good), Some(u!("de-DE").to_cstring16()));
        assert_eq!(layout_language(&layout("de-DE", 1)), None);
        assert_eq!(layout_language(&layout(" German\0", 1)), None);
        assert_eq!(layout_language(&layout("de-DE German\0", 0)), None);
        assert_eq!(layout_language(&good[..good.len() - 1]), None);
        for off in [u32::MAX, good.len() as u32, good.len() as u32 - 1] {
            let mut bad = good.clone();
            bad[18..22].copy_from_slice(&off.to_le_bytes());
            assert_eq!(layout_language(&bad), None);
        }
    }
}
