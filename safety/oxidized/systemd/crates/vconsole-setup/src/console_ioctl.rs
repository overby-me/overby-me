//! The ioctls of virtual consoles, from linux/kd.h, linux/vt.h and linux/tiocl.h.

use std::os::fd::{AsRawFd, BorrowedFd};

use sd_basic::{Errno, Result};

const GIO_UNIMAP: libc::c_ulong = 0x4b66;
const PIO_UNIMAP: libc::c_ulong = 0x4b67;
const PIO_UNIMAPCLR: libc::c_ulong = 0x4b68;
const KDGETMODE: libc::c_ulong = 0x4b3b;
const KDGKBMODE: libc::c_ulong = 0x4b44;
const KDSKBMODE: libc::c_ulong = 0x4b45;
const KDFONTOP: libc::c_ulong = 0x4b72;
const VT_GETSTATE: libc::c_ulong = 0x5603;
const TIOCL_GETFGCONSOLE: u8 = 12;

pub const KD_TEXT: i32 = 0;
pub const K_XLATE: i32 = 1;
pub const K_UNICODE: i32 = 3;

const KD_FONT_OP_SET: u32 = 0;
const KD_FONT_OP_GET: u32 = 1;

/// `struct console_font_op`
#[repr(C)]
struct ConsoleFontOp {
    op: u32,
    flags: u32,
    width: u32,
    height: u32,
    charcount: u32,
    data: *mut u8,
}

/// `struct vt_stat`
#[repr(C)]
#[derive(Default)]
struct VtStat {
    v_active: u16,
    v_signal: u16,
    v_state: u16,
}

/// `struct unipair`
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Unipair {
    unicode: u16,
    fontpos: u16,
}

/// `struct unimapdesc`
#[repr(C)]
struct Unimapdesc {
    entry_ct: u16,
    entries: *mut Unipair,
}

/// `struct unimapinit`
#[repr(C)]
#[derive(Default)]
struct Unimapinit {
    advised_hashsize: u16,
    advised_hashstep: u16,
    advised_hashlevel: u16,
}

#[derive(Clone, Copy)]
pub struct FontMetadata {
    pub width: u32,
    pub height: u32,
    pub charcount: u32,
}

pub struct ConsoleFont {
    metadata: FontMetadata,
    data: Vec<u8>,
    pub unipairs: Vec<Unipair>,
}

/// # Safety
/// `T` must be what the request reads or writes, including all that it points to.
unsafe fn ioctl_ptr<T>(fd: BorrowedFd, request: libc::c_ulong, arg: &mut T) -> Result<i32> {
    // SAFETY: the caller guarantees that the argument fits the request.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), request as _, std::ptr::from_mut(arg)) })
}

/// Fails if the terminal is not a virtual console.
pub fn foreground_console(fd: BorrowedFd) -> Result<i32> {
    let mut data = [TIOCL_GETFGCONSOLE];
    // SAFETY: this subcode has no arguments, and the answer is the return value.
    unsafe { ioctl_ptr(fd, libc::TIOCLINUX as _, &mut data) }
}

pub fn active_console(fd: BorrowedFd) -> Result<u16> {
    let mut vcs = VtStat::default();
    // SAFETY: the request writes a vt_stat.
    unsafe { ioctl_ptr(fd, VT_GETSTATE, &mut vcs) }?;
    Ok(vcs.v_active)
}

pub fn keyboard_mode(fd: BorrowedFd) -> Result<i32> {
    let mut mode: libc::c_int = 0;
    // SAFETY: the request writes an integer.
    unsafe { ioctl_ptr(fd, KDGKBMODE, &mut mode) }?;
    Ok(mode)
}

pub fn set_keyboard_mode(fd: BorrowedFd, mode: i32) -> Result {
    // SAFETY: the request takes an integer.
    Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), KDSKBMODE as _, mode) }).map(drop)
}

pub fn display_mode(fd: BorrowedFd) -> Result<i32> {
    let mut mode: libc::c_int = 0;
    // SAFETY: the request writes an integer.
    unsafe { ioctl_ptr(fd, KDGETMODE, &mut mode) }?;
    Ok(mode)
}

impl FontMetadata {
    /// The limits of the kernel.
    pub fn is_valid(self) -> bool {
        self.width <= 32 && self.height <= 32 && self.charcount <= 512
    }

