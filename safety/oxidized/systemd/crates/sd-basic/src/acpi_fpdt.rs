//! `src/shared/acpi-fpdt.c`: the Firmware Performance Data Table of ACPI.

use std::os::unix::fs::FileExt;

use crate::errno::{Errno, Result, errno_of};
use crate::fileio::{read_full_virtual_file, read_timestamp_file};
use crate::time::{NSEC_PER_HOUR, NSEC_PER_USEC, Nsec, Usec};

const ACPI_TABLE_HEADER_SIZE: usize = 36;
const ACPI_FPDT_HEADER_SIZE: usize = 16;
const ACPI_FPDT_BOOT_HEADER_SIZE: usize = 8;
const ACPI_FPDT_BOOT_SIZE: usize = 48;

const ACPI_FPDT_TYPE_BOOT: u16 = 0;
const ACPI_FPDT_BOOT_REC: u16 = 2;

/// `ENODATA` if this was not an EFI boot, `EINVAL` if the times are nonsense.
fn check(start: Nsec, end: Nsec) -> Result<(Usec, Usec)> {
    if end == 0 {
        return Err(Errno::ENODATA);
    }
    if start == 0 || end < start || end > NSEC_PER_HOUR {
        return Err(Errno::EINVAL);
    }
    Ok((start / NSEC_PER_USEC, end / NSEC_PER_USEC))
}

/// The kernel parses the table since 5.12 on x86, and 6.2 on arm64.
fn acpi_get_boot_usec_kernel_parsed() -> Result<(Usec, Usec)> {
    let end = read_timestamp_file("/sys/firmware/acpi/fpdt/boot/exitbootservice_end_ns")?;
    if end == 0 {
        return Err(Errno::ENODATA);
    }
    check(
        read_timestamp_file("/sys/firmware/acpi/fpdt/boot/bootloader_launch_ns")?,
        end,
    )
}

/// The caller has checked that `b` is long enough.
fn field<const N: usize>(b: &[u8], offset: usize) -> [u8; N] {
    std::array::from_fn(|i| b[offset + i])
}

/// The physical address of the Firmware Basic Boot Performance Data Record.
fn find_boot_record(table: &[u8]) -> Result<u64> {
    if table.len() < ACPI_TABLE_HEADER_SIZE + ACPI_FPDT_HEADER_SIZE
        || table.len() != u32::from_le_bytes(field(table, 4)) as usize
        || !table.starts_with(b"FPDT")
    {
        return Err(Errno::EINVAL);
    }

    let mut records = &table[ACPI_TABLE_HEADER_SIZE..];
    while records.len() >= 3 {
        let length = usize::from(records[2]);
        if length == 0 {
            break;
        }
        if u16::from_le_bytes(field(records, 0)) == ACPI_FPDT_TYPE_BOOT
            && length == ACPI_FPDT_HEADER_SIZE
            && length <= records.len()
        {
            return Some(u64::from_le_bytes(field(records, 8)))
                .filter(|p| *p != 0)
                .ok_or(Errno::ENODATA);
        }
        records = records.get(length..).unwrap_or_default();
    }
    Err(Errno::ENODATA)
}

/// When the firmware started the boot loader, and when that was done, both since the firmware was
/// started.
pub fn acpi_get_boot_usec() -> Result<(Usec, Usec)> {
    match acpi_get_boot_usec_kernel_parsed() {
        // The kernel is too old, so go to /dev/mem, if we may.
        Err(Errno::ENOENT) => {}
        r => return r,
    }

    let ptr = find_boot_record(&read_full_virtual_file("/sys/firmware/acpi/tables/FPDT")?)?;
    let mem = std::fs::File::open("/dev/mem").map_err(|e| errno_of(&e))?;
    let read = |b: &mut [u8], offset| match mem.read_at(b, offset) {
        Ok(l) if l == b.len() => Ok(()),
        Ok(_) => Err(Errno::EINVAL),
        Err(e) => Err(errno_of(&e)),
    };

    let mut hbrec = [0; ACPI_FPDT_BOOT_HEADER_SIZE];
    read(&mut hbrec, ptr)?;
    if !hbrec.starts_with(b"FBPT")
        || (u32::from_le_bytes(field(&hbrec, 4)) as usize)
            < ACPI_FPDT_BOOT_HEADER_SIZE + ACPI_FPDT_BOOT_SIZE
    {
        return Err(Errno::EINVAL);
    }

    let mut brec = [0; ACPI_FPDT_BOOT_SIZE];
    read(&mut brec, ptr + ACPI_FPDT_BOOT_HEADER_SIZE as u64)?;
    if usize::from(brec[2]) != ACPI_FPDT_BOOT_SIZE
        || u16::from_le_bytes(field(&brec, 0)) != ACPI_FPDT_BOOT_REC
    {
        return Err(Errno::EINVAL);
    }
    let startup_start = u64::from_le_bytes(field(&brec, 24));
    let exit_services_exit = u64::from_le_bytes(field(&brec, 40));
    check(startup_start, exit_services_exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(records: &[(u16, u8, u64)]) -> Vec<u8> {
        let mut t = vec![0; ACPI_TABLE_HEADER_SIZE];
        for (kind, length, ptr) in records {
            t.extend_from_slice(&kind.to_le_bytes());
            t.extend_from_slice(&[*length, 1, 0, 0, 0, 0]);
            t.extend_from_slice(&ptr.to_le_bytes());
        }
        t[..4].copy_from_slice(b"FPDT");
        let length = t.len() as u32;
        t[4..8].copy_from_slice(&length.to_le_bytes());
        t
    }

    #[test]
    fn test_find_boot_record() {
        assert_eq!(
            find_boot_record(&table(&[(1, 16, 5), (0, 16, 0x1234)])),
            Ok(0x1234)
        );
        assert_eq!(find_boot_record(&table(&[(1, 16, 5)])), Err(Errno::ENODATA));
        assert_eq!(find_boot_record(&table(&[(0, 16, 0)])), Err(Errno::ENODATA));
        assert_eq!(
            find_boot_record(&table(&[(1, 0, 5), (0, 16, 1)])),
            Err(Errno::ENODATA)
        );
        assert_eq!(
            find_boot_record(&table(&[(1, 200, 5)])),
            Err(Errno::ENODATA)
        );
        assert_eq!(find_boot_record(&table(&[])), Err(Errno::EINVAL));
        let mut t = table(&[(0, 16, 1)]);
        t.push(0);
        assert_eq!(find_boot_record(&t), Err(Errno::EINVAL));
    }

    #[test]
    fn test_check() {
        assert_eq!(check(5_000, 9_000), Ok((5, 9)));
        assert_eq!(check(5_000, 0), Err(Errno::ENODATA));
        assert_eq!(check(0, 9_000), Err(Errno::EINVAL));
        assert_eq!(check(9_000, 5_000), Err(Errno::EINVAL));
        assert_eq!(check(1, NSEC_PER_HOUR + 1), Err(Errno::EINVAL));
    }
}
