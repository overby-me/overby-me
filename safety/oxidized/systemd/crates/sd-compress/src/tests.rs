use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::process::Command;

use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::path_util::find_executable;
use sd_basic::random_util::random_bytes;
use sd_basic::sha256::sha256_direct_hex;

use super::*;

const TEXT: &[u8] = b"text\0foofoofoofoo AAAA aaaaaaaaa ghost busters barbarbar FFF\
    foofoofoofoo AAAA aaaaaaaaa ghost busters barbarbar FFF\0";
const HUGE_SIZE: usize = 4096 * 1024;

fn compressions() -> impl Iterator<Item = Compression> {
    Compression::ALL
        .iter()
        .copied()
        .filter(|c| *c != Compression::None)
}

fn random_data() -> Vec<u8> {
    let mut data = vec![0; 512];
    data[..7].copy_from_slice(b"random\0");
    random_bytes(&mut data[7..]);
    data
}

fn huge_data() -> Vec<u8> {
    let mut huge = vec![b'x'; HUGE_SIZE];
    huge[..5].copy_from_slice(b"HUGE=");
    huge[HUGE_SIZE - 1] = 0;
    huge
}

fn alphabet(n: usize) -> Vec<u8> {
    (0..n).map(|i| b'A' + (i % 26) as u8).collect()
}

fn tempfile(content: &[u8]) -> File {
    let fd = sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, OFlag::O_RDWR).unwrap();
    let mut f = File::from(fd);
    f.write_all(content).unwrap();
    f.rewind().unwrap();
    f
}

fn content(f: &mut File) -> Vec<u8> {
    let mut v = Vec::new();
    f.rewind().unwrap();
    f.read_to_end(&mut v).unwrap();
    v
}

fn compress_to_file(c: Compression, data: &[u8]) -> File {
    let src = tempfile(data);
    let mut dst = tempfile(b"");
    assert_eq!(
        compress_stream(c, src.as_fd(), dst.as_fd(), u64::MAX),
        Ok(data.len() as u64)
    );
    dst.rewind().unwrap();
    dst
}

fn compress_push(c: Compression, data: &[u8]) -> Vec<u8> {
    let mut compressor = Compressor::new(c).unwrap();
    assert_eq!(compressor.compression(), c);
    let mut v = Vec::new();
    compressor.write(data, &mut v).unwrap();
    compressor.finish(&mut v).unwrap();
    v
}

#[test]
fn names() {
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
}

#[test]
fn magic() {
    for (data, c) in [
        (&b"\x1f\x8b\x08"[..], Some(Compression::Gzip)),
        (b"\xfd7zXZ\0\0", Some(Compression::Xz)),
        (b"\x28\xb5\x2f\xfd\x20", Some(Compression::Zstd)),
        (b"\x04\x22\x4d\x18\x64", Some(Compression::Lz4)),
        (b"BZh9", Some(Compression::Bzip2)),
        (b"garbage", None),
        (b"", None),
    ] {
        assert_eq!(compression_detect_from_magic(data), c);
    }
}

#[test]
fn compress_decompress_blob() {
    for c in compressions() {
        for input in [TEXT, &random_data()] {
            let compressed = compress_blob(c, input, 2048, -1).unwrap();
            assert_eq!(
                decompress_blob(c, &compressed, 0).as_deref(),
                Ok(input),
                "{c:?}"
            );
            assert!(decompress_blob(c, b"garbage", 0).is_err());
        }
    }
}

/// What gets larger by the attempt, up to and beyond the size of a block.
#[test]
fn compress_decompress_incompressible() {
    for c in compressions() {
        for n in [
            100, 1000, 1024, 4096, 65_524, 131_071, 131_072, 131_073, 400_000,
        ] {
            let mut data = vec![0; n];
            random_bytes(&mut data);
            let compressed = compress_blob(c, &data, 2 * n + 1024, -1)
                .unwrap_or_else(|e| panic!("{c:?} {n}: {e}"));
            assert!(
                decompress_blob(c, &compressed, 0).unwrap() == data,
                "{c:?} {n}"
            );
        }
    }
}

