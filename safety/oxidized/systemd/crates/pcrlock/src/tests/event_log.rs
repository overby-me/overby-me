use super::*;

/// The firmware's log, which drivers of any device can have written to.
#[test]
#[ignore = "takes long"]
fn fuzz_firmware_log() {
    sd_basic::log::fuzz_setup_logging();
    let event = |pcr: u32, event_type: u32, payload: &[u8]| {
        let numbers = [pcr, event_type, 2].map(u32::to_le_bytes).concat();
        let digests = [&[4, 0][..], &[1; 20], &[0xb, 0], &[2; 32]].concat();
        let size = (payload.len() as u32).to_le_bytes();
        [&numbers, &digests, &size[..], payload].concat()
    };
    let id = b"Spec ID Event03\0\0\0\0\0\0\x02\0\x02\x02\0\0\0\x04\0\x14\0\x0b\0\x20\0\0";
    let mut log = [0, EV_NO_ACTION].map(u32::to_le_bytes).concat();
    log.extend([0; 20]);
    log.extend((id.len() as u32).to_le_bytes());
    log.extend(id);
    // A variable without data and with a name of one character
    let mut variable = vec![7; 16];
    variable.extend([1u64, 0].map(u64::to_le_bytes).concat());
    variable.extend([b'a', 0]);
    // The size of an image, and a path of a file
    let mut image = [0u8; 24].to_vec();
    image.extend(14u64.to_le_bytes());
    image.extend(b"\x04\x04\x0a\0a\0\0\0\0\0\x7f\xff\x04\0");
    let tag = [
        &INITRD_EVENT_TAG_ID.to_le_bytes()[..],
        &3u32.to_le_bytes(),
        b"abc",
    ]
    .concat();
    for (pcr, event_type, payload) in [
        (0, EV_NO_ACTION, &b"StartupLocality\0\x03"[..]),
        (7, EV_SEPARATOR, &[0; 4]),
        (7, EV_EFI_VARIABLE_DRIVER_CONFIG, &variable),
        (7, EV_EFI_VARIABLE_AUTHORITY, &variable),
        (4, EV_EFI_BOOT_SERVICES_APPLICATION, &image),
        (5, EV_EFI_GPT_EVENT, &[0; 100]),
        (
            4,
            EV_EFI_ACTION,
            b"Calling EFI Application from Boot Option",
        ),
        (9, EV_EVENT_TAG, &tag),
        (12, EV_IPL, b"a\0b\0\0\0"),
        (0, EV_EFI_PLATFORM_FIRMWARE_BLOB, &[1; 16]),
        (0, EV_S_CRTM_VERSION, b"1\0.\02\0\0\0"),
    ] {
        log.extend(event(pcr, event_type, payload));
    }
    let args = crate::parse_argv(vec!["systemd-pcrlock".into()])
        .unwrap()
        .unwrap();
    fuzz_harness::Target::without_corpus("fuzz-firmware-log")
        .seeds([log])
        .run(|data| {
            for keep_no_action in [false, true] {
                let mut el = EventLog::new();
                let _ = el.add_firmware(&args, data, &"fuzz".into(), keep_no_action);
            }
        });
}
