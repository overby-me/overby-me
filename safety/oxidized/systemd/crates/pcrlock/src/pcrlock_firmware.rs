//! The event log of the firmware: `src/pcrlock/pcrlock-firmware.c`. It is in the crypto agile format of the "TCG PC
//! Client Specific Platform Firmware Profile Specification", little-endian and without alignment.

use sd_basic::memory_util::memeqzero;
use sd_basic::{Errno, Result, log_debug, log_notice};
use sd_shared::log_error_synthetic;
use sd_tpm2::tpm2_event_log::EV_NO_ACTION;
use sd_tpm2::tpm2_util::tpm2_hash_alg_to_string;
use sd_tpm2::tss::hash::digest_size;

/// TCG_PCClientPCREvent and TCG_PCR_EVENT2 up to where the variable part starts.
const PCR_EVENT_HEADER_SIZE: usize = 32;
const PCR_EVENT2_HEADER_SIZE: usize = 12;
/// TCG_EfiSpecIDEvent without its algorithms
const SPEC_ID_HEADER_SIZE: usize = 28;
const SPEC_ID_SIGNATURE: &[u8; 16] = b"Spec ID Event03\0";

fn bad(message: std::fmt::Arguments<'_>) -> Errno {
    log_error_synthetic!(Errno::EBADMSG, "{message}")
}

/// Like an index this panics if there are not as many bytes.
pub fn array_at<const N: usize>(b: &[u8], offset: usize) -> [u8; N] {
    let mut a = [0; N];
    a.copy_from_slice(&b[offset..offset + N]);
    a
}

pub fn le16(b: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(array_at(b, offset))
}

pub fn le32(b: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(array_at(b, offset))
}

pub fn le64(b: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(array_at(b, offset))
}

/// A hash algorithm the log has digests of, and their size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlgorithmSize {
    pub algorithm: u16,
    pub digest_size: u16,
}

/// The first event of the log, which is still in the old format.
pub struct FirmwareHeader<'a> {
    pub pcr: u32,
    pub event_type: u32,
    pub digest: &'a [u8],
    pub payload: &'a [u8],
    pub algorithms: Vec<AlgorithmSize>,
    /// What follows
    pub events: &'a [u8],
}

pub struct FirmwareEvent<'a> {
    pub pcr: u32,
    pub event_type: u32,
    /// The algorithms with their digests. The order may differ from the one of the header.
    digests: &'a [u8],
    pub payload: &'a [u8],
    /// What follows
    pub next: &'a [u8],
}

