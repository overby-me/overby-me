//! What libFuzzer is for upstream's `fuzz-*.c`: gives a function the files of upstream's corpus, and then damaged and random input made
//! from them. A unit test that uses it is a target, and `#[ignore]`d since it needs the corpora.
//!
//! | Variable | |
//! |-|-|
//! | `FUZZ_CORPUS` | upstream's `test/fuzz`. Has to be set |
//! | `FUZZ_ROUNDS` | how much input is made, 1000 by default. 0: only the files |
//! | `FUZZ_SECONDS` | stop after that time even if there are rounds left |
//! | `FUZZ_SEED` | which input is made, 1 by default |
//! | `FUZZ_OUTPUT` | the directory that input is written to which makes something fail, the one for temporary files by default |
//! | `FUZZ_INPUT` | a file, to try only this |
//! | `FUZZ_QUEUE` | a directory with one for each target, for input that has reached something new, to begin with it the next time |
//!
//! A failure is a panic, an abort, a signal, an exit, a round of more than `Target::seconds()`, and more memory than `Target::memory()`.
//! After a panic the run goes on, and names each place where one happened once.
//!
//! With the compiler flags of `just fuzz` the run remembers input that reaches new code and makes more from it.
//!
//! Because it has the allocator [`leaks`] is here, too: it finds secrets that were not erased.

mod coverage;
mod mutate;
mod report;
mod secrets;

pub use secrets::leaks;

