//! Whether the splash image is a bitmap that can be shown, as far as its header says. Upstream has Pillow look at it, and nobody if that is
//! not installed. What this accepts, and what it says, was found out by trying Pillow 13.

use std::path::Path;

use crate::error::{Error, Result};
use crate::pe::clip;
use crate::python::{self, repr_os};

const BI_RLE4: u32 = 2;
const BI_BITFIELDS: u32 = 3;

/// Which bits of a pixel are red, green, blue and alpha
const LAYOUTS_32: [[u32; 4]; 6] = [
    [0xff_0000, 0xff00, 0xff, 0],
    [0xff_0000, 0xff00, 0xff, 0xff00_0000],
    [0xff00_0000, 0xff_0000, 0xff00, 0],
    [0xff00_0000, 0xff_0000, 0xff00, 0xff],
    [0xff, 0xff00, 0xff_0000, 0xff00_0000],
    [0, 0, 0, 0],
];
const LAYOUT_24: [u32; 3] = [0xff_0000, 0xff00, 0xff];
const LAYOUTS_16: [[u32; 3]; 2] = [[0xf800, 0x7e0, 0x1f], [0x7c00, 0x3e0, 0x1f]];

const PIXELS_MAX: u64 = 178_956_970;

fn unsupported(what: &str) -> Error {
    Error::other("OSError", format!("Unsupported BMP {what}"))
}

/// Its width and height, None if this is no bitmap at all
fn parse(data: &[u8]) -> Result<Option<(u32, u32)>> {
    let u16 = |at| {
        clip(data, at, 2)
            .first_chunk()
            .map_or(0, |b| u16::from_le_bytes(*b))
    };
    let u32 = |at| {
        clip(data, at, 4)
            .first_chunk()
            .map_or(0, |b| u32::from_le_bytes(*b))
    };
    if !data.starts_with(b"BM") || data.len() < 18 {
        return Ok(None);
    }
    let header = u32(14);
    if data.len() < 14 + header as usize {
        return Err(Error::other("OSError", "Truncated File Read"));
    }
    let (width, height, depth, compression) = match header {
        // Of OS/2
        12 => (u16(18).into(), u16(20).into(), u16(24), 0),
        // The height is negative if the image begins at the top.
        40 | 52 | 56 | 64 | 108 | 124 => (
            u32(18),
            u32(22).cast_signed().unsigned_abs(),
            u16(28),
            u32(30),
        ),
        n => return Err(unsupported(&format!("header type ({n})"))),
    };
    if !matches!(depth, 1 | 4 | 8 | 16 | 24 | 32) {
        return Err(unsupported(&format!("pixel depth ({depth})")));
    }
    if compression == BI_BITFIELDS {
        let colors = [u32(54), u32(58), u32(62)];
        let alpha = if header >= 56 { u32(66) } else { 0 };
        let known = match depth {
            32 => LAYOUTS_32.contains(&[colors[0], colors[1], colors[2], alpha]),
            24 => colors == LAYOUT_24,
            16 => LAYOUTS_16.contains(&colors),
            _ => false,
        };
        if !known {
            return Err(unsupported("bitfields layout"));
        }
    } else if compression > BI_RLE4 {
        return Err(unsupported(&format!("compression ({compression})")));
    }
    Ok(Some((width, height)).filter(|(w, h)| *w > 0 && *h > 0))
}

pub fn check_splash(path: &Path) -> Result {
    let data = python::read_bytes(path)?;
    let (width, height) = parse(&data)?.ok_or_else(|| {
        Error::other(
            "PIL.UnidentifiedImageError",
            format!("cannot identify image file {}", repr_os(path.as_os_str())),
        )
    })?;
    let pixels = u64::from(width) * u64::from(height);
    if pixels > PIXELS_MAX {
        return Err(Error::other(
            "PIL.Image.DecompressionBombError",
            format!(
                "Image size ({pixels} pixels) exceeds limit of {PIXELS_MAX} pixels, could be decompression bomb DOS attack."
            ),
        ));
    }
    eprintln!("Splash image {} is {width}×{height} pixels", path.display());
    Ok(())
}
