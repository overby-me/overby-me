use super::*;
use crate::hexdecoct::unbase64mem;
use crate::random_util::random_bytes;
use Compression::{Bzip2, Gzip, Lz4, Xz, Zstd};
use std::fs::File;
use std::io::Seek;
use std::os::fd::AsFd;

const TEXT: &[u8] = b"text\0foofoofoofoo AAAA aaaaaaaaa ghost busters barbarbar FFF\
    foofoofoofoo AAAA aaaaaaaaa ghost busters barbarbar FFF\0";
const ENCODERS: [Compression; 2] = [Lz4, Zstd];

fn letters(n: usize) -> Vec<u8> {
    (0..n).map(|i| b'A' + (i % 26) as u8).collect()
}

/// A file without a name.
fn file(contents: &[u8]) -> File {
    let fd = crate::tmpfile_util::open_tmpfile_unlinkable(None, nix::fcntl::OFlag::O_RDWR).unwrap();
    let mut f = File::from(fd);
    f.write_all(contents).unwrap();
    f.rewind().unwrap();
    f
}

fn contents(f: &mut File) -> Vec<u8> {
    let mut b = Vec::new();
    f.rewind().unwrap();
    f.read_to_end(&mut b).unwrap();
    f.rewind().unwrap();
    b
}

fn stream(c: Compression, data: &[u8]) -> Vec<u8> {
    let mut dst = file(b"");
    assert_eq!(
        compress_stream(c, file(data).as_fd(), dst.as_fd(), u64::MAX),
        Ok(data.len() as u64)
    );
    contents(&mut dst)
}

fn unstream(c: Compression, data: &[u8], max: u64) -> Result<Vec<u8>> {
    let mut dst = file(b"");
    decompress_stream(c, file(data).as_fd(), dst.as_fd(), max).map(|()| contents(&mut dst))
}

#[test]
fn names_and_magic() {
    for c in Compression::ALL.iter().copied() {
        assert_eq!(compression_from_string_harder(c.as_str()), Some(c));
        assert_eq!(
            compression_from_string_harder(compression_uppercase_to_string(c)),
            Some(c)
        );
        assert_eq!(
            compression_from_filename(&format!("a.b{}", compression_extension_to_string(c))),
            c
        );
    }
    assert_eq!(compression_from_string_harder("Zstd"), None);
    assert_eq!(compression_from_filename("zst"), Compression::None);
    for c in ENCODERS {
        assert_eq!(compression_detect_from_magic(&stream(c, TEXT)), Some(c));
    }
    assert_eq!(compression_detect_from_magic(&xz()), Some(Xz));
    assert_eq!(compression_detect_from_magic(b"garbage"), None);
}

#[test]
fn blobs_round_trip() {
    let mut data = [0u8; 512];
    data[..6].copy_from_slice(b"random");
    random_bytes(&mut data[7..]);
    for c in ENCODERS {
        for input in [TEXT, &data] {
            let compressed = compress_blob(c, input, 2048, -1).unwrap();
            assert_eq!(decompress_blob(c, &compressed, 0).unwrap(), input);
        }
        assert_eq!(compress_blob(c, &data, 511, -1), Err(Errno::ENOBUFS));
    }
    for c in [Xz, Lz4, Zstd] {
        assert!(decompress_blob(c, b"garbage", 0).is_err());
    }
    assert_eq!(
        compress_blob(Xz, TEXT, 4096, -1),
        Err(Errno::EPROTONOSUPPORT)
    );
    assert_eq!(decompress_blob(Gzip, TEXT, 0), Err(Errno::EPROTONOSUPPORT));
    assert_eq!(decompress_blob(Bzip2, TEXT, 0), Err(Errno::EPROTONOSUPPORT));
    assert_eq!(
        decompress_blob(Compression::None, TEXT, 0),
        Err(Errno::EOPNOTSUPP)
    );
}

/// A stream as upstream writes it, of 40 times the letters from A to Z and `\n`.
fn xz() -> Vec<u8> {
    let s = "/Td6WFoAAATm1rRGAgAhARYAAAB0L+Wj4AQ3ACZdACCQhHa6inXPtA2y6J8Th/gFV33sre50eADuw8ag\
        +seCk/UIJecAAAAAetAMAwBiP0MAAUK4CAAAAIAUxmSxxGf7AgAAAAAEWVo=";
    unbase64mem(s).unwrap()
}

fn xz_contents() -> Vec<u8> {
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZ\n".repeat(40)
}

#[test]
fn xz_written_by_the_c_library() {
    let (compressed, expected) = (xz(), xz_contents());
    assert_eq!(decompress_blob(Xz, &compressed, 0).unwrap(), expected);
    assert_eq!(
        decompress_blob(Xz, &compressed, 100).unwrap(),
        expected[..100]
    );
    assert_eq!(unstream(Xz, &compressed, u64::MAX).unwrap(), expected);
    // Several streams with padding in between.
    let several = [&compressed[..], &[0; 8], &compressed, &compressed].concat();
    assert_eq!(
        unstream(Xz, &several, u64::MAX).unwrap(),
        expected.repeat(3)
    );
    for damaged in [
        &compressed[..compressed.len() - 1],
        &[&compressed[..], b"a"].concat(),
        b"",
    ] {
        assert_eq!(unstream(Xz, damaged, u64::MAX), Err(Errno::EBADMSG));
    }
    assert_eq!(unstream(Xz, &compressed, 100), Err(Errno::EFBIG));
}

