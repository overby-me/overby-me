//! `src/boot/splash.c`: shows a picture, a BMP file, in the middle of the screen.

use alloc::vec::Vec;

use crate::console::query_screen_resolution;
use crate::efi::*;
use crate::efi_string::strcaseeq;
use crate::firmware::{Interface, firmware_vendor, locate_protocol};
use crate::graphics::graphics_mode;
use crate::proto::graphics_output::*;

type Pixel = EFI_GRAPHICS_OUTPUT_BLT_PIXEL;

const BMP_FILE_SIZE: usize = 14;
/// `BITMAPINFOHEADER`, which is what we need. There are longer ones, of which we only use the masks for the colors.
const BMP_DIB_SIZE: usize = 40;
const BMP_DIB_RGB_SIZE: usize = BMP_DIB_SIZE + 3 * 4;

/// How many bits a picture has at most.
const BMP_BITS_MAX: usize = 64 * 1024 * 1024;

/// A picture whose sizes were checked.
struct Bmp<'a> {
    width: usize,
    height: usize,
    depth: usize,
    dib: &'a [u8],
    /// Blue, green, red and a byte that is not used. As many as `depth` can choose from.
    map: &'a [[u8; 4]],
    /// The rows from the bottom to the top, each with `row_size` bytes.
    pixmap: &'a [u8],
    row_size: usize,
}

/// Where a color is in a pixel of 16 or 32 bits, and what to multiply it with so that it goes up to 255.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Channel {
    mask: u32,
    shift: u32,
    scale: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Channels {
    r: Channel,
    g: Channel,
    b: Channel,
    a: Channel,
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..)?
        .first_chunk()
        .map(|b| u32::from_le_bytes(*b))
}

fn bmp_parse_header(bmp: &[u8]) -> Result<Bmp<'_>> {
    if bmp.len() < BMP_FILE_SIZE + BMP_DIB_SIZE {
        return Err(EFI_INVALID_PARAMETER);
    }
    let field = |at: usize| u32_at(bmp, at).map_or(0, |n| n as usize);

    let (file_size, offset) = (field(2), field(10));
    if !bmp.starts_with(b"BM") || file_size != bmp.len() || file_size < offset {
        return Err(EFI_INVALID_PARAMETER);
    }

    let dib_field = |at: usize| field(BMP_FILE_SIZE + at);
    let (dib_size, width, height) = (dib_field(0), dib_field(4), dib_field(8));
    // The other half of this field is the number of planes.
    let depth = dib_field(12) >> 16;
    let (compression, colors_used) = (dib_field(16), dib_field(32));
    if dib_size < BMP_DIB_SIZE {
        return Err(EFI_UNSUPPORTED);
    }
    match depth {
        1 | 4 | 8 | 24 if compression == 0 => {}
        16 | 32 if [0, 3].contains(&compression) => {}
        _ => return Err(EFI_UNSUPPORTED),
    }
    // With these bounds nothing below overflows.
    if width == 0
        || height == 0
        || width > BMP_BITS_MAX / depth
        || height > BMP_BITS_MAX / depth / width
    {
        return Err(EFI_INVALID_PARAMETER);
    }
    // Rows begin at multiples of 32 bits.
    let row_size = (depth * width).div_ceil(32) * 4;
    let pixmap = bmp.get(offset..).unwrap_or_default();
    if pixmap.len() < height * row_size {
        return Err(EFI_INVALID_PARAMETER);
    }

    // The color table is between the header and the picture, and nothing else is there.
    let has_map = depth <= 8;
    let (dib, map) = bmp
        .get(BMP_FILE_SIZE..offset)
        .and_then(|b| b.split_at_checked(dib_size))
        .ok_or(EFI_INVALID_PARAMETER)?;
    if !map.is_empty() {
        let count = match colors_used {
            0 if has_map => 1 << depth,
            n => n,
        };
        if count.checked_mul(4) != Some(map.len()) {
            return Err(EFI_INVALID_PARAMETER);
        }
    }
    let map = map.as_chunks::<4>().0;
    // The pixels are indices into it.
    if has_map && map.len() < 1 << depth {
        return Err(EFI_INVALID_PARAMETER);
    }

    Ok(Bmp {
        width,
        height,
        depth,
        dib,
        map,
        pixmap,
        row_size,
    })
}

