//! `src/boot/ticks.c`: how long the computer runs already.

use crate::firmware::stall;
use crate::runtime::Global;

#[cfg(target_arch = "x86_64")]
fn ticks_read_arch() -> u64 {
    // In a virtual machine the counter may be that of the host, or begin anywhere.
    if crate::vmm::in_hypervisor() {
        return 0;
    }
    // SAFETY: every x86_64 has it.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// What the processor says about its counter. 0 if it does not.
#[cfg(target_arch = "x86_64")]
fn ticks_freq_arch() -> u64 {
    use core::arch::x86_64::__cpuid;

    let r = __cpuid(0);
    let max_leaf = r.eax;
    // Leaf 0x15 is Intel only.
    if max_leaf < 0x15 || crate::vmm::signature([r.ebx, r.edx, r.ecx]) != *b"GenuineIntel" {
        return 0;
    }
    let r = __cpuid(0x15);
    let (denominator, numerator, crystal_hz) = (u64::from(r.eax), u64::from(r.ebx), r.ecx);
    if denominator == 0 || numerator == 0 {
        return 0;
    }
    let mut freq = u64::from(crystal_hz);
    if freq == 0 {
        // The frequency of the processor is a multiple of it.
        if max_leaf < 0x16 {
            return 0;
        }
        freq = u64::from(__cpuid(0x16).eax) * 1000 * 1000 * denominator / numerator;
    }
    freq * numerator / denominator
}

#[cfg(target_arch = "aarch64")]
fn ticks_read_arch() -> u64 {
    let ticks;
    // SAFETY: it only reads a register.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack)) };
    ticks
}

#[cfg(target_arch = "aarch64")]
fn ticks_freq_arch() -> u64 {
    let freq;
    // SAFETY: it only reads a register.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack)) };
    freq
}

fn ticks_freq() -> u64 {
    static CACHE: Global<u64> = Global::new(0);
    if CACHE.get() == 0 {
        CACHE.set(ticks_freq_arch());
    }
    if CACHE.get() == 0 {
        // Count what happens in a millisecond. The counter can have started again meanwhile.
        let start = ticks_read_arch();
        stall(1000);
        let ticks = ticks_read_arch().saturating_sub(start);
        CACHE.set(ticks.saturating_mul(1000));
    }
    CACHE.get()
}

/// Microseconds, or 0 if there is no good clock.
pub fn time_usec() -> u64 {
    let ticks = ticks_read_arch();
    if ticks == 0 {
        return 0;
    }
    match ticks_freq() {
        0 => 0,
        // Upstream multiplies first with 64 bits, which is too little after a few hours.
        freq => u64::try_from(u128::from(ticks) * 1_000_000 / u128::from(freq)).unwrap_or(0),
    }
}