#[test]
fn decompress_xz_single_byte() {
    let compressed = compress_push(Compression::Xz, b"x");
    assert_eq!(
        decompress_blob(Compression::Xz, &compressed, 0).unwrap(),
        b"x"
    );
}

#[test]
fn decompress_lzma_alone() {
    // Made by liblzma, which does not write down the size but an end marker.
    const COMPRESSED: &str = "\
        5d00000100ffffffffffffffff002a1a08a2032566f14b78c5a205ff2ee6d9d2201aaf02eeb3b8d413c54ec0e58491e054ec12b578b6ddfaf66f2ac0213b6d0044b8446f0d20cd40533592\
         85394cb41c5691b64f22ae553bfe6048a8e143ebe5b58ebe1b8621d27e74d3f42112a80b6e5b0982a82d91177c35a02c2ff5025d0185c86ce67b71f0e4a27a19acf128f733038e5099e712\
         94fb9d0a93548180b3e56a8035d5f69aa30119a5575a81d3d02f31e5d16de43ad7416486526c36ef74fec1b31f2ba9da75aadac78844270b7b8a3faf2d746f265ce46b6babca8b9b41fc0e\
         706aa21d36983e5cead1cbac70a6f62b0c61dffbe8aa0547fbd03a3f2383b95cf5d214fb1f59e136fc79fb33f10b203214f19a38c0c9c451d04e232715b816dbcdcb58dd2ba8e117acee89\
         cb4d6be07a8f8d7f3057d8691cb81c94cc5324108b704cb582e66046f8577e3710293d9bf900757296be69811e4c96a73fd9acd6e90dfffecf2800";
    let compressed = unhexmem(COMPRESSED).unwrap();
    let mut data = b"The quick brown fox. ".repeat(7000);
    data.truncate(140_000);
    data.extend(0..=u8::MAX);
    let decompress = |data: &[u8]| crate::decompress_lzma_alone(data, data.len() * 1000);
    assert_eq!(decompress(&compressed).unwrap(), data);
    assert_eq!(
        decompress(&[&compressed[..], b"junk"].concat()).unwrap(),
        data
    );
    assert!(crate::decompress_lzma_alone(&compressed, data.len() - 1).is_err());

    // With the size the marker may stay.
    let mut sized = compressed.clone();
    sized[5..13].copy_from_slice(&(data.len() as u64).to_le_bytes());
    assert_eq!(decompress(&sized).unwrap(), data);
    for size in [data.len() as u64 - 1, data.len() as u64 + 1, 1 << 40] {
        sized[5..13].copy_from_slice(&size.to_le_bytes());
        assert!(decompress(&sized).is_err(), "{size}");
    }
    for n in 0..compressed.len() {
        assert!(decompress(&compressed[..n]).is_err(), "{n}");
        let mut damaged = compressed.clone();
        damaged[n] ^= 0x55;
        let _ = decompress(&damaged);
    }
}

#[test]
fn compress_blob_limits() {
    for c in compressions() {
        let data = random_data();
        assert_eq!(
            compress_blob(c, &data, data.len(), -1),
            Err(Errno::ENOBUFS),
            "{c:?}"
        );
        let data = alphabet(3000);
        let n = compress_blob(c, &data, 3000, -1).unwrap().len();
        assert!(compress_blob(c, &data, n, -1).is_ok(), "{c:?}");
        assert_eq!(
            compress_blob(c, &data, n - 1, -1),
            Err(Errno::ENOBUFS),
            "{c:?}"
        );
    }
    assert_eq!(
        compress_blob(Compression::Xz, &[b'a'; 79], 79, -1),
        Err(Errno::ENOBUFS)
    );
    assert_eq!(
        compress_blob(Compression::Xz, &[b'a'; 80], 100, 10),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        compress_blob(Compression::Lz4, &[b'a'; 8], 100, -1),
        Err(Errno::ENOBUFS)
    );
}