fn read_channel_mask(dib: &[u8], depth: usize) -> Result<Channels> {
    let channel = |mask: u32| match mask.count_ones() {
        32 => Err(EFI_INVALID_PARAMETER),
        n => Ok(Channel {
            mask,
            shift: mask.trailing_zeros(),
            // No scale is right for more than 8 bits. Upstream has 0 there, thus black.
            scale: (0xff / ((1u32 << n) - 1)) as u8,
        }),
    };
    let default = |mask: u32, shift, scale| Channel { mask, shift, scale };

    if ![16, 32].contains(&depth) || dib.len() < BMP_DIB_RGB_SIZE {
        return Ok(if depth == 16 {
            Channels {
                r: default(0x7C00, 10, 8),
                g: default(0x03E0, 5, 8),
                b: default(0x001F, 0, 8),
                a: Channel::default(),
            }
        } else {
            Channels {
                r: default(0xFF0000, 16, 1),
                g: default(0x00FF00, 8, 1),
                b: default(0x0000FF, 0, 1),
                a: Channel::default(),
            }
        });
    }
    // Without a fourth one nothing is transparent.
    let mask = |i: usize| u32_at(dib, BMP_DIB_SIZE + i * 4).unwrap_or(0);
    if (0..3).any(|i| mask(i) == 0) {
        return Err(EFI_INVALID_PARAMETER);
    }
    Ok(Channels {
        r: channel(mask(0))?,
        g: channel(mask(1))?,
        b: channel(mask(2))?,
        a: match mask(3) {
            0 => Channel::default(),
            n => channel(n)?,
        },
    })
}

/// Puts `new` over `old`. Like upstream this does not get beyond 254.
fn blend(old: u8, new: u8, a: u8) -> u8 {
    let (old, new, a) = (u32::from(old), u32::from(new), u32::from(a));
    ((old * (0xff - a) + new * a) >> 8) as u8
}

/// Draws the picture into `buf`, which has what was on the screen and as many pixels as the picture.
fn bmp_to_blt(buf: &mut [Pixel], bmp: &Bmp<'_>) -> Result {
    let channels = read_channel_mask(bmp.dib, bmp.depth)?;
    let rows = bmp.pixmap.chunks_exact(bmp.row_size);
    for (out, row) in buf.chunks_exact_mut(bmp.width).rev().zip(rows) {
        for (x, out) in out.iter_mut().enumerate() {
            let [blue, green, red] = match bmp.depth {
                1 | 4 | 8 => {
                    // The first pixel is in the highest bits.
                    let bit = x * bmp.depth;
                    let index = row[bit / 8] >> (8 - bmp.depth - bit % 8);
                    let [b, g, r, _] = bmp.map[usize::from(index) & ((1 << bmp.depth) - 1)];
                    [b, g, r]
                }
                24 => [row[x * 3], row[x * 3 + 1], row[x * 3 + 2]],
                depth => {
                    let bytes = &row[x * depth / 8..][..depth / 8];
                    let i = bytes.iter().rev().fold(0u32, |i, b| i << 8 | u32::from(*b));
                    let get =
                        |c: Channel| ((i & c.mask) >> c.shift).wrapping_mul(c.scale.into()) as u8;
                    let c = &channels;
                    let a = if c.a.mask == 0 { 0xff } else { get(c.a) };
                    [
                        blend(out.Blue, get(c.b), a),
                        blend(out.Green, get(c.g), a),
                        blend(out.Red, get(c.r), a),
                    ]
                }
            };
            (out.Blue, out.Green, out.Red) = (blue, green, red);
        }
    }
    Ok(())
}

