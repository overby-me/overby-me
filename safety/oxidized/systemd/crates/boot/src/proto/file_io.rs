use alloc::vec;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr;

use crate::efi::*;
use crate::efi_string::CStr16;
use crate::firmware::{Interface, Protocol};

pub const EFI_FILE_INFO_GUID: EFI_GUID = EFI_GUID::new(
    0x09576e92,
    0x6d3f,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);
pub const EFI_FILE_SYSTEM_INFO_GUID: EFI_GUID = EFI_GUID::new(
    0x09576e93,
    0x6d3f,
    0x11d2,
    [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
);

pub const EFI_FILE_MODE_READ: u64 = 1;
pub const EFI_FILE_MODE_WRITE: u64 = 2;
pub const EFI_FILE_MODE_CREATE: u64 = 1 << 63;

pub const EFI_FILE_READ_ONLY: u64 = 0x01;
pub const EFI_FILE_DIRECTORY: u64 = 0x10;

#[repr(C)]
pub struct EFI_SIMPLE_FILE_SYSTEM_PROTOCOL {
    pub Revision: u64,
    pub OpenVolume:
        unsafe extern "efiapi" fn(this: *mut Self, root: *mut *mut EFI_FILE_PROTOCOL) -> EFI_STATUS,
}

// SAFETY: from the specification.
unsafe impl Protocol for EFI_SIMPLE_FILE_SYSTEM_PROTOCOL {
    const GUID: EFI_GUID = EFI_GUID::new(
        0x964e5b22,
        0x6459,
        0x11d2,
        [0x8e, 0x39, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
    );
}

#[repr(C)]
pub struct EFI_FILE_PROTOCOL {
    pub Revision: u64,
    pub Open: unsafe extern "efiapi" fn(
        this: *mut Self,
        new_handle: *mut *mut Self,
        file_name: *const u16,
        open_mode: u64,
        attributes: u64,
    ) -> EFI_STATUS,
    pub Close: unsafe extern "efiapi" fn(this: *mut Self) -> EFI_STATUS,
    pub Delete: Unused,
    pub Read: unsafe extern "efiapi" fn(
        this: *mut Self,
        buffer_size: *mut usize,
        buffer: *mut c_void,
    ) -> EFI_STATUS,
    pub Write: unsafe extern "efiapi" fn(
        this: *mut Self,
        buffer_size: *mut usize,
        buffer: *const c_void,
    ) -> EFI_STATUS,
    pub GetPosition: Unused,
    pub SetPosition: unsafe extern "efiapi" fn(this: *mut Self, position: u64) -> EFI_STATUS,
    pub GetInfo: unsafe extern "efiapi" fn(
        this: *mut Self,
        information_type: *const EFI_GUID,
        buffer_size: *mut usize,
        buffer: *mut c_void,
    ) -> EFI_STATUS,
    pub SetInfo: unsafe extern "efiapi" fn(
        this: *mut Self,
        information_type: *const EFI_GUID,
        buffer_size: usize,
        buffer: *const c_void,
    ) -> EFI_STATUS,
    pub Flush: unsafe extern "efiapi" fn(this: *mut Self) -> EFI_STATUS,
}

/// `EFI_FILE *`: an open file or directory. It is closed when it goes away.
pub struct File(Interface<EFI_FILE_PROTOCOL>);

impl Drop for File {
    fn drop(&mut self) {
        // SAFETY: it is open.
        unsafe { (self.0.Close)(self.0.as_ptr()) };
    }
}

impl Interface<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL> {
    pub fn open_volume(self) -> Result<File> {
        let mut root = ptr::null_mut();
        // SAFETY: there is a place for the result.
        unsafe { (self.OpenVolume)(self.as_ptr(), &raw mut root) }.ok()?;
        // SAFETY: the firmware has just opened it.
        unsafe { Interface::new(root) }
            .map(File)
            .ok_or(EFI_NOT_FOUND)
    }
}

impl File {
    /// `name` is relative to this directory, or to the root of the volume if it begins with a backslash.
    pub fn open(&self, name: &CStr16, mode: u64, attributes: u64) -> Result<Self> {
        let mut file = ptr::null_mut();
        // SAFETY: there is a place for the result, and the name has a NUL.
        unsafe {
            (self.0.Open)(
                self.0.as_ptr(),
                &raw mut file,
                name.as_ptr(),
                mode,
                attributes,
            )
        }
        .ok()?;
        // SAFETY: the firmware has just opened it.
        unsafe { Interface::new(file) }
            .map(Self)
            .ok_or(EFI_NOT_FOUND)
    }

    /// Reads into `buffer`, up to its size or the end of the file. For a directory see [`crate::util::readdir`].
    ///
    /// Many a firmware fails for large sizes, [`crate::util::chunked_read`] does not.
    pub fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let mut size = buffer.len();
        // SAFETY: the buffer has this size.
        unsafe { (self.0.Read)(self.0.as_ptr(), &raw mut size, buffer.as_mut_ptr().cast()) }
            .ok()?;
        if size > buffer.len() {
            return Err(EFI_BAD_BUFFER_SIZE);
        }
        Ok(size)
    }

    /// How much was written.
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        let mut size = data.len();
        // SAFETY: there is as much to read.
        unsafe { (self.0.Write)(self.0.as_ptr(), &raw mut size, data.as_ptr().cast()) }.ok()?;
        Ok(size)
    }

    pub fn set_position(&self, position: u64) -> Result {
        // SAFETY: only numbers.
        unsafe { (self.0.SetPosition)(self.0.as_ptr(), position) }.ok()
    }

    pub fn flush(&self) -> Result {
        // SAFETY: it is open.
        unsafe { (self.0.Flush)(self.0.as_ptr()) }.ok()
    }

    /// Fills the buffer with what `GetInfo()` has for `kind`, and makes it larger if necessary.
    pub(crate) fn get_info(&self, kind: &EFI_GUID, info: &mut InfoBuffer) -> Result {
        info.fill(|size, p| {
            // SAFETY: there are this many bytes.
            unsafe { (self.0.GetInfo)(self.0.as_ptr(), kind, size, p) }
        })
    }

    /// The same with the next entry of a directory. It is empty at the end.
    pub(crate) fn read_entry(&self, info: &mut InfoBuffer) -> Result {
        info.fill(|size, p| {
            // SAFETY: there are this many bytes.
            unsafe { (self.0.Read)(self.0.as_ptr(), size, p) }
        })
    }

    /// Changes what is different in `info`, in particular the name.
    pub fn set_info(&self, info: &FileInfo) -> Result {
        // SAFETY: there are at least as many bytes, and the name in them has a NUL.
        unsafe {
            (self.0.SetInfo)(
                self.0.as_ptr(),
                &EFI_FILE_INFO_GUID,
                info.0.size,
                info.0.words.as_ptr().cast(),
            )
        }
        .ok()
    }
}

