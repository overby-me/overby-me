//! Files of a program that has crashed, and those with its debug information.

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::{Errno, Result};

use crate::elf::Elf;

/// A file in memory, which is only read where somebody looks.
///
/// Whoever may write to it can cut it off meanwhile, and that kills the process. Hence [`crate`] is for a child process.
pub struct Mapping {
    address: *mut libc::c_void,
    size: usize,
}

impl Mapping {
    pub fn new(file: impl AsFd) -> Result<Self> {
        let file = file.as_fd();
        let size = nix::sys::stat::fstat(file)?.st_size;
        let size = usize::try_from(size).ok().ok_or(Errno::EFBIG)?;
        if size == 0 {
            return Ok(Self {
                address: null_mut(),
                size,
            });
        }
        // SAFETY: a new mapping that is private and only read.
        let address = unsafe {
            libc::mmap(
                null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        Ok(Self { address, size })
    }

    pub fn bytes(&self) -> &[u8] {
        if self.size == 0 {
            return &[];
        }
        // SAFETY: the mapping has this size and lives as long as we do.
        unsafe { std::slice::from_raw_parts(self.address.cast(), self.size) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if self.size > 0 {
            // SAFETY: it is ours, and what was borrowed from it is gone.
            unsafe { libc::munmap(self.address, self.size) };
        }
    }
}

/// An ELF file.
pub struct File {
    /// Without the directory that stands for the root.
    pub path: PathBuf,
    mapping: Mapping,
}

impl File {
    pub fn elf(&self) -> Option<Elf<'_>> {
        Elf::parse(self.mapping.bytes())
    }
}

/// Where files are looked for.
#[derive(Default)]
pub struct Places {
    /// Instead of "/".
    pub root: Option<PathBuf>,
    /// Instead of /usr/lib/debug, which is not looked for in another root, as in elfutils.
    pub debug: Option<PathBuf>,
    /// Whether a file that is not in `root` may be another one with the same name, unless their IDs differ.
    pub may_leave_root: bool,
}

impl Places {
    fn debug_directory(&self) -> &Path {
        self.debug.as_deref().unwrap_or(Path::new("/usr/lib/debug"))
    }

    pub fn open(&self, path: &Path) -> Option<File> {
        let Some(root) = &self.root else {
            return Self::open_real(path, path);
        };
        let real = chase(path.to_str()?, root.to_str(), ChaseFlags::PREFIX_ROOT).ok()?;
        Self::open_real(Path::new(&real.path), path)
    }

    /// The file with this name in our own root.
    pub fn open_outside(&self, path: &Path) -> Option<File> {
        self.root.as_ref().filter(|_| self.may_leave_root)?;
        Self::open_real(path, path)
    }

    fn open_real(real: &Path, path: &Path) -> Option<File> {
        let file = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(real)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let file = File {
            path: path.to_owned(),
            mapping: Mapping::new(&file).ok()?,
        };
        file.elf().is_some().then_some(file)
    }

    /// GDB, "Debugging Information in Separate Files": with the first byte of the ID as a directory.
    fn open_by_build_id(&self, id: &[u8], suffix: &str) -> Option<File> {
        let (first, rest) = id.split_first()?;
        let hex: String = rest.iter().map(|b| format!("{b:02x}")).collect();
        let path = self
            .debug_directory()
            .join(format!(".build-id/{first:02x}/{hex}{suffix}"));
        Self::open_real(&path, &path)
            .filter(|file| file.elf().and_then(|elf| elf.build_id()) == Some(id))
    }

    /// The file itself, which some distributions link to there.
    pub fn program_by_build_id(&self, id: &[u8]) -> Option<File> {
        self.open_by_build_id(id, "")
    }

    /// Where the debug information of a file is, if not in there: GDB, as above.
    pub fn debug_file(
        &self,
        elf: &Elf<'_>,
        path: Option<&Path>,
        id: Option<&[u8]>,
    ) -> Option<File> {
        if let Some(file) = id.and_then(|id| self.open_by_build_id(id, ".debug")) {
            return Some(file);
        }
        let link = elf.section_by_name(".gnu_debuglink")?;
        let link = elf.section_bytes(&link)?;
        let end = link.iter().position(|b| *b == 0)?;
        let name = Path::new(OsStr::from_bytes(&link[..end]));
        let sum = link.get((end + 1).next_multiple_of(4)..)?.get(..4)?;
        let sum = elf.number(sum) as u32;
        if name.as_os_str().is_empty() {
            return None;
        }
        let directory = path?.parent()?;
        let mut below: OsString = self.debug_directory().into();
        below.push(directory);
        let below = Path::new(&below).join(name);
        [directory.join(name), directory.join(".debug").join(name)]
            .iter()
            .filter(|candidate| Some(candidate.as_path()) != path)
            .find_map(|candidate| {
                self.open(candidate)
                    .filter(|file| crc32(file.mapping.bytes()) == sum)
            })
            .or_else(|| {
                Self::open_real(&below, &below).filter(|file| crc32(file.mapping.bytes()) == sum)
            })
    }

    /// The file that dwz(1) has moved common parts to.
    pub fn supplementary_file(&self, elf: &Elf<'_>, path: &Path) -> Option<File> {
        let link = elf.section_by_name(".gnu_debugaltlink")?;
        let link = elf.section_bytes(&link)?;
        let end = link.iter().position(|b| *b == 0)?;
        let (name, id) = (Path::new(OsStr::from_bytes(&link[..end])), &link[end + 1..]);
        self.open(&path.parent()?.join(name))
            .filter(|file| file.elf().and_then(|elf| elf.build_id()) == Some(id))
            .or_else(|| self.open_by_build_id(id, ".debug"))
    }
}

/// The checksum of .gnu_debuglink: GDB has the polynomial 0xedb88320 in its description.
pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        *entry = (0..8).fold(i as u32, |c, _| {
            c >> 1 ^ if c & 1 == 1 { 0xedb8_8320 } else { 0 }
        });
    }
    !data.iter().fold(!0, |c, b| {
        table[((c ^ u32::from(*b)) & 0xff) as usize] ^ c >> 8
    })
}
