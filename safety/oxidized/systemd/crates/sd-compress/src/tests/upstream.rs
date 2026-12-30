//! The files that the libraries are tested with, read by ours and by the library, which always comes first. `$COMPRESSION_TESTS` is a
//! directory with the sources of bzip2, lz4, xz, zlib and zstd, by these names.

use std::path::{Path, PathBuf};

use super::*;

/// The files of a directory of the sources, in order. An error if there are none.
fn files(dir: &str) -> Vec<PathBuf> {
    let root = std::env::var("COMPRESSION_TESTS").expect("COMPRESSION_TESTS is not set");
    let dir = Path::new(&root).join(dir);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

fn name(path: &Path) -> &str {
    path.file_name().unwrap().to_str().unwrap()
}

/// What both make of it, in pieces of several sizes. `None` if it is refused.
fn read_by_both(c: Compression, path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::read(path).unwrap();
    let mut result = None;
    for size in [file.len(), 1, 7] {
        let pieces: Vec<&[u8]> = file.chunks(size).collect();
        let (theirs, r_theirs) = decompress_theirs(c, &pieces, usize::MAX);
        let (ours, r_ours) = decompress_ours(c, &pieces, usize::MAX);
        let path = path.display();
        assert_eq!(r_ours.is_ok(), r_theirs.is_ok(), "{path}, {size} at once");
        if r_ours.is_ok() {
            assert!(ours == theirs, "{path}, {size} at once");
            result = Some(ours);
        }
    }
    result
}

/// `tests/files`, for `test_files.sh`
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES and $COMPRESSION_TESTS"]
fn files_of_xz() {
    libraries::load();
    let (mut n_xz, mut n_lzma, mut n_others) = (0, 0, 0);
    for path in files("xz/tests/files") {
        let name = name(&path);
        let is_good = name.starts_with("good-");
        if name.ends_with(".xz") {
            n_xz += 1;
            assert_eq!(
                read_by_both(Compression::Xz, &path).is_some(),
                is_good,
                "{name}"
            );
        } else if name.ends_with(".lzma") {
            n_lzma += 1;
            let file = std::fs::read(&path).unwrap();
            let theirs = libraries::decompress_lzma_alone(&file, 1 << 20);
            assert_eq!(theirs.is_ok(), is_good, "{name}");
            assert_eq!(
                decompress_lzma_alone(&file, 1 << 20).ok(),
                theirs.ok(),
                "{name}"
            );
        } else {
            // lzip, and the README
            n_others += 1;
        }
    }
    assert_eq!((n_xz, n_lzma, n_others), (71, 8, 19));
}

/// The three `golden-*` directories without dictionaries
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES and $COMPRESSION_TESTS"]
fn files_of_zstd() {
    libraries::load();
    let c = Compression::Zstd;
    let good = files("zstd/tests/golden-decompression");
    for path in &good {
        assert!(read_by_both(c, path).is_some(), "{}", path.display());
    }
    let bad: Vec<PathBuf> = files("zstd/tests/golden-decompression-errors")
        .into_iter()
        .filter(|path| name(path).ends_with(".zst"))
        .collect();
    for path in &bad {
        assert_eq!(read_by_both(c, path), None, "{}", path.display());
    }
    let data = files("zstd/tests/golden-compression");
    for path in &data {
        let data = std::fs::read(path).unwrap();
        let compressed = compress_ours(c, &[&data]);
        assert!(compressed == compress_theirs(c, &[&data]));
        for decompress in [decompress_ours, decompress_theirs] {
            assert!(decompress(c, &[&compressed], usize::MAX) == (data.clone(), Ok(())));
        }
        for level in [-1, 3, 5, 9, 19] {
            let blob = compress_blob(c, &data, usize::MAX, level).unwrap();
            assert!(decompress_blob(c, &blob, 0).unwrap() == data);
        }
    }
    assert_eq!((good.len(), bad.len(), data.len()), (4, 3, 4));
}

/// `test-lz4-skippable.sh`
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES and $COMPRESSION_TESTS"]
fn files_of_lz4() {
    libraries::load();
    let all = files("lz4/tests/goldenSamples");
    assert_eq!(all.len(), 1);
    let skip = std::fs::read(&all[0]).unwrap();
    assert_eq!(
        read_by_both(Compression::Lz4, &all[0]).as_deref(),
        Some(&b""[..])
    );
    // Before, between and after others
    let frame = compress_theirs(Compression::Lz4, &[b"some data"]);
    let file = [&skip[..], &frame, &skip, &frame, &skip].concat();
    for decompress in [decompress_ours, decompress_theirs] {
        assert_eq!(
            decompress(Compression::Lz4, &[&file], usize::MAX),
            (b"some datasome data".to_vec(), Ok(()))
        );
    }
}

/// `make test`
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES and $COMPRESSION_TESTS"]
fn files_of_bzip2() {
    libraries::load();
    let c = Compression::Bzip2;
    let samples: Vec<PathBuf> = files("bzip2")
        .into_iter()
        .filter(|path| name(path).starts_with("sample") && name(path).ends_with(".bz2"))
        .collect();
    assert_eq!(samples.len(), 3);
    for (level, path) in (1..).zip(samples) {
        let data = std::fs::read(path.with_extension("ref")).unwrap();
        assert!(read_by_both(c, &path).unwrap() == data);
        let blob = compress_blob(c, &data, usize::MAX, level).unwrap();
        assert!(blob == std::fs::read(&path).unwrap(), "{}", path.display());
    }
}

/// A call of `inf()` or `try()` in `test/infcover.c`: the data, the window bits, and what is to come out. `None` for what our function
/// does not have.
fn case_of_zlib(call: &str) -> Option<(Vec<u8>, i32, &str)> {
    // The strings, of which some are in parts
    let mut strings = vec![String::new()];
    let mut rest = call;
    while let Some(start) = rest.find('"') {
        let (before, after) = rest.split_at(start);
        if before.contains(',') {
            strings.push(String::new());
        }
        let end = after[1..].find('"').unwrap() + 1;
        strings.last_mut().unwrap().push_str(&after[1..end]);
        rest = &after[end + 1..];
    }
    let data = strings[0]
        .split_whitespace()
        .map(|h| u8::from_str_radix(h, 16).unwrap())
        .collect::<Vec<_>>();
    let is_gzip = data.starts_with(&[0x1f, 0x8b]);
    match rest
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()[..]
    {
        ["1"] => Some((data, -15, "Z_DATA_ERROR")),
        ["0"] => Some((data, -15, "Z_STREAM_END")),
        ["-1"] => Some((data, 31, "Z_DATA_ERROR")),
        [_, window, _, result] => {
            let window = match window.parse().unwrap() {
                // Both kinds of headers
                47 if is_gzip => 31,
                47 => 15,
                n @ (-15..=-8 | 9..=15 | 25..=31) => n,
                _ => return None,
            };
            Some((data, window, result))
        }
        _ => panic!("{call}"),
    }
}

#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES and $COMPRESSION_TESTS"]
fn streams_of_zlib() {
    libraries::load();
    let source = files("zlib/test")
        .into_iter()
        .find(|path| name(path) == "infcover.c")
        .unwrap();
    let source = std::fs::read_to_string(source).unwrap();
    let calls: Vec<&str> = ["    inf(\"", "    try(\""]
        .iter()
        .flat_map(|function| source.split(function).skip(1))
        .map(|rest| {
            let start = rest.as_ptr() as usize - source.as_ptr() as usize - 1;
            &source[start..start + 1 + rest.find(");").unwrap()]
        })
        .collect();
    let mut n = 0;
    for (data, window, result) in calls.iter().filter_map(|call| case_of_zlib(call)) {
        n += 1;
        // Nobody says how much comes out.
        let mut sizes = Vec::new();
        for size in 0..70_000 {
            // Most are short.
            if size >= 1000 && (!sizes.is_empty() || result != "Z_STREAM_END") {
                break;
            }
            let (mut ours, mut theirs) = (vec![0; size], vec![0; size]);
            let r = libraries::decompress_zlib_raw(&data, &mut theirs, window);
            assert_eq!(
                decompress_zlib_raw(&data, &mut ours, window),
                r,
                "{data:x?}"
            );
            if r.is_ok() {
                assert_eq!(ours, theirs, "{data:x?}");
                sizes.push(size);
            }
        }
        match result {
            "Z_STREAM_END" => assert_eq!(sizes.len(), 1, "{data:x?}"),
            "Z_DATA_ERROR" => assert_eq!(sizes.len(), 0, "{data:x?}"),
            // That is about the first piece of the data.
            _ => {}
        }
        if window == 31 {
            let (_, theirs) = decompress_theirs(Compression::Gzip, &[&data], usize::MAX);
            let (_, ours) = decompress_ours(Compression::Gzip, &[&data], usize::MAX);
            assert_eq!(ours, theirs, "{data:x?}");
        }
    }
    assert_eq!((calls.len(), n), (47, 43));
}
