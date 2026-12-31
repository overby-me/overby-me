//! What happens to each file: whether it is taken at all, where the result goes, and what replaces what.

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use crate::codec::{compress_stream, decompress_or_passthrough, decompress_stream_opts, is_known};
use crate::names;
use crate::options::{Format, Mode, Options};
use crate::replacement::Replacement;
use crate::suffix::{output_path_compress, output_path_decompress, suffix_of_compressed};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Done,
    /// With a warning that says why.
    Skipped,
}

fn skip(path: &str, reason: &str, opts: &Options) -> io::Result<Outcome> {
    if !opts.quiet {
        eprintln!("xz: {}: {reason}, skipping", names::printable(path));
    }
    Ok(Outcome::Skipped)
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
            unpack(input, io::sink(), opts)?;
            if opts.verbose {
                eprintln!("xz: {}: OK", names::printable(name));
            }
            Ok(Outcome::Done)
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
    let filter = opts.filter.as_ref();
    let write = |output: &mut dyn io::Write| {
        compress_stream(input, output, opts.preset(), opts.format, filter)
    };
    if opts.stdout {
        write(&mut io::stdout().lock())?;
        return Ok(Outcome::Done);
    }
    let suffix = opts.suffix.as_deref();
    if let Some(suffix) = suffix_of_compressed(path, opts.format, suffix) {
        return skip(name, &format!("File already has '{suffix}' suffix"), opts);
    }
    let output_path = output_path_compress(path, opts.format, suffix).ok_or_else(|| {
        let message = "no suffix to use for output (use --suffix= with raw format)";
        io::Error::new(io::ErrorKind::InvalidInput, message)
    })?;
    replace(path, metadata, &output_path, opts, write)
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
    if opts.stdout {
        let stdout = io::stdout().lock();
        if opts.force {
            let filter = opts.filter.as_ref();
            decompress_or_passthrough(input, stdout, opts.no_warn, opts.format, filter)?;
        } else {
            unpack(input, stdout, opts)?;
        }
        return Ok(Outcome::Done);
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
        unpack(input, output, opts)
    })
}

fn unpack(input: File, output: impl io::Write, opts: &Options) -> io::Result<()> {
    let filter = opts.filter.as_ref();
    decompress_stream_opts(input, output, opts.no_warn, opts.format, filter)
}

/// Writes a new file with `write`, which then takes the place of the one at `path`.
fn replace(
    path: &Path,
    original: &Metadata,
    output_path: &Path,
    opts: &Options,
    write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<Outcome> {
    let in_output = |e: io::Error| {
        let name = names::from_os(output_path);
        io::Error::new(e.kind(), format!("{}: {e}", names::printable(&name)))
    };
    let replacement = Replacement::create(output_path, opts.force).map_err(in_output)?;
    write(&mut &replacement.file)?;
    replacement.finish(original).map_err(in_output)?;
    if opts.verbose {
        let names = [path, output_path].map(|path| names::printable(&names::from_os(path)));
        eprintln!("xz: {} -> {}", names[0], names[1]);
    }
    if !opts.keep {
        fs::remove_file(path)?;
    }
    Ok(Outcome::Done)
}