#[test]
fn decompress_blob_limits() {
    let data = alphabet(300_000);
    for c in compressions() {
        let compressed = compress_blob(c, &data, data.len(), -1).unwrap();
        for max in [1, 4096, 299_999] {
            let r = decompress_blob(c, &compressed, max);
            if c == Compression::Lz4 {
                assert_eq!(r, Err(Errno::ENOBUFS));
            } else {
                assert_eq!(r.as_deref(), Ok(&data[..max]), "{c:?}");
            }
        }
        for max in [300_000, 300_001] {
            assert_eq!(
                decompress_blob(c, &compressed, max).as_deref(),
                Ok(data.as_slice()),
                "{c:?}"
            );
        }
        let e = if c == Compression::Xz {
            Errno::ENOMEM
        } else {
            Errno::EBADMSG
        };
        assert_eq!(
            decompress_blob(c, &compressed[..compressed.len() - 1], 0),
            Err(e),
            "{c:?}"
        );
    }
}

#[test]
fn decompress_blob_zstd_unknown_size() {
    let c = Compression::Zstd;
    let input = alphabet(1024 * 1024);
    let mut compressed = compress_push(c, &input);
    assert_eq!(
        decompress_blob(c, &compressed, 0).as_deref(),
        Ok(input.as_slice())
    );
    assert_eq!(
        decompress_blob(c, &compressed, 4096).as_deref(),
        Ok(&input[..4096])
    );

    assert_eq!(
        decompress_startswith(c, &compressed, &input[..4096], input[4096]),
        Ok(true)
    );
    assert_eq!(
        decompress_startswith(c, &compressed, &input[..4096], 0xff),
        Ok(false)
    );

    // Concatenated frames must be decoded in full, not silently truncated at the end of the first one.
    let multiframe = [compressed.as_slice(), &compressed].concat();
    assert_eq!(
        decompress_blob(c, &multiframe, 0),
        Ok([input.as_slice(), &input].concat())
    );

    // Without a checksum the frame ends together with the content.
    assert_ne!(compressed[4] & 0x04, 0);
    compressed[4] &= !0x04;
    compressed.truncate(compressed.len() - 4);
    assert_eq!(decompress_blob(c, &compressed, 0), Ok(input));

    let short = compress_push(c, b"hi\0");
    assert_eq!(
        decompress_startswith(c, &short, b"hello world", b'x'),
        Ok(false)
    );
}

#[test]
fn decompress_startswith_all() {
    let (data, huge) = (random_data(), huge_data());
    for c in compressions() {
        for (input, may_fail) in [(TEXT, false), (&data, true), (&huge, true)] {
            let compressed = match compress_blob(c, input, 512, -1) {
                Err(Errno::ENOBUFS) if may_fail => match compress_blob(c, input, 20000, -1) {
                    Err(Errno::ENOBUFS) => continue,
                    r => r.unwrap(),
                },
                r => r.unwrap(),
            };
            let len = input.iter().position(|b| *b == 0).unwrap();
            let starts =
                |n: usize, extra: u8| decompress_startswith(c, &compressed, &input[..n], extra);
            assert_eq!(starts(len, 0), Ok(true), "{c:?}");
            assert_eq!(starts(len, b'w'), Ok(false), "{c:?}");
            assert_eq!(starts(len - 1, input[len - 1]), Ok(true), "{c:?}");
            assert_eq!(starts(len - 1, b'w'), Ok(false), "{c:?}");
        }
    }
}

#[test]
fn decompress_startswith_large() {
    let large = alphabet(8 * 1024);
    for c in compressions() {
        let compressed = compress_blob(c, &large, large.len(), -1).unwrap();
        for n in [1, 512, 4096] {
            assert_eq!(
                decompress_startswith(c, &compressed, &large[..n], large[n]),
                Ok(true)
            );
            assert_eq!(
                decompress_startswith(c, &compressed, &large[..n], 0xff),
                Ok(false)
            );
        }
    }
}

