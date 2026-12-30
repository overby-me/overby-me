//! What both interfaces need

use sd_tpm2::tss::mu::{Marshal, put_u16, put_u32};
use sd_tpm2::tss::*;

/// `TPMS_CAPABILITY_DATA`, which only the TPM sends.
pub fn capability_data(capability: u32, data: &TpmuCapabilities) -> Vec<u8> {
    fn list<T>(out: &mut Vec<u8>, items: &[T], one: impl Fn(&mut Vec<u8>, &T)) {
        put_u32(out, items.len() as u32);
        items.iter().for_each(|i| one(out, i));
    }
    let mut out = Vec::new();
    put_u32(&mut out, capability);
    match data {
        TpmuCapabilities::Algorithms(l) => list(&mut out, l, |o, a| {
            put_u16(o, a.alg);
            put_u32(o, a.alg_properties);
        }),
        TpmuCapabilities::Handles(l) | TpmuCapabilities::Command(l) => {
            list(&mut out, l, |o, h| put_u32(o, *h));
        }
        TpmuCapabilities::AssignedPcr(l) => l.marshal(&mut out),
        TpmuCapabilities::TpmProperties(l) => list(&mut out, l, |o, p| {
            put_u32(o, p.property);
            put_u32(o, p.value);
        }),
        TpmuCapabilities::EccCurves(l) => list(&mut out, l, |o, c| put_u16(o, *c)),
    }
    out
}
