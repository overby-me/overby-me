//! Our compression and that of the C libraries, on the same data.

use std::fmt::Write;

use super::*;
use crate::tests::lines;

#[path = "libraries.rs"]
mod libraries;
#[path = "upstream.rs"]
mod upstream;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 11
    }

    fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    /// Of all kinds one after the other: random bytes, text, numbers of a few bits, repetitions of what was there, and zeros.
    fn data(&mut self, max: usize) -> Vec<u8> {
        let text = lines(3000);
        let mut data = Vec::new();
        let n = self.below(max);
        while data.len() < n {
            let magnitude = self.below(17);
            let k = 1 + self.below(1 << magnitude);
            match self.below(6) {
                0 => data.extend(self.bytes(k)),
                1 => {
                    let start = self.below(text.len());
                    data.extend(text[start..].iter().take(k));
                }
                2 => {
                    let mask = 1u8 << self.below(5);
                    data.extend(self.bytes(k).iter().map(|b| b & mask.wrapping_sub(1)));
                }
                3 if !data.is_empty() => {
                    let distance = 1 + self.below(data.len()).min(self.below(1 << 21));
                    for _ in 0..k {
                        data.push(data[data.len() - distance]);
                    }
                }
                4 => data.extend(vec![self.next() as u8; k]),
                _ => {
                    // As in programs and tables
                    let mut base = self.next() as u32;
                    for _ in 0..k / 4 {
                        base = base.wrapping_add(self.below(300) as u32);
                        data.extend(base.to_le_bytes());
                    }
                }
            }
        }
        data.truncate(n);
        data
    }

    fn pieces<'a>(&mut self, mut data: &'a [u8]) -> Vec<&'a [u8]> {
        let mut pieces = Vec::new();
        while !data.is_empty() {
            let (piece, rest) = data.split_at((1 + self.below(200_000)).min(data.len()));
            pieces.push(piece);
            data = rest;
        }
        pieces
    }
}

fn compressions() -> impl Iterator<Item = Compression> {
    Compression::ALL
        .iter()
        .copied()
        .filter(|c| *c != Compression::None)
}

fn compress_ours(c: Compression, pieces: &[&[u8]]) -> Vec<u8> {
    let mut compressor = Compressor::new(c).unwrap();
    let mut out = Vec::new();
    for piece in pieces {
        compressor.write(piece, &mut out).unwrap();
    }
    compressor.finish(&mut out).unwrap();
    out
}

fn compress_theirs(c: Compression, pieces: &[&[u8]]) -> Vec<u8> {
    push_theirs(libraries::compressor_new(c).unwrap(), pieces)
}

fn push_theirs(mut compressor: libraries::Compressor, pieces: &[&[u8]]) -> Vec<u8> {
    let (mut out, mut buffer) = (Vec::new(), Vec::new());
    for piece in pieces {
        compressor.start(piece, &mut buffer).unwrap();
        out.append(&mut buffer);
    }
    compressor.finish(&mut buffer).unwrap();
    out.append(&mut buffer);
    out
}

/// Also returns what came before an error.
fn decompress(
    mut push: impl FnMut(&[u8], &mut dyn FnMut(&[u8]) -> Result) -> Result,
    pieces: &[&[u8]],
    max: usize,
) -> (Vec<u8>, Result) {
    let mut out = Vec::new();
    for piece in pieces.iter().copied().chain([&b""[..]]) {
        let r = push(piece, &mut |data| {
            out.extend_from_slice(data);
            if out.len() > max {
                Err(Errno::EFBIG)
            } else {
                Ok(())
            }
        });
        if r.is_err() {
            return (out, r);
        }
    }
    (out, Ok(()))
}

fn decompress_ours(c: Compression, pieces: &[&[u8]], max: usize) -> (Vec<u8>, Result) {
    let mut d = Decompressor::new(c);
    decompress(|data, callback| d.push(data, callback), pieces, max)
}

fn decompress_theirs(c: Compression, pieces: &[&[u8]], max: usize) -> (Vec<u8>, Result) {
    let mut d = libraries::decompressor_new(c).unwrap();
    decompress(|data, callback| d.push(data, callback), pieces, max)
}

