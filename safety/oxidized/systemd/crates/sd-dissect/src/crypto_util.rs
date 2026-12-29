//! The part of `src/shared/crypto-util.c` that is about PKCS#7 signatures.

use sd_basic::{Errno, Result};
pub use sd_shared::crypto_util::{dlopen_libcrypto, pkcs7_verify_detached};

/// One element of a DER encoding.
struct Der<'a> {
    tag: u8,
    contents: &'a [u8],
    /// The contents with the header in front.
    whole: &'a [u8],
    /// What follows.
    rest: &'a [u8],
}

fn der(b: &[u8]) -> Result<Der<'_>> {
    let (&[tag, first], rest) = b.split_first_chunk().ok_or(Errno::EBADMSG)?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        let bytes = rest
            .get(..n)
            .filter(|b| (1..=4).contains(&b.len()))
            .ok_or(Errno::EBADMSG)?;
        (
            bytes.iter().fold(0, |l, b| l << 8 | usize::from(*b)),
            &rest[n..],
        )
    };
    let contents = rest.get(..len).ok_or(Errno::EBADMSG)?;
    let rest = &rest[len..];
    Ok(Der {
        tag,
        contents,
        whole: &b[..b.len() - rest.len()],
        rest,
    })
}

fn der_expect(b: &[u8], tag: u8) -> Result<(&[u8], &[u8])> {
    let d = der(b)?;
    if d.tag == tag {
        Ok((d.contents, d.rest))
    } else {
        Err(Errno::EBADMSG)
    }
}

/// Issuer and serial number, both in DER, of the certificates that a PKCS#7 signature was made with.
pub fn pkcs7_extract_signers(signature: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    const INTEGER: u8 = 0x02;
    const OID: u8 = 0x06;
    const SEQUENCE: u8 = 0x30;
    const SET: u8 = 0x31;

    let (content_info, _) = der_expect(signature, SEQUENCE)?;
    let (_, rest) = der_expect(content_info, OID)?;
    let (explicit, _) = der_expect(rest, 0xa0)?;
    let (signed_data, _) = der_expect(explicit, SEQUENCE)?;
    let (_version, rest) = der_expect(signed_data, INTEGER)?;
    let (_digest_algorithms, rest) = der_expect(rest, SET)?;
    let (_content, mut rest) = der_expect(rest, SEQUENCE)?;
    // Certificates and revocation lists, both optional.
    while matches!(rest.first(), Some(0xa0 | 0xa1)) {
        rest = der(rest)?.rest;
    }
    let (mut infos, _) = der_expect(rest, SET)?;

    let mut signers = Vec::new();
    while !infos.is_empty() {
        let (info, next) = der_expect(infos, SEQUENCE)?;
        infos = next;
        let (_version, rest) = der_expect(info, INTEGER)?;
        let (issuer_and_serial, _) = der_expect(rest, SEQUENCE)?;
        let issuer = der(issuer_and_serial)?;
        let serial = der(issuer.rest)?;
        if serial.tag != INTEGER {
            return Err(Errno::EBADMSG);
        }
        signers.push((issuer.whole.to_vec(), serial.whole.to_vec()));
    }
    Ok(signers)
}

#[cfg(test)]
#[path = "tests/crypto_util.rs"]
mod tests;
