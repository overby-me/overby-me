//! Whether we are in a virtual machine that is protected from its host, so that nothing the host
//! passes to us can be trusted.

use std::sync::OnceLock;

string_table! {
    pub enum ConfidentialVirtualization {
        None = "none",
        Sev = "sev",
        SevEs = "sev-es",
        SevSnp = "sev-snp",
        Tdx = "tdx",
        Protvirt = "protvirt",
        Cca = "cca",
    }
}

pub fn detect_confidential_virtualization() -> ConfidentialVirtualization {
    static CACHED: OnceLock<ConfidentialVirtualization> = OnceLock::new();
    *CACHED.get_or_init(detect)
}

#[cfg(target_arch = "x86_64")]
use x86::detect;

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::ConfidentialVirtualization as V;
    use crate::errno::errno_of;
    use crate::{Errno, Result};
    use std::arch::x86_64::{__cpuid_count, CpuidResult};
    use std::os::unix::fs::FileExt;

    const FEATURE_HYPERVISOR: u32 = 1 << 31;

    const AMD_GET_ENCRYPTED_MEMORY_CAPABILITIES: u32 = 0x8000_001f;
    const EAX_SEV: u32 = 1 << 1;
    const MSR_AMD64_SEV: u64 = 0xc001_0131;
    const MSR_SEV: u64 = 1 << 0;
    const MSR_SEV_ES: u64 = 1 << 1;
    const MSR_SEV_SNP: u64 = 1 << 2;

    const INTEL_TDX_ENUMERATION: u32 = 0x21;

    const HYPERV_VENDOR_AND_MAX_FUNCTIONS: u32 = 0x4000_0000;
    const HYPERV_FEATURES: u32 = 0x4000_0003;
    const HYPERV_ISOLATION_CONFIG: u32 = 0x4000_000c;
    const HYPERV_MIN: u32 = 0x4000_0005;
    const HYPERV_MAX: u32 = 0x4000_ffff;
    /// The root partition.
    const HYPERV_CPU_MANAGEMENT: u32 = 1 << 12;
    /// A confidential one.
    const HYPERV_ISOLATION: u32 = 1 << 22;
    const HYPERV_ISOLATION_TYPE_MASK: u32 = 0xf;
    const HYPERV_ISOLATION_TYPE_SNP: u32 = 2;
    const HYPERV_ISOLATION_TYPE_TDX: u32 = 3;

    /// Leaves that do not exist return the data of another one, which is why signatures are compared.
    #[allow(unused_unsafe)]
    fn cpuid(leaf: u32) -> CpuidResult {
        // SAFETY: every x86-64 processor has this instruction.
        let r = unsafe { __cpuid_count(leaf, 0) };
        log_debug!(
            "CPUID func {leaf:x} result {:x} {:x} {:x} {:x}",
            r.eax,
            r.ebx,
            r.ecx,
            r.edx
        );
        r
    }

    fn signature(registers: [u32; 3]) -> [u8; 12] {
        let mut sig = [0; 12];
        for (bytes, r) in sig.as_chunks_mut::<4>().0.iter_mut().zip(registers) {
            *bytes = r.to_le_bytes();
        }
        sig
    }

    /// The order Intel and AMD have the registers in.
    fn cpu_signature(leaf: u32) -> [u8; 12] {
        let r = cpuid(leaf);
        signature([r.ebx, r.edx, r.ecx])
    }

    fn read_msr(index: u64) -> Result<u64> {
        let f = std::fs::File::open("/dev/cpu/0/msr").map_err(|e| errno_of(&e))?;
        let mut v = [0; 8];
        match f.read_at(&mut v, index).map_err(|e| errno_of(&e))? {
            8 => Ok(u64::from_ne_bytes(v)),
            _ => Err(Errno::EIO),
        }
    }

    fn is_hyperv_cvm(isolation_type: u32) -> bool {
        let r = cpuid(HYPERV_VENDOR_AND_MAX_FUNCTIONS);
        if !(HYPERV_MIN..=HYPERV_MAX).contains(&r.eax)
            || signature([r.ebx, r.ecx, r.edx]) != *b"Microsoft Hv"
        {
            return false;
        }
        let features = cpuid(HYPERV_FEATURES).ebx;
        features & HYPERV_ISOLATION != 0
            && features & HYPERV_CPU_MANAGEMENT == 0
            && cpuid(HYPERV_ISOLATION_CONFIG).ebx & HYPERV_ISOLATION_TYPE_MASK == isolation_type
    }

    /// The bits of the stronger variants imply those of the weaker ones.
    pub(super) fn sev_from_msr(v: u64) -> V {
        if v & MSR_SEV_SNP != 0 {
            V::SevSnp
        } else if v & MSR_SEV_ES != 0 {
            V::SevEs
        } else if v & MSR_SEV != 0 {
            V::Sev
        } else {
            V::None
        }
    }

    fn detect_sev() -> V {
        if cpuid(0x8000_0000).eax < AMD_GET_ENCRYPTED_MEMORY_CAPABILITIES {
            return V::None;
        }
        if cpuid(AMD_GET_ENCRYPTED_MEMORY_CAPABILITIES).eax & EAX_SEV == 0 {
            // Azure hides this from its guests.
            log_debug!("No sev in CPUID, trying hyperv CPUID");
            return if is_hyperv_cvm(HYPERV_ISOLATION_TYPE_SNP) {
                V::SevSnp
            } else {
                V::None
            };
        }
        match read_msr(MSR_AMD64_SEV) {
            Ok(v) => sev_from_msr(v),
            Err(e) => {
                // The kernel module may be missing. Err on the safe side, or else we would trust the host.
                log_debug_errno!(e, "Failed to read SEV MSR, assuming SEV");
                V::Sev
            }
        }
    }

    fn detect_tdx() -> V {
        if cpu_signature(INTEL_TDX_ENUMERATION) == *b"IntelTDX    " {
            return V::Tdx;
        }
        log_debug!("No tdx in CPUID, trying hyperv CPUID");
        if is_hyperv_cvm(HYPERV_ISOLATION_TYPE_TDX) {
            V::Tdx
        } else {
            V::None
        }
    }

    pub(super) fn detect() -> V {
        if cpuid(1).ecx & FEATURE_HYPERVISOR == 0 {
            return V::None;
        }
        match &cpu_signature(0) {
            b"AuthenticAMD" => detect_sev(),
            b"GenuineIntel" => detect_tdx(),
            _ => V::None,
        }
    }
}

