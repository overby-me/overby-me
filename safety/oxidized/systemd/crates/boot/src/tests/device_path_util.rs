use super::*;
use crate::efi_string::CStr16;

fn acpi(uid: u32) -> Vec<u8> {
    let data = [EISA_PNP_ID(0x0501).to_le_bytes(), uid.to_le_bytes()].concat();
    node(ACPI_DEVICE_PATH, ACPI_DP, &data).unwrap()
}

fn file(name: &CStr16) -> Vec<u8> {
    node(
        MEDIA_DEVICE_PATH,
        MEDIA_FILEPATH_DP,
        name.as_bytes_with_nul(),
    )
    .unwrap()
}

fn path(nodes: &[&[u8]]) -> DevicePathBuf {
    DevicePathBuf::from_nodes(nodes).unwrap()
}

#[test]
fn only_good_paths() {
    let good = path(&[&acpi(1), &file(u!("a"))]);
    let bytes = good.as_bytes();
    assert_eq!(good.nodes().count(), 2);
    // More bytes are no problem, fewer are.
    let longer = [bytes, &[1, 2, 3]].concat();
    assert!(DevicePath::from_bytes(&longer) == Some(&*good), "longer");
    for n in 0..bytes.len() {
        assert!(DevicePath::from_bytes(&bytes[..n]).is_none(), "{n} bytes");
    }
    // Lengths that lead nowhere
    for len in [0u8, 1, 3, 200] {
        let mut bad = bytes.to_vec();
        bad[2] = len;
        assert!(DevicePath::from_bytes(&bad).is_none(), "length {len}");
    }
    // An end in the middle
    let end = &DEVICE_PATH_END_NODE[..];
    assert!(DevicePathBuf::from_nodes(&[end, &acpi(1)]).is_err(), "end");
    assert!(DevicePathBuf::from_nodes(&[]).is_ok(), "nothing but an end");
    assert!(node(1, 2, &[0; 0x10000]).is_err(), "too long for a node");
    assert_eq!(node(1, 2, &[0; 0xfffb]).unwrap().len(), 0xffff);
}

#[test]
fn from_firmware() {
    let good = path(&[&acpi(1), &file(u!("a"))]);
    // SAFETY: a path with an end.
    let found = unsafe { DevicePath::from_ptr(good.as_ptr()) };
    // SAFETY: NULL is allowed.
    let null = unsafe { DevicePath::from_ptr(ptr::null()) };
    assert!(found == Some(&*good), "the same");
    assert!(null.is_none(), "NULL");
    let bad = [1u8, 1, 0, 0, 0x7f, 0xff, 4, 0];
    // SAFETY: the first node is there.
    let bad = unsafe { DevicePath::from_ptr(bad.as_ptr().cast()) };
    assert!(bad.is_none(), "length 0");
}

#[test]
fn text() {
    let run = |nodes: &[&[u8]]| device_path_to_str_internal(&path(nodes)).to_string();
    assert_eq!(run(&[]), "");
    assert_eq!(
        run(&[&file(u!("\\EFI")), &file(u!("x.efi"))]),
        "\\EFI\\x.efi"
    );
    assert_eq!(run(&[&acpi(2)]), "Path(2,1,d041010502000000)");
    let instance = node(END_DEVICE_PATH_TYPE, END_INSTANCE_DEVICE_PATH_SUBTYPE, &[]).unwrap();
    assert_eq!(
        run(&[
            &node(3, 9, &[]).unwrap(),
            &node(1, 1, &[1]).unwrap(),
            &instance
        ]),
        "Path(3,9)/Path(1,1,01)\\,"
    );
    // Without a NUL a name ends with its node.
    let name = node(MEDIA_DEVICE_PATH, MEDIA_FILEPATH_DP, b"a\0b\0c").unwrap();
    assert_eq!(run(&[&name]), "ab");
}

#[test]
fn startswith_and_replace() {
    let (disk, part) = (path(&[&acpi(1)]), path(&[&acpi(1), &acpi(2)]));
    assert!(device_path_startswith(&part, &disk), "a part of it");
    assert!(device_path_startswith(&part, &part), "itself");
    assert!(device_path_startswith(&part, &path(&[])), "nothing");
    assert!(!device_path_startswith(&disk, &part), "longer");
    assert!(
        !device_path_startswith(&path(&[&acpi(2), &acpi(1)]), &disk),
        "other"
    );

    let second = part.nodes().nth(1).unwrap().offset;
    assert!(
        device_path_replace_node(&part, Some(second), None) == disk,
        "cut"
    );
    assert!(
        device_path_replace_node(&disk, None, Some(&acpi(2))) == part,
        "appended"
    );
    assert!(
        device_path_replace_node(&part, Some(second), Some(&acpi(3)))
            == path(&[&acpi(1), &acpi(3)]),
        "replaced"
    );
    assert!(
        part.tail(second).unwrap() == &*path(&[&acpi(2)]),
        "the rest"
    );
    assert!(part.tail(1000).is_none(), "beyond");
}

#[test]
fn url() {
    let p = make_url_device_path(u!("http://x/y")).unwrap();
    let uri = p.nodes().next().unwrap();
    assert!(uri.is(MESSAGING_DEVICE_PATH, MSG_URI_DP), "its type");
    assert_eq!(uri.data(), b"http://x/y");
    assert!(make_url_device_path(u!("http://ü")).is_err(), "not ASCII");
}
