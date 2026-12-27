use super::*;

fn device() -> ScsiIdDevice {
    let mut dev = ScsiIdDevice {
        kernel: "8:0".to_string(),
        ..Default::default()
    };
    dev.vendor.set(b"EXAMPLE ");
    dev.model.set(b"Disk Model 12345");
    dev
}

/// A reply with this page number and data after the header.
fn page(number: u8, data: &[u8]) -> InquiryBuffer {
    let mut buf = [0; SCSI_INQ_BUFF_LEN];
    (buf[1], buf[3]) = (number, data.len() as u8);
    let n = data.len().min(SCSI_INQ_BUFF_LEN - 4);
    buf[4..4 + n].copy_from_slice(&data[..n]);
    buf
}

fn text<const N: usize>(b: &Buffer<N>) -> &str {
    std::str::from_utf8(b.as_bytes()).unwrap()
}

const NAA_5: [u8; 12] = [
    0x01, 0x03, 0, 8, 0x50, 0x01, 0x4e, 0xe0, 0x01, 0x6e, 0xb5, 0x72,
];
const VENDOR_SPECIFIC: [u8; 8] = [0x02, 0x00, 0, 4, b'A', b'B', b'C', b'1'];
const TARGET_PORT_GROUP: [u8; 8] = [0x51, 0x15, 0, 4, 0, 0, 0x12, 0x34];

#[test]
fn page83_prefers_naa() {
    let mut dev = device();
    assert!(dev.parse_page83(&page(
        PAGE_83,
        &[&VENDOR_SPECIFIC[..], &NAA_5, &TARGET_PORT_GROUP].concat()
    )));
    assert_eq!(text(&dev.serial), "350014ee0016eb572");
    assert_eq!(text(&dev.serial_short), "50014ee0016eb572");
    assert_eq!(text(&dev.wwn), "50014ee0016eb572");
    assert_eq!(text(&dev.wwn_vendor_extension), "");
    assert_eq!(dev.tgpt_group, "1234");
}

#[test]
fn page83_extended_naa() {
    let mut id = vec![0x01, 0x03, 0, 16, 0x60];
    id.extend(1..16);
    let mut dev = device();
    assert!(dev.parse_page83(&page(PAGE_83, &[&NAA_5[..], &id].concat())));
    assert_eq!(text(&dev.serial), "3600102030405060708090a0b0c0d0e0f");
    assert_eq!(text(&dev.wwn), "6001020304050607");
    assert_eq!(text(&dev.wwn_vendor_extension), "08090a0b0c0d0e0f");
}

#[test]
fn page83_vendor_specific() {
    let mut dev = device();
    assert!(dev.parse_page83(&page(PAGE_83, &VENDOR_SPECIFIC)));
    assert_eq!(text(&dev.serial), "0EXAMPLE Disk Model 12345ABC1");
    assert_eq!(text(&dev.serial_short), "ABC1");

    // Without a complete vendor only the type is there.
    let mut dev = device();
    dev.vendor.set(b"SHORT");
    assert!(!dev.parse_page83(&page(PAGE_83, &VENDOR_SPECIFIC)));
    assert_eq!(text(&dev.serial), "0");
}

#[test]
fn page83_malformed() {
    // The association is with a port, the descriptor goes beyond the buffer, and there is nothing at all.
    for data in [
        &[0x01, 0x13, 0, 8, 0x50, 1, 2, 3, 4, 5, 6, 7][..],
        &[0x01, 0x03, 0, 251, 0x50, 1, 2, 3],
        &[],
    ] {
        let mut dev = device();
        assert!(!dev.parse_page83(&page(PAGE_83, data)), "{data:x?}");
        assert_eq!(text(&dev.serial), "");
    }
    let mut buf = page(PAGE_83, &[0xff; 255]);
    buf[6] = 0;
    assert!(!device().parse_page83(&buf));
}

#[test]
fn page83_prespc3() {
    let wwn = [0x60, 0x06, 0x04, 0x80, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
    let mut dev = device();
    assert!(dev.parse_page83(&page(PAGE_83, &wwn)));
    assert_eq!(
        text(&dev.serial),
        "3600604800001020304050607".to_owned() + "08090a0b"
    );
    assert_eq!(text(&dev.serial_short), text(&dev.serial));
    assert_eq!(text(&dev.wwn), "");

    assert!(device().parse_page83(&page(PAGE_83, &[0xff; 255])));
}

#[test]
fn page80() {
    let mut dev = device();
    assert!(dev.parse_page80(&page(PAGE_80, b"  B3G1P8500RWT")));
    assert_eq!(text(&dev.serial), "SEXAMPLE Disk Model 12345  B3G1P8500RWT");
    assert_eq!(text(&dev.serial_short), "  B3G1P8500RWT");
    assert!(dev.parse_page80(&page(PAGE_80, &[b'x'; 255])));
    assert_eq!(dev.serial_short.as_bytes().len(), 250);
}

#[test]
fn page0() {
    let dev = device();
    assert_eq!(
        dev.supported_pages(&page(0, &[0, 0x80, 0x83])),
        Some(&[0, 0x80, 0x83][..])
    );
    assert_eq!(dev.supported_pages(&page(0x12, &[0, 0x80, 0x83])), None);
    assert_eq!(dev.supported_pages(&page(0, &[0; 255])), None);
    assert_eq!(
        dev.supported_pages(&page(0, b"\0\0\0\0EXAMPLE Disk Model 1")),
        None
    );
}

#[test]
fn error_categories() {
    let sense = |bytes: &[u8]| {
        let mut sense = [0; SENSE_BUFF_LEN];
        sense[..bytes.len()].copy_from_slice(bytes);
        Status {
            scsi: SCSI_CHECK_CONDITION,
            sense,
            sense_len: bytes.len(),
            ..Default::default()
        }
    };
    let failed = [
        Status {
            host: 1,
            ..Default::default()
        },
        Status {
            driver: 6,
            ..Default::default()
        },
        Status {
            scsi: 8,
            ..Default::default()
        },
        sense(&[]),
        // A unit attention
        sense(&[0x70, 0, 6, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x29, 0]),
    ];
    for status in failed {
        assert_eq!(sg_err_category(&status), ErrorCategory::Failed);
        scsi_dump("8:0", &status);
    }
    assert_eq!(sg_err_category(&Status::default()), ErrorCategory::Clean);
    assert_eq!(
        sg_err_category(&Status {
            host: 0xe,
            ..Default::default()
        }),
        ErrorCategory::Retry
    );
    assert_eq!(
        sg_err_category(&sense(&[0x70, 0, 5])),
        ErrorCategory::NotSupported
    );
    assert_eq!(
        sg_err_category(&sense(&[0x72, 5, 0x24, 0])),
        ErrorCategory::NotSupported
    );
    assert_eq!(sg_err_category(&sense(&[0x70, 0, 1])), ErrorCategory::Clean);
}
