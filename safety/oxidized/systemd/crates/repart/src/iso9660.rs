//! `src/repart/iso9660.c`, and the El Torito boot catalog that repart.c writes with it: an ISO 9660
//! file system without files, which makes firmware find the ESP on a CD-ROM.

use sd_basic::io_util::pwrite_full;
use sd_basic::time::{Usec, localtime_or_gmtime_usec};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;
use std::os::fd::BorrowedFd;

pub const ISO9660_BLOCK_SIZE: u64 = 2048;
pub const ISO9660_START: u64 = 16;
const ISO9660_PRIMARY_DESCRIPTOR: u64 = ISO9660_START;
const ISO9660_ELTORITO_DESCRIPTOR: u64 = ISO9660_START + 1;
const ISO9660_TERMINAL_DESCRIPTOR: u64 = ISO9660_START + 2;
const ISO9660_BOOT_CATALOG: u64 = ISO9660_START + 3;
const ISO9660_ROOT_DIRECTORY: u64 = ISO9660_START + 4;
pub const ISO9660_SIZE: u64 = 5;

/// Size of an entry whose name has one character.
const DIRECTORY_ENTRY_SIZE: u8 = 34;

/// A block that is filled from the front, zeros behind that.
#[derive(Default)]
struct Block(Vec<u8>);

impl Block {
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }

    fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes(&[v])
    }

    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }

    /// Numbers are stored in both byte orders.
    fn both16(&mut self, v: u16) -> &mut Self {
        self.bytes(&v.to_le_bytes()).bytes(&v.to_be_bytes())
    }

    fn both32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_le_bytes()).bytes(&v.to_be_bytes())
    }

    fn string(
        &mut self,
        len: usize,
        source: Option<&str>,
        allow_a_chars: bool,
    ) -> Result<&mut Self> {
        self.0
            .extend(iso9660_set_string(len, source, allow_a_chars)?);
        Ok(self)
    }

    fn write(&self, fd: BorrowedFd, sector: u64) -> Result {
        let mut block = [0; ISO9660_BLOCK_SIZE as usize];
        block
            .get_mut(..self.0.len())
            .ok_or(Errno::E2BIG)?
            .copy_from_slice(&self.0);
        pwrite_full(fd, &block, sector * ISO9660_BLOCK_SIZE)
    }
}

/// The ranges of `struct tm` differ from those of ISO 9660.
fn validate_tm(t: &libc::tm) -> Result {
    let message = if !(0..=11).contains(&t.tm_mon) {
        "Month out of range."
    } else if !(1..=31).contains(&t.tm_mday) {
        "Day of month out of range."
    } else if !(0..=23).contains(&t.tm_hour) {
        "Hour out of range."
    } else if !(0..=59).contains(&t.tm_min) {
        "Minute out of range."
    } else if !(0..=60).contains(&t.tm_sec) {
        "Seconds out of range."
    } else {
        return Ok(());
    };
    Err(log_error_synthetic!(Errno::ERANGE, "{message}"))
}

/// Time zones are in units of 15 minutes.
fn gmt_offset(t: &libc::tm) -> Result<u8> {
    i8::try_from(t.tm_gmtoff / (15 * 60))
        .map(|o| o as u8)
        .ok()
        .ok_or_else(|| log_error_synthetic!(Errno::ERANGE, "GMT offset out of range."))
}

/// What stands for "no time".
fn iso9660_datetime_zero() -> [u8; 17] {
    let mut d = [b'0'; 17];
    d[16] = 0;
    d
}

fn iso9660_datetime_from_usec(usec: Usec, utc: bool) -> Result<[u8; 17]> {
    let t = localtime_or_gmtime_usec(usec, utc)?;
    validate_tm(&t)?;
    if t.tm_year >= 10000 - 1900 {
        return Err(log_error_synthetic!(
            Errno::ERANGE,
            "Year has more than 4 digits and is incompatible with ISO9660."
        ));
    }
    if t.tm_year + 1900 < 0 {
        return Err(log_error_synthetic!(
            Errno::ERANGE,
            "Year is negative and is incompatible with ISO9660."
        ));
    }
    let offset = gmt_offset(&t)?;

    // No leap seconds, there is no real hope for hardware. The hundredths are always zero.
    let text = format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}00",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec.min(59)
    );
    let mut d = [0; 17];
    d[..16].copy_from_slice(text.as_bytes());
    d[16] = offset;
    Ok(d)
}

fn iso9660_dir_datetime_from_usec(usec: Usec, utc: bool) -> Result<[u8; 7]> {
    let t = localtime_or_gmtime_usec(usec, utc)?;
    validate_tm(&t)?;
    let year = u8::try_from(t.tm_year)
        .ok()
        .ok_or_else(|| log_error_synthetic!(Errno::ERANGE, "Year is incompatible with ISO9660."))?;
    Ok([
        year,
        t.tm_mon as u8 + 1,
        t.tm_mday as u8,
        t.tm_hour as u8,
        t.tm_min as u8,
        t.tm_sec.min(59) as u8,
        gmt_offset(&t)?,
    ])
}

