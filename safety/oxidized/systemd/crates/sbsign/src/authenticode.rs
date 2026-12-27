//! `src/sbsign/authenticode.c`: what a Secure Boot signature is about.

use sd_shared::pkcs7::der::{self, context, oid, tlv};

pub const SPC_INDIRECT_DATA_OBJID: &str = "1.3.6.1.4.1.311.2.1.4";
const SPC_PE_IMAGE_DATA_OBJID: &str = "1.3.6.1.4.1.311.2.1.15";
const OID_SHA256: &str = "2.16.840.1.101.3.4.2.1";

/// Where the file would be named, and nobody looks at it: "<<<Obsolete>>>", as everybody writes there.
const OBSOLETE: &str = "<<<Obsolete>>>";

/// The `SpcIndirectDataContent` for a PE file with that hash, in DER.
pub fn spc_indirect_data_content(digest: &[u8]) -> Vec<u8> {
    let name: Vec<u8> = OBSOLETE.encode_utf16().flat_map(u16::to_be_bytes).collect();
    // SpcString is a choice, and its member 0 is a BMPString.
    let spc_string = tlv(0x80, name);
    let spc_link = tlv(context(2), spc_string);
    let no_flags = tlv(der::BIT_STRING, [0]);
    let pe_image_data = tlv(
        der::SEQUENCE,
        [no_flags, tlv(context(0), spc_link)].concat(),
    );

    let data = tlv(
        der::SEQUENCE,
        [oid(SPC_PE_IMAGE_DATA_OBJID), pe_image_data].concat(),
    );
    let algorithm = tlv(der::SEQUENCE, [&oid(OID_SHA256), der::NULL].concat());
    let message_digest = tlv(
        der::SEQUENCE,
        [algorithm, tlv(der::OCTET_STRING, digest)].concat(),
    );
    tlv(der::SEQUENCE, [data, message_digest].concat())
}