#[test]
fn decompress_startswith_short() {
    let mut text = vec![b'x'; 136];
    text[..5].copy_from_slice(b"HUGE=");
    text[135] = 0;
    for c in compressions() {
        let compressed = compress_blob(c, &text, 1024, -1).unwrap();
        for i in 1..135 {
            assert_eq!(
                decompress_startswith(c, &compressed, &text[..i], text[i]),
                Ok(true)
            );
            assert_eq!(
                decompress_startswith(c, &compressed, &text[..i], b'y'),
                Ok(false)
            );
        }
        // More room for the output cannot substitute for missing input.
        for i in 1..compressed.len() {
            let r = decompress_startswith(c, &compressed[..i], &text[..135], 0);
            assert!(matches!(r, Ok(_) | Err(Errno::EBADMSG)), "{c:?} {i} {r:?}");
        }
    }
}

#[test]
fn compress_decompress_stream() {
    let data = std::fs::read("/proc/self/exe").unwrap();
    let data = &data[..data.len().min(3_000_000)];
    for c in compressions() {
        let mut dst = compress_to_file(c, data);
        let cat = match c {
            Compression::Xz => "xzcat",
            Compression::Lz4 => "lz4cat",
            Compression::Zstd => "zstdcat",
            Compression::Gzip => "zcat",
            _ => "bzcat",
        };
        if find_executable(cat).is_ok() {
            let out = Command::new(cat)
                .stdin(dst.try_clone().unwrap())
                .output()
                .unwrap();
            assert!(out.status.success() && out.stdout == data, "{cat}");
            dst.rewind().unwrap();
        } else {
            eprintln!("Skipping {cat}, could not find it");
        }

        let mut dst2 = tempfile(b"");
        let n = data.len() as u64;
        assert_eq!(decompress_stream(c, dst.as_fd(), dst2.as_fd(), n), Ok(()));
        assert!(content(&mut dst2) == data);

        dst.seek(SeekFrom::Start(1)).unwrap();
        assert_eq!(
            decompress_stream(c, dst.as_fd(), dst2.as_fd(), n),
            Err(Errno::EBADMSG)
        );
        dst.rewind().unwrap();
        dst2.rewind().unwrap();
        assert_eq!(
            decompress_stream(c, dst.as_fd(), dst2.as_fd(), n - 1),
            Err(Errno::EFBIG)
        );
    }
}

fn assert_sparse(f: &File) {
    let st = fstat(f).unwrap();
    if lseek(f, 0, Whence::SeekHole).unwrap() < st.st_size {
        assert!(st.st_blocks * 512 < st.st_size);
    }
}

#[test]
fn decompress_stream_sparse() {
    let mut data_block = vec![0; 4096];
    random_bytes(&mut data_block);
    let zeros = vec![0; 65536];
    let input = [&data_block[..], &zeros, &data_block, &zeros].concat();

    for c in compressions() {
        let mut compressed = compress_to_file(c, &input);
        let mut decompressed = tempfile(b"");
        let limit = input.len() as u64;
        assert_eq!(
            decompress_stream(c, compressed.as_fd(), decompressed.as_fd(), limit),
            Ok(())
        );
        assert!(content(&mut decompressed) == input);
        assert_sparse(&decompressed);

        // Previous data is overwritten.
        let old = [
            vec![0; 4096],
            data_block.repeat(16),
            vec![0; 4096],
            data_block.repeat(16),
        ]
        .concat();
        let mut decompressed = tempfile(&old);
        compressed.rewind().unwrap();
        assert_eq!(
            decompress_stream(c, compressed.as_fd(), decompressed.as_fd(), limit),
            Ok(())
        );
        assert!(content(&mut decompressed) == input);

        let stream = content(&mut compressed);
        let multi = tempfile(&stream.repeat(4));
        let mut decompressed = tempfile(b"");
        assert_eq!(
            decompress_stream(c, multi.as_fd(), decompressed.as_fd(), u64::MAX),
            Ok(())
        );
        assert!(content(&mut decompressed) == input.repeat(4));

        for bad in [
            [&stream[..], b"a"].concat(),
            stream[..stream.len() - 1].to_vec(),
            Vec::new(),
        ] {
            let (bad, out) = (tempfile(&bad), tempfile(b""));
            assert_eq!(
                decompress_stream(c, bad.as_fd(), out.as_fd(), limit),
                Err(Errno::EBADMSG),
                "{c:?}"
            );
        }

        for input in [zeros.clone(), [&zeros[..], &data_block].concat()] {
            let compressed = compress_to_file(c, &input);
            let mut out = tempfile(b"");
            assert_eq!(
                decompress_stream(c, compressed.as_fd(), out.as_fd(), input.len() as u64),
                Ok(())
            );
            assert!(content(&mut out) == input);
            assert_sparse(&out);
        }
    }
}

