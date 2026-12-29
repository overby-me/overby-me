use super::*;

#[test]
fn passwords() {
    let mut settings = Settings::default();
    settings.disable_dict_check();
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..1000 {
        let password = settings.generate(64).unwrap();
        // Between eight syllables of two characters and eight of three.
        assert!((13..=22).contains(&password.len()), "{password}");
        assert!(settings.check(password.as_bytes(), None, None).is_ok());
        assert!(seen.insert(password));
    }
}

#[test]
fn bits() {
    let zeros = syllables(64, Erased::from(vec![0; 20]));
    assert_eq!(zeros, "abababababababa");
    // All bits set: a consonant of 6 bits, a vowel and one of 5 bits make 15.
    let ones = syllables(64, Erased::from(vec![0xff; 20]));
    assert_eq!(ones, ",@S,@S,@S,@S,");
    let mut bits = Bits {
        bytes: Erased::from(vec![0b1010_0000, 0b0000_0110]),
        used: 5,
    };
    assert_eq!((bits.take(6), bits.used), (0b110_101, 11));
}

#[test]
fn impossible_settings() {
    let mut settings = Settings::default();
    settings.read_config(None).ok();
    settings.min_length = 100;
    assert_eq!(settings.generate(64), Err(Error::GenerationFailed));
}
