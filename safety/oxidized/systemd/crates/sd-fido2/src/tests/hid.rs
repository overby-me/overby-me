use super::*;

/// The report descriptor of CTAP 2.1, 11.2.8.1
const FIDO: [u8; 34] = [
    0x06, 0xd0, 0xf1, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x20, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
    0x95, 0x40, 0x81, 0x02, 0x09, 0x21, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x20, 0x91,
    0x02, 0xc0,
];

#[test]
fn report_descriptors() {
    assert!(is_fido(&FIDO));
    assert_eq!(report_sizes(&FIDO), Some((64, 32)));
    // A mouse
    let mouse = [
        0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x95, 0x03, 0x81, 0x02, 0xc0,
    ];
    assert!(!is_fido(&mouse));
    assert_eq!(report_sizes(&mouse), None);
    assert!(!is_fido(&[]));
    // One that has another page at its end, and one that ends in an item
    assert!(!is_fido(&[&FIDO[..], &mouse[..]].concat()));
    assert!(!is_fido(&FIDO[..2]));
    assert!(!is_fido(&FIDO[..12]));
    assert_eq!(report_sizes(&FIDO[..33]), Some((64, 32)));
    assert_eq!(report_sizes(&FIDO[..32]), None);
    // Long items, and items with four bytes
    assert!(!is_fido(&[&FIDO[..], &[0xfe, 0x00, 0x00]].concat()));
    assert!(!is_fido(
        &[&FIDO[..], &[0x27, 0xff, 0xff, 0x00, 0x00]].concat()
    ));
}

#[test]
fn uevents() {
    let u = "DRIVER=hid-generic\nHID_ID=0003:00001050:00000407\nHID_NAME=Yubico YubiKey\nHID_PHYS=usb-1/input0";
    assert_eq!(parse_uevent(u), Some((3, "Yubico YubiKey")));
    assert_eq!(
        parse_uevent("HID_NAME=x\nHID_ID=0005:0000046D:0000B023"),
        Some((5, "x"))
    );
    assert_eq!(parse_uevent("HID_ID=0003:00001050\nHID_NAME=x"), None);
    assert_eq!(
        parse_uevent("HID_ID=0003:00001050:00000407\n\nHID_NAME=x"),
        None
    );
    assert_eq!(parse_uevent("HID_NAME=x"), None);
}

#[test]
fn no_devices() {
    assert!(Hid::open("/dev/null-and-void").is_none());
    assert!(Hid::open("/").is_none());
    // One that is a device, but without reports: the sizes are the usual ones, as with libfido2.
    assert_eq!(Hid::open("/dev/null").unwrap().report_sizes(), (64, 64));
}
