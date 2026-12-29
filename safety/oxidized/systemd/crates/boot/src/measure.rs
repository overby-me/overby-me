//! `src/boot/measure.c`: measurements into the TPM, or into what a confidential virtual machine has instead, with a record in the event log.
//!
//! Old records are `EV_IPL`, which nobody recognizes as ours, and their format is an interface that cannot change. New ones are
//! `EV_EVENT_TAG` with a tag.

use alloc::vec::Vec;
use core::mem::offset_of;

use crate::config::ENABLE_TPM;
use crate::efi::*;
use crate::efi_string::{CStr16, xstr8_to_16};
use crate::firmware::{Interface, locate_protocol};
use crate::proto::cc_measurement::*;
use crate::proto::tcg::*;
use crate::tpm2_pcr::TPM2_PCR_KERNEL_CONFIG;
use crate::util::POINTER_TO_PHYSICAL_ADDRESS;

/// `EFI_TCG2_EVENT` and `EFI_CC_EVENT`, which only differ in the meaning of `index`: the size, a packed header of 14 bytes, the event.
fn make_event(index: u32, event_type: u32, version: u16, event: &[&[u8]]) -> Result<Vec<u8>> {
    let size = 18 + event.iter().map(|e| e.len()).sum::<usize>();
    let mut v = Vec::with_capacity(size);
    v.extend(
        u32::try_from(size)
            .map_err(|_e| EFI_BAD_BUFFER_SIZE)?
            .to_le_bytes(),
    );
    v.extend(14u32.to_le_bytes());
    v.extend(version.to_le_bytes());
    v.extend(index.to_le_bytes());
    v.extend(event_type.to_le_bytes());
    v.extend(event.iter().copied().flatten());
    Ok(v)
}

fn tpm2_hash_log_extend(tcg: Interface<EFI_TCG2_PROTOCOL>, buffer: &[u8], event: &[u8]) -> Result {
    // SAFETY: the firmware only reads, and the event begins with its size.
    unsafe {
        (tcg.HashLogExtendEvent)(
            tcg.as_ptr(),
            0,
            POINTER_TO_PHYSICAL_ADDRESS(buffer.as_ptr()),
            buffer.len() as u64,
            event.as_ptr(),
        )
    }
    .ok()
}

fn tpm2_measure_to_pcr_and_tagged_event_log(
    tcg: Interface<EFI_TCG2_PROTOCOL>,
    pcrindex: u32,
    buffer: &[u8],
    event_id: u32,
    description: &CStr16,
) -> Result {
    let desc = description.as_bytes_with_nul();
    let desc_len = u32::try_from(desc.len()).map_err(|_e| EFI_BAD_BUFFER_SIZE)?;
    let event = make_event(
        pcrindex,
        EV_EVENT_TAG,
        EFI_TCG2_EVENT_HEADER_VERSION,
        &[&event_id.to_le_bytes(), &desc_len.to_le_bytes(), desc],
    )?;
    tpm2_hash_log_extend(tcg, buffer, &event)
}

fn tpm2_measure_to_pcr_and_ipl_event_log(
    tcg: Interface<EFI_TCG2_PROTOCOL>,
    pcrindex: u32,
    buffer: &[u8],
    description: &CStr16,
) -> Result {
    let event = make_event(
        pcrindex,
        EV_IPL,
        EFI_TCG2_EVENT_HEADER_VERSION,
        &[description.as_bytes_with_nul()],
    )?;
    tpm2_hash_log_extend(tcg, buffer, &event)
}

fn cc_measure_to_mr_and_ipl_event_log(
    cc: Interface<EFI_CC_MEASUREMENT_PROTOCOL>,
    pcrindex: u32,
    buffer: &[u8],
    description: &CStr16,
) -> Result {
    let mut mr = 0;
    // SAFETY: there is a place for the result.
    if unsafe { (cc.MapPcrToMrIndex)(cc.as_ptr(), pcrindex, &raw mut mr) } != EFI_SUCCESS {
        return Err(EFI_NOT_FOUND);
    }
    let event = make_event(
        mr,
        EV_IPL,
        EFI_CC_EVENT_HEADER_VERSION,
        &[description.as_bytes_with_nul()],
    )?;
    // SAFETY: the firmware only reads, and the event begins with its size.
    unsafe {
        (cc.HashLogExtendEvent)(
            cc.as_ptr(),
            0,
            POINTER_TO_PHYSICAL_ADDRESS(buffer.as_ptr()),
            buffer.len() as u64,
            event.as_ptr(),
        )
    }
    .ok()
}

fn cc_interface_check() -> Option<Interface<EFI_CC_MEASUREMENT_PROTOCOL>> {
    if !ENABLE_TPM {
        return None;
    }
    let cc = locate_protocol::<EFI_CC_MEASUREMENT_PROTOCOL>().ok()?;
    let mut capability = EFI_CC_BOOT_SERVICE_CAPABILITY {
        Size: size_of::<EFI_CC_BOOT_SERVICE_CAPABILITY>() as u8,
        ..Default::default()
    };
    // SAFETY: there is a place for the result.
    unsafe { (cc.GetCapability)(cc.as_ptr(), &raw mut capability) }
        .ok()
        .ok()?;
    (capability.SupportedEventLogs & EFI_CC_EVENT_LOG_FORMAT_TCG_2 != 0).then_some(cc)
}