#[test]
fn zstd_without_a_known_size() {
    // More than the decoder returns at once.
    let input = letters(1024 * 1024);
    let compressed = stream(Zstd, &input);
    assert_eq!(decompress_blob(Zstd, &compressed, 0).unwrap(), input);
    assert_eq!(
        decompress_blob(Zstd, &compressed, 4096).unwrap(),
        input[..4096]
    );
    assert_eq!(
        decompress_startswith(Zstd, &compressed, &input[..4096], input[4096]),
        Ok(true)
    );
    assert_eq!(
        decompress_startswith(Zstd, &compressed, &input[..4096], 0xff),
        Ok(false)
    );
    let twice = [&compressed[..], &compressed].concat();
    assert_eq!(decompress_blob(Zstd, &twice, 0).unwrap(), input.repeat(2));
    // The same without the checksum at the end.
    assert_eq!(compressed[4] & 4, 4);
    let mut plain = compressed[..compressed.len() - 4].to_vec();
    plain[4] &= !4;
    assert_eq!(decompress_blob(Zstd, &plain, 0).unwrap(), input);
    assert_eq!(
        decompress_startswith(Zstd, &stream(Zstd, b"hi\0"), b"hello world", b'x'),
        Ok(false)
    );
}

#[test]
fn prefixes() {
    let mut inputs: Vec<(Compression, Vec<u8>, Vec<u8>)> = vec![(Xz, xz_contents(), xz())];
    for c in ENCODERS {
        for input in [
            letters(8192),
            [b"HUGE=".to_vec(), vec![b'x'; 4096 * 1024]].concat(),
        ] {
            let compressed = compress_blob(c, &input, usize::MAX, -1).unwrap();
            inputs.push((c, input, compressed));
        }
    }
    for (c, input, compressed) in &inputs {
        for n in [0, 1, 2, 25, 512, 1000, 4096, input.len() - 1] {
            if n >= input.len() {
                continue;
            }
            let starts = |extra| decompress_startswith(*c, compressed, &input[..n], extra);
            assert_eq!(starts(input[n]), Ok(true), "{c} {n}");
            assert_eq!(starts(0xff), Ok(false), "{c} {n}");
        }
        assert_eq!(decompress_startswith(*c, compressed, input, 0), Ok(false));
        // A truncated one may match, not match, or be damaged.
        for n in 1..compressed.len().min(300) {
            let r = decompress_startswith(*c, &compressed[..n], &input[..100], input[100]);
            assert!(matches!(r, Ok(_) | Err(Errno::EBADMSG)), "{c} {n} {r:?}");
        }
    }
}

#[test]
fn streams_round_trip() {
    let input = [letters(300_000), vec![0; 500_000], letters(77)].concat();
    let max = input.len() as u64;
    for c in ENCODERS {
        let compressed = stream(c, &input);
        assert!(compressed.len() < input.len() / 10);
        assert_eq!(unstream(c, &compressed, max).unwrap(), input);
        assert_eq!(unstream(c, &compressed, max - 1), Err(Errno::EFBIG));
        assert_eq!(
            unstream(c, &compressed.repeat(4), u64::MAX).unwrap(),
            input.repeat(4)
        );
        assert_eq!(unstream(c, &compressed[1..], max), Err(Errno::EBADMSG));
        assert_eq!(
            unstream(c, &[&compressed[..], b"a"].concat(), max),
            Err(Errno::EBADMSG)
        );
        assert_eq!(unstream(c, b"", max), Err(Errno::EBADMSG));
        for n in (1..compressed.len())
            .step_by(compressed.len() / 25 + 1)
            .chain([compressed.len() - 1])
        {
            assert_eq!(
                unstream(c, &compressed[..n], max),
                Err(Errno::EBADMSG),
                "{c} {n}"
            );
        }
        assert_eq!(unstream(c, &stream(c, b""), max).unwrap(), b"");

        let mut limited = file(b"");
        assert_eq!(
            compress_stream(c, file(&input).as_fd(), limited.as_fd(), 1000),
            Ok(1000)
        );
        assert_eq!(
            unstream(c, &contents(&mut limited), max).unwrap(),
            input[..1000]
        );
    }
    let null = file(b"");
    assert_eq!(
        compress_stream(Xz, null.as_fd(), null.as_fd(), u64::MAX),
        Err(Errno::EPROTONOSUPPORT)
    );
    assert_eq!(
        decompress_stream_by_filename("a.txt", null.as_fd(), null.as_fd(), 0),
        Err(Errno::EPROTONOSUPPORT)
    );
}

/// Data over which holes would be wrong is overwritten, and there are holes otherwise.
#[test]
fn zeros_become_holes() {
    let mut block = [0u8; 4096];
    random_bytes(&mut block);
    let input = [&block[..], &[0; 65536], &block, &[0; 65536]].concat();
    for c in ENCODERS {
        let compressed = file(&stream(c, &input));
        let mut dst = file(b"");
        decompress_stream(c, compressed.as_fd(), dst.as_fd(), input.len() as u64).unwrap();
        assert_eq!(contents(&mut dst), input);
        let st = nix::sys::stat::fstat(&dst).unwrap();
        let hole = nix::unistd::lseek(&dst, 0, nix::unistd::Whence::SeekHole).unwrap();
        if hole < st.st_size {
            assert!(st.st_blocks * 512 < st.st_size);
        }

        let mut dst = file(&vec![0xaa; input.len()]);
        (&compressed).rewind().unwrap();
        decompress_stream(c, compressed.as_fd(), dst.as_fd(), input.len() as u64).unwrap();
        assert_eq!(contents(&mut dst), input);
    }
}
