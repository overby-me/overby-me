//! `src/boot/util.c`

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::ffi::c_void;

use crate::device_path_util::{DevicePath, device_path_to_str};
use crate::efi::*;
use crate::efi_log::log_wait;
use crate::efi_string::{
    CStr16, CString16, parse_number_tail, strchr, strcspn, strspn, xstr8_to_16,
};
use crate::firmware::{handle_protocol, locate_device_path, stall};
use crate::proto::device_path::{MEDIA_DEVICE_PATH, MEDIA_FILEPATH_DP};
use crate::proto::file_io::*;
use crate::proto::simple_text_io::con_out;
use crate::runtime::{BS, ST};

/// Never read more than this into memory.
const FILE_READ_MAX: u64 = 16 * 1024 * 1024 * 1024;

/// Memory in whole pages. What the kernel or another program gets has to be allocated like this. It is freed when it goes away.
#[derive(Debug, Default)]
pub struct Pages {
    addr: EFI_PHYSICAL_ADDRESS,
    n_pages: usize,
}

impl Drop for Pages {
    fn drop(&mut self) {
        if self.n_pages > 0 {
            // SAFETY: from AllocatePages(), and nobody uses it anymore.
            unsafe { (BS().FreePages)(self.addr, self.n_pages) };
        }
    }
}

impl Pages {
    pub fn addr(&self) -> EFI_PHYSICAL_ADDRESS {
        self.addr
    }

    pub fn n_pages(&self) -> usize {
        self.n_pages
    }

    pub fn as_ptr(&self) -> *mut u8 {
        PHYSICAL_ADDRESS_TO_POINTER(self.addr)
    }

