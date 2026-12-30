//! Whether both ways do the same, with random input and with the vectors of others: docs/TESTING.md, "With other things".

use std::fmt::Debug;

use sd_basic::Result;
use sd_basic::log::LOG_DEBUG;

use super::{library, rust};

mod certificates;
mod ciphers;
mod evp;
mod hashes;
mod keys;
mod signatures;
mod wycheproof;

const NO_LIBRARY: &str = "libcrypto.so.4 or .3 has to be in $LD_LIBRARY_PATH";

fn need_library() {
    library::dlopen_libcrypto(LOG_DEBUG).expect(NO_LIBRARY);
}

/// xorshift64*, from `$SEED`
struct Random(u64);

impl Random {
    fn new() -> Self {
        let seed = std::env::var("SEED").map_or(1, |s| s.parse().unwrap());
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }

    fn up_to(&mut self, n: usize) -> Vec<u8> {
        let n = self.below(n + 1);
        self.bytes(n)
    }

    /// As many as one of these says
    fn any_of(&mut self, sizes: &[usize]) -> Vec<u8> {
        let n = self.pick(sizes);
        self.bytes(n)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }

    /// Damages it in one place.
    fn damage(&mut self, data: &[u8]) -> Vec<u8> {
        if data.is_empty() {
            return vec![0];
        }
        loop {
            let mut damaged = data.to_vec();
            let i = self.below(damaged.len());
            match self.below(6) {
                0 => damaged.truncate(i),
                1 => drop(damaged.remove(i)),
                2 => damaged.insert(i, self.next() as u8),
                3 => damaged[i] = self.pick(&[0, 1, 0x7f, 0x80, 0xff]),
                _ => damaged[i] ^= 1 << self.below(8),
            }
            if damaged != data {
                return damaged;
            }
        }
    }
}

/// Where the damage is, with what is around it: "at 12 of 300: 30 0d [06 -> 07] 09"
fn difference(whole: &[u8], damaged: &[u8]) -> String {
    let at = whole
        .iter()
        .zip(damaged)
        .take_while(|(a, b)| a == b)
        .count();
    let around = |d: &[u8]| {
        sd_basic::hexdecoct::hexmem(&d[at.saturating_sub(8).min(d.len())..(at + 6).min(d.len())])
    };
    format!(
        "at {at} of {}, now {}: {} -> {}",
        whole.len(),
        damaged.len(),
        around(whole),
        around(damaged)
    )
}

/// As many rounds as `$N` says.
fn rounds(default: usize) -> usize {
    std::env::var("N").map_or(default, |n| n.parse().unwrap())
}

/// All files below the directories in `$CERTIFICATES`, separated by colons.
fn corpus() -> Vec<(String, Vec<u8>)> {
    fn walk(path: &std::path::Path, files: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
            let (path, kind) = (e.path(), e.file_type().unwrap());
            if kind.is_dir() {
                walk(&path, files);
            } else if kind.is_file() && e.metadata().is_ok_and(|m| m.len() < 1 << 20) {
                files.push((path.display().to_string(), std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut files = Vec::new();
    let directories = std::env::var("CERTIFICATES").expect("$CERTIFICATES is not set");
    for d in directories.split(':') {
        walk(d.as_ref(), &mut files);
    }
    files.sort();
    files
}

/// The blocks in PEM format with a label that ends like this, whole and in DER.
fn pem_blocks(files: &[(String, Vec<u8>)], label: &str) -> Vec<(String, Vec<u8>, Vec<u8>)> {
    let mut found = Vec::new();
    for (path, text) in files {
        for block in sd_crypto::pem::blocks(text).filter(|b| b.label.ends_with(label) && !b.headers)
        {
            if let Some(data) = &block.data {
                found.push((
                    path.clone(),
                    sd_crypto::pem::encode(block.label, data).to_vec(),
                    data.to_vec(),
                ));
            }
        }
    }
    found.sort_by(|a, b| a.2.cmp(&b.2));
    found.dedup_by(|a, b| a.2 == b.2);
    found
}

/// How many cases there were, how many of them succeeded in both, and which errors were not the same. Two that both
/// refuse agree, but if hardly anything succeeds the cases are wrong.
#[derive(Default)]
struct Count {
    cases: usize,
    succeeded: usize,
    other_errno: std::collections::BTreeMap<String, usize>,
}

impl Count {
    #[track_caller]
    fn same<T: PartialEq + Debug>(
        &mut self,
        library: &Result<T>,
        rust: &Result<T>,
        what: impl Debug,
    ) {
        self.cases += 1;
        match (library, rust) {
            (Ok(l), Ok(r)) => {
                assert_eq!(l, r, "{what:?}");
                self.succeeded += 1;
            }
            (Err(l), Err(r)) => {
                if l != r {
                    *self
                        .other_errno
                        .entry(format!("{l:?} / {r:?}"))
                        .or_default() += 1;
                }
            }
            _ => panic!("library: {library:?}, rust: {rust:?}: {what:?}"),
        }
    }

    fn print(&self, what: &str) {
        let (cases, succeeded) = (self.cases, self.succeeded);
        println!(
            "{what}: {cases} cases, {succeeded} of them succeed in both, other errno: {:?}",
            self.other_errno
        );
        assert!(succeeded * 4 > cases, "too few succeed");
    }
}