/// Each understands what the other one wrote, and ours is not much longer. `$COMPRESSION_CORPUS` can name more files, with colons in
/// between.
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES"]
fn streams_like_those_of_the_libraries() {
    libraries::load();
    let n: usize = std::env::var("N").map_or(if cfg!(debug_assertions) { 5 } else { 60 }, |n| {
        n.parse().unwrap()
    });
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut all = vec![
        Vec::new(),
        b"a".to_vec(),
        vec![0; 5_000_000],
        lines(100_000),
    ];
    all.push(random.bytes(1_000_000));
    // More than twice the window of any of them.
    all.push(
        [random.bytes(300_000), random.data(9_000_000)]
            .concat()
            .repeat(3),
    );
    all.extend((0..n).map(|_| random.data(3_000_000)));
    let corpus = std::env::var("COMPRESSION_CORPUS").unwrap_or_default();
    let corpus = corpus.split(':').filter(|f| !f.is_empty());
    all.extend(corpus.map(|f| std::fs::read(f).unwrap()));

    let mut report = String::new();
    for c in compressions() {
        let (mut size, mut size_theirs, mut n_same) = (0, 0, 0);
        let mut worst = 0f64;
        for data in &all {
            let pieces = random.pieces(data);
            let ours = compress_ours(c, &pieces);
            let theirs = compress_theirs(c, &pieces);
            size += ours.len();
            size_theirs += theirs.len();
            n_same += usize::from(ours == theirs);
            if data.len() > 100_000 {
                worst = worst.max(ours.len() as f64 / theirs.len() as f64);
            }
            for (from, compressed) in [("ours", &ours), ("theirs", &theirs)] {
                // Upstream forgets the header if there is no data.
                if c == Compression::Lz4 && data.is_empty() && from == "theirs" {
                    continue;
                }
                let pieces = random.pieces(compressed);
                for (by, (out, r)) in [
                    ("us", decompress_ours(c, &pieces, usize::MAX)),
                    ("them", decompress_theirs(c, &pieces, usize::MAX)),
                ] {
                    let same = out.iter().zip(data).take_while(|(a, b)| a == b).count();
                    assert!(
                        r == Ok(()) && out == *data,
                        "{c}, {} bytes, {from} read by {by}: {r:?} after {}, {same} the same",
                        data.len(),
                        out.len()
                    );
                }
            }
        }
        writeln!(
            report,
            "{c}: {} streams, {n_same} the same, {size} bytes, theirs {size_theirs}, {:+.2}%, at worst {:+.2}%",
            all.len(),
            100.0 * (size as f64 / size_theirs as f64 - 1.0),
            100.0 * (worst - 1.0)
        )
        .unwrap();
        // Ours does not look for matches of three bytes, which some kinds of numbers are full of, and takes half the time.
        let (all_max, worst_max) = if c == Compression::Gzip {
            (1.1, 1.4)
        } else {
            (1.01, 1.05)
        };
        assert!(size as f64 <= all_max * size_theirs as f64, "{report}");
        assert!(worst <= worst_max, "{report}");
        let is_translation = matches!(c, Compression::Xz | Compression::Bzip2);
        assert!(!is_translation || n_same == all.len(), "{report}");
    }
    println!("{report}");
}