    /// All of it. What was not written yet is anything.
    pub fn as_slice(&self) -> &[u8] {
        if self.n_pages == 0 {
            return &[];
        }
        // SAFETY: it is ours, and the firmware has mapped it.
        unsafe { core::slice::from_raw_parts(self.as_ptr(), self.n_pages * EFI_PAGE_SIZE) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.n_pages == 0 {
            return &mut [];
        }
        // SAFETY: as above.
        unsafe { core::slice::from_raw_parts_mut(self.as_ptr(), self.n_pages * EFI_PAGE_SIZE) }
    }
}

/// On 32 bit systems not every address is one of a pointer.
pub fn PHYSICAL_ADDRESS_TO_POINTER(addr: EFI_PHYSICAL_ADDRESS) -> *mut u8 {
    core::ptr::with_exposed_provenance_mut(usize::try_from(addr).unwrap_or(0))
}

pub fn POINTER_TO_PHYSICAL_ADDRESS<T: ?Sized>(p: *const T) -> EFI_PHYSICAL_ADDRESS {
    p.expose_provenance() as EFI_PHYSICAL_ADDRESS
}

/// Upstream stops the computer if there is not enough memory. Here the caller hears about it, since the size often comes from a file.
pub fn xmalloc_pages(
    kind: EFI_ALLOCATE_TYPE,
    memory_type: EFI_MEMORY_TYPE,
    n_pages: usize,
    addr: EFI_PHYSICAL_ADDRESS,
) -> Result<Pages> {
    let mut pages = Pages { addr, n_pages: 0 };
    // SAFETY: there is a place for the result.
    unsafe { (BS().AllocatePages)(kind, memory_type, n_pages, &raw mut pages.addr) }.ok()?;
    if usize::try_from(pages.addr).is_err() {
        return Err(EFI_OUT_OF_RESOURCES);
    }
    pages.n_pages = n_pages;
    Ok(pages)
}

/// `alignment` can be that of a block device, where 0 and 1 mean that there is none. Others have to be a power of 2.
pub fn xmalloc_aligned_pages(
    kind: EFI_ALLOCATE_TYPE,
    memory_type: EFI_MEMORY_TYPE,
    n_pages: usize,
    alignment: usize,
    addr: EFI_PHYSICAL_ADDRESS,
) -> Result<Pages> {
    if alignment <= EFI_PAGE_SIZE {
        return xmalloc_pages(kind, memory_type, n_pages, addr);
    }
    if !alignment.is_power_of_two() {
        return Err(EFI_INVALID_PARAMETER);
    }
    let total = n_pages
        .checked_add(EFI_SIZE_TO_PAGES(alignment))
        .ok_or(EFI_OUT_OF_RESOURCES)?;
    let mut all = xmalloc_pages(kind, memory_type, total, addr)?;
    let page = EFI_PAGE_SIZE as u64;
    let aligned = all.addr.next_multiple_of(alignment as u64);
    let before = ((aligned - all.addr) / page) as usize;
    let end = aligned + n_pages as u64 * page;
    // What is before and behind goes back when these go away.
    let _before = Pages {
        addr: all.addr,
        n_pages: before,
    };
    let _behind = Pages {
        addr: end,
        n_pages: total - n_pages - before,
    };
    all.addr = aligned;
    all.n_pages = n_pages;
    Ok(all)
}

/// Memory for `size` bytes of initrds. The original boot protocol of the kernel for x86 wants them below 4 GiB, and it is not known yet which
/// one it will be. If there is not enough memory there, it can be anywhere.
pub fn xmalloc_initrd_pages(size: usize) -> Result<Pages> {
    let n_pages = EFI_SIZE_TO_PAGES(size);
    if cfg!(any(target_arch = "x86", target_arch = "x86_64"))
        && let Ok(pages) =
            xmalloc_pages(AllocateMaxAddress, EfiLoaderData, n_pages, u32::MAX.into())
    {
        return Ok(pages);
    }
    xmalloc_pages(AllocateAnyPages, EfiLoaderData, n_pages, 0)
}

/// From "/a//b" to "\a\b".
pub fn convert_efi_path(path: &CStr16) -> CString16 {
    let backslash = u16::from(b'\\');
    let mut units: Vec<u16> = Vec::with_capacity(path.len());
    for c in path.iter() {
        let c = if *c == u16::from(b'/') { backslash } else { *c };
        if c != backslash || units.last() != Some(&backslash) {
            units.push(c);
        }
    }
    CString16::from_units(&units)
}

pub fn xstr8_to_path(str8: &[u8]) -> CString16 {
    convert_efi_path(&xstr8_to_16(str8))
}

/// Control characters become spaces, and there are none at the beginning and the end.
pub fn mangle_stub_cmdline(cmdline: &CStr16) -> CString16 {
    let blank = |c: &u16| *c <= 0x20 || *c == 0x7f;
    let start = cmdline.iter().position(|c| !blank(c));
    let end = cmdline.iter().rposition(|c| !blank(c));
    let (Some(start), Some(end)) = (start, end) else {
        return CString16::new();
    };
    let units: Vec<u16> = cmdline[start..=end]
        .iter()
        .map(|c| if blank(c) { u16::from(b' ') } else { *c })
        .collect();
    CString16::from_units(&units)
}

/// Like [`File::read`], but in small pieces: some firmware fails for a large size, and has lost the file then
/// (<https://github.com/systemd/systemd/issues/25911>).
pub fn chunked_read(file: &File, buffer: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    for chunk in buffer.chunks_mut(1024 * 1024) {
        let mut filled = 0;
        while filled < chunk.len() {
            match file.read(&mut chunk[filled..])? {
                // There is less in the file than was asked for.
                0 => return Ok(n),
                r => {
                    filled += r;
                    n += r;
                }
            }
        }
    }
    Ok(n)
}

/// `size` bytes from `offset` on, or as much as there is. A size of 0 stands for that of the file.
pub fn file_handle_read(handle: &File, offset: u64, size: u64) -> Result<Vec<u8>> {
    let size = match size {
        0 => get_file_info(handle)?.FileSize(),
        n => n,
    };
    if size > FILE_READ_MAX {
        return Err(EFI_BAD_BUFFER_SIZE);
    }
    let size = usize::try_from(size).map_err(|_e| EFI_BAD_BUFFER_SIZE)?;
    if offset > 0 {
        handle.set_position(offset)?;
    }
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(size)
        .map_err(|_e| EFI_OUT_OF_RESOURCES)?;
    buffer.resize(size, 0);
    let n = chunked_read(handle, &mut buffer)?;
    buffer.truncate(n);
    Ok(buffer)
}

pub fn file_read(dir: &File, name: &CStr16, offset: u64, size: u64) -> Result<Vec<u8>> {
    file_handle_read(&dir.open(name, EFI_FILE_MODE_READ, 0)?, offset, size)
}

pub fn load_file_from_simple_filesystem(device_path: &DevicePath) -> Result<Vec<u8>> {
    let (device, file) = locate_device_path(
        &<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL as crate::firmware::Protocol>::GUID,
        device_path,
    )?;
    let root = open_volume(device)?;
    file_read(&root, &device_path_to_str(file)?, 0, 0)
}

/// Some firmware ignores a color that is the current one already, but it has to come out. So the brightness changes for a moment.
pub fn set_attribute_safe(attribute: usize) {
    con_out().set_attribute(attribute ^ 0x08);
    con_out().set_attribute(attribute);
}

pub fn print_at(x: usize, y: usize, attribute: usize, s: &CStr16) {
    con_out().set_cursor_position(x, y);
    set_attribute_safe(attribute);
    con_out().output_string(s);
}

pub fn clear_screen(attribute: usize) {
    log_wait();
    set_attribute_safe(attribute);
    con_out().clear_screen();
}

/// Keeps the order of what is equal. Unlike `sort_by()` it works, and gives the same result as upstream, if `compare` contradicts itself.
pub fn sort_pointer_array<T>(array: &mut [T], mut compare: impl FnMut(&T, &T) -> Ordering) {
    for i in 1..array.len() {
        let mut k = i;
        while k > 0 && compare(&array[k - 1], &array[k]).is_gt() {
            array.swap(k - 1, k);
            k -= 1;
        }
    }
}

pub fn get_file_info(handle: &File) -> Result<FileInfo> {
    let mut info = FileInfo::new();
    handle.get_info(&EFI_FILE_INFO_GUID, &mut info.0)?;
    Ok(info)
}

/// Whether the file system is read-only.
pub fn get_volume_ro(handle: &File) -> Result<bool> {
    // The label begins at byte 36.
    let mut info = InfoBuffer::new(36 + 256 * size_of::<u16>());
    handle.get_info(&EFI_FILE_SYSTEM_INFO_GUID, &mut info)?;
    Ok(info.word(8) & 0xff != 0)
}

/// Reads the next entry of a directory. False at the end.
pub fn readdir(handle: &File, entry: &mut FileInfo) -> Result<bool> {
    handle.read_entry(&mut entry.0)?;
    Ok(entry.0.len() > 0)
}

pub fn is_ascii(f: &CStr16) -> bool {
    f.iter().all(|c| *c <= 127)
}

/// Opens `path` if it is a directory.
pub fn open_directory(root: &File, path: &CStr16) -> Result<File> {
    let dir = root.open(path, EFI_FILE_MODE_READ, 0)?;
    if !get_file_info(&dir)?.is_directory() {
        return Err(EFI_LOAD_ERROR);
    }
    Ok(dir)
}

/// Lets the speaker beep.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub fn beep(beep_count: u32) {
    const PITCH: u32 = 500;
    const BEEP_DURATION_USEC: usize = 100 * 1000;
    const WAIT_DURATION_USEC: usize = 400 * 1000;
    const PIT_FREQUENCY: u32 = 0x1234dd;
    const SPEAKER_CONTROL_PORT: u16 = 0x61;
    const SPEAKER_ON_MASK: u8 = 0x03;
    const TIMER_PORT_MAGIC: u8 = 0xb6;
    const TIMER_CONTROL_PORT: u16 = 0x43;
    const TIMER_CONTROL2_PORT: u16 = 0x42;

