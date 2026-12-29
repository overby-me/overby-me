use super::*;

#[test]
fn numbers() {
    // Where the number of digits changes: 48, then 8, 4, 2, 1 and 1 first digits.
    let limits = [
        48,
        48 + (8 << 6),
        48 + (8 << 6) + (4 << 12),
        48 + (8 << 6) + (4 << 12) + (2 << 18),
    ];
    for (len, limit) in (1..).zip(limits) {
        for (value, len) in [(limit - 1, len), (limit, len + 1)] {
            for min in [0, 1, 2] {
                let mut text = String::new();
                push_uint32(&mut text, value + min, min);
                assert_eq!(text.len(), len);
                let mut rest = text.as_bytes().iter();
                assert_eq!(uint32(&mut rest, min), Some(value + min));
                assert!(rest.as_slice().is_empty());
            }
        }
    }
    assert_eq!(uint32(&mut b"z".iter(), 0), None);
    assert_eq!(uint32(&mut b"-".iter(), 0), None);
}

#[test]
fn salts() {
    let random: Vec<u8> = (1..=16).collect();
    let salt = gensalt("$y$", 0, &random).unwrap();
    assert_eq!(salt, "$y$j9T$/6k.2IU/5UE08g.1Bsk1E.");
    let setting = Setting::parse(&salt).unwrap();
    assert_eq!((setting.parameters.n, setting.parameters.r), (4096, 32));
    assert_eq!(setting.salt, random);
    let salt = gensalt("$gy$", 1, &random).unwrap();
    assert_eq!(salt, "$gy$j75$/6k.2IU/5UE08g.1Bsk1E.");
    for (count, random) in [(12, &random[..]), (5, &random[..15])] {
        assert_eq!(gensalt("$y$", count, random), Err(Errno::EINVAL));
    }
}

#[test]
fn settings() {
    let long = ".".repeat(87);
    for bad in [
        "$y$",
        "$y$j",
        "$y$j9T",
        "$y$j9T.$salt",
        // Half a byte, and bits that belong to none.
        "$y$j9T$a",
        "$y$j9T$zz",
        "$y$j9T$sa-t",
        "$y$j9T$sa$lt$",
        &format!("$y$j9T${long}"),
    ] {
        assert!(Setting::parse(bad).is_none(), "{bad}");
    }
    let setting = Setting::parse("$y$j9T$$9cKOWsAm4m97WiYk61lPPibZpy3oaGPIbsL4koRe/XD").unwrap();
    assert_eq!((setting.text, setting.salt.len()), ("$y$j9T$", 0));
}
