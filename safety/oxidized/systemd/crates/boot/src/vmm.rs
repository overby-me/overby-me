//! `src/boot/vmm.c`: virtual machines, among them confidential ones, where the host is not trusted.
//!
//! Keep it like `src/basic/confidential-virt.c`, that is `sd_basic::confidential_virt`.

use crate::device_path_util::{DevicePath, device_path_startswith};
use crate::drivers::reconnect_all_drivers;
use crate::efi::*;
use crate::efi_efivars::efivar_get_raw;
use crate::firmware::{handle_device_path, locate_handles};
use crate::proto::device_path::*;
use crate::proto::file_io::*;
use crate::runtime::Global;
use crate::smbios::smbios_in_hypervisor;
use crate::util::open_volume;

const QEMU_KERNEL_LOADER_FS_MEDIA_GUID: EFI_GUID = EFI_GUID::new(
    0x1428f772,
    0xb64a,
    0x441e,
    [0xb8, 0xc3, 0x9e, 0xbd, 0xd7, 0xf8, 0x93, 0xc7],
);

const VMM_BOOT_ORDER_GUID: EFI_GUID = EFI_GUID::new(
    0x668f4529,
    0x63d0,
    0x4bb5,
    [0xb6, 0x5d, 0x6f, 0xbb, 0x9d, 0x36, 0xa4, 0x4a],
);

/// Whether we were not started from a disk, but by `qemu -kernel systemd-bootx64.efi` or as a part of the firmware.
pub fn is_direct_boot(device: EFI_HANDLE) -> bool {
    let Ok(dp) = handle_device_path(device) else {
        return false;
    };
    dp.nodes().next().is_some_and(|first| {
        first.is(MEDIA_DEVICE_PATH, MEDIA_PIWG_FW_VOL_DP)
            || first.is(MEDIA_DEVICE_PATH, MEDIA_VENDOR_DP)
                && first.field(0) == Some(QEMU_KERNEL_LOADER_FS_MEDIA_GUID.to_bytes())
    })
}