    let inb = |port: u16| {
        let value: u8;
        // SAFETY: only for the ports of the timer and the speaker, which every PC has.
        unsafe {
            core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
        }
        value
    };
    let outb = |port: u16, value: u8| {
        // SAFETY: as above.
        unsafe {
            core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
        }
    };

    let [low, high, ..] = (PIT_FREQUENCY / PITCH).to_le_bytes();
    outb(TIMER_CONTROL_PORT, TIMER_PORT_MAGIC);
    outb(TIMER_CONTROL2_PORT, low);
    outb(TIMER_CONTROL2_PORT, high);

    let mut value = inb(SPEAKER_CONTROL_PORT);
    for i in 0..beep_count {
        if i > 0 {
            stall(WAIT_DURATION_USEC);
        }
        value |= SPEAKER_ON_MASK;
        outb(SPEAKER_CONTROL_PORT, value);
        stall(BEEP_DURATION_USEC);
        value &= !SPEAKER_ON_MASK;
        outb(SPEAKER_CONTROL_PORT, value);
    }
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
pub fn beep(_beep_count: u32) {}

pub fn open_volume(device: EFI_HANDLE) -> Result<File> {
    handle_protocol::<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL>(device)?.open_volume()
}

/// NULL if there is no such table.
pub fn find_configuration_table(guid: &EFI_GUID) -> *mut c_void {
    let (n, p) = (ST().NumberOfTableEntries, ST().ConfigurationTable);
    if p.is_null() || n == 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: from the table of the firmware. It is only used here.
    let tables = unsafe { core::slice::from_raw_parts(p, n) };
    tables
        .iter()
        .find(|t| t.VendorGuid == *guid)
        .map_or(core::ptr::null_mut(), |t| t.VendorTable)
}

/// From "foo+3-1.efi" to "foo.efi".
pub(crate) fn remove_boot_count(path: &CStr16) -> CString16 {
    fn split(path: &CStr16) -> Option<(usize, &[u16])> {
        let prefix = strchr(path, b'+'.into())?;
        let (_, mut tail) = parse_number_tail(&path[prefix + 1..])?;
        if let [c, rest @ ..] = tail
            && *c == u16::from(b'-')
        {
            (_, tail) = parse_number_tail(rest)?;
        }
        (tail.is_empty() || tail[0] == u16::from(b'.')).then_some((prefix, tail))
    }
    match split(path) {
        Some((prefix, tail)) => concat16!(path[..prefix], *tail),
        None => path.to_cstring16(),
    }
}

/// Where extra files for an image are: "\EFI\Linux\foo.efi.extra.d". None if it is not a file.
pub fn get_extra_dir(file_path: Option<&DevicePath>) -> Option<CString16> {
    // A path can have more than one node with a part of the name. The firmware puts a slash between them, which is wrong for the file system
    // but repaired below. With other nodes this would not work.
    let file_path = file_path?;
    if file_path
        .nodes()
        .any(|n| !n.is(MEDIA_DEVICE_PATH, MEDIA_FILEPATH_DP))
    {
        return None;
    }
    let path = convert_efi_path(&device_path_to_str(file_path).ok()?);
    Some(concat16!(remove_boot_count(&path), ".extra.d"))
}

/// Puts another file name into a URL. None if it has none.
pub fn url_replace_last_component(url: &CStr16, filename: &CStr16) -> Option<CString16> {
    // The colon between the protocol and the host
    let colon = strchr(url, b':'.into()).filter(|n| *n > 0)?;
    let slash = u16::from(b'/');
    let mut d = colon + 1;
    d += strspn(&url[d..], &[slash]);
    // The name of the host
    let n = strcspn(&url[d..], u!("/?#"));
    if n == 0 {
        return None;
    }
    d += n;

    // Without the query and the fragment, and without slashes at the end
    let mut end = d + strcspn(&url[d..], u!("?#"));
    while end > d && url[end - 1] == slash {
        end -= 1;
    }
    let mut start = end;
    while start > d && url[start - 1] != slash {
        start -= 1;
    }
    if end <= start {
        return None;
    }
    Some(concat16!(url[..start], "/", filename))
}

/// `EFI_STATUS_IS_WRITE_REFUSED()`: that a volume or a file is read-only has many names.
pub fn EFI_STATUS_IS_WRITE_REFUSED(status: EFI_STATUS) -> bool {
    matches!(
        status,
        EFI_WRITE_PROTECTED | EFI_DEVICE_ERROR | EFI_ACCESS_DENIED
    )
}

#[cfg(test)]
#[path = "tests/util.rs"]
mod tests;