/// The TPM, and the version of the protocol.
fn tcg2_interface_check() -> Option<(Interface<EFI_TCG2_PROTOCOL>, [u8; 2])> {
    if !ENABLE_TPM {
        return None;
    }
    let tcg = locate_protocol::<EFI_TCG2_PROTOCOL>().ok()?;
    let mut capability = EFI_TCG2_BOOT_SERVICE_CAPABILITY {
        Size: size_of::<EFI_TCG2_BOOT_SERVICE_CAPABILITY>() as u8,
        ..Default::default()
    };
    // SAFETY: there is a place for the result.
    unsafe { (tcg.GetCapability)(tcg.as_ptr(), &raw mut capability) }
        .ok()
        .ok()?;
    // The specification wants one to look at the size before the other fields.
    let end = offset_of!(EFI_TCG2_BOOT_SERVICE_CAPABILITY, TPMPresentFlag) + 1;
    (usize::from(capability.Size) >= end && capability.TPMPresentFlag.get())
        .then_some((tcg, capability.ProtocolVersion))
}

pub fn tpm_present() -> bool {
    tcg2_interface_check().is_some()
}

pub fn runtime_measurement_available() -> bool {
    tpm_present() || cc_interface_check().is_some()
}

/// A bit for each hash that is in use, all of them if the firmware is too old to tell.
pub fn tpm_get_active_pcr_banks() -> u32 {
    let Some((tpm2, version)) = tcg2_interface_check() else {
        return 0;
    };
    if version < [1, 1] {
        log_debug!(
            "TCG protocol too old for GetActivePcrBanks(), returning wildcard bank information."
        );
        return u32::MAX;
    }
    let mut banks = 0;
    // SAFETY: there is a place for the result.
    let r = unsafe { (tpm2.GetActivePcrBanks)(tpm2.as_ptr(), &raw mut banks) }.ok();
    if let Err(err) = r {
        log_warning_status!(err, "Failed to get TPM2 active PCR banks, assuming none");
        return 0;
    }
    banks
}

/// Measures `buffer` with a tagged record if there is a tag, and an old one otherwise. Whether there was something to measure into.
fn log_event(
    pcrindex: u32,
    buffer: &[u8],
    event_id: Option<u32>,
    description: Option<&CStr16>,
) -> Result<bool> {
    if pcrindex == u32::MAX {
        return Ok(false);
    }
    let description = description.ok_or(EFI_INVALID_PARAMETER)?;

    // Into both if there are both, otherwise it is like CVE-2021-42299.
    let cc = cc_interface_check();
    if let Some(cc) = cc {
        // It knows no tags.
        cc_measure_to_mr_and_ipl_event_log(cc, pcrindex, buffer, description)?;
    }
    let tpm2 = tcg2_interface_check();
    if let Some((tpm2, _)) = tpm2 {
        match event_id {
            Some(id) => {
                tpm2_measure_to_pcr_and_tagged_event_log(tpm2, pcrindex, buffer, id, description)?
            }
            None => tpm2_measure_to_pcr_and_ipl_event_log(tpm2, pcrindex, buffer, description)?,
        }
    }
    Ok(cc.is_some() || tpm2.is_some())
}

/// Measures `buffer`, with a record `EV_IPL`. The result is false if there is nothing to measure into, or if `pcrindex` is `u32::MAX`, which
/// turns it off. Only then the description can be missing.
pub fn tpm_log_ipl_event(
    pcrindex: u32,
    buffer: &[u8],
    description: Option<&CStr16>,
) -> Result<bool> {
    log_event(pcrindex, buffer, None, description)
}

pub fn tpm_log_ipl_event_ascii(pcrindex: u32, buffer: &[u8], description: &str) -> Result<bool> {
    tpm_log_ipl_event(pcrindex, buffer, Some(&xstr8_to_16(description.as_bytes())))
}

/// The same with a record `EV_EVENT_TAG`.
pub fn tpm_log_tagged_event(
    pcrindex: u32,
    buffer: &[u8],
    event_id: u32,
    description: &CStr16,
) -> Result<bool> {
    log_event(pcrindex, buffer, Some(event_id), Some(description))
}

/// Measures options for an image, that is, the kernel command line.
pub fn tpm_log_load_options(load_options: &CStr16) -> Result<bool> {
    tpm_log_ipl_event(
        TPM2_PCR_KERNEL_CONFIG,
        load_options.as_bytes_with_nul(),
        Some(load_options),
    )
    .map_err(|err| {
        log_error_status!(
            err,
            "Unable to add load options (i.e. kernel command) line measurement to PCR {}",
            TPM2_PCR_KERNEL_CONFIG
        )
    })
}

#[cfg(test)]
#[path = "tests/measure.rs"]
mod tests;