/// The standard has two sets, a-characters and d-characters. Lower case letters are in neither, but
/// common practice.
fn iso9660_valid_string(s: &str, allow_a_chars: bool) -> bool {
    s.bytes().all(|c| match c {
        b'A'..=b'Z' | b'0'..=b'9' | b'_' => true,
        b'a'..=b'z' => allow_a_chars,
        c => allow_a_chars && b" !\"%&'()*+,-./:;<=>?".contains(&c),
    })
}

/// Padded with spaces.
fn iso9660_set_string(len: usize, source: Option<&str>, allow_a_chars: bool) -> Result<Vec<u8>> {
    let source = source.unwrap_or_default();
    if !iso9660_valid_string(source, allow_a_chars) || source.len() > len {
        return Err(Errno::EINVAL);
    }
    let mut target = source.as_bytes().to_vec();
    target.resize(len, b' ');
    Ok(target)
}

/// In theory this has d-characters only, but in practice a-characters are allowed.
pub fn iso9660_volume_name_valid(name: &str) -> bool {
    iso9660_valid_string(name, true) && name.len() <= 32
}

pub fn iso9660_system_name_valid(name: &str) -> bool {
    iso9660_valid_string(name, true) && name.len() <= 32
}

pub fn iso9660_publisher_name_valid(name: &str) -> bool {
    iso9660_valid_string(name, true) && name.len() <= 128
}

/// An entry for the root directory, which has no others than itself (0) and its parent (1).
fn directory_entry(block: &mut Block, time: &[u8; 7], ident: u8) {
    block
        .u8(DIRECTORY_ENTRY_SIZE)
        .u8(0)
        .both32(ISO9660_ROOT_DIRECTORY as u32)
        .both32(2 * u32::from(DIRECTORY_ENTRY_SIZE))
        .bytes(time)
        .u8(2) // directory
        .zeros(2)
        .both16(1)
        .u8(1)
        .u8(ident);
}

fn descriptor(kind: u8) -> Block {
    let mut block = Block::default();
    block.u8(kind).bytes(b"CD001").u8(1);
    block
}

/// Names of the image, `None` for empty ones.
#[derive(Clone, Copy, Default)]
pub struct Names<'a> {
    pub system: Option<&'a str>,
    pub volume: Option<&'a str>,
    pub publisher: Option<&'a str>,
}

fn write_primary_descriptor(fd: BorrowedFd, usec: Usec, utc: bool, names: Names<'_>) -> Result {
    let time = iso9660_dir_datetime_from_usec(usec, utc)?;
    let date = iso9660_datetime_from_usec(usec, utc)?;

    let mut b = descriptor(1);
    b.u8(0)
        .string(32, names.system, true)?
        .string(32, names.volume, true)?
        .zeros(8)
        .both32((ISO9660_START + ISO9660_SIZE) as u32)
        .zeros(32)
        .both16(1) // volume set size
        .both16(1) // volume sequence number
        .both16(ISO9660_BLOCK_SIZE as u16)
        .zeros(8 + 4 * 4); // path tables
    directory_entry(&mut b, &time, 0);
    b.string(128, None, false)? // volume set
        .string(128, names.publisher, true)?
        .string(128, None, true)? // data preparer
        .string(128, Some("SYSTEMD-REPART"), true)?
        .string(37, None, false)? // copyright, abstract, bibliographic file
        .string(37, None, false)?
        .string(37, None, false)?
        .bytes(&date) // creation
        .bytes(&date) // modification
        .bytes(&iso9660_datetime_zero()) // expiration
        .bytes(&iso9660_datetime_zero()) // effective
        .u8(1); // file structure version
    b.write(fd, ISO9660_PRIMARY_DESCRIPTOR)
        .map_err(|e| log_error_errno!(e, "Failed to write ISO9660 primary descriptor"))
}

fn write_eltorito_descriptor(fd: BorrowedFd) -> Result {
    let mut b = descriptor(0);
    let id = b"EL TORITO SPECIFICATION";
    b.bytes(id)
        .zeros(32 - id.len() + 32)
        .bytes(&(ISO9660_BOOT_CATALOG as u32).to_le_bytes());
    b.write(fd, ISO9660_ELTORITO_DESCRIPTOR)
        .map_err(|e| log_error_errno!(e, "Failed to write ISO9660 El-Torito descriptor"))
}

fn write_terminal_descriptor(fd: BorrowedFd) -> Result {
    descriptor(255)
        .write(fd, ISO9660_TERMINAL_DESCRIPTOR)
        .map_err(|e| log_error_errno!(e, "Failed to write ISO9660 terminal descriptor"))
}

