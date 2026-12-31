use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::cli::{Mode, Options};
use crate::compress::compress_stream;
use crate::decompress::{canonical_decode_error, decompress_stream};
use crate::list::{self, Listed};
use crate::names;
use crate::replacement::Replacement;
use crate::util::{CountingReader, has_suffix, strip_gz_suffix, with_suffix};

pub fn run_stdio(opts: &Options) -> i32 {
    let stdin = io::stdin();
    let stdout = io::stdout();

    match opts.mode {
        Mode::Compress => {
            let reader = stdin.lock();
            let writer = stdout.lock();
            // Stdin has no source mtime to record, so emit 0 regardless
            // of -N/-n. Same for the original filename.
            if let Err(e) = compress_stream(reader, writer, opts.level, None, 0) {
                eprintln!("gzip: {e}");
                return 1;
            }
        }
        Mode::Decompress => {
            let reader = stdin.lock();
            let writer = stdout.lock();
            match decompress_stream(reader, writer, opts.force) {
                Ok(decompressed) if !decompressed.has_garbage => {}
                Ok(_) => {
                    eprintln!("\ngzip: stdin: decompression OK, trailing garbage ignored");
                    return WARNING;
                }
                Err(e) => {
                    eprintln!("\ngzip: stdin: {}", canonical_decode_error(&e));
                    return 1;
                }
            }
        }
        Mode::Test => {
            let reader = stdin.lock();
            if let Err(e) = decompress_stream(reader, io::sink(), false) {
                eprintln!("\ngzip: stdin: {}", canonical_decode_error(&e));
                return 1;
            }
        }
        Mode::List => {
            // Stream stdin through a tee-ing reader so we can count both
            // compressed and uncompressed bytes without buffering either.
            let mut reader = BufReader::with_capacity(1 << 16, stdin.lock());
            let start = reader.fill_buf().map(<[u8]>::to_vec).unwrap_or_default();
            let counted = CountingReader::new(reader);
            let compressed_counter = counted.counter();
            let mut size = Size(0);
            let members = match decompress_stream(counted, &mut size, false) {
                Ok(decompressed) => decompressed.members,
                Err(e) => {
                    eprintln!("gzip: stdin: {}", canonical_decode_error(&e));
                    return 1;
                }
            };
            list::show(
                &Listed {
                    name: "stdout",
                    start: &start,
                    crc: 0,
                    compressed: compressed_counter.get(),
                    uncompressed: size.0,
                    members,
                    modified: 0,
                },
                opts,
            );
        }
    }
    0
}

pub fn run_files(opts: &Options) -> i32 {
    let mut exit_code = 0;
    let bump = worse;

    for path_str in &opts.files {
        if path_str == "-" {
            exit_code = bump(exit_code, run_stdio(opts));
            continue;
        }

        let path = find_original(&names::to_path(path_str), opts);

        if path.is_dir() {
            if opts.recursive {
                exit_code = bump(exit_code, process_dir(&path, opts));
            } else {
                if !opts.quiet {
                    eprintln!("gzip: {path_str} is a directory -- ignored");
                }
                exit_code = bump(exit_code, WARNING);
            }
            continue;
        }

        exit_code = bump(exit_code, process_file(&path, opts));
    }
    if opts.mode == Mode::List {
        list::show_sum(opts);
    }

    exit_code
}

fn process_dir(dir: &Path, opts: &Options) -> i32 {
    let mut exit_code = 0;
    let bump = worse;
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("gzip: {}: {e}", dir.display());
            return 1;
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                eprintln!("gzip: {e}");
                exit_code = bump(exit_code, 1);
                continue;
            }
        };
        let path = entry.path();
        if path.is_dir() {
            exit_code = bump(exit_code, process_dir(&path, opts));
        } else {
            exit_code = bump(exit_code, process_file(&path, opts));
        }
    }

    exit_code
}

fn process_file(path: &Path, opts: &Options) -> i32 {
    match opts.mode {
        Mode::Compress => compress_file(path, opts),
        Mode::Decompress => decompress_file(path, opts),
        Mode::Test => test_file(path, opts),
        Mode::List => list_file(path, opts),
    }
}

/// Counts what is written to it.
struct Size(u64);

