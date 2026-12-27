//! `src/udev/mtd_probe/probe_smartmedia.c`

use std::os::fd::BorrowedFd;

use nix::unistd::{Whence, lseek, read};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result};
use sd_shared::log_full_synthetic;

use crate::{MTD_NANDFLASH, MtdInfo};

/// Always, but a sector may consist of two pages.
const SM_SECTOR_SIZE: usize = 512;
const SM_SMALL_PAGE: usize = 256;

const CIS_SIGNATURE: [u8; 10] = [0x01, 0x03, 0xD9, 0x01, 0xFF, 0x18, 0x02, 0xDF, 0x01, 0x20];

pub fn probe_smart_media(mtd_fd: BorrowedFd, info: &MtdInfo) -> Result {
    if info.type_ != MTD_NANDFLASH {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Not marked MTD_NANDFLASH."
        ));
    }

    let sector_size = info.writesize as usize;
    if ![SM_SECTOR_SIZE, SM_SMALL_PAGE].contains(&sector_size) {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "Unexpected sector size: {sector_size}"
        ));
    }

    let spare_count = match info.size / (1024 * 1024) {
        1 | 2 => 6,
        4 => 12,
        _ => 24,
    };

    // The card information structure is in the first sector that is readable.
    let mut cis_buffer = [0; SM_SECTOR_SIZE];
    let cis_found = (0..i64::from(info.erasesize) * spare_count)
        .step_by(sector_size)
        .any(|offset| {
            let _ = lseek(mtd_fd, offset, Whence::SeekSet);
            read(mtd_fd, &mut cis_buffer) == Ok(SM_SECTOR_SIZE)
        });
    if !cis_found {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "CIS not found"
        ));
    }

    if !cis_buffer.starts_with(&CIS_SIGNATURE)
        && !cis_buffer[SM_SMALL_PAGE..].starts_with(&CIS_SIGNATURE)
    {
        return Err(log_full_synthetic!(
            LOG_DEBUG,
            Errno::EINVAL,
            "CIS signature didn't match"
        ));
    }

    println!("MTD_FTL=smartmedia");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::AsFd;

    use super::*;

    fn probe(content: &[u8], info: MtdInfo) -> Result {
        let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
        let _cleanup = sd_basic::rm_rf::RemoveOnDrop(Some(dir.clone()));
        let path = format!("{dir}/mtd");
        std::fs::File::create(&path)
            .unwrap()
            .write_all(content)
            .unwrap();
        probe_smart_media(std::fs::File::open(&path).unwrap().as_fd(), &info)
    }

    fn nand(writesize: u32) -> MtdInfo {
        MtdInfo {
            type_: MTD_NANDFLASH,
            size: 1 << 20,
            erasesize: 16384,
            writesize,
            ..Default::default()
        }
    }

    #[test]
    fn signature() {
        let mut sector = [0xff; 1024];
        assert_eq!(probe(&sector, nand(512)), Err(Errno::EINVAL));
        sector[256..266].copy_from_slice(&CIS_SIGNATURE);
        assert_eq!(probe(&sector, nand(512)), Ok(()));
        sector.copy_within(256..266, 0);
        assert_eq!(probe(&sector, nand(256)), Ok(()));
        assert_eq!(probe(&sector, nand(2048)), Err(Errno::EINVAL));
        assert_eq!(probe(&sector[..100], nand(256)), Err(Errno::EINVAL));
        assert_eq!(
            probe(
                &sector,
                MtdInfo {
                    type_: 3,
                    ..nand(512)
                }
            ),
            Err(Errno::EINVAL)
        );
    }
}