    /// One bit per pixel, and always 32 lines per character, see `max_font_size` in
    /// drivers/tty/vt/vt.c of the kernel.
    fn data_size(self) -> usize {
        self.width.div_ceil(8) as usize * 32 * self.charcount as usize
    }
}

pub fn font_metadata(fd: BorrowedFd) -> Result<FontMetadata> {
    let mut cfo = ConsoleFontOp {
        op: KD_FONT_OP_GET,
        flags: 0,
        width: u32::MAX,
        height: u32::MAX,
        charcount: u32::MAX,
        data: std::ptr::null_mut(),
    };
    // SAFETY: the request takes a console_font_op, and without a buffer only fills in the numbers.
    unsafe { ioctl_ptr(fd, KDFONTOP, &mut cfo) }?;
    Ok(FontMetadata {
        width: cfo.width,
        height: cfo.height,
        charcount: cfo.charcount,
    })
}

fn font_op(fd: BorrowedFd, op: u32, metadata: FontMetadata, data: &mut [u8]) -> Result {
    if data.len() < metadata.data_size() {
        return Err(Errno::EINVAL);
    }
    let mut cfo = ConsoleFontOp {
        op,
        flags: 0,
        width: metadata.width,
        height: metadata.height,
        charcount: metadata.charcount,
        data: data.as_mut_ptr(),
    };
    // SAFETY: the request takes a console_font_op, whose buffer has room for a font of this size.
    unsafe { ioctl_ptr(fd, KDFONTOP, &mut cfo) }.map(drop)
}

/// Without the map to Unicode. The metadata must be valid.
pub fn font_data(fd: BorrowedFd, metadata: FontMetadata) -> Result<ConsoleFont> {
    let mut data = vec![0; metadata.data_size()];
    font_op(fd, KD_FONT_OP_GET, metadata, &mut data)?;
    Ok(ConsoleFont {
        metadata,
        data,
        unipairs: Vec::new(),
    })
}

pub fn set_font(fd: BorrowedFd, font: &mut ConsoleFont) -> Result {
    font_op(fd, KD_FONT_OP_SET, font.metadata, &mut font.data)
}

pub fn unicode_map(fd: BorrowedFd) -> Result<Vec<Unipair>> {
    let mut entries = vec![Unipair::default(); usize::from(u16::MAX)];
    let mut unimapd = Unimapdesc {
        entry_ct: u16::MAX,
        entries: entries.as_mut_ptr(),
    };
    // SAFETY: the request takes a unimapdesc, whose array has as many entries as it says.
    unsafe { ioctl_ptr(fd, GIO_UNIMAP, &mut unimapd) }?;
    entries.truncate(unimapd.entry_ct.into());
    Ok(entries)
}

pub fn clear_unicode_map(fd: BorrowedFd) -> Result {
    let mut adv = Unimapinit::default();
    // SAFETY: the request reads a unimapinit.
    unsafe { ioctl_ptr(fd, PIO_UNIMAPCLR, &mut adv) }.map(drop)
}

pub fn set_unicode_map(fd: BorrowedFd, entries: &mut [Unipair]) -> Result {
    let mut unimapd = Unimapdesc {
        entry_ct: u16::try_from(entries.len()).map_err(|_e| Errno::EINVAL)?,
        entries: entries.as_mut_ptr(),
    };
    // SAFETY: the request takes a unimapdesc, whose array has as many entries as it says.
    unsafe { ioctl_ptr(fd, PIO_UNIMAP, &mut unimapd) }.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    // As the headers of the kernel have them on 64-bit machines.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn layout() {
        assert_eq!(size_of::<ConsoleFontOp>(), 32);
        assert_eq!(std::mem::offset_of!(ConsoleFontOp, data), 24);
        assert_eq!(size_of::<Unimapdesc>(), 16);
        assert_eq!(size_of::<Unipair>(), 4);
        assert_eq!(size_of::<VtStat>(), 6);
    }

    #[test]
    fn size_of_fonts() {
        let size = |width, charcount| {
            FontMetadata {
                width,
                height: 16,
                charcount,
            }
            .data_size()
        };
        assert_eq!(size(8, 256), 8192);
        assert_eq!(size(9, 512), 32768);
        assert_eq!(size(32, 512), 65536);
    }
}
