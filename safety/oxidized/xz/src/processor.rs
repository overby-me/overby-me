//! What happens to each file: whether it is taken at all, where the result goes, and what replaces what.

use std::fs::{self, File, Metadata};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::cli::describe;
use crate::codec::{self, is_known};
use crate::filter::Filter;
use crate::names;
use crate::options::{Format, Mode, Options};
use crate::replacement::Replacement;
use crate::suffix::{output_path_compress, output_path_decompress, suffix_of_compressed};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done,
    /// There was a message. The file may have been left alone.
    Warned,
}

fn warn(name: &str, message: &str, opts: &Options) -> Outcome {
    if opts.quiet == 0 {
        eprintln!("xz: {name}: {message}");
    }
    Outcome::Warned
}

fn skip(path: &str, reason: &str, opts: &Options) -> io::Result<Outcome> {
    Ok(warn(
        &names::printable(path),
        &format!("{reason}, skipping"),
        opts,
    ))
}

/// From standard input to standard output.
pub fn process_standard_input(opts: &Options) -> io::Result<Outcome> {
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    match opts.mode {
        Mode::Compress if stdout.is_terminal() => Err(io::Error::other(
            "Compressed data cannot be written to a terminal",
        )),
        Mode::Decompress if stdin.is_terminal() => Err(io::Error::other(
            "Compressed data cannot be read from a terminal",
        )),
        Mode::Compress => pack(stdin, &mut stdout, opts),
        Mode::Decompress => unpack("(stdin)", stdin, &mut stdout, opts),
        Mode::Test => unpack("(stdin)", stdin, &mut io::sink(), opts),
        Mode::List => Err(io::Error::other(
            "--list does not support reading from standard input",
        )),
    }
}

fn pack(input: impl Read, output: &mut dyn Write, opts: &Options) -> io::Result<Outcome> {
    let packing = opts.packing().map_err(io::Error::other)?;
    codec::pack(input, output, opts.format, &packing)?;
    output.flush()?;
    Ok(Outcome::Done)
}

fn unpack(
    name: &str,
    input: impl Read,
    output: &mut dyn Write,
    opts: &Options,
) -> io::Result<Outcome> {
    let chain: Vec<Filter> = match opts.format {
        Format::Raw => opts.default_chain(),
        _ => Vec::new(),
    };
    let copies_unknown = opts.force && opts.stdout && opts.mode == Mode::Decompress;
    let options = opts.unpacking();
    let warning = codec::unpack(input, output, opts.format, &chain, copies_unknown, &options)?;
    output.flush()?;
    Ok(match warning {
        Some(warning) => warn(name, warning, opts),
        None => Outcome::Done,
    })
}

/// Why the file is left alone, since replacing it would change more than its content.
fn reason_to_skip(metadata: &Metadata, opts: &Options) -> Option<&'static str> {
    let mode = metadata.mode();
    if metadata.is_dir() {
        return Some("Is a directory");
    }
    if opts.stdout || opts.mode == Mode::Test {
        return None;
    }
    if !metadata.is_file() {
        return Some("Not a regular file");
    }
    if opts.force || opts.keep {
        return None;
    }
    if mode & 0o6000 != 0 {
        return Some("File has setuid or setgid bit set");
    }
    if mode & 0o1000 != 0 {
        return Some("File has sticky bit set");
    }
    (metadata.nlink() > 1).then_some("Input file has more than one hard link")
}

pub fn process_file(name: &str, opts: &Options) -> io::Result<Outcome> {
    let path = &names::to_path(name);
    let is_replaced = !opts.stdout && opts.mode != Mode::Test;
    let mut flags = 0;
    if is_replaced {
        // So that a pipe without a writer does not hold us.
        flags |= libc::O_NONBLOCK;
        if !opts.force && !opts.keep {
            flags |= libc::O_NOFOLLOW;
        }
    }
    let input = match File::options().read(true).custom_flags(flags).open(path) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) && flags & libc::O_NOFOLLOW != 0 => {
            return skip(name, "Is a symbolic link", opts);
        }
        input => input?,
    };
    let metadata = input.metadata()?;
    if let Some(reason) = reason_to_skip(&metadata, opts) {
        return skip(name, reason, opts);
    }

    match opts.mode {
        Mode::Compress => compress(name, path, input, &metadata, opts),
        Mode::Decompress => decompress(name, path, input, &metadata, opts),
        Mode::Test => {
            let outcome = unpack(&names::printable(name), input, &mut io::sink(), opts)?;
            if opts.verbose > 0 {
                eprintln!("xz: {}: OK", names::printable(name));
            }
            Ok(outcome)
        }
        Mode::List => unreachable!("main() has done it"),
    }
}

