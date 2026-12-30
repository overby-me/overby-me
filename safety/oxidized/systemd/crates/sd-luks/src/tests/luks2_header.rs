use std::rc::Rc;

use super::*;
use crate::luks2::metadata::set_member;

fn metadata(size: u64) -> Metadata {
    let json = format!(
        r#"{{"keyslots":{{}},"tokens":{{}},"segments":{{"0":{{"type":"linear","offset":"0","size":"dynamic"}}}},"digests":{{}},"config":{{"json_size":"{}","keyslots_size":"0"}}}}"#,
        size - 4096
    );
    Metadata::new(serde_json::from_str(&json).unwrap(), size).unwrap()
}

const UUID: &str = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";

/// A file with a header in it
fn file(name: &str, size: u64) -> (String, Rc<Device>, Header) {
    let path = std::env::temp_dir().join(format!("test-luks2-{}-{name}", std::process::id()));
    std::fs::File::create(&path)
        .unwrap()
        .set_len(10 << 20)
        .unwrap();
    let path = path.into_os_string().into_string().unwrap();
    let device = Device::new(&path).unwrap();
    let mut h = Header::new(size, UUID, "label", "sub", metadata(size)).unwrap();
    h.write(&device).unwrap();
    (path, device, h)
}

fn copies(device: &Device, size: u64) -> [Vec<u8>; 2] {
    [0, size].map(|offset| {
        let mut b = vec![0; size as usize];
        device.read_at(&mut b, offset).unwrap();
        b
    })
}

fn add_token(h: &mut Header, device: &Device) {
    h.metadata
        .change(h.size, |m| {
            let token = serde_json::json!({"type": "x", "keyslots": []});
            m.get_mut("tokens")?
                .as_object_mut()?
                .insert("0".to_owned(), token);
            Some(())
        })
        .unwrap();
    h.write(device).unwrap();
}

#[test]
fn there_and_back() {
    for size in HEADER_SIZES {
        let (path, device, h) = file("back", size);
        let back = Header::read(&device, true).unwrap();
        assert_eq!((back.size, back.sequence), (size, 2));
        assert_eq!(
            (&*back.label, &*back.subsystem, &*back.uuid),
            ("label", "sub", UUID)
        );
        assert_eq!(back.metadata, h.metadata);
        assert_eq!(back.salts, h.salts);
        back.is_current(&device).unwrap();
        let [a, b] = copies(&device, size);
        assert!(a[..6] == *MAGIC[0] && b[..6] == *MAGIC[1]);
        assert_ne!(a[104..168], b[104..168]);
        assert_eq!(a[4096..], b[4096..]);
        std::fs::remove_file(path).unwrap();
    }
}

/// Whichever copy is damaged, and wherever, the other one is used, and both are there again afterwards.
#[test]
fn damaged_copies() {
    let size = HEADER_SIZES[0];
    let (path, device, h) = file("damaged", size);
    let good = copies(&device, size);
    for copy in [0, 1] {
        for at in [
            0, 5, 7, 8, 23, 24, 70, 72, 104, 170, 210, 263, 400, 450, 600, 4095, 4096, 4200, 16383,
        ] {
            device.write_at(&good[0], 0).unwrap();
            device.write_at(&good[1], size).unwrap();
            let offset = copy * size + at;
            let mut b = [0];
            device.read_at(&mut b, offset).unwrap();
            device.write_at(&[b[0] ^ 0x41], offset).unwrap();
            let back = Header::read(&device, true).unwrap();
            assert_eq!(
                (back.sequence, &back.metadata),
                (h.sequence, &h.metadata),
                "{copy} {at}"
            );
            let repaired = copies(&device, size);
            // The good one is not touched, and the other one has a new salt.
            assert_eq!(repaired[1 - copy as usize], good[1 - copy as usize]);
            let changed = (&repaired[copy as usize], &good[copy as usize]);
            assert_eq!(changed.0[4096..], changed.1[4096..]);
            assert_ne!(changed.0[104..168], changed.1[104..168]);
            Header::read(&device, true)
                .unwrap()
                .is_current(&device)
                .unwrap();
            assert_eq!(copies(&device, size), repaired);
        }
    }
    // Both of them
    device.write_at(b"x", 5000).unwrap();
    device.write_at(b"x", size + 5000).unwrap();
    let before = copies(&device, size);
    assert_eq!(Header::read(&device, true).map(drop), Err(Errno::EINVAL));
    assert_eq!(copies(&device, size), before);
    std::fs::remove_file(path).unwrap();
}