/// The ESP, if we were not started from it: the first file system with a directory \EFI.
///
/// OVMF has the order of devices of QEMU (`bootindex=`) in the variables VMMBootOrderNNNN, each with a path such as
/// PciRoot(0x0)/Pci(0x14,0x0)/Scsi(0x4,0x0). They come first, and all file systems at last.
pub fn vmm_open() -> Result<(EFI_HANDLE, File)> {
    // So that there is every file system. On real hardware this would take too long.
    let _ = reconnect_all_drivers();

    let handles = locate_handles::<EFI_SIMPLE_FILE_SYSTEM_PROTOCOL>()?;
    let mut order = 0;
    loop {
        let name = xasprintf!("VMMBootOrder{order:04x}");
        let variable = efivar_get_raw(&VMM_BOOT_ORDER_GUID, &name).unwrap_or_default();
        let dp = DevicePath::from_bytes(&variable);

        for handle in &handles {
            let fs = handle_device_path(*handle)?;
            if dp.is_some_and(|dp| !device_path_startswith(&fs, dp)) {
                continue;
            }
            let Ok(root_dir) = open_volume(*handle) else {
                continue;
            };
            let attributes = EFI_FILE_READ_ONLY | EFI_FILE_DIRECTORY;
            if root_dir
                .open(u!("\\EFI"), EFI_FILE_MODE_READ, attributes)
                .is_ok()
            {
                return Ok((*handle, root_dir));
            }
        }
        if dp.is_none() {
            return Err(EFI_NOT_FOUND);
        }
        order += 1;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod x86 {
    use core::arch::x86_64::{__cpuid, __cpuid_count};

    const CPUID_GET_HIGHEST_FUNCTION: u32 = 0x80000000;
    const CPUID_AMD_GET_ENCRYPTED_MEMORY_CAPABILITIES: u32 = 0x8000001f;
    const MSR_AMD64_SEV: u32 = 0xc0010131;
    const CPUID_INTEL_TDX_ENUMERATION: u32 = 0x21;
    const CPUID_HYPERV_VENDOR_AND_MAX_FUNCTIONS: u32 = 0x40000000;
    const CPUID_HYPERV_FEATURES: u32 = 0x40000003;
    const CPUID_HYPERV_ISOLATION_CONFIG: u32 = 0x4000000c;
    const CPUID_HYPERV_MIN: u32 = 0x40000005;
    const CPUID_HYPERV_MAX: u32 = 0x4000ffff;
    const CPUID_FEATURE_HYPERVISOR: u32 = 1 << 31;
    const CPUID_HYPERV_CPU_MANAGEMENT: u32 = 1 << 12;
    const CPUID_HYPERV_ISOLATION: u32 = 1 << 22;
    const CPUID_HYPERV_ISOLATION_TYPE_MASK: u32 = 0xf;
    const CPUID_HYPERV_ISOLATION_TYPE_SNP: u32 = 2;
    const CPUID_HYPERV_ISOLATION_TYPE_TDX: u32 = 3;
    const EAX_SEV: u32 = 1 << 1;
    /// SEV, SEV-ES or SEV-SNP
    const MSR_SEV_ANY: u64 = 0b111;

    pub fn cpuid_in_hypervisor() -> bool {
        __cpuid(1).ecx & CPUID_FEATURE_HYPERVISOR != 0
    }

    /// # Safety
    /// The processor has this one, or there is an exception.
    unsafe fn msr(index: u32) -> u64 {
        let (low, high): (u32, u32);
        // SAFETY: it only reads, and we run with the highest privileges.
        unsafe {
            core::arch::asm!("rdmsr", in("ecx") index, out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags));
        }
        u64::from(high) << 32 | u64::from(low)
    }

    fn detect_hyperv_cvm(isoltype: u32) -> bool {
        let r = __cpuid_count(CPUID_HYPERV_VENDOR_AND_MAX_FUNCTIONS, 0);
        if !(CPUID_HYPERV_MIN..=CPUID_HYPERV_MAX).contains(&r.eax)
            || super::signature([r.ebx, r.ecx, r.edx]) != *b"Microsoft Hv"
        {
            return false;
        }
        let features = __cpuid(CPUID_HYPERV_FEATURES).ebx;
        features & CPUID_HYPERV_ISOLATION != 0
            && features & CPUID_HYPERV_CPU_MANAGEMENT == 0
            && __cpuid(CPUID_HYPERV_ISOLATION_CONFIG).ebx & CPUID_HYPERV_ISOLATION_TYPE_MASK
                == isoltype
    }

    fn detect_sev() -> bool {
        if __cpuid(CPUID_GET_HIGHEST_FUNCTION).eax < CPUID_AMD_GET_ENCRYPTED_MEMORY_CAPABILITIES {
            return false;
        }
        if __cpuid(CPUID_AMD_GET_ENCRYPTED_MEMORY_CAPABILITIES).eax & EAX_SEV == 0 {
            // Azure hides this from its guests.
            return detect_hyperv_cvm(CPUID_HYPERV_ISOLATION_TYPE_SNP);
        }
        // SAFETY: a processor that can encrypt memory has it.
        unsafe { msr(MSR_AMD64_SEV) & MSR_SEV_ANY != 0 }
    }

    fn detect_tdx() -> bool {
        // A processor without this leaf gives us that of another one.
        let r = __cpuid_count(CPUID_INTEL_TDX_ENUMERATION, 0);
        super::signature([r.ebx, r.edx, r.ecx]) == *b"IntelTDX    "
            || detect_hyperv_cvm(CPUID_HYPERV_ISOLATION_TYPE_TDX)
    }

    pub fn is_confidential_vm() -> bool {
        if !cpuid_in_hypervisor() {
            return false;
        }
        let r = __cpuid_count(0, 0);
        match &super::signature([r.ebx, r.edx, r.ecx]) {
            b"AuthenticAMD" => detect_sev(),
            b"GenuineIntel" => detect_tdx(),
            _ => false,
        }
    }
}

/// What CPUID has to say in letters.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub(crate) fn signature(registers: [u32; 3]) -> [u8; 12] {
    let mut s = [0; 12];
    for (bytes, r) in s.as_chunks_mut().0.iter_mut().zip(registers) {
        *bytes = r.to_le_bytes();
    }
    s
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
mod x86 {
    pub fn cpuid_in_hypervisor() -> bool {
        false
    }

    pub fn is_confidential_vm() -> bool {
        false
    }
}

pub fn in_hypervisor() -> bool {
    static CACHE: Global<Option<bool>> = Global::new(None);
    if let Some(b) = CACHE.get() {
        return b;
    }
    let b = x86::cpuid_in_hypervisor() || smbios_in_hypervisor();
    CACHE.set(Some(b));
    b
}

pub fn is_confidential_vm() -> bool {
    x86::is_confidential_vm()
}
