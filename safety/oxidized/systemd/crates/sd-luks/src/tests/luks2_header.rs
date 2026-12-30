use std::rc::Rc;

use serde_json::json;

use super::*;
use crate::device::tests::{File, writes_of};

const UUID: &str = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";

/// A file with a header in it
fn file(name: &str, size: u64) -> (File, Rc<Device>, Header) {
    let file = File::new(name, 10 << 20);
    let device = file.device();
    let mut m = Metadata::new(size, 0);
    let segment = json!({"type": "linear", "offset": "0", "size": "dynamic"});
    m.insert("segments", 0, segment).unwrap();
    let mut h = Header::new(UUID, m).unwrap();
    h.set_labels("label", "sub").unwrap();
    h.write(&device, true).unwrap();
    (file, device, h)
}

fn copies(device: &Device, size: u64) -> [Vec<u8>; 2] {
    [0, size].map(|offset| {
        let mut b = vec![0; size as usize];
        device.read_at(&mut b, offset).unwrap();
        b
    })
}

fn read(device: &Device) -> Result<Header> {
    Header::read(device, true, Repair::Safe)
}

fn add_token(h: &mut Header, kind: &str) {
    let token = json!({"type": kind, "keyslots": []});
    h.metadata.insert("tokens", 0, token).unwrap();
}

#[test]
fn there_and_back() {
    for size in HEADER_SIZES {
        let (_file, device, h) = file("back", size);
        let back = read(&device).unwrap();
        assert_eq!((back.size, back.sequence), (size, 2));
        assert_eq!(
            (back.label(), back.subsystem(), back.uuid()),
            ("label".into(), "sub".into(), UUID.into())
        );
        assert_eq!(back, h);
        back.check_sequence(&device).unwrap();
        let [a, b] = copies(&device, size);
        assert!(a[..6] == *MAGIC[0] && b[..6] == *MAGIC[1]);
        assert_ne!(a[104..168], b[104..168]);
        assert_eq!(a[4096..], b[4096..]);
        assert_eq!(version(&device), 2);
    }
}

/// Whichever copy is damaged, and wherever, the other one is used, and both are there again afterwards.
#[test]
fn damaged_copies() {
    let size = HEADER_SIZES[0];
    let (_file, device, h) = file("damaged", size);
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
            // Without a lock somebody else could just be writing it.
            assert_eq!(
                Header::read(&device, false, Repair::Safe).unwrap().metadata,
                h.metadata
            );
            assert_eq!(
                Header::read_only(&device, true).unwrap().metadata,
                h.metadata
            );
            device.read_at(&mut b, offset).unwrap();
            assert_ne!(b[0], good[copy as usize][at as usize]);

            let back = read(&device).unwrap();
            let same = (back.sequence, &back.metadata) == (h.sequence, &h.metadata);
            assert!(same, "{copy} {at}");
            let repaired = copies(&device, size);
            // The good one is not touched, and the other one has a new salt.
            assert_eq!(repaired[1 - copy as usize], good[1 - copy as usize]);
            let changed = (&repaired[copy as usize], &good[copy as usize]);
            assert_eq!(changed.0[4096..], changed.1[4096..]);
            assert_ne!(changed.0[104..168], changed.1[104..168]);
            read(&device).unwrap();
            assert_eq!(copies(&device, size), repaired);
        }
    }
    // Both of them
    device.write_at(b"x", 5000).unwrap();
    device.write_at(b"x", size + 5000).unwrap();
    let before = copies(&device, size);
    assert_eq!(read(&device).map(drop), Err(Errno::EINVAL));
    assert_eq!(
        Header::read(&device, true, Repair::Forced).map(drop),
        Err(Errno::EINVAL)
    );
    assert_eq!(copies(&device, size), before);
}

/// A copy with metadata that only libcryptsetup takes is no damage: the other one does not take its place, unless it is the newer one.
#[test]
fn copies_that_are_not_supported() {
    let size = HEADER_SIZES[0];
    let (_file, device, mut h) = file("unsupported", size);
    let good = copies(&device, size);
    // Its numbers have a zero in front.
    let token = json!({"type": "x", "keyslots": []});
    let tokens = h.metadata.section_mut("tokens").unwrap();
    tokens.insert("01".to_owned(), token);
    let text = h.metadata.text();
    let other = |which: usize, sequence: u8| {
        let mut b = good[which].clone();
        b[23] = sequence;
        b[4096..4096 + text.len()].copy_from_slice(text.as_bytes());
        b[448..512].fill(0);
        let sum = Hash::Sha256.digest(&[&b]);
        b[448..480].copy_from_slice(&sum);
        b
    };
    for which in [0, 1] {
        for (sequence, opened) in [(1, true), (2, false), (3, false)] {
            device.write_at(&good[0], 0).unwrap();
            device.write_at(&good[1], size).unwrap();
            let other = other(which, sequence);
            device.write_at(&other, which as u64 * size).unwrap();
            assert_eq!(read(&device).is_ok(), opened, "{which} {sequence}");
            let kept = copies(&device, size)[which] == other;
            assert_eq!(kept, !opened, "{which} {sequence}");
        }
        assert_eq!(
            Header::read(&device, true, Repair::Forced).map(drop),
            Err(Errno::EINVAL)
        );
    }
}

