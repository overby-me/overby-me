//! Upstream's `fuzz-catalog.c`, `fuzz-compress.c` and `fuzz-decompress.c`, see `fuzz-harness`.

use crate::catalog::{Catalog, catalog_import_file};
use crate::compress::*;
use crate::journal_file::*;
use crate::journal_file_util::journal_file_offline_close;
use crate::journal_verify::journal_file_verify;
use crate::logs_show::show_journal;
use crate::mmap_cache::mmap_cache_new;
use crate::sd_journal::*;
use fuzz_harness::{MemFile, Target};
use sd_basic::Errno;
use sd_basic::id128::Id128;
use sd_basic::log::fuzz_setup_logging;
use sd_basic::time::DualTimestamp;
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_shared::output_mode::{OutputFlags, OutputMode};
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_catalog() {
    fuzz_setup_logging();
    Target::new("fuzz-catalog").run(|data| {
        let mut h = Catalog::new();
        let _ = catalog_import_file(&mut h, MemFile::new(data).as_fd(), "fuzz.de.catalog");
    });
}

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
    let magic = std::array::from_fn(|i| blob.get(i).copied().unwrap_or(0));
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
            let mut d = None;
            if !decompressor_detect(&mut d, blob) {
                return;
            }
            let mut d = d.unwrap();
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
                .try_for_each(|chunk| decompressor_push(&mut d, chunk, &mut callback))
                .is_ok()
            {
                let _ = decompressor_push(&mut d, &[], &mut callback);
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

/// How large a new file is. The header says it, and a smaller one is not read.
const FILE_SIZE: u64 = 8 << 20;

/// A journal with compressed fields, chains of entry arrays and more than one boot, without the zeroes at its end.
fn journal(flags: JournalFileFlags) -> Vec<u8> {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/test.journal");
    let create = libc::O_RDWR | libc::O_CREAT;
    let mut f = journal_file_open(
        None,
        Some(&path),
        create,
        flags,
        0o600,
        512,
        None,
        &mmap_cache_new(),
        None,
    )
    .unwrap();
    let long = format!("COREDUMP={}", "abcdefgh".repeat(200));
    for n in 0..20u64 {
        let ts = DualTimestamp {
            realtime: 1_700_000_000_000_000 + n * 1_000_000,
            monotonic: 1 + n % 10,
        };
        let boot_id = format!("_BOOT_ID=1531fd22ec84429e85ae888b12fadb9{}", n / 10);
        let id = Id128::make(boot_id.split_at(9).1);
        let message = format!("MESSAGE=entry {n}");
        let mut fields = vec![
            message.as_bytes(),
            boot_id.as_bytes(),
            b"PRIORITY=6",
            b"SYSLOG_IDENTIFIER=fuzz",
        ];
        if n % 5 == 0 {
            fields.push(long.as_bytes());
        }
        journal_file_append_entry(&mut f, Some(&ts), Some(id), &fields, None, None).unwrap();
    }
    journal_file_offline_close(f);
    let mut data = std::fs::read(&path).unwrap();
    assert_eq!(data.len() as u64, FILE_SIZE);
    std::fs::remove_dir_all(dir).unwrap();
    data.truncate(data.iter().rposition(|b| *b != 0).unwrap() + 1);
    data
}

/// Upstream has no target for this, though `journalctl --file=` gets such files from others.
#[test]
#[ignore = "takes long"]
fn fuzz_journal_file() {
    fuzz_setup_logging();
    let none = JournalFileFlags::empty();
    let mut seeds = vec![journal(none), journal(JournalFileFlags::COMPRESS)];
    // Each thread looks once whether to write the format of large files.
    // SAFETY: no other thread reads the environment meanwhile.
    unsafe { std::env::set_var("SYSTEMD_JOURNAL_COMPACT", "0") };
    seeds.push(std::thread::spawn(move || journal(none)).join().unwrap());
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/fuzz.journal");
    Target::without_corpus("fuzz-journal-file")
        .seeds(seeds)
        .max_len(1 << 20)
        .run(|data| {
            // Files that have no name any more are not read.
            let file = File::create_new(&path).unwrap();
            file.write_all_at(data, 0).unwrap();
            file.set_len(FILE_SIZE).unwrap();
            if let Ok(mut f) = journal_file_open(
                None,
                Some(&path),
                libc::O_RDONLY,
                none,
                0,
                u64::MAX,
                None,
                &mmap_cache_new(),
                None,
            ) {
                let _ = journal_file_verify(&mut f, None, false);
            }

            let j = sd_journal_open_files(&[&path], JournalFlags::ASSUME_IMMUTABLE);
            std::fs::remove_file(&path).unwrap();
            let Ok(mut j) = j else {
                return;
            };
            for mode in [
                OutputMode::Short,
                OutputMode::Export,
                OutputMode::JsonPretty,
            ] {
                let mut out = std::io::sink();
                let _ = show_journal(
                    &mut out,
                    &mut j,
                    mode,
                    0,
                    0,
                    u32::MAX,
                    OutputFlags::empty(),
                    &mut false,
                );
                let _ = sd_journal_seek_head(&mut j);
            }
            let _ = sd_journal_seek_tail(&mut j);
            for _ in 0..100 {
                if sd_journal_previous(&mut j) != Ok(true) {
                    break;
                }
                let _ = sd_journal_get_cursor(&mut j);
            }
            while let Ok(Some(_)) = sd_journal_enumerate_fields(&mut j) {}
            if sd_journal_query_unique(&mut j, "PRIORITY").is_ok() {
                while let Ok(Some(_)) = sd_journal_enumerate_unique(&mut j) {}
            }
            let _ = sd_journal_add_match(&mut j, b"PRIORITY=6");
            let _ = sd_journal_seek_realtime_usec(&mut j, 1_700_000_010_000_000);
            while sd_journal_next(&mut j) == Ok(true) {}
            let _ = sd_journal_get_cutoff_realtime_usec(&mut j);
            let _ = sd_journal_get_usage(&mut j);
        });
    std::fs::remove_dir_all(dir).unwrap();
}
