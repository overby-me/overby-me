use super::*;

#[test]
fn urls_are_completed() {
    for (url, expected) in [
        ("localhost", "https://localhost:19532/upload"),
        ("http://localhost", "http://localhost:19532/upload"),
        ("https://localhost//", "https://localhost:19532/upload"),
        ("https://localhost:80", "https://localhost:80/upload"),
        (
            "http://localhost:80/prefix",
            "http://localhost:80/prefix/upload",
        ),
        ("[::1]", "https://[::1]/upload"),
    ] {
        assert_eq!(upload_url(url), expected);
    }
}

#[test]
fn compressed_chunks_are_small() {
    use sd_journal::compress::decompress_blob;

    // The worst case: nothing repeats itself.
    let mut x = 1u64;
    let random: Vec<u8> = std::iter::repeat_with(|| {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (x >> 56) as u8
    })
    .take(65_524)
    .collect();
    for c in [
        Compression::Xz,
        Compression::Lz4,
        Compression::Zstd,
        Compression::Gzip,
        Compression::Bzip2,
    ] {
        let mut chunks = Vec::new();
        compress_chunks(c, -1, &random, &mut chunks).unwrap();
        assert!(chunks.iter().all(|c| c.len() < 16 * 1024 - 8));
        let whole: Vec<u8> = chunks
            .iter()
            .flat_map(|d| decompress_blob(c, d, 0).unwrap())
            .collect();
        assert!(whole == random);

        for data in [&[b'a'; 65_524][..], b"x"] {
            chunks.clear();
            compress_chunks(c, -1, data, &mut chunks).unwrap();
            assert_eq!(chunks.len(), 1);
            assert_eq!(decompress_blob(c, &chunks[0], 0).unwrap(), data);
        }
    }
}
