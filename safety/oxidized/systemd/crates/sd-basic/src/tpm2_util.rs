//! The part of `src/shared/tpm2-util.c` that tells whether there is a TPM.

use crate::efi_api::efi_has_tpm2;
use crate::errno::Errno;
use crate::stat_util::dir_is_empty;
use crate::virt::{Virtualization, detect_container};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct Tpm2Support: u32 {
        /// The firmware reports that a TPM was used.
        const FIRMWARE = 1 << 0;
        /// The kernel has a driver loaded for it.
        const DRIVER = 1 << 1;
        /// We support it ourselves, which is always the case.
        const SYSTEM = 1 << 2;
        /// The kernel has the subsystem enabled.
        const SUBSYSTEM = 1 << 3;
        /// What upstream needs the TSS libraries for can be done. That is always so and does not depend on the
        /// libraries, as sd-tpm2 has code of its own for it.
        const LIBRARIES = 1 << 4;
        const API = Self::FIRMWARE.bits() | Self::DRIVER.bits() | Self::SYSTEM.bits() | Self::SUBSYSTEM.bits()
            | Self::LIBRARIES.bits();
        /// The TPM has the command PolicyAuthorizeNV. This and the next one only a caller with a connection to
        /// the TPM can find out.
        const AUTHORIZE_NV = 1 << 5;
        /// The TPM has SHA-256.
        const SHA256 = 1 << 6;
        const API_PCRLOCK = Self::API.bits() | Self::AUTHORIZE_NV.bits() | Self::SHA256.bits();
        const LIBTSS2_ESYS = 1 << 7;
        const LIBTSS2_RC = 1 << 8;
        const LIBTSS2_MU = 1 << 9;
        const LIBTSS2_ALL = Self::LIBTSS2_ESYS.bits() | Self::LIBTSS2_RC.bits() | Self::LIBTSS2_MU.bits();
        const FULL = Self::API.bits() | Self::LIBTSS2_ALL.bits();
        /// All but the firmware, which systems that do not boot with EFI go without.
        const SOFTWARE = Self::FULL.bits() & !Self::FIRMWARE.bits();
    }
}

/// Which of the kinds of support asked for there are.
pub fn tpm2_support_full(mask: Tpm2Support) -> Tpm2Support {
    let mut support = Tpm2Support::SYSTEM | Tpm2Support::LIBRARIES | Tpm2Support::LIBTSS2_ALL;

    // Devices are not virtualized for containers, whose sysfs is likely the one of the host.
    let in_container = detect_container().is_ok_and(|v| v != Virtualization::None);
    if mask.intersects(Tpm2Support::SUBSYSTEM | Tpm2Support::DRIVER) && !in_container {
        match dir_is_empty("/sys/class/tpmrm", false) {
            Ok(false) => support |= Tpm2Support::SUBSYSTEM | Tpm2Support::DRIVER,
            Ok(true) => support |= Tpm2Support::SUBSYSTEM,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                crate::log_debug_errno!(
                    e,
                    "Unable to test whether /sys/class/tpmrm/ exists and is populated, assuming it is not"
                );
            }
        }
    }
    if mask.contains(Tpm2Support::FIRMWARE) && efi_has_tpm2() {
        support |= Tpm2Support::FIRMWARE;
    }
    support & mask
}

pub fn tpm2_support() -> Tpm2Support {
    tpm2_support_full(Tpm2Support::FULL)
}

pub fn tpm2_is_fully_supported() -> bool {
    tpm2_support() == Tpm2Support::FULL
}

pub fn tpm2_is_mostly_supported() -> bool {
    tpm2_support().contains(Tpm2Support::SOFTWARE)
}
