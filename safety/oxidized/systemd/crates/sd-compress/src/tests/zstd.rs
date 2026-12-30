use sd_basic::sha256::sha256_direct_hex;

use super::*;
use crate::tests::lines;
use crate::{Compression, decompress_blob};

/// The same every time.
fn random(n: usize) -> Vec<u8> {
    let mut seed = 1u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 56) as u8
    };
    (0..n).map(|_| next()).collect()
}

/// Data that changes, that cannot be compressed, and that is all the same.
fn mixed() -> Vec<u8> {
    let text = lines(30000);
    [
        &random(200_000)[..],
        &text[..200_000],
        &[0; 300_000],
        &random(300).repeat(3),
        &text[..9000],
    ]
    .concat()
}

fn stream(mut encoder: ZstdEncoder, data: &[u8], piece: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for p in data.chunks(piece) {
        encoder.write(p, &mut v).unwrap();
    }
    encoder.finish(&mut v).unwrap();
    v
}

fn assert_contents(frame: &[u8], data: &[u8]) {
    assert!(decompress_blob(Compression::Zstd, frame, 0).unwrap() == data);
}

/// The output is that of `ZSTD_compress()` of libzstd 1.6.0 with level 3, which has other parameters for each of these
/// sizes.
#[test]
fn same_as_libzstd() {
    let text = lines(30000);
    for (data, hash) in [
        (
            &text[..5],
            "01462632a648642bacb95cefaa223be7712390ec9f2aec2a2c0412f289c4bb4d",
        ),
        (
            &text[..300],
            "cc95403b0c199030885d01f41d815e9c52ed66818a3821152ce34b844c3343af",
        ),
        (
            &text[..10_000],
            "dfffb9fc6b2e0ce7c7eaf81ccd68bae22dbb8f4b8a86532e33edcf04d803ace2",
        ),
        (
            &text[..100_000],
            "a0b23391dc1cf7365e818a0b2f28040cb69cbabbd41cf20f5b038d715a85de11",
        ),
        (
            &text[..200_000],
            "1c007bba2ea3735b4d92f2562988408b52c7962e1a4fde535dfbd793ddf89aa6",
        ),
        (
            &text,
            "97288c41d95a0d6eb30c7c195f3685cba507c87e4b891e30189968aa6e49f079",
        ),
        (
            &random(1000),
            "5819521ba108a604693d16a4516863c911b4c95ebf0f498f5f2a907d37949819",
        ),
        (
            &mixed(),
            "26b29c9b3054ed4c84d996ce99c1135f23a0122caef498c1a79f4e7b449b56df",
        ),
    ] {
        let v = compress_blob(data, usize::MAX, -1).unwrap();
        assert_eq!(sha256_direct_hex(&v), hash, "{}", data.len());
        assert_contents(&v, data);
    }
}

#[test]
fn stream_same_as_libzstd() {
    for (data, hash) in [
        (
            &mixed()[..],
            "338214d6e44a68fc57389f9ef962e939bcb59089bb9a4a9b2b85d1b4b1b21351",
        ),
        (
            b"",
            "f96deff1816083fdff8bc3e46c3fe6ca46a6bb49f4d5a00627616c13237a512c",
        ),
        (
            b"line ",
            "31957784514ced941e55aeb2dbabd2adb050ce68242d7529592a5530993bd489",
        ),
    ] {
        for piece in [1000, 131_072, usize::MAX] {
            let v = stream(ZstdEncoder::new(), data, piece);
            assert_eq!(sha256_direct_hex(&v), hash, "{} {piece}", data.len());
            assert_contents(&v, data);
        }
    }
}

/// The window moves, and the positions get too large for 32 bits.
#[test]
fn long_stream() {
    let data = [mixed(), lines(100_000)].concat().repeat(2);
    let v = stream(ZstdEncoder::new(), &data, 100_000);
    assert_contents(&v, &data);

    let mut encoder = ZstdEncoder::new();
    encoder.base = (3 << 30) - 3_000_000;
    encoder.encoder.set_first_position(encoder.base);
    assert!(stream(encoder, &data, 100_000) == v);
}

/// A frame with a larger window than the limit is fine if its contents fit.
#[test]
fn large_window() {
    // A block of one byte that is repeated 1000 times, with a window of 256 MiB
    let frame = [
        0x28, 0xB5, 0x2F, 0xFD, 0x40, 0x90, 0xE8, 0x02, 0x43, 0x1F, 0x00, b'a',
    ];
    let c = Compression::Zstd;
    assert_eq!(decompress_blob(c, &frame, 0), Ok(vec![b'a'; 1000]));
    assert_eq!(decompress_blob(c, &frame, 1000), Ok(vec![b'a'; 1000]));
    assert_eq!(decompress_blob(c, &frame, 999), Err(Errno::EBADMSG));
    let mut decoder = Zstd::new(false, 0);
    assert_eq!(decoder.step(&mut &frame[..]), Err(Errno::EBADMSG));

    // One that promises more than there is in the world costs nothing.
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0xE0];
    frame.extend([0xFF; 8]);
    frame.extend([0x42, 0x1F, 0x00, b'a']);
    assert_eq!(decompress_blob(c, &frame, 0), Err(Errno::EBADMSG));
    let mut decoder = Zstd::new(false, u64::MAX);
    assert_eq!(decoder.step(&mut &frame[..]), Ok(Step::Output));
    assert_eq!(decoder.output(), [b'a'; 1000]);
}