/// The sum of all words of the entry is 0.
fn calculate_validation_entry_checksum(entry: &[u8]) -> u16 {
    entry
        .as_chunks()
        .0
        .iter()
        .fold(0u16, |sum, w| sum.wrapping_sub(u16::from_le_bytes(*w)))
}

fn write_boot_catalog(fd: BorrowedFd, load_block: u32) -> Result {
    let mut b = Block::default();
    b.u8(1) // header indicator
        .u8(0xef) // EFI
        .zeros(2 + 24 + 2)
        .bytes(&[0x55, 0xaa]);
    let checksum = calculate_validation_entry_checksum(&b.0);
    b.0[28..30].copy_from_slice(&checksum.to_le_bytes());

    b.u8(0x88) // bootable
        .u8(0) // no emulation
        .zeros(2 + 1 + 1)
        // UEFI: with 0 or 1 sectors the system partition extends to the end of the CD-ROM.
        .bytes(&0u16.to_le_bytes())
        .bytes(&load_block.to_le_bytes())
        .zeros(20);

    b.u8(0x91) // final header, no more entries
        .zeros(1 + 2 + 28);
    b.write(fd, ISO9660_BOOT_CATALOG)
        .map_err(|e| log_error_errno!(e, "Failed to write El-Torito boot catalog"))
}

fn write_directories(fd: BorrowedFd, usec: Usec, utc: bool) -> Result {
    let time = iso9660_dir_datetime_from_usec(usec, utc)?;
    let mut b = Block::default();
    directory_entry(&mut b, &time, 0);
    directory_entry(&mut b, &time, 1);
    b.write(fd, ISO9660_ROOT_DIRECTORY)
        .map_err(|e| log_error_errno!(e, "Failed to write ISO9660 root directory"))
}

/// `load_block` is where the ESP starts, in blocks of ISO 9660.
pub fn write_eltorito(
    fd: BorrowedFd,
    usec: Usec,
    utc: bool,
    load_block: u32,
    names: Names<'_>,
) -> Result {
    write_primary_descriptor(fd, usec, utc, names)?;
    write_eltorito_descriptor(fd)?;
    write_terminal_descriptor(fd)?;
    write_boot_catalog(fd, load_block)?;
    write_directories(fd, usec, utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    fn written() -> Vec<u8> {
        let fd = sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, nix::fcntl::OFlag::O_RDWR)
            .unwrap();
        let names = Names {
            volume: Some("My Volume"),
            ..Default::default()
        };
        write_eltorito(fd.as_fd(), 1_700_000_000_000_000, true, 0x1234, names).unwrap();
        let mut image = vec![0; ((ISO9660_START + ISO9660_SIZE) * ISO9660_BLOCK_SIZE) as usize];
        sd_basic::io_util::loop_read_exact(
            {
                nix::unistd::lseek(&fd, 0, nix::unistd::Whence::SeekSet).unwrap();
                fd.as_fd()
            },
            &mut image,
            false,
        )
        .unwrap();
        image
    }

    /// Offsets of ECMA-119 and the El Torito specification.
    #[test]
    fn fields_are_where_the_standards_have_them() {
        let image = written();
        let pvd = &image[16 * 2048..17 * 2048];
        assert_eq!(&pvd[..8], b"\x01CD001\x01\0");
        assert_eq!(&pvd[40..72], b"My Volume                       ");
        assert_eq!(pvd[128..132], [0, 8, 8, 0]); // block size
        assert_eq!(pvd[156], 34); // root directory
        assert_eq!(&pvd[813..830], b"2023111422132000\0"); // creation
        assert_eq!(pvd[881], 1); // version

        assert_eq!(
            &image[17 * 2048 + 7..17 * 2048 + 30],
            b"EL TORITO SPECIFICATION"
        );
        assert_eq!(image[17 * 2048 + 71..17 * 2048 + 75], [19, 0, 0, 0]);
        assert_eq!(image[18 * 2048], 255);

        let catalog = &image[19 * 2048..20 * 2048];
        assert_eq!(catalog[30..32], [0x55, 0xaa]);
        assert_eq!(calculate_validation_entry_checksum(&catalog[..32]), 0);
        assert_eq!(catalog[32], 0x88);
        assert_eq!(catalog[40..44], [0x34, 0x12, 0, 0]);
        assert_eq!(catalog[64], 0x91);
    }

    #[test]
    fn names() {
        assert!(iso9660_volume_name_valid("A volume (1.0)"));
        assert!(!iso9660_volume_name_valid("ä"));
        assert!(!iso9660_volume_name_valid(&"x".repeat(33)));
        assert!(iso9660_publisher_name_valid(&"x".repeat(128)));
        assert_eq!(iso9660_set_string(4, Some("a"), false), Err(Errno::EINVAL));
        assert_eq!(iso9660_set_string(4, Some("AB"), false).unwrap(), b"AB  ");
    }
}