/// Memory for a structure that ends in a string. In words, because the firmware wants it aligned.
pub(crate) struct InfoBuffer {
    words: Vec<u64>,
    size: usize,
}

impl InfoBuffer {
    pub fn new(size: usize) -> Self {
        Self {
            words: vec![0; Self::words_for(size)],
            size: 0,
        }
    }

    /// With room for a NUL, should the firmware forget it.
    fn words_for(size: usize) -> usize {
        size / 8 + 2
    }

    fn capacity(&self) -> usize {
        (self.words.len() - 1) * 8
    }

    fn fill(&mut self, mut f: impl FnMut(*mut usize, *mut c_void) -> EFI_STATUS) -> Result {
        self.size = 0;
        // Nothing of an earlier use may be behind what the firmware writes.
        self.words.fill(0);
        let mut size = self.capacity();
        let mut status = f(&raw mut size, self.words.as_mut_ptr().cast());
        if status == EFI_BUFFER_TOO_SMALL {
            // The specification bounds the lengths of names and labels, and nothing needs a megabyte.
            if size > 1024 * 1024 {
                return Err(EFI_BAD_BUFFER_SIZE);
            }
            self.words = vec![0; Self::words_for(size)];
            size = self.capacity();
            status = f(&raw mut size, self.words.as_mut_ptr().cast());
        }
        status.ok()?;
        if size > self.capacity() {
            return Err(EFI_BAD_BUFFER_SIZE);
        }
        self.size = size;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.size
    }

    pub fn word(&self, offset: usize) -> u64 {
        self.words.get(offset / 8).copied().unwrap_or(0)
    }

    fn units(&self) -> &[u16] {
        // SAFETY: the same memory, and any value is one of a unit.
        unsafe { core::slice::from_raw_parts(self.words.as_ptr().cast(), self.words.len() * 4) }
    }
}

/// `EFI_FILE_INFO`
pub struct FileInfo(pub(crate) InfoBuffer);

/// Where the name begins.
const FILE_NAME_OFFSET: usize = 80;

impl FileInfo {
    /// Some firmware goes on to the next file when the buffer was too small. Therefore it has room for the longest name of FAT32.
    pub fn new() -> Self {
        Self(InfoBuffer::new(FILE_NAME_OFFSET + 256 * size_of::<u16>()))
    }

    pub fn FileSize(&self) -> u64 {
        self.0.word(8)
    }

    pub fn Attribute(&self) -> u64 {
        self.0.word(72)
    }

    pub fn is_directory(&self) -> bool {
        self.Attribute() & EFI_FILE_DIRECTORY != 0
    }

    pub fn is_read_only(&self) -> bool {
        self.Attribute() & EFI_FILE_READ_ONLY != 0
    }

    pub fn FileName(&self) -> &CStr16 {
        let units = self.0.units().get(FILE_NAME_OFFSET / 2..);
        units
            .and_then(CStr16::from_units_until_nul)
            .unwrap_or(u!(""))
    }

    /// For [`File::set_info`]. The size of the structure stays what it was, as in C.
    pub fn set_file_name(&mut self, name: &CStr16) {
        let bytes = FILE_NAME_OFFSET + name.size();
        let words = bytes.div_ceil(8).max(self.0.words.len());
        self.0.words.resize(words, 0);
        let name = name.units_with_nul();
        for (i, word) in self.0.words[FILE_NAME_OFFSET / 8..].iter_mut().enumerate() {
            let unit = |j: usize| u64::from(name.get(i * 4 + j).copied().unwrap_or(0)) << (16 * j);
            *word = unit(0) | unit(1) | unit(2) | unit(3);
        }
    }
}

impl Default for FileInfo {
    fn default() -> Self {
        Self::new()
    }
}

const _: () = assert!(
    FILE_NAME_OFFSET.is_multiple_of(8),
    "the name begins with a word"
);