fn push_all(d: &mut Decompressor, pieces: &[&[u8]]) -> Result<Vec<u8>> {
    let mut result = Vec::new();
    for p in pieces {
        d.push(p, &mut |data| {
            result.extend_from_slice(data);
            Ok(())
        })?;
    }
    Ok(result)
}

#[test]
fn compressor_decompressor_push_api() {
    for c in compressions() {
        let full = compress_push(c, TEXT);
        let mut d = Decompressor::detect(&full).unwrap();
        assert_eq!(d.compression(), c);
        assert_eq!(
            push_all(&mut d, &[&full, &full, &full, &full, b""]),
            Ok(TEXT.repeat(4))
        );

        let mut d = Decompressor::new(c);
        let bytes: Vec<&[u8]> = full.chunks(1).chain([&b""[..]]).collect();
        assert_eq!(push_all(&mut d, &bytes).as_deref(), Ok(TEXT), "{c:?}");

        let empty = compress_push(c, b"");
        assert_eq!(
            push_all(&mut Decompressor::new(c), &[&empty, b""]),
            Ok(Vec::new()),
            "{c:?}"
        );
    }
    let mut d = Decompressor::detect(b"abcdef").unwrap();
    assert_eq!(d.compression(), Compression::None);
    assert_eq!(push_all(&mut d, &[b"abc", b""]).as_deref(), Ok(&b"abc"[..]));
    assert_eq!(push_all(&mut d, &[b"abc"]), Err(Errno::EBADMSG));

    assert!(Decompressor::detect(b"x").is_none(), "too short to tell");
}

#[test]
fn decompressor_push_output_buffer_boundary() {
    let mut src = vec![0; 2 * COMPRESS_PIPE_BUFFER_SIZE];
    random_bytes(&mut src);
    for c in compressions() {
        let full = compress_push(c, &src);
        for split in (COMPRESS_PIPE_BUFFER_SIZE - 64
            ..full.len().min(COMPRESS_PIPE_BUFFER_SIZE + 192))
            .step_by(3)
        {
            let mut d = Decompressor::new(c);
            let r = push_all(&mut d, &[&full[..split], &full[split..], b""]);
            assert!(r.as_ref() == Ok(&src), "{c:?} {split}");
        }
    }
}

#[test]
fn zlib_raw() {
    let data = alphabet(5000);
    let mut s = flate2::Compress::new_with_window_bits(flate2::Compression::default(), false, 12);
    let mut v = Vec::with_capacity(10000);
    s.compress_vec(&data, &mut v, flate2::FlushCompress::Finish)
        .unwrap();
    let decompress = |size, wbits| {
        let mut out = vec![0; size];
        decompress_zlib_raw(&v, &mut out, wbits).map(|()| out)
    };
    assert_eq!(decompress(5000, -12), Ok(data));
    assert_eq!(decompress(5001, -12), Err(Errno::EBADMSG));
    assert_eq!(decompress(4999, -12), Err(Errno::EBADMSG));
    assert_eq!(decompress(5000, 12), Err(Errno::EBADMSG));
}

pub fn lines(n: usize) -> Vec<u8> {
    let mut text = Vec::new();
    for i in 0..n {
        writeln!(
            text,
            "line {i} of {}, {}",
            i * 7919 % 1000,
            ["warning", "error", "notice"][i % 3]
        )
        .unwrap();
    }
    text
}

