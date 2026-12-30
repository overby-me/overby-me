use super::*;
use crate::luks2::validate::tests::{good, json, parse};

#[test]
fn nothing_is_lost() {
    let m = parse(&good()).unwrap();
    assert_eq!(m.text(), good().to_string());
    assert_eq!((m.metadata_size(), m.size()), (16384, 16 << 20));
    assert_eq!(m.key_size_of_slot(0), Some(64));
    assert_eq!(
        m.area(0),
        Some(Area {
            offset: 32768,
            size: 258_048
        })
    );
    assert!(m.slot_is_for(0, Some(0)) && !m.slot_is_for(0, Some(1)) && !m.slot_is_for(1, None));
    assert_eq!((m.data_offset(), m.data_size()), (16 << 20, (0, true)));
}

#[test]
fn slots() {
    let mut m = parse(&good()).unwrap();
    let status = |m: &Metadata, slots: [i32; 5]| slots.map(|s| m.slot_status(s));
    assert_eq!(
        status(&m, [0, 1, 32, -1, 31]),
        [
            CRYPT_SLOT_ACTIVE_LAST,
            CRYPT_SLOT_INACTIVE,
            CRYPT_SLOT_INVALID,
            CRYPT_SLOT_INVALID,
            CRYPT_SLOT_INACTIVE
        ]
    );
    let slot = Value::Object(m.get("keyslots", 0).unwrap().clone());
    m.insert("keyslots", 1, slot).unwrap();
    m.assign(0, "keyslots", 1, true).unwrap();
    assert_eq!(status(&m, [0, 1, 2, 3, 4])[..2], [CRYPT_SLOT_ACTIVE; 2]);
    assert_eq!((m.active_slots(), m.free_slot()), (2, Some(2)));
    m.remove_slot(0).unwrap();
    assert_eq!(m.slot_status(1), CRYPT_SLOT_ACTIVE_LAST);
    assert_eq!(m.get("tokens", 1).unwrap()["keyslots"], json("[]"));
    // It is for nothing now.
    m.assign(0, "segments", 0, false).unwrap();
    assert_eq!(m.slot_status(1), CRYPT_SLOT_UNBOUND);
    m.remove_slot(1).unwrap();
    m.erase_unused_digests();
    assert_eq!(m.section("digests").unwrap().len(), 0);
}

#[test]
fn flags() {
    let mut m = parse(&good()).unwrap();
    let flags = CRYPT_ACTIVATE_ALLOW_DISCARDS | CRYPT_ACTIVATE_HIGH_PRIORITY;
    // What cannot be stored is left out.
    m.set_flags(flags | CRYPT_ACTIVATE_READONLY).unwrap();
    assert_eq!(
        m.section("config").unwrap()["flags"],
        json(r#"["allow-discards","high_priority"]"#)
    );
    assert_eq!(m.flags(), flags);
    m.set_flags(0).unwrap();
    assert_eq!(m.section("config").unwrap()["flags"], json("[]"));
}

#[test]
fn requirements() {
    let mut m = parse(&good()).unwrap();
    assert!(m.requirements().is_empty());
    let which = Requirements::ONLINE_REENCRYPT;
    assert_eq!(m.set_requirement(which, Some(7)), Err(Errno::EINVAL));
    m.set_requirement(Requirements::OPAL, Some(1)).unwrap();
    m.set_requirement(which, Some(1)).unwrap();
    m.set_requirement(which, Some(2)).unwrap();
    let mandatory = json(r#"{"mandatory":["opal","online-reencrypt-v2"]}"#);
    assert_eq!(m.section("config").unwrap()["requirements"], mandatory);
    assert_eq!(
        (m.requirements(), m.reencryption_version()),
        (which | Requirements::OPAL, Some(2))
    );
    m.set_requirement(which, None).unwrap();
    m.set_requirement(Requirements::OPAL, None).unwrap();
    assert_eq!(m.section("config").unwrap().get("requirements"), None);
    let mut v = good();
    v["config"]["requirements"] = json(r#"{"mandatory":["something new"]}"#);
    assert_eq!(parse(&v).unwrap().requirements(), Requirements::UNKNOWN);
}
