//! `src/shared/boot-timestamps.c`.

use crate::acpi_fpdt::acpi_get_boot_usec;
use crate::efi_loader::efi_loader_get_boot_usec;
use crate::errno::Result;
use crate::time::{DualTimestamp, Usec};

fn relative_to_kernel(n: DualTimestamp, before_kernel: Usec) -> DualTimestamp {
    DualTimestamp {
        monotonic: before_kernel,
        realtime: n.realtime.saturating_sub(n.monotonic + before_kernel),
    }
}

/// When the firmware and the boot loader started. The monotonic timestamps tell how long before the
/// kernel that was, i.e. they are to be read as negative. `n` is the current time.
pub fn boot_timestamps(n: Option<DualTimestamp>) -> Result<(DualTimestamp, DualTimestamp)> {
    let n = n.unwrap_or_else(DualTimestamp::now);
    let (x, y) = acpi_get_boot_usec().or_else(|_| efi_loader_get_boot_usec())?;
    Ok((relative_to_kernel(n, y), relative_to_kernel(n, y - x)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // From `src/test/test-boot-timestamps.c`.
    #[test]
    fn test_boot_timestamps() {
        let n = DualTimestamp::now();
        // Without EFI, or without the privileges to read the table.
        let Ok((firmware, loader)) = boot_timestamps(Some(n)) else {
            return;
        };
        assert!(firmware.monotonic >= loader.monotonic);
        assert!(firmware.realtime <= loader.realtime && loader.realtime < n.realtime);
    }

    #[test]
    fn test_relative_to_kernel() {
        let n = DualTimestamp {
            realtime: 1000,
            monotonic: 100,
        };
        assert_eq!(
            relative_to_kernel(n, 50),
            DualTimestamp {
                realtime: 850,
                monotonic: 50
            }
        );
        assert_eq!(
            relative_to_kernel(n, 5000),
            DualTimestamp {
                realtime: 0,
                monotonic: 5000
            }
        );
    }
}