/// The test files of XZ Utils and some for the filters.
#[test]
fn xz_files() {
    let c = Compression::Xz;
    let files = include_str!("tests/xz.txt")
        .lines()
        .filter(|l| !l.starts_with('#'));
    for line in files {
        let [name, hash, file] = line.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{line}");
        };
        let file = unhexmem(file).unwrap();
        for size in [1, 100, file.len()] {
            let pieces: Vec<&[u8]> = file.chunks(size).chain([&b""[..]]).collect();
            match push_all(&mut Decompressor::new(c), &pieces) {
                Ok(v) => assert_eq!(sha256_direct_hex(v), hash, "{name}"),
                Err(e) => assert_eq!((e, "bad"), (Errno::EBADMSG, hash), "{name}"),
            }
        }
        for i in 0..file.len() {
            let mut damaged = file.clone();
            damaged[i] ^= 1 << (i % 8);
            let _ = push_all(&mut Decompressor::new(c), &[&damaged, b""]);
        }
    }
}

/// A stream with `n` empty blocks: header, block, and index with footer. The index says that each has so many bytes.
fn xz_of_blocks(n: usize, uncompressed: u8) -> [Vec<u8>; 3] {
    let mut c = Compressor::new(Compression::Xz).unwrap();
    let mut file = Vec::new();
    c.write(b"x", &mut file).unwrap();
    c.finish(&mut file).unwrap();
    // The header, the end mark, padding, and the check
    let block = [&file[12..24], &[0; 4], &[0; 8]].concat();
    let mut index = vec![0];
    let mut n_left = n;
    while n_left >= 0x80 {
        index.push(n_left as u8 | 0x80);
        n_left >>= 7;
    }
    index.push(n_left as u8);
    index.extend([21, uncompressed].repeat(n));
    index.resize(index.len().next_multiple_of(4), 0);
    let crc = crc32(0, &index);
    index.extend(crc.to_le_bytes());
    let mut fields = (index.len() as u32 / 4 - 1).to_le_bytes().to_vec();
    fields.extend([0, 4]);
    index.extend(crc32(0, &fields).to_le_bytes());
    index.extend(&fields);
    index.extend(b"YZ");
    [file[..12].to_vec(), block, index]
}

#[test]
fn xz_with_an_index_of_other_blocks() {
    let read = |n: usize, [header, block, end]: [Vec<u8>; 3]| {
        let file = [&header[..], &block.repeat(n), &end].concat();
        push_all(&mut Decompressor::new(Compression::Xz), &[&file, b""])
    };
    for n in [0, 1, 2, 3, 200] {
        assert_eq!(read(n, xz_of_blocks(n, 0)), Ok(Vec::new()));
        assert_eq!(read(n, xz_of_blocks(n + 1, 0)), Err(Errno::EBADMSG));
    }
    assert_eq!(read(3, xz_of_blocks(2, 0)), Err(Errno::EBADMSG));
    assert_eq!(read(2, xz_of_blocks(2, 1)), Err(Errno::EBADMSG));
}

/// The time that the index takes must not depend on the pieces in which it comes, nor may anything be kept for each block.
#[test]
fn xz_with_many_blocks() {
    const N: usize = 100_000;
    let [header, block, end] = xz_of_blocks(N, 0);
    let mut d = Decompressor::new(Compression::Xz);
    let nothing = &mut |_: &[u8]| panic!("there is nothing in it");
    d.push(&header, nothing).unwrap();
    d.push(&block.repeat(N), nothing).unwrap();
    let started = std::time::Instant::now();
    for (i, b) in end.iter().enumerate() {
        d.push(&[*b], nothing).unwrap();
        let time = started.elapsed();
        assert!(time.as_secs() < 5, "{i} of {} bytes in {time:?}", end.len());
    }
    d.push(&[], nothing).unwrap();
}