/// What is wrong with damaged data is found by both.
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES"]
fn damaged_streams() {
    const MAX: usize = 4_000_000;
    libraries::load();
    let n: usize = std::env::var("N")
        .map_or(if cfg!(debug_assertions) { 500 } else { 3000 }, |n| {
            n.parse().unwrap()
        });
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut report = String::new();
    for c in compressions() {
        // Refused by both, by one of them, accepted by both
        let mut count = [[0; 2]; 2];
        let mut n_other = 0;
        for i in 0..n {
            let data = random.data(if i % 10 == 0 { 400_000 } else { 5000 });
            let mut v = if random.below(2) == 0 {
                compress_theirs(c, &[&data])
            } else {
                compress_ours(c, &[&data])
            };
            if c == Compression::Zstd && random.below(4) > 0 {
                // Without the checksum, which would find everything.
                v[4] &= !4;
                v.truncate(v.len() - 4);
            }
            for _ in 0..=random.below(3) {
                // The beginning has the interesting parts.
                let at = random.below(v.len()).min(random.below(v.len()));
                match random.below(4) {
                    0 => v[at] = random.next() as u8,
                    1 => drop(v.remove(at)),
                    2 => v.insert(at, random.next() as u8),
                    _ => v[at] ^= 1 << random.below(8),
                }
                if v.is_empty() {
                    v.push(0);
                }
            }
            if random.below(8) == 0 {
                v.truncate(1 + random.below(v.len()));
            }
            let pieces = random.pieces(&v);
            let (ours, r) = decompress_ours(c, &pieces, MAX);
            let (theirs, r_theirs) = decompress_theirs(c, &pieces, MAX);
            count[usize::from(r.is_ok())][usize::from(r_theirs.is_ok())] += 1;
            if r.is_ok() && r_theirs.is_ok() {
                n_other += usize::from(ours != theirs);
            }
        }
        writeln!(
            report,
            "{c}: {n} damaged streams, refused by both {}, only by us {}, only by them {}, accepted {}, {n_other} differ",
            count[0][0], count[0][1], count[1][0], count[1][1]
        )
        .unwrap();
        assert_eq!(n_other, 0, "{report}");
        assert_eq!(count[1][0], 0, "{report}");
        // liblz4 takes the distance 0, which the format does not allow, for that many zeros. libzstd does not look whether the
        // literals end where their streams do.
        let is_lax = matches!(c, Compression::Lz4 | Compression::Zstd);
        assert!(count[0][1] == 0 || is_lax, "{report}");
    }
    println!("{report}");
}

#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES"]
fn raw_deflate() {
    libraries::load();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut n_accepted = 0;
    for _ in 0..1000 {
        let data = random.data(65536);
        // Header and end of gzip
        let gzip = compress_theirs(Compression::Gzip, &[&data]);
        let mut raw = gzip[10..gzip.len() - 8].to_vec();
        if random.below(3) == 0 {
            let at = random.below(raw.len());
            raw[at] ^= 1 << random.below(8);
        }
        for size in [data.len(), data.len() + 1, data.len().saturating_sub(1)] {
            for wbits in [-15, -12, -8, 15, 31, -16] {
                let (mut ours, mut theirs) = (vec![0; size], vec![0; size]);
                let r = decompress_zlib_raw(&raw, &mut ours, wbits);
                assert_eq!(
                    r,
                    libraries::decompress_zlib_raw(&raw, &mut theirs, wbits),
                    "{wbits}"
                );
                if r.is_ok() {
                    n_accepted += 1;
                    assert!(ours == theirs);
                }
            }
        }
    }
    println!("18000 calls, {n_accepted} accepted");
}

/// What the header and the contents of a 7-Zip archive are
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES"]
fn lzma1() {
    libraries::load();
    let mut random = Random(0x1234_5678_9abc_def1);
    let mut size = 0;
    // The last ones are larger than the window.
    let (n_small, n_large) = if cfg!(debug_assertions) {
        (5, 1)
    } else {
        (50, 4)
    };
    let sizes = [100, 5000, 200_000, 1 << 20].map(|size| vec![size; n_small]);
    let sizes = sizes.concat().into_iter().chain(vec![1 << 25; n_large]);
    for max in sizes {
        let data = random.data(max);
        let pieces = random.pieces(&data);
        let mut encoder = LzmaEncoder::default();
        let mut ours = Vec::new();
        pieces.iter().for_each(|p| encoder.write(p, &mut ours));
        encoder.finish(&mut ours);
        let theirs = push_theirs(libraries::compressor_new_lzma1().unwrap(), &pieces);
        assert!(ours == theirs, "{} bytes, less than {max}", data.len());
        size += data.len();
    }
    println!("{} streams of {size} bytes", 4 * n_small + n_large);
}

