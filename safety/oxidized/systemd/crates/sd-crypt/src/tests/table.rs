use super::*;

fn text(t: &Target) -> &str {
    t.text().unwrap()
}

#[test]
fn crypt() {
    let mut t = CryptTable {
        cipher: "aes-xts-plain64".into(),
        key: CryptKey::Inline(Erased::from(vec![0, 0xff])),
        iv_offset: 0,
        device: "7:0".into(),
        offset: 32768,
        flags: 0,
        sector_size: 512,
        large_iv: false,
        integrity: None,
    };
    assert_eq!(text(&t.target(0, 8)), "aes-xts-plain64 00ff 0 7:0 32768");
    assert_eq!(CryptTable::parse(&t.target(0, 8)), Some(t.clone()));
    t.key = CryptKey::Keyring {
        size: 64,
        kind: "logon".into(),
        description: "cryptsetup:uuid-d0:x".into(),
    };
    t.flags = CRYPT_ACTIVATE_ALLOW_DISCARDS | CRYPT_ACTIVATE_NO_WRITE_WORKQUEUE;
    t.sector_size = 4096;
    t.large_iv = true;
    t.integrity = Some(CryptIntegrity {
        kind: "aead".into(),
        tag_size: 28,
        key_size: Some(16),
    });
    assert_eq!(
        text(&t.target(0, 8)),
        "aes-xts-plain64 :64:logon:cryptsetup:uuid-d0:x 0 7:0 32768 6 allow_discards no_write_workqueue integrity:28:aead \
         integrity_key_size:16 sector_size:4096 iv_large_sectors"
    );
    assert_eq!(CryptTable::parse(&t.target(0, 8)), Some(t.clone()));
    // No key at all
    t.key = CryptKey::Inline(Erased::default());
    assert!(text(&t.target(0, 8)).starts_with("aes-xts-plain64 - 0 "));
    assert_eq!(CryptTable::parse(&t.target(0, 8)), Some(t));
}

#[test]
fn verity() {
    let mut t = VerityTable {
        hash_type: 1,
        data_device: "7:0".into(),
        hash_device: "7:1".into(),
        data_block_size: 4096,
        hash_block_size: 4096,
        data_blocks: 100,
        hash_start: 1,
        algorithm: "sha256".into(),
        root_hash: vec![0xab; 32],
        salt: Vec::new(),
        flags: 0,
        fec: None,
        signature: None,
    };
    let hash = "ab".repeat(32);
    let start = format!("1 7:0 7:1 4096 4096 100 1 sha256 {hash} -");
    assert_eq!(text(&t.target(800)), start);
    assert_eq!(VerityTable::parse(&t.target(800)), Some(t.clone()));
    t.flags = CRYPT_ACTIVATE_IGNORE_CORRUPTION | CRYPT_ACTIVATE_CHECK_AT_MOST_ONCE;
    t.fec = Some(VerityFec {
        device: "7:2".into(),
        blocks: 200,
        start: 3,
        roots: 2,
    });
    t.signature = Some("cryptsetup:x".into());
    assert_eq!(
        text(&t.target(800)),
        format!(
            "{start} 12 ignore_corruption check_at_most_once use_fec_from_device 7:2 fec_roots 2 fec_blocks 200 fec_start 3 \
             root_hash_sig_key_desc cryptsetup:x"
        )
    );
    assert_eq!(VerityTable::parse(&t.target(800)), Some(t));
}

#[test]
fn integrity() {
    let mut t = IntegrityTable {
        device: "7:0".into(),
        offset: 0,
        tag_size: 32,
        flags: 0,
        journal_sectors: 0,
        journal_watermark: 0,
        journal_commit_time: 0,
        interleave_sectors: 0,
        sector_size: 512,
        buffer_sectors: 0,
        fix_padding: true,
        fix_hmac: false,
        keyed_discards: false,
        internal_hash: Some(IntegrityAlgorithm {
            name: "hmac(sha256)".into(),
            key: Erased::from(vec![0xab; 2]),
        }),
        meta_device: None,
    };
    assert_eq!(
        text(&t.target(8)),
        "7:0 0 32 J 2 fix_padding internal_hash:hmac(sha256):abab"
    );
    assert_eq!(IntegrityTable::parse(&t.target(8)), Some(t.clone()));
    t.flags = CRYPT_ACTIVATE_NO_JOURNAL | CRYPT_ACTIVATE_NO_JOURNAL_BITMAP;
    t.journal_watermark = 5;
    t.internal_hash = None;
    t.sector_size = 4096;
    assert_eq!(
        text(&t.target(8)),
        "7:0 0 32 B 3 sectors_per_bit:5 block_size:4096 fix_padding"
    );
    assert_eq!(IntegrityTable::parse(&t.target(8)), Some(t.clone()));
    t.flags |= CRYPT_ACTIVATE_ALLOW_DISCARDS;
    for (keyed, option) in [(false, " allow_discards"), (true, " allow_discards_keyed")] {
        t.keyed_discards = keyed;
        assert!(text(&t.target(8)).ends_with(option));
        assert_eq!(IntegrityTable::parse(&t.target(8)), Some(t.clone()));
    }
}

#[test]
fn what_is_not_one() {
    let target = |kind: &str, s: &str| Target::new(0, 8, kind, Erased::from(s.as_bytes().to_vec()));
    for s in [
        "",
        "aes-xts-plain64",
        "aes-xts-plain64 0 0 7:0 0",
        "aes-xts-plain64 zz 0 7:0 0",
        "aes-xts-plain64 :64 0 7:0 0",
        "aes-xts-plain64 00 0 7:0 0 2 allow_discards",
        "aes-xts-plain64 00 0 7:0 0 1 something_new",
        "aes-xts-plain64 00 0 7:0 99999999999999999999",
    ] {
        assert_eq!(CryptTable::parse(&target("crypt", s)), None, "{s}");
        assert_eq!(VerityTable::parse(&target("verity", s)), None, "{s}");
        assert_eq!(IntegrityTable::parse(&target("integrity", s)), None, "{s}");
    }
    assert_eq!(
        CryptTable::parse(&target("linear", "aes-xts-plain64 00 0 7:0 0")),
        None
    );
}