/// The output is the same as that of liblzma: `xz -T1 --check=none --lzma2=preset=LEVEL,dict=256KiB`, and `xz -T1` for
/// the stream. The first one has `mode=fast,mf=hc4,nice=128,depth=4` instead of a preset.
#[test]
fn xz_presets() {
    let c = Compression::Xz;
    let data = lines(6000);
    let hashes = [
        "e1535b9c8d226759792a3252759dc761989faa8068d6d5e5e2c31a2d9b2c7b52",
        "209024aa37e5f043b90f9123456fa0703530dbdaad5f557899bb79ea7f1b07d2",
        "13241e9212e41b3606d3c8c2205e0dce021f045e65df9294f81d2c8e8637235c",
        "347089e163da8e2b6355c15d4c3abd32b572494cf6906de44ab96ded7014588e",
        "569294a78f16cd9f25178ca370af6c7158ebf1b6705d5fa9d5037b53a14fa4d1",
        "05132c52f9a3f440b57659aa04eec33b8f0cdc36106b2e6047759891fbdfb783",
        "88543d3040349182af84bf6524609368f25a59eb5e573c525f9999761b5931cb",
        "0e3afb2269f226156ce2e041a5b36a2c051738b353013f28d0d6fb333e84265e",
    ];
    for (level, hash) in (-1..).zip(hashes) {
        let v = compress_blob(c, &data, data.len(), level).unwrap();
        assert_eq!(sha256_direct_hex(&v), hash, "{level}");
        assert!(decompress_blob(c, &v, 0).unwrap() == data, "{level}");
    }
    assert_eq!(
        sha256_direct_hex(compress_push(c, &data)),
        "d4faa0726123bf38251d33ffeaecd0223680fedd51408f478af97cc4e7d2a6e5"
    );
}

/// The output is the same as that of `lzma_raw_encoder()` with the preset 6.
#[test]
fn lzma1() {
    let data = lines(6000);
    let compress = |data: &[u8]| {
        let (mut e, mut out) = (LzmaEncoder::default(), Vec::new());
        data.chunks(1000).for_each(|d| e.write(d, &mut out));
        e.finish(&mut out);
        out
    };
    assert_eq!(LzmaEncoder::PROPERTIES, [0x5d, 0, 0, 0x80, 0]);
    assert_eq!(hexmem(&compress(b"")), "0083fffbffffc0000000");
    assert_eq!(
        hexmem(&compress(b"aaaaaaaab")),
        "0030ea94a0fffffffff0000000"
    );
    assert_eq!(
        sha256_direct_hex(compress(&data)),
        "fca0d35c489e483bc6efaf2be1ef0022ba655b75275c59fd7b421f4278a8dc12"
    );
}