/// Only as much is written as there is, or was, unless all of it is wanted.
#[test]
fn how_much_is_written() {
    let size = HEADER_SIZES[0];
    let (_file, device, mut h) = file("less", size);
    let sizes = |h: &mut Header, whole| {
        let (r, writes) = writes_of(|| h.write(&device, whole));
        r.unwrap();
        let all: Vec<_> = writes.iter().map(|(b, o)| (*o, b.len() as u64)).collect();
        assert_eq!(
            all[3..],
            all[..3]
                .iter()
                .map(|(o, n)| (o + size, *n))
                .collect::<Vec<_>>()
        );
        assert_eq!((all[0], all[2]), ((0, 4096), (0, 4096)));
        assert_eq!(all[1].0, 4096);
        all[1].1
    };
    let short = h.metadata.text().len() as u64;
    assert_eq!(sizes(&mut h, true), size - 4096);
    assert_eq!(sizes(&mut h, false), short);
    add_token(&mut h, "a type with a name that is long");
    let long = h.metadata.text().len() as u64;
    assert_eq!(sizes(&mut h, false), long);
    h.metadata.remove("tokens", 0).unwrap();
    // Nothing is left of the longer one.
    assert_eq!(sizes(&mut h, false), long);
    assert_eq!(sizes(&mut h, false), short);
    h.forget_disk();
    assert_eq!(sizes(&mut h, false), size - 4096);
    assert_eq!(read(&device).unwrap(), h);
}

#[test]
fn somebody_else_was_faster() {
    let (_file, device, mut h) = file("faster", HEADER_SIZES[0]);
    let stale = read(&device).unwrap();
    add_token(&mut h, "x");
    h.write(&device, false).unwrap();
    h.check_sequence(&device).unwrap();
    assert_eq!(stale.check_sequence(&device), Err(Errno::EINVAL));
    // Another volume
    let mut other = stale;
    other.set_uuid("0d318174-56b0-4d6e-a324-ac1e7e7d2350");
    assert_eq!(other.check_sequence(&device), Ok(()));
}

/// If something else was made of the device, the copy that is left must not bring the old header back.
#[test]
fn something_else_is_there_now() {
    let size = HEADER_SIZES[0];
    let mut swap = vec![0; 4096];
    swap[1024..1028].copy_from_slice(&1u32.to_ne_bytes());
    swap[1028..1032].copy_from_slice(&100u32.to_ne_bytes());
    swap[4086..].copy_from_slice(b"SWAPSPACE2");
    let (_file, device, h) = file("foreign", size);
    let second = copies(&device, size)[1].clone();
    device.write_at(&swap, 0).unwrap();
    let before = copies(&device, size);
    assert_eq!(read(&device).map(drop), Err(Errno::EINVAL));
    assert_eq!(copies(&device, size), before);
    // Somebody who knows better
    let back = Header::read(&device, true, Repair::Forced).unwrap();
    assert_eq!(back.metadata, h.metadata);
    assert_eq!(copies(&device, size)[1], second);
    assert_eq!(read(&device).unwrap(), back);
}

#[test]
fn what_does_not_fit_is_not_written() {
    let size = HEADER_SIZES[0];
    let (_file, device, mut h) = file("large", size);
    let empty = h.metadata.text().len() + r#""0":{"type":"","keyslots":[]}"#.len();
    let room = size as usize - 4096 - empty;
    add_token(&mut h, &"x".repeat(room));
    let (r, writes) = writes_of(|| h.write(&device, false));
    assert_eq!((r, writes.len(), h.sequence), (Err(Errno::EINVAL), 0, 2));
    // With room for the NUL
    add_token(&mut h, &"x".repeat(room - 1));
    h.write(&device, false).unwrap();
    assert_eq!(read(&device).unwrap(), h);
}

#[test]
fn names_that_are_too_long() {
    let mut h = Header::new(UUID, Metadata::new(HEADER_SIZES[0], 0)).unwrap();
    assert_eq!(h.set_labels(&"x".repeat(47), ""), Ok(()));
    assert_eq!(h.set_labels(&"x".repeat(48), ""), Err(Errno::EINVAL));
    assert_eq!(h.set_labels("", &"x".repeat(48)), Err(Errno::EINVAL));
}
