use super::*;

#[test]
fn bytes_there_and_back() {
    for len in 0..=64 {
        let data: Vec<u8> = (0..len).map(|i: u8| i.wrapping_mul(37)).collect();
        let mut text = String::new();
        push_bytes(&mut text, &data);
        assert_eq!(text.len(), (data.len() * 8).div_ceil(6));
        assert_eq!(bytes(text.as_bytes()), Some(data));
    }
}

#[test]
fn bytes_that_no_encoder_writes() {
    for text in [
        ".", ".....", /* half a byte */
        "/z", "..z", "a-", "a$", "\u{e9}a",
    ] {
        assert_eq!(bytes(text.as_bytes()), None, "{text}");
    }
    assert_eq!(bytes(b"z1"), Some(vec![0xff]));
}

#[test]
fn digits() {
    for (i, c) in (0..).zip(ALPHABET) {
        assert_eq!(digit(*c), Some(i));
    }
    assert_eq!((0..=255).filter(|c| digit(*c).is_some()).count(), 64);
}