/// The levels that journal-upload can have
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES"]
fn levels() {
    libraries::load();
    let mut random = Random(0x0123_4567_89ab_cdef);
    let journal = std::env::var_os("JOURNAL_EXPORT").map(|p| std::fs::read(p).unwrap());
    let mut n = 0;
    for round in 0..if cfg!(debug_assertions) { 1000 } else { 3000 } {
        let max = random.below(5);
        let max = [100, 3000, 16 << 10, 40_000, 128 << 10][max];
        let data = match &journal {
            Some(j) if round % 2 == 0 => {
                let start = random.below(j.len());
                let size = random.below(max + 1);
                j[start..].iter().take(size).copied().collect()
            }
            _ => random.data(max),
        };
        if data.is_empty() {
            continue;
        }
        for level in 3..=10 {
            // For little data libzstd has other ways from 9 on.
            let is_same = level < 9 || data.len() > 16 << 10;
            let ours = compress_blob(Compression::Zstd, &data, usize::MAX, level).unwrap();
            if is_same {
                let theirs = libraries::compress_blob_with_level(Compression::Zstd, &data, level);
                assert!(
                    ours == theirs,
                    "zstd {level}, round {round}, {} bytes",
                    data.len()
                );
            }
            assert!(decompress_blob(Compression::Zstd, &ours, 0).unwrap() == data);
            n += usize::from(is_same);
        }
        if data.len() < 9 {
            continue;
        }
        for level in 3..=8 {
            let ours = compress_blob(Compression::Lz4, &data, usize::MAX, level).unwrap();
            let theirs = libraries::compress_blob_with_level(Compression::Lz4, &data, level);
            assert!(
                ours == theirs,
                "lz4 {level}, round {round}, {} bytes",
                data.len()
            );
            assert!(decompress_blob(Compression::Lz4, &ours, 0).unwrap() == data);
            n += 1;
        }
    }
    println!("{n} blobs");
}

/// What a header may ask for: windows and contents of zstd around libzstd's limit, and all dictionaries of xz, for which upstream sets
/// none. Each stream goes on with a little data, and ends too early.
#[test]
#[ignore = "needs $COMPRESSION_LIBRARIES"]
fn limits_of_memory() {
    const LIMIT: u32 = 1 << 27;
    libraries::load();
    // Refused, and accepted, which is when data came out
    let mut n = [0; 2];
    let mut compare = |c: Compression, stream: &[u8], what: &str| {
        let ours = decompress_ours(c, &[stream], usize::MAX);
        assert_eq!(ours, decompress_theirs(c, &[stream], usize::MAX), "{what}");
        n[usize::from(!ours.0.is_empty())] += 1;
    };

    // A block of one byte that is repeated 1000 times, and not the last one
    let block = [0x42, 0x1f, 0, b'a'];
    let zstd = |header: &[u8]| [&[0x28, 0xb5, 0x2f, 0xfd], header, &block].concat();
    for window in 0..=u8::MAX {
        let what = format!("window {window:#x}");
        compare(Compression::Zstd, &zstd(&[0, window]), &what);
        let size = [&[0x80, window][..], &(LIMIT + 2).to_le_bytes()].concat();
        compare(Compression::Zstd, &zstd(&size), &what);
    }
    for size in [LIMIT - 1, LIMIT, LIMIT + 1, LIMIT + 2, 1 << 31, u32::MAX] {
        let single_segment = [&[0xa0][..], &size.to_le_bytes()].concat();
        compare(
            Compression::Zstd,
            &zstd(&single_segment),
            &format!("{size} bytes"),
        );
    }

    let xz = compress_theirs(Compression::Xz, &[b"a"]);
    for dictionary in 0..=u8::MAX {
        let mut xz = xz[..xz.len() - 12].to_vec();
        // The properties of LZMA2 in the header of the block, which is behind that of the stream
        assert_eq!(xz[12..16], [2, 0, 0x21, 1]);
        xz[16] = dictionary;
        let crc = crate::xz::crc32(0, &xz[12..20]);
        xz[20..24].copy_from_slice(&crc.to_le_bytes());
        compare(Compression::Xz, &xz, &format!("dictionary {dictionary}"));
    }
    // Windows of 1 KiB to 128 MiB twice, three contents, and the dictionaries: 41, or less if there is no memory for more than 768 MiB.
    let without = 2 * 137 + 3;
    assert_eq!(n[0] + n[1], 774);
    assert!((without + 36..=without + 41).contains(&n[1]), "{n:?}");
}