use coverage::Coverage;
use mutate::{Mutator, Random};
use std::fmt::Display;
use std::fs::{self, File};
use std::io::{Seek, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// One target after the other: what is reported belongs to one input.
static RUNNING: Mutex<()> = Mutex::new(());

/// After so many different failures the rest is noise.
const FAILURES_MAX: usize = 20;

pub struct Target {
    name: &'static str,
    corpus: bool,
    seeds: Vec<Vec<u8>>,
    words: Vec<Vec<u8>>,
    max_len: usize,
    memory: usize,
    seconds: u64,
    quiet: bool,
    leaks: bool,
}

fn variable<T: FromStr<Err: Display>>(name: &str) -> Option<T> {
    let value = std::env::var(name).ok().filter(|v| !v.is_empty())?;
    match value.parse() {
        Ok(v) => Some(v),
        Err(e) => fail(&format!("${name}={value}: {e}")),
    }
}

/// For functions that want a string: up to the first NUL byte, as C sees it.
#[must_use]
pub fn text(data: &[u8]) -> String {
    let end = data.iter().position(|b| *b == 0).unwrap_or(data.len());
    String::from_utf8_lossy(&data[..end]).into_owned()
}

/// Other files of upstream's that make good seeds, with their names: those in `directory`, seen from `$FUZZ_CORPUS`.
///
/// # Panics
/// If `$FUZZ_CORPUS` is not set, or has no such directory.
#[must_use]
pub fn corpus_files(directory: &str) -> Vec<(String, Vec<u8>)> {
    let Some(corpus) = variable::<String>("FUZZ_CORPUS") else {
        fail("$FUZZ_CORPUS is not set");
    };
    files(&Path::new(&corpus).join(directory))
}

/// For functions that want a file.
pub struct MemFile(OwnedFd);

impl MemFile {
    /// # Panics
    /// If the kernel does not want to.
    #[must_use]
    pub fn new(data: &[u8]) -> Self {
        // SAFETY: the name is a string.
        let fd = unsafe { libc::memfd_create(c"fuzz".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(
            fd >= 0,
            "memfd_create(): {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: nobody else has it.
        let mut file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        if let Err(e) = file.write_all(data).and_then(|()| file.rewind()) {
            fail(&format!("memfd: {e}"));
        }
        Self(file.into())
    }

    /// Whoever opens it begins at the start.
    #[must_use]
    pub fn path(&self) -> String {
        format!("/proc/self/fd/{}", self.0.as_raw_fd())
    }

    #[must_use]
    pub fn into_fd(self) -> OwnedFd {
        self.0
    }
}

impl AsFd for MemFile {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[expect(clippy::panic, reason = "it is how a test fails")]
fn fail(message: &str) -> ! {
    panic!("{message}")
}

fn files(directory: &Path) -> Vec<(String, Vec<u8>)> {
    let mut paths: Vec<_> = match fs::read_dir(directory) {
        Ok(d) => d
            .flatten()
            .map(|entry| entry.path())
            .filter(|p| p.is_file())
            .collect(),
        Err(e) => fail(&format!("{}: {e}", directory.display())),
    };
    paths.sort();
    paths
        .iter()
        .map(|p| match fs::read(p) {
            Ok(data) => (
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                data,
            ),
            Err(e) => fail(&format!("{}: {e}", p.display())),
        })
        .collect()
}

impl Target {
    /// The target of upstream's `NAME.c`, with the files of `$FUZZ_CORPUS/NAME`.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            corpus: true,
            seeds: Vec::new(),
            words: Vec::new(),
            max_len: 65536,
            memory: 256 << 20,
            seconds: 20,
            quiet: false,
            leaks: false,
        }
    }

    /// Upstream has no files for some, and some are ours alone. Without `seeds()` they begin with nothing.
    #[must_use]
    pub const fn without_corpus(name: &'static str) -> Self {
        let mut target = Self::new(name);
        target.corpus = false;
        target
    }

    /// Input that is not in the corpus.
    #[must_use]
    pub fn seeds<T: AsRef<[u8]>>(mut self, seeds: impl IntoIterator<Item = T>) -> Self {
        self.seeds
            .extend(seeds.into_iter().map(|s| s.as_ref().to_vec()));
        self
    }

    /// Words of the format, in addition to those that are found in the seeds.
    #[must_use]
    pub fn words<T: AsRef<[u8]>>(mut self, words: impl IntoIterator<Item = T>) -> Self {
        self.words
            .extend(words.into_iter().map(|s| s.as_ref().to_vec()));
        self
    }

    /// Upstream's `outside_size_range()`.
    #[must_use]
    pub const fn max_len(mut self, max_len: usize) -> Self {
        self.max_len = max_len;
        self
    }

    /// How many bytes a round may allocate.
    #[must_use]
    pub const fn memory(mut self, memory: usize) -> Self {
        self.memory = memory;
        self
    }

    /// How long a round may take.
    #[must_use]
    pub const fn seconds(mut self, seconds: u64) -> Self {
        self.seconds = seconds;
        self
    }

    /// For functions that print: their standard output goes to `/dev/null`, unless there is a `$FUZZ_INPUT`. They have to flush it.
    #[must_use]
    pub const fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    /// For functions that never free what they return. All others may keep a megabyte, for caches, in all rounds together.
    #[must_use]
    pub const fn leaks(mut self) -> Self {
        self.leaks = true;
        self
    }

    /// # Panics
    /// If the function did, or a variable makes no sense.
    pub fn run(mut self, mut function: impl FnMut(&[u8])) {
        let _running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);

        let single = variable::<String>("FUZZ_INPUT");
        let rounds = if single.is_some() {
            0
        } else {
            variable("FUZZ_ROUNDS").unwrap_or(1000)
        };
        let limit = variable("FUZZ_SECONDS").map(Duration::from_secs);
        let seed = variable("FUZZ_SEED").unwrap_or(1);
        let queue = variable::<String>("FUZZ_QUEUE").map(|d| Path::new(&d).join(self.name));

        if let Some(path) = &single {
            self.seeds = match fs::read(path) {
                Ok(data) => vec![data],
                Err(e) => fail(&format!("{path}: {e}")),
            };
        } else {
            if self.corpus {
                let Some(corpus) = variable::<String>("FUZZ_CORPUS") else {
                    fail("$FUZZ_CORPUS is not set");
                };
                let files = files(&Path::new(&corpus).join(self.name));
                assert!(!files.is_empty(), "no corpus for {}", self.name);
                self.seeds.extend(files.into_iter().map(|(_, data)| data));
            }
            if let Some(queue) = &queue {
                fs::create_dir_all(queue)
                    .unwrap_or_else(|e| fail(&format!("{}: {e}", queue.display())));
                let kept = files(queue).into_iter().map(|(_, data)| data);
                // The limit may have been another one when they were written.
                self.seeds
                    .extend(kept.filter(|data| data.len() <= self.max_len));
            }
        }

        let output = (self.quiet && single.is_none()).then(report::Quiet::new);
        let mut coverage = Coverage::new();
        let guard = report::Guard::new(self.name, seed, self.memory, self.seconds);
        let mut inputs = Vec::new();
        for data in std::mem::take(&mut self.seeds) {
            guard.round(0, &data, &mut function);
            coverage.is_new();
            inputs.push(data);
        }
        let n_seeds = inputs.len();

        let mut mutator = Mutator::new(&inputs, self.words, self.max_len);
        let start = Instant::now();
        let mut round = 0;
        while round < rounds
            && limit.is_none_or(|l| start.elapsed() < l)
            && report::failures() < FAILURES_MAX
        {
            round += 1;
            let mut random = Random::new(seed, round);
            let data = mutator.mutate(&inputs, n_seeds, &mut random);
            guard.round(round, &data, &mut function);
            if coverage.is_new() {
                if let Some(queue) = &queue {
                    let file = queue.join(format!("{seed}-{round}"));
                    fs::write(&file, &data)
                        .unwrap_or_else(|e| fail(&format!("{}: {e}", file.display())));
                }
                inputs.push(data);
            }
        }

        drop(output);
        println!(
            "{}: {n_seeds} files, {round} rounds in {:.1} s, seed {seed}, {coverage}, {}",
            self.name,
            start.elapsed().as_secs_f64(),
            guard.finish(),
        );
        if let Some(failures) = report::take_failures() {
            fail(&failures);
        }
        if !self.leaks
            && let Some(leak) = guard.leak()
        {
            fail(&leak);
        }
    }
}
