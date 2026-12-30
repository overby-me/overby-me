//! Upstream's `fuzz-compress.c` and `fuzz-decompress.c`, see `fuzz-harness`.

use fuzz_harness::{MemFile, Target};
use sd_basic::Errno;
use sd_basic::log::fuzz_setup_logging;
use std::fs::File;
use std::os::fd::AsFd;

use crate::*;

fn u32_at(data: &[u8], at: usize) -> usize {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_compress() {
    // The algorithm, a length, one that Rust has no use for, and 12 bytes for later.
    const HEADER: usize = 24;
    fuzz_setup_logging();
    Target::new("fuzz-compress").run(|data| {
        let Some((header, data)) = data.split_at_checked(HEADER).filter(|(_, d)| !d.is_empty())
        else {
            return;
        };
        let algorithm = Compression::ALL[header[0] as usize % Compression::ALL.len()];
        let Ok(compressed) = compress_blob(algorithm, data, HEADER + data.len(), -1) else {
            return;
        };
        let n = (data.len() - 1).min(u32_at(header, 4));
        assert_eq!(
            decompress_startswith(algorithm, &compressed, &data[..n], data[n]),
            Ok(true)
        );
        assert_eq!(
            decompress_blob(algorithm, &compressed, 0).as_deref(),
            Ok(data)
        );
    });
}

fn decompress(entrypoint: u8, header: &[u8], blob: &[u8]) {
    let magic: [u8; COMPRESSION_MAGIC_BYTES_MAX] =
        std::array::from_fn(|i| blob.get(i).copied().unwrap_or(0));
    let Some(algorithm) = compression_detect_from_magic(&magic) else {
        return;
    };
    let extra = header[1];
    let prefix = usize::from(u16::from_le_bytes([header[2], header[3]]));
    let dst_max = u32_at(header, 12) % (2 << 20) + 1;
    match entrypoint {
        0 => {
            if let Ok(data) = decompress_blob(algorithm, blob, dst_max) {
                assert!(data.len() <= dst_max);
            }
        }
        1 => {
            let _ = decompress_startswith(algorithm, blob, &blob[..prefix.min(blob.len())], extra);
        }
        2 => {
            let null = File::options().write(true).open("/dev/null").unwrap();
            let _ = decompress_stream(
                algorithm,
                MemFile::new(blob).as_fd(),
                null.as_fd(),
                dst_max as u64,
            );
        }
        _ => {
            let Some(mut d) = Decompressor::detect(blob) else {
                return;
            };
            let mut written = 0;
            let mut callback = |data: &[u8]| {
                written += data.len();
                if written > dst_max {
                    Err(Errno::EFBIG)
                } else {
                    Ok(())
                }
            };
            if blob
                .chunks(prefix % 4096 + 1)
                .try_for_each(|chunk| d.push(chunk, &mut callback))
                .is_ok()
            {
                let _ = d.push(&[], &mut callback);
            }
        }
    }
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_decompress() {
    // The function, `extra`, the length of the prefix as 16 bit, 8 bytes for later, and the limit.
    const HEADER: usize = 16;
    fuzz_setup_logging();
    Target::new("fuzz-decompress").run(|data| {
        if let Some((header, blob)) = data.split_at_checked(HEADER).filter(|(_, d)| !d.is_empty()) {
            decompress(header[0], header, blob);
        }
    });
}

/// What the compressor of streams gets in pieces, or all at once with a level, comes back as it was.
#[test]
#[ignore = "takes long"]
fn fuzz_compressor() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-compressor")
        .seeds([b"\x01\x00\x10some text, some text, some text".to_vec()])
        .run(|data| {
            let Some((header, data)) = data.split_at_checked(3) else {
                return;
            };
            let algorithm = Compression::ALL[header[0] as usize % Compression::ALL.len()];
            let size = usize::from(u16::from_le_bytes([header[1], header[2]])) + 1;
            if matches!(algorithm, Compression::Zstd | Compression::Lz4) && !data.is_empty() {
                let level = i32::from(header[1] % 13);
                if let Ok(blob) = compress_blob(algorithm, data, usize::MAX, level) {
                    let result = decompress_blob(algorithm, &blob, 0).unwrap();
                    assert!(result == data, "{algorithm:?} with level {level}");
                }
            }
            let mut c = Compressor::new(algorithm).unwrap();
            let mut compressed = Vec::new();
            for chunk in data.chunks(size) {
                c.write(chunk, &mut compressed).unwrap();
            }
            c.finish(&mut compressed).unwrap();

            let mut d = Decompressor::new(algorithm);
            let mut result = Vec::new();
            let mut callback = |piece: &[u8]| {
                result.extend_from_slice(piece);
                Ok(())
            };
            for chunk in compressed.chunks(size) {
                d.push(chunk, &mut callback).unwrap();
            }
            d.push(&[], &mut callback).unwrap();
            assert!(result == data, "{algorithm:?} in pieces of {size}");
        });
}