pub fn validate_firmware_header(log: &[u8]) -> Result<FirmwareHeader<'_>> {
    if log.len() < PCR_EVENT_HEADER_SIZE {
        return Err(bad(format_args!(
            "Event log too short for TCG_PCClientPCREvent."
        )));
    }
    let (pcr, event_type, digest) = (le32(log, 0), le32(log, 4), &log[8..28]);
    let size = le32(log, 28) as usize;
    let Some((payload, events)) = log[PCR_EVENT_HEADER_SIZE..].split_at_checked(size) else {
        return Err(bad(format_args!(
            "Event log too short for TCG_PCClientPCREvent events data."
        )));
    };
    if event_type != EV_NO_ACTION {
        return Err(bad(format_args!(
            "Event log header has unexpected event type 0x{event_type:08x}. (Probably not a TPM2 event log?)"
        )));
    }
    if pcr != 0 {
        return Err(bad(format_args!(
            "Event log header has unexpected PCR index {pcr}. (Probably not a TPM2 event log?)"
        )));
    }
    if !memeqzero(digest) {
        return Err(bad(format_args!(
            "Event log header has unexpected non-zero digest. (Probably not a TPM2 event log?)"
        )));
    }

    if payload.len() < SPEC_ID_HEADER_SIZE {
        return Err(bad(format_args!(
            "Event log header too short for TCG_EfiSpecIdEvent."
        )));
    }
    if !payload.starts_with(SPEC_ID_SIGNATURE) {
        return Err(bad(format_args!("Missing TPM2 event log signature.")));
    }
    let n_algorithms = le32(payload, 24) as usize;
    if n_algorithms == 0 {
        return Err(bad(format_args!(
            "Number of advertised hash algorithms is zero."
        )));
    }
    if n_algorithms > (u32::MAX / 4) as usize {
        return Err(bad(format_args!(
            "Number of advertised hash algorithms too large."
        )));
    }
    let (minor, major, errata) = (payload[20], payload[21], payload[22]);
    log_debug!(
        "TPM PC Client Platform Firmware Profile: family {major}.{minor}, revision {}.{}",
        errata / 100,
        errata % 100
    );

    // The size of the vendor's data, and that, come after the algorithms.
    let vendor_offset = SPEC_ID_HEADER_SIZE + n_algorithms * 4;
    let Some(vendor_size) = payload.get(vendor_offset) else {
        return Err(bad(format_args!(
            "Event log header doesn't fit all algorithms."
        )));
    };
    if payload.len() != vendor_offset + 1 + usize::from(*vendor_size) {
        return Err(bad(format_args!(
            "Event log header doesn't fit vendor info."
        )));
    }
    let algorithms: Vec<AlgorithmSize> = payload[SPEC_ID_HEADER_SIZE..vendor_offset]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| AlgorithmSize {
            algorithm: le16(b, 0),
            digest_size: le16(b, 2),
        })
        .collect();
    for a in &algorithms {
        let Some(name) = tpm2_hash_alg_to_string(a.algorithm) else {
            log_notice!(
                "Event log advertises unknown hash algorithm 0x{:4x}, can't validate.",
                a.algorithm
            );
            continue;
        };
        let Some(size) = digest_size(a.algorithm) else {
            log_notice!(
                "Event log advertises hash algorithm '{name}' we don't implement, can't validate."
            );
            continue;
        };
        if size != usize::from(a.digest_size) {
            return Err(bad(format_args!(
                "Advertised digest size for '{name}' is wrong, refusing."
            )));
        }
    }
    Ok(FirmwareHeader {
        pcr,
        event_type,
        digest,
        payload,
        algorithms,
        events,
    })
}

/// The event at the front of `log`, `None` at its end.
pub fn validate_firmware_event<'a>(
    log: &'a [u8],
    algorithms: &[AlgorithmSize],
) -> Result<Option<FirmwareEvent<'a>>> {
    if log.is_empty() {
        return Ok(None);
    }
    let digests_size: usize = algorithms
        .iter()
        .map(|a| 2 + usize::from(a.digest_size))
        .sum();
    let payload_offset = PCR_EVENT2_HEADER_SIZE + digests_size + 4;
    if log.len() < payload_offset {
        return Err(bad(format_args!("Event header too short.")));
    }
    if le32(log, 8) as usize != algorithms.len() {
        return Err(bad(format_args!(
            "Number of digests in event doesn't match log."
        )));
    }
    let payload_size = le32(log, payload_offset - 4) as usize;
    let Some((payload, next)) = log[payload_offset..].split_at_checked(payload_size) else {
        return Err(bad(format_args!("Event header too short.")));
    };
    Ok(Some(FirmwareEvent {
        pcr: le32(log, 0),
        event_type: le32(log, 4),
        digests: &log[PCR_EVENT2_HEADER_SIZE..payload_offset - 4],
        payload,
        next,
    }))
}

impl<'a> FirmwareEvent<'a> {
    pub fn digests(&self, algorithms: &[AlgorithmSize]) -> Result<Vec<(u16, &'a [u8])>> {
        let mut digests = Vec::new();
        let mut left = self.digests;
        for _ in algorithms {
            let digest = left.get(..2).map(|b| le16(b, 0)).and_then(|algorithm| {
                let a = algorithms.iter().find(|a| a.algorithm == algorithm)?;
                Some((
                    algorithm,
                    left.get(2..)?.split_at_checked(a.digest_size.into())?,
                ))
            });
            let Some((algorithm, (digest, next))) = digest else {
                return Err(bad(format_args!(
                    "Hash algorithms in event log record not among those advertised by log header."
                )));
            };
            digests.push((algorithm, digest));
            left = next;
        }
        Ok(digests)
    }
}

#[cfg(test)]
#[path = "tests/pcrlock_firmware.rs"]
mod tests;