/// `Blt()` between the screen at a position and `buffer`, which has `width` times `height` pixels.
fn blt(
    output: Interface<EFI_GRAPHICS_OUTPUT_PROTOCOL>,
    buffer: &mut [Pixel],
    operation: EFI_GRAPHICS_OUTPUT_BLT_OPERATION,
    (x, y): (usize, usize),
    (width, height): (usize, usize),
) -> Result {
    let needed = match operation {
        EfiBltVideoFill => Some(1),
        _ => width.checked_mul(height),
    };
    if needed.is_none_or(|n| buffer.len() < n) {
        return Err(EFI_BUFFER_TOO_SMALL);
    }
    let (source, destination) = match operation {
        EfiBltVideoToBltBuffer => ((x, y), (0, 0)),
        _ => ((0, 0), (x, y)),
    };
    // SAFETY: the buffer has enough pixels, and the firmware checks the positions on the screen.
    unsafe {
        (output.Blt)(
            output.as_ptr(),
            buffer.as_mut_ptr(),
            operation,
            source.0,
            source.1,
            destination.0,
            destination.1,
            width,
            height,
            0,
        )
    }
    .ok()
}

pub fn graphics_splash(content: &[u8]) -> Result {
    if content.is_empty() {
        return Ok(());
    }
    // The color that Apple has around its own logo.
    let gray = if strcaseeq(&firmware_vendor(), u!("Apple")) {
        0xc0
    } else {
        0
    };
    let mut background = Pixel {
        Blue: gray,
        Green: gray,
        Red: gray,
        Reserved: 0,
    };

    let output = locate_protocol::<EFI_GRAPHICS_OUTPUT_PROTOCOL>()?;
    let bmp = bmp_parse_header(content)?;
    let (screen_width, screen_height) = query_screen_resolution()?;
    let screen = (screen_width as usize, screen_height as usize);
    let size = (bmp.width, bmp.height);
    let position = (
        screen.0.saturating_sub(size.0) / 2,
        screen.1.saturating_sub(size.1) / 2,
    );

    let background = core::slice::from_mut(&mut background);
    blt(output, background, EfiBltVideoFill, (0, 0), screen)?;

    // Parts of the picture can be transparent.
    let mut buffer: Vec<Pixel> = Vec::new();
    buffer
        .try_reserve_exact(size.0 * size.1)
        .map_err(|_e| EFI_OUT_OF_RESOURCES)?;
    buffer.resize(size.0 * size.1, Pixel::default());
    blt(output, &mut buffer, EfiBltVideoToBltBuffer, position, size)?;
    bmp_to_blt(&mut buffer, &bmp)?;

    graphics_mode(true)?;
    blt(output, &mut buffer, EfiBltBufferToVideo, position, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with a color table of these bytes, or masks in the header.
    fn bmp(size: (u32, u32), depth: u16, masks: &[u32], map: &[u8], pixmap: &[u8]) -> Vec<u8> {
        let dib_size = BMP_DIB_SIZE + masks.len() * 4;
        let offset = (BMP_FILE_SIZE + dib_size + map.len()) as u32;
        let compression = if masks.is_empty() { 0u32 } else { 3 };
        [
            b"BM",
            &(offset + pixmap.len() as u32).to_le_bytes()[..],
            &[0; 4],
            &offset.to_le_bytes(),
            &(dib_size as u32).to_le_bytes(),
            &size.0.to_le_bytes(),
            &size.1.to_le_bytes(),
            &1u16.to_le_bytes(),
            &depth.to_le_bytes(),
            &compression.to_le_bytes(),
            &[0; 20],
            &masks
                .iter()
                .flat_map(|m| m.to_le_bytes())
                .collect::<Vec<u8>>(),
            map,
            pixmap,
        ]
        .concat()
    }

    /// Red, green and blue of every pixel, over a gray screen.
    fn draw(bmp: &[u8]) -> Result<Vec<[u8; 3]>> {
        let bmp = bmp_parse_header(bmp)?;
        let gray = Pixel {
            Blue: 100,
            Green: 100,
            Red: 100,
            Reserved: 0,
        };
        let mut buf = alloc::vec![gray; bmp.width * bmp.height];
        bmp_to_blt(&mut buf, &bmp)?;
        Ok(buf.iter().map(|p| [p.Red, p.Green, p.Blue]).collect())
    }

    #[test]
    fn depths() {
        let (black, white) = ([0, 0, 0], [255, 255, 255]);
        // The last row comes first, and rows are multiples of 4 bytes.
        let map = [0, 0, 0, 0, 255, 255, 255, 0];
        let pixmap = [0b1000_0000, 0b1000_0000, 0, 0, 0b0100_0000, 0, 0, 0];
        let picture = draw(&bmp((9, 2), 1, &[], &map, &pixmap)).unwrap();
        let mut expected = [black; 18];
        (expected[1], expected[9], expected[17]) = (white, white, white);
        assert_eq!(picture, expected);

        let map: Vec<u8> = (0..16).flat_map(|i| [i, i * 2, i * 3, 0]).collect();
        let picture = draw(&bmp((3, 1), 4, &[], &map, &[0x1f, 0x20, 0, 0])).unwrap();
        assert_eq!(picture, [[3, 2, 1], [45, 30, 15], [6, 4, 2]]);

        let picture = draw(&bmp((1, 1), 24, &[], &[], &[1, 2, 3, 0])).unwrap();
        assert_eq!(picture, [[3, 2, 1]]);

        // 5 bits for each color
        let picture = draw(&bmp((2, 1), 16, &[], &[], &[0, 0x7c, 0x1f, 0])).unwrap();
        assert_eq!(picture, [[247, 0, 0], [0, 0, 247]]);

        let masks = [0xff, 0xff00, 0xff0000, 0xff000000];
        let pixels = [255, 0, 128, 255, 255, 0, 128, 0, 255, 0, 128, 128];
        let picture = draw(&bmp((3, 1), 32, &masks, &[], &pixels)).unwrap();
        assert_eq!(picture, [[254, 0, 127], [99, 99, 99], [177, 49, 113]]);
    }

    #[test]
    fn bad_files() {
        let good = bmp((2, 2), 8, &[], &[0; 1024], &[0; 8]);
        assert!(draw(&good).is_ok());
        let changed = |at: usize, value: u32| {
            let mut b = good.clone();
            b[at..at + 4].copy_from_slice(&value.to_le_bytes());
            draw(&b)
        };
        let invalid = Err(EFI_INVALID_PARAMETER);
        assert_eq!(draw(&good[..53]), invalid);
        assert_eq!(draw(&good[..good.len() - 1]), invalid);
        assert_eq!(changed(0, 0), invalid);
        // Offset of the picture, sizes, compression, colors
        for (at, value) in [
            (10, 0),
            (10, u32::MAX),
            (10, 1082),
            (14, 1068),
            (14, u32::MAX),
            (18, 0),
            (18, 5),
            (18, u32::MAX),
            (22, 0),
            (22, 3),
            (22, u32::MAX),
            (46, 255),
            (46, u32::MAX),
        ] {
            assert_eq!(changed(at, value), invalid, "{value} at {at}");
        }
        let unsupported = Err(EFI_UNSUPPORTED);
        assert_eq!(changed(14, 39), unsupported);
        assert_eq!(changed(26, 7 << 16 | 1), unsupported);
        assert_eq!(changed(30, 1), unsupported);
        // Masks without a bit, and with all of them
        assert_eq!(draw(&bmp((1, 1), 32, &[0, 1, 1], &[], &[0; 4])), invalid);
        assert_eq!(
            draw(&bmp((1, 1), 32, &[1, 1, u32::MAX], &[], &[0; 4])),
            invalid
        );
        assert!(draw(&bmp((1, 1), 32, &[1, 1, u32::MAX >> 1], &[], &[0; 4])).is_ok());
    }
}