#[cfg(target_arch = "s390x")]
fn detect() -> ConfidentialVirtualization {
    match std::fs::read("/sys/firmware/uv/prot_virt_guest") {
        Ok(s) if s.first() == Some(&b'1') => ConfidentialVirtualization::Protvirt,
        _ => ConfidentialVirtualization::None,
    }
}

#[cfg(target_arch = "aarch64")]
fn detect() -> ConfidentialVirtualization {
    let paths = [
        "/sys/firmware/cca/realm_guest",
        "/sys/devices/platform/arm-cca-dev",
    ];
    if paths.iter().any(|p| std::path::Path::new(p).exists()) {
        ConfidentialVirtualization::Cca
    } else {
        ConfidentialVirtualization::None
    }
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "s390x", target_arch = "aarch64")))]
fn detect() -> ConfidentialVirtualization {
    log_debug!("No confidential virtualization detection on this architecture");
    ConfidentialVirtualization::None
}

#[cfg(test)]
mod tests {
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn strongest_variant_of_sev_counts() {
        use super::ConfidentialVirtualization as V;
        use super::x86::sev_from_msr;

        assert_eq!(
            [0, 1, 3, 7].map(sev_from_msr),
            [V::None, V::Sev, V::SevEs, V::SevSnp]
        );
    }
}