fn compress(
    name: &str,
    path: &Path,
    input: File,
    metadata: &Metadata,
    opts: &Options,
) -> io::Result<Outcome> {
    if opts.stdout {
        return pack(input, &mut io::stdout().lock(), opts);
    }
    let suffix = opts.suffix.as_deref();
    if let Some(suffix) = suffix_of_compressed(path, opts.format, suffix) {
        return skip(name, &format!("File already has '{suffix}' suffix"), opts);
    }
    let output_path = output_path_compress(path, opts.format, suffix).ok_or_else(|| {
        let message = "no suffix to use for output (use --suffix= with raw format)";
        io::Error::new(io::ErrorKind::InvalidInput, message)
    })?;
    replace(path, metadata, &output_path, opts, |output| {
        pack(input, output, opts)
    })
}

fn decompress(
    name: &str,
    path: &Path,
    mut input: File,
    metadata: &Metadata,
    opts: &Options,
) -> io::Result<Outcome> {
    if opts.format == Format::Raw && opts.suffix.is_none() {
        let message = "raw format requires --suffix=";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
    }
    let printable = names::printable(name);
    if opts.stdout {
        return unpack(&printable, input, &mut io::stdout().lock(), opts);
    }
    let Some(output_path) = output_path_decompress(path, opts.format, opts.suffix.as_deref())
    else {
        // What is not compressed at all is an error, whatever its name.
        let mut start = Vec::new();
        Read::by_ref(&mut input).take(13).read_to_end(&mut start)?;
        input.rewind()?;
        if opts.format == Format::Auto && !is_known(&start) {
            let message = "File format not recognized";
            return Err(io::Error::new(io::ErrorKind::InvalidData, message));
        }
        return skip(name, "Filename has an unknown suffix", opts);
    };
    replace(path, metadata, &output_path, opts, |output| {
        if !opts.is_sparse {
            return unpack(&printable, input, output, opts);
        }
        let mut sparse = Sparse {
            file: output,
            hole: 0,
        };
        let outcome = unpack(&printable, input, &mut sparse, opts)?;
        sparse.finish()?;
        Ok(outcome)
    })
}

/// A file in which long rows of zeros take no place.
struct Sparse<'a> {
    file: &'a File,
    /// The zeros that were not written yet.
    hole: u64,
}

impl Sparse<'_> {
    const BLOCK: usize = 4096;

    fn skip_hole(&mut self, all_but: u64) -> io::Result<()> {
        if self.hole > all_but {
            self.file
                .seek(SeekFrom::Current((self.hole - all_but) as i64))?;
            self.hole = all_but;
        }
        Ok(())
    }

    /// The last byte has to be there, since the file would be too short otherwise.
    fn finish(mut self) -> io::Result<()> {
        self.skip_hole(1)?;
        self.file.write_all(&[0][..self.hole as usize])
    }
}

impl Write for Sparse<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        for block in bytes.chunks(Self::BLOCK) {
            if block.len() == Self::BLOCK && block.iter().all(|byte| *byte == 0) {
                self.hole += block.len() as u64;
            } else {
                self.skip_hole(0)?;
                self.file.write_all(block)?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes a new file with `write`, which then takes the place of the one at `path`.
fn replace(
    path: &Path,
    original: &Metadata,
    output_path: &Path,
    opts: &Options,
    write: impl FnOnce(&mut &File) -> io::Result<Outcome>,
) -> io::Result<Outcome> {
    let in_output = |e: io::Error| {
        let name = names::from_os(output_path);
        io::Error::new(
            e.kind(),
            format!("{}: {}", names::printable(&name), describe(&e)),
        )
    };
    let replacement = Replacement::create(output_path, opts.force).map_err(in_output)?;
    let outcome = write(&mut &replacement.file)?;
    replacement.finish(original).map_err(in_output)?;
    if opts.verbose > 0 {
        let names = [path, output_path].map(|path| names::printable(&names::from_os(path)));
        eprintln!("xz: {} -> {}", names[0], names[1]);
    }
    if !opts.keep {
        fs::remove_file(path)?;
    }
    Ok(outcome)
}