/// The output is the same as that of `ZSTD_compress()` and `LZ4_compress_HC()`.
#[test]
fn levels() {
    let data = lines(6000);
    let blob = |c, data: &[u8], level| {
        let v = compress_blob(c, data, usize::MAX, level).unwrap();
        assert!(decompress_blob(c, &v, 0).unwrap() == data, "{level}");
        v
    };
    let c = Compression::Zstd;
    for (level, hash) in [
        (
            4,
            "b3ef2e3c57e4052eac61733b3d01a3adfb2f987d7451833dece742621064c68c",
        ),
        (
            5,
            "daa2717ecc9dce028e5f650f76c5ee39b851abf78253fe8ad661fdb1603ad119",
        ),
        (
            6,
            "8801b79027cf61c1767d5486e044e57af9219e122a5d5d806ff9314fde86c33f",
        ),
        (
            7,
            "fb7fe3e210bb3edc475534a2b0c16e0178343991f0195d707ba344cc86b301b1",
        ),
        (
            8,
            "7a9bd026823eac72ef20af224539d13f2a3f947cae78cb50283ee4475c2be016",
        ),
    ] {
        let both = [
            blob(c, &data[..10_000], level),
            blob(c, &data[..100_000], level),
        ];
        assert_eq!(sha256_direct_hex(both.concat()), hash, "zstd {level}");
    }
    for (level, hash) in [
        (
            9,
            "f29ecfbdddeb695f2da8bf8188ab153d988eddb45f83863cb0ab8ca13c6049ec",
        ),
        (
            10,
            "6d81edb84be8186c7cf4957edbe9fd6b175f6265e8e6b98c422169981639efe6",
        ),
    ] {
        assert_eq!(
            sha256_direct_hex(blob(c, &data[..100_000], level)),
            hash,
            "zstd {level}"
        );
    }
    // The others are like the nearest one, and there is one for much data.
    for (level, other, size) in [
        (0, 3, 100_000),
        (1, 3, 100_000),
        (2, 3, 100_000),
        (11, 10, 100_000),
        (22, 10, 100_000),
        (9, 8, 10_000),
        (22, 8, 10_000),
        (9, 3, data.len()),
    ] {
        assert_eq!(
            blob(c, &data[..size], level),
            blob(c, &data[..size], other),
            "zstd {level}"
        );
    }
    assert_ne!(blob(c, &data[..100_000], 4), blob(c, &data[..100_000], 3));

    let c = Compression::Lz4;
    for (level, hash) in [
        (
            3,
            "376908a06da0129ad4d873af0f908b704de8f52145c6f081c10fa4de0dde26d6",
        ),
        (
            4,
            "f3b3e5573864ab629f76c3cd9a1d452991b4413884c23e7b1cae6fa778c04d68",
        ),
        (
            5,
            "4b1751b0d7a16b85c575cb0360982dc70e56ff581ca6f96ff606d3331405a5ee",
        ),
        (
            6,
            "60481435f3335034f82dbb2e406eb39267a0adc75a805a5d18c07adf53517181",
        ),
        (
            7,
            "77e458206640a05cea6ea3c6d23cc4b69e586e53cdbe5de00daa15658b76c2e0",
        ),
        (
            8,
            "3c7399785029d7832989c8e1046a89da8c25e1380260a64663faf4c2b5b7bf31",
        ),
    ] {
        let both = [blob(c, &data[..10_000], level), blob(c, &data, level)];
        assert_eq!(sha256_direct_hex(both.concat()), hash, "lz4 {level}");
    }
    for (level, other) in [(1, 3), (2, 3), (9, 8), (12, 8), (100, 8)] {
        assert_eq!(blob(c, &data, level), blob(c, &data, other), "lz4 {level}");
    }

    // The ends are the difficult part.
    for size in 9..300 {
        let repeated = vec![b'x'; size];
        for level in 1..=12 {
            for data in [&data[..size], &repeated] {
                blob(Compression::Zstd, data, level);
                blob(Compression::Lz4, data, level);
            }
        }
    }
}

/// What a corrupted input gives does not matter, as long as it is an answer.
#[test]
fn corrupted_input() {
    let text = lines(400);
    let mut seed = 1u64;
    let mut random = |n: usize| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as usize % n
    };
    for c in compressions() {
        for original in [
            compress_blob(c, &text, text.len(), -1).unwrap(),
            compress_push(c, &text),
        ] {
            for _ in 0..400 {
                let mut v = original.clone();
                for _ in 0..=random(3) {
                    // The beginning has the interesting parts.
                    let at = random(v.len()).min(random(v.len()));
                    v[at] ^= 1 << random(8);
                }
                if random(4) == 0 {
                    v.truncate(random(v.len()) + 1);
                }
                let limit = 1 << 20;
                let _ = decompress_blob(c, &v, limit);
                let _ = decompress_startswith(c, &v, &text[..200], text[200]);
                let mut total = 0;
                let mut d = Decompressor::new(c);
                for piece in v.chunks(1000).chain([&b""[..]]) {
                    let r = d.push(piece, &mut |data| {
                        total += data.len();
                        if total > limit {
                            Err(Errno::EFBIG)
                        } else {
                            Ok(())
                        }
                    });
                    if r.is_err() {
                        break;
                    }
                }
            }
        }
    }
}