impl Write for Size {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The status after a warning.
const WARNING: i32 = 2;

/// Of two states the one that says more: an error, then a warning.
fn worse(one: i32, other: i32) -> i32 {
    if one == 1 || other == 0 { one } else { other }
}

fn fail(path: &Path, problem: impl std::fmt::Display) -> i32 {
    eprintln!("gzip: {}: {problem}", path.display());
    1
}

/// `foo` can stand for `foo.gz` if it is not there itself.
fn find_original(path: &Path, opts: &Options) -> PathBuf {
    if opts.mode == Mode::Compress || path.symlink_metadata().is_ok() {
        return path.to_path_buf();
    }
    [&opts.suffix, ".gz", ".z", "-z", ".Z"]
        .iter()
        .map(|suffix| with_suffix(path, suffix))
        .find(|path| path.is_file())
        .unwrap_or_else(|| path.to_path_buf())
}

/// Opens a file, unless it is to be replaced and that would not be the same to all who use it.
fn open_original(path: &Path, opts: &Options) -> Result<(File, fs::Metadata), i32> {
    let is_replaced = !opts.to_stdout && matches!(opts.mode, Mode::Compress | Mode::Decompress);
    let mut flags = 0;
    if is_replaced {
        // So that a pipe without a writer does not hold us.
        flags |= libc::O_NONBLOCK;
        if !opts.force {
            flags |= libc::O_NOFOLLOW;
        }
    }
    let opened = File::options().read(true).custom_flags(flags).open(path);
    let file = opened.map_err(|e| fail(path, e))?;
    let metadata = file.metadata().map_err(|e| fail(path, e))?;
    let mode = metadata.mode();
    let links = metadata.nlink();
    let reason = match () {
        () if !is_replaced => None,
        () if !metadata.is_file() => Some("is not a directory or a regular file - ignored"),
        () if mode & 0o4000 != 0 => Some("is set-user-ID on execution - ignored"),
        () if mode & 0o2000 != 0 => Some("is set-group-ID on execution - ignored"),
        () if opts.force => None,
        () if mode & 0o1000 != 0 => Some("has the sticky bit set - file ignored"),
        () if links > 1 => Some("has other links -- file ignored"),
        () => None,
    };
    if let Some(reason) = reason {
        if !opts.quiet {
            eprintln!("gzip: {} {reason}", path.display());
        }
        return Err(WARNING);
    }
    Ok((file, metadata))
}

/// Writes what `write` makes of the original into a file at `out_path`, which then replaces it.
fn replace(
    path: &Path,
    original: &fs::Metadata,
    out_path: &Path,
    opts: &Options,
    write: impl FnOnce(&mut BufWriter<&File>) -> io::Result<i32>,
) -> Result<i32, i32> {
    if !opts.force && out_path.symlink_metadata().is_ok() {
        eprintln!(
            "gzip: {} already exists;\tnot overwritten",
            out_path.display()
        );
        return Err(WARNING);
    }
    let created = Replacement::create(out_path, opts.force);
    let replacement = created.map_err(|e| fail(out_path, e))?;
    let mut writer = BufWriter::new(&replacement.file);
    let status = write(&mut writer).map_err(|e| {
        eprintln!("\ngzip: {}: {}", path.display(), canonical_decode_error(&e));
        1
    })?;
    // Before the original is gone it has to be certain that all is written.
    writer.flush().map_err(|e| fail(out_path, e))?;
    drop(writer);
    replacement
        .finish(original)
        .map_err(|e| fail(out_path, e))?;
    if !opts.keep {
        fs::remove_file(path).map_err(|e| fail(path, e))?;
    }
    Ok(status)
}

fn compress_file(path: &Path, opts: &Options) -> i32 {
    let (input, metadata) = match open_original(path, opts) {
        Ok(opened) => opened,
        Err(status) => return status,
    };
    if !opts.to_stdout && has_suffix(path, &opts.suffix) {
        if opts.verbose || (!opts.recursive && !opts.quiet) {
            eprintln!("gzip: {} already has a suffix -- unchanged", path.display());
        }
        return 0;
    }

    let file_name = path.file_name().filter(|_| opts.store_name);
    let file_name = file_name.map(OsStrExt::as_bytes);
    // Seconds since 1970 in 32 bits are all that the format has, and 0 stands for no time.
    let mtime = metadata.modified().ok().filter(|_| opts.store_name);
    let since_1970 = mtime.map(|time| time.duration_since(UNIX_EPOCH));
    let seconds = since_1970.map(|time| time.map_or(0, |time| time.as_secs()));
    let stored = seconds.map(|seconds| u32::try_from(seconds).unwrap_or(0));
    let is_out_of_range = stored == Some(0);
    let stored = stored.unwrap_or(0);

    let reader = BufReader::new(input);
    if opts.to_stdout {
        let stdout = io::stdout().lock();
        if let Err(e) = compress_stream(reader, stdout, opts.level, file_name, stored) {
            return fail(path, e);
        }
    } else {
        let out_path = with_suffix(path, &opts.suffix);
        let result = replace(path, &metadata, &out_path, opts, |writer| {
            compress_stream(reader, writer, opts.level, file_name, stored).map(|()| 0)
        });
        if let Err(status) = result {
            return status;
        }
        if opts.verbose {
            let compressed_size = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
            let ratio = if metadata.len() == 0 {
                0.0
            } else {
                (1.0 - compressed_size as f64 / metadata.len() as f64) * 100.0
            };
            let verb = if opts.keep {
                "created"
            } else {
                "replaced with"
            };
            eprintln!(
                "{}: {ratio:.1}% -- {verb} {}",
                path.display(),
                out_path.display()
            );
        }
    }

    if is_out_of_range {
        if !opts.quiet {
            fail(path, "file timestamp out of range for gzip format");
        }
        return WARNING;
    }
    0
}

/// Unpacks into `writer`, and returns the status.
fn unpack<W: Write>(path: &Path, input: File, writer: W, opts: &Options) -> io::Result<i32> {
    let pass_through = opts.force && opts.to_stdout;
    if !decompress_stream(input, writer, pass_through)?.has_garbage {
        return Ok(0);
    }
    if !opts.quiet {
        eprintln!(
            "\ngzip: {}: decompression OK, trailing garbage ignored",
            path.display()
        );
    }
    Ok(WARNING)
}

fn decompress_file(path: &Path, opts: &Options) -> i32 {
    let (input, metadata) = match open_original(path, opts) {
        Ok(opened) => opened,
        Err(status) => return status,
    };
    if opts.to_stdout {
        return unpack(path, input, io::stdout().lock(), opts).unwrap_or_else(|e| {
            eprintln!("\ngzip: {}: {}", path.display(), canonical_decode_error(&e));
            1
        });
    }
    let Some(stem) = strip_gz_suffix(path, &opts.suffix) else {
        if opts.verbose || (!opts.recursive && !opts.quiet) {
            fail(path, "unknown suffix -- ignored");
            return WARNING;
        }
        return 0;
    };
    let out_path = names::to_path(&stem);
    let result = replace(path, &metadata, &out_path, opts, |writer| {
        unpack(path, input, writer, opts)
    });
    if result.is_ok() && opts.verbose {
        eprintln!(
            "{}: -- replaced with {}",
            path.display(),
            out_path.display()
        );
    }
    result.unwrap_or_else(|status| status)
}

fn test_file(path: &Path, opts: &Options) -> i32 {
    let input = match File::open(path) {
        Ok(file) => file,
        Err(e) => return fail(path, e),
    };
    match unpack(path, input, io::sink(), opts) {
        Ok(status) => {
            if opts.verbose {
                eprintln!("{}: OK", path.display());
            }
            status
        }
        Err(e) => {
            eprintln!("\ngzip: {}: {}", path.display(), canonical_decode_error(&e));
            1
        }
    }
}

fn list_file(path: &Path, opts: &Options) -> i32 {
    let input = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("gzip: {}: {e}", path.display());
            return 1;
        }
    };

    let compressed_size = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) => {
            eprintln!("gzip: {}: {e}", path.display());
            return 1;
        }
    };

    let mut size = Size(0);
    let members = match decompress_stream(input, &mut size, false) {
        Ok(decompressed) => decompressed.members,
        Err(e) => return fail(path, canonical_decode_error(&e)),
    };

    let mut start = vec![0; 1 << 16];
    let mut crc = [0; 4];
    let read = File::open(path).and_then(|mut file| {
        let length = file.read(&mut start)?;
        file.seek(SeekFrom::End(-8))?;
        file.read_exact(&mut crc)?;
        Ok(length)
    });
    let modified = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());

    let out_name = strip_gz_suffix(path, &opts.suffix).unwrap_or_else(|| names::from_os(path));

    list::show(
        &Listed {
            name: &out_name,
            start: &start[..read.unwrap_or(0)],
            crc: u32::from_le_bytes(crc),
            compressed: compressed_size,
            uncompressed: size.0,
            members,
            modified: modified.map_or(0, |time| time.as_secs() as i64),
        },
        opts,
    );

    0
}