/// A power failure after any number of blocks that were written: there is always a header, the old one or the new one.
#[test]
fn interrupted_anywhere() {
    let size = HEADER_SIZES[0];
    let (path, device, mut h) = file("interrupted", size);
    let old = copies(&device, size).concat();
    let sequence = h.sequence;
    add_token(&mut h, &device);
    let new = copies(&device, size).concat();
    // What is written, in the order of write_copy(): the binary part without a checksum, the JSON, the binary part
    let mut states = vec![old.clone()];
    let mut now = old.clone();
    for copy in [0, size as usize] {
        let mut unfinished = new[copy..copy + 4096].to_vec();
        unfinished[448..512].fill(0);
        for at in (0..4096).step_by(512) {
            now[copy + at..copy + at + 512].copy_from_slice(&unfinished[at..at + 512]);
            states.push(now.clone());
        }
        for at in (4096..size as usize).step_by(512) {
            now[copy + at..copy + at + 512].copy_from_slice(&new[copy + at..copy + at + 512]);
            states.push(now.clone());
        }
        now[copy..copy + 4096].copy_from_slice(&new[copy..copy + 4096]);
        states.push(now.clone());
    }
    assert_eq!(now, new);
    for (i, state) in states.iter().enumerate() {
        device.write_at(state, 0).unwrap();
        let back = Header::read(&device, true).unwrap();
        assert!([sequence, sequence + 1].contains(&back.sequence), "{i}");
        assert_eq!(
            back.metadata.tokens.len() as u64,
            back.sequence - sequence,
            "{i}"
        );
        // Whoever looks next finds the same one.
        Header::read(&device, true)
            .unwrap()
            .is_current(&device)
            .unwrap();
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn somebody_else_was_faster() {
    let (path, device, mut h) = file("faster", HEADER_SIZES[0]);
    let stale = Header::read(&device, true).unwrap();
    add_token(&mut h, &device);
    h.is_current(&device).unwrap();
    assert_eq!(stale.is_current(&device), Err(Errno::EINVAL));
    std::fs::remove_file(path).unwrap();
}

/// If something else was made of the device, the copy that is left must not bring the old header back.
#[test]
fn something_else_is_there_now() {
    let size = HEADER_SIZES[0];
    for (offset, magic) in [
        (0, b"XFSB".as_slice()),
        (0, b"LUKS\xba\xbe\0\x01"),
        (510, b"\x55\xaa"),
        (512, b"EFI PART"),
        (1080, b"\x53\xef"),
        (4086, b"SWAPSPACE2"),
        (512, b"LABELONE"),
    ] {
        let (path, device, _) = file("foreign", size);
        device.write_at(&[0; 4096], 0).unwrap();
        device.write_at(magic, offset).unwrap();
        let before = copies(&device, size);
        assert_eq!(
            Header::read(&device, true).map(drop),
            Err(Errno::EINVAL),
            "{magic:?}"
        );
        assert_eq!(copies(&device, size), before);
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn what_does_not_fit_is_not_written() {
    let size = HEADER_SIZES[0];
    let (path, device, mut h) = file("large", size);
    let before = copies(&device, size);
    h.metadata
        .change(size, |m| {
            let token = serde_json::json!({"type": "x".repeat(12288), "keyslots": []});
            m.get_mut("tokens")?
                .as_object_mut()?
                .insert("0".to_owned(), token);
            Some(())
        })
        .unwrap();
    assert_eq!(h.write(&device), Err(Errno::ENOSPC));
    assert_eq!(copies(&device, size), before);
    assert_eq!(h.sequence, 2);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn names_that_are_too_long() {
    let size = HEADER_SIZES[0];
    let new =
        |uuid: &str, label: &str| Header::new(size, uuid, label, "", metadata(size)).map(drop);
    assert_eq!(new(UUID, &"x".repeat(47)), Ok(()));
    assert_eq!(new(UUID, &"x".repeat(48)), Err(Errno::EINVAL));
    assert_eq!(new("x", ""), Err(Errno::EINVAL));
    assert!(set_member(&mut Value::Null, 0, false).is_none());
}
