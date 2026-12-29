//! `src/boot/test-chid-match.c`

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use super::*;

/// The files in upstream's `src/boot/hwids/test`.
const DEVICES: [(u32, &str, &str, &[&str]); 4] = [
    (
        DEVICE_TYPE_DEVICETREE,
        "Device 1",
        "test,device-1",
        &["75caebc1-5b41-5d33-a262-154720304180"],
    ),
    (
        DEVICE_TYPE_DEVICETREE,
        "Device 2",
        "test,device-2",
        &[
            "0afb4762-c5bb-5fba-887b-d56ce73ee793",
            "6ff16153-a32f-548a-9cd7-3574a5d0caa4",
        ],
    ),
    (
        DEVICE_TYPE_DEVICETREE,
        "Device 3",
        "test,device-3",
        &[
            "06b74502-e5d8-5ecd-a67a-e77654cf3b17",
            "a8d84e4e-23d9-5629-86da-a49d859b5cde",
        ],
    ),
    (
        DEVICE_TYPE_UEFI_FW,
        "Device 4",
        "test,vmware",
        &[
            "208a77d5-ba4b-518a-8ea7-18eab0e50654",
            "4a8a248d-9e6b-5216-b83e-6cdf9bde8d0d",
        ],
    ),
];

fn guid(s: &str) -> EFI_GUID {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    let n = u128::from_str_radix(&hex, 16).unwrap();
    EFI_GUID::new(
        (n >> 96) as u32,
        (n >> 80) as u16,
        (n >> 64) as u16,
        (n as u64).to_be_bytes(),
    )
}

/// `parse_hwid_dir()` of ukify
pub fn hwids_section() -> Vec<u8> {
    let strings: BTreeSet<&str> = DEVICES.iter().flat_map(|d| [d.1, d.2]).collect();
    let n: usize = DEVICES.iter().map(|d| d.3.len()).sum();
    let mut blob = Vec::new();
    let mut offsets = BTreeMap::new();
    for s in strings {
        offsets.insert(s, ((n + 1) * DEVICE_SIZE + blob.len()) as u32);
        blob.extend(s.bytes());
        blob.push(0);
    }
    let mut section = Vec::new();
    for (kind, name, second, chids) in DEVICES {
        for chid in chids {
            section.extend((kind << 28 | DEVICE_SIZE as u32).to_le_bytes());
            section.extend(guid(chid).to_bytes());
            section.extend(offsets[name].to_le_bytes());
            section.extend(offsets[second].to_le_bytes());
        }
    }
    section.extend([0; DEVICE_SIZE]);
    section.extend(blob);
    section
}

fn info(fields: [&'static str; 6]) -> RawSmbiosInfo<'static> {
    let [
        manufacturer,
        product_name,
        product_sku,
        family,
        baseboard_product,
        baseboard_manufacturer,
    ] = fields.map(|f| Some(f.as_bytes()));
    RawSmbiosInfo {
        manufacturer,
        product_name,
        product_sku,
        family,
        baseboard_product,
        baseboard_manufacturer,
    }
}

const FIRST: [&str; 6] = [
    "First Vendor",
    "Device 1",
    "KD01",
    "Laptop X",
    "FODM1",
    "First ODM",
];

#[test]
fn test_chid_match() {
    let machines = [
        (info(FIRST), Some(u!("TST42")), DEVICE_TYPE_DEVICETREE),
        (
            info([
                "Second Vendor",
                "Device 2",
                "KD02",
                "Laptop 2",
                "SODM2",
                "Second ODM",
            ]),
            None,
            DEVICE_TYPE_DEVICETREE,
        ),
        (
            info([
                "First Vendor",
                "Device 3",
                "KD03",
                "Tablet Y",
                "FODM2",
                "First ODM",
            ]),
            None,
            DEVICE_TYPE_DEVICETREE,
        ),
        (
            info([
                "VMware, Inc.",
                "VMware20,1",
                "0000000000000001",
                "VMware",
                "VBSA",
                "VMware, Inc.",
            ]),
            None,
            DEVICE_TYPE_UEFI_FW,
        ),
    ];
    let section = hwids_section();
    for ((raw, panel, kind), (_, name, second, _)) in machines.into_iter().zip(DEVICES) {
        let panel = panel.map(CStr16::to_cstring16);
        let dev = chid_match_board(&section, kind, &raw, panel.clone()).unwrap();
        assert_eq!(dev.kind, kind);
        assert_eq!(device_get_name(&section, &dev), Some(name.as_bytes()));
        let second = Some(second.as_bytes());
        let (compatible, fwid) = if kind == DEVICE_TYPE_DEVICETREE {
            (second, None)
        } else {
            (None, second)
        };
        assert_eq!(device_get_compatible(&section, &dev), compatible);
        assert_eq!(device_get_fwid(&section, &dev), fwid);

        let other = DEVICE_TYPE_DEVICETREE + DEVICE_TYPE_UEFI_FW - kind;
        let r = chid_match_board(&section, other, &raw, panel);
        assert_eq!(r, Err(EFI_NOT_FOUND));
    }
}

#[test]
fn bad_sections() {
    let good = hwids_section();
    let run = |section: &[u8]| {
        chid_match_board(
            section,
            DEVICE_TYPE_DEVICETREE,
            &info(FIRST),
            Some(u!("TST42").to_cstring16()),
        )
    };
    assert!(run(&good).is_ok(), "the good one");
    assert_eq!(run(&[]), Err(EFI_NOT_FOUND));
    // An entry that ends with the section does not count.
    assert_eq!(run(&good[..DEVICE_SIZE]), Err(EFI_NOT_FOUND));
    for n in 0..good.len() {
        // Whatever comes out, it comes out.
        let _ = run(&good[..n]);
    }
    // An unknown type, a string outside of the section, one without a NUL
    let len = good.len() as u32;
    for (at, value, err) in [
        (0, 3 << 28 | 28, EFI_UNSUPPORTED),
        (20, len, EFI_INVALID_PARAMETER),
        (24, u32::MAX, EFI_INVALID_PARAMETER),
    ] {
        let mut bad = good.clone();
        bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(run(&bad), Err(err));
    }
    let mut bad = good.clone();
    bad.pop();
    assert_eq!(run(&bad), Err(EFI_INVALID_PARAMETER));
}

/// The function for Linux programs has the same result.
#[test]
fn same_as_sd_basic() {
    use sd_basic::chid::{ChidSmbiosField as B, chid_calculate as calculate};

    let value = |i: usize| ["Micro-Star", "", "MS-7D70", "To be filled by O.E.M."][i % 4];
    // Each field is missing once.
    for missing in 0..=F::EdidPanel as usize + 1 {
        let ours: ChidSmbiosFields =
            core::array::from_fn(|i| (i != missing).then(|| xstr8_to_16(value(i).as_bytes())));
        let theirs = B::ALL.map(|f| {
            (f as usize != missing).then(|| value(f as usize).encode_utf16().collect::<Vec<u16>>())
        });
        assert_eq!(
            chid_calculate(&ours).map(EFI_GUID::to_bytes),
            calculate(&theirs)
        );
    }
}

#[test]
fn hashable_strings() {
    let run = |s: &str| smbios_to_hashable_string(Some(s.as_bytes())).to_string();
    assert_eq!(run("  00Foo 0  "), "Foo 0");
    assert_eq!(run("0 x"), " x");
    assert_eq!(run("  "), "");
    assert_eq!(smbios_to_hashable_string(None), CString16::new());
}

use crate::efi_string::CStr16;
