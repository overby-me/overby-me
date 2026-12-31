//! Looks for the pattern in one file.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use crate::args::{BinaryFiles, Options};
use crate::matcher::Matcher;
use crate::names;
use crate::print::{Line, Printer, describe};

#[derive(Default)]
pub(crate) struct Outcome {
    pub(crate) has_match: bool,
    pub(crate) had_error: bool,
}

pub(crate) fn is_device(metadata: &fs::Metadata) -> bool {
    let kind = metadata.file_type();
    kind.is_char_device() || kind.is_block_device() || kind.is_fifo() || kind.is_socket()
}

fn failed(opts: &Options, name: &str, e: &io::Error) -> Outcome {
    if !opts.no_messages {
        eprintln!("grep: {}: {}", names::printable(name), describe(e));
    }
    Outcome {
        had_error: true,
        ..Outcome::default()
    }
}

/// `path` is None for standard input.
pub(crate) fn grep_file(path: Option<&Path>, matcher: &Matcher, opts: &Options) -> Outcome {
    let name = path.map_or(opts.label.clone(), names::from_os);
    // To open a FIFO would wait for somebody who writes to it.
    let is_skipped = |path: &Path| fs::metadata(path).is_ok_and(|metadata| is_device(&metadata));
    if opts.skip_devices && path.is_some_and(is_skipped) {
        return Outcome::default();
    }
    let file = match path {
        Some(path) => File::open(path),
        None => io::stdin().as_fd().try_clone_to_owned().map(File::from),
    };
    let file = file.and_then(|file| Ok((file.metadata()?, file)));
    let (metadata, mut file) = match file {
        Ok(opened) => opened,
        Err(e) => return failed(opts, &name, &e),
    };
    let is_output = |out: fs::Metadata| {
        out.is_file() && (out.dev(), out.ino()) == (metadata.dev(), metadata.ino())
    };
    let can_loop = !opts.shows_nothing && !opts.count && !opts.lists_files();
    let can_loop = can_loop && opts.max_count.is_none_or(|max| max > 1);
    let output = io::stdout().as_fd().try_clone_to_owned().map(File::from);
    if can_loop && output.and_then(|out| out.metadata()).is_ok_and(is_output) {
        if !opts.no_messages {
            eprintln!(
                "grep: {}: input file is also the output",
                names::printable(&name)
            );
        }
        return Outcome {
            had_error: true,
            ..Outcome::default()
        };
    }
    let start = file.stream_position();
    let size = Some(metadata.len()).filter(|_| metadata.is_file());
    let mut printer = Printer::new(opts, &name, size);
    let reader = BufReader::with_capacity(1 << 16, &file);
    let found = search(reader, matcher, opts, &mut printer);
    // Who reads on from standard input after `-m` starts behind the last line that was found.
    if let (None, Ok(start)) = (path, start) {
        let is_stopped = opts.max_count.is_some_and(|max| found.count >= max);
        let position = if is_stopped {
            SeekFrom::Start(start + found.end as u64)
        } else {
            SeekFrom::End(0)
        };
        let _ = file.seek(position);
    }
    let has_match = found.count > 0;
    if opts.count {
        printer.print_count(found.count);
    } else if opts.files_with_matches && has_match || opts.files_without_match && !has_match {
        printer.print_name();
    }
    let has_hidden_line = printer.has_hidden_line;
    printer.finish();
    if (found.is_binary || has_hidden_line) && opts.binary_files == BinaryFiles::Binary {
        eprintln!("grep: {}: binary file matches", names::printable(&name));
    }
    let error = found.error.map(|e| failed(opts, &name, &e));
    Outcome {
        has_match,
        had_error: error.is_some(),
    }
}

#[derive(Default)]
struct Found {
    count: usize,
    /// Behind the last line that was found, in bytes from where the search started.
    end: usize,
    /// It would have been printed if the file was text.
    is_binary: bool,
    error: Option<io::Error>,
}

fn search(
    mut reader: impl BufRead,
    matcher: &Matcher,
    opts: &Options,
    printer: &mut Printer,
) -> Found {
    let mut found = Found::default();
    if let Err(e) = search_lines(&mut reader, matcher, opts, printer, &mut found) {
        found.error = Some(e);
    }
    found
}

fn search_lines(
    reader: &mut impl BufRead,
    matcher: &Matcher,
    opts: &Options,
    printer: &mut Printer,
    found: &mut Found,
) -> io::Result<()> {
    let delimiter = if opts.null_data { b'\0' } else { b'\n' };
    let looks_for_zeros = !opts.null_data && opts.binary_files != BinaryFiles::Text;
    let is_printed = !opts.shows_nothing && !opts.count && !opts.lists_files();
    // With `-m` the place of the last one of them counts.
    let stops_at_match = opts.max_count.is_none() && (opts.shows_nothing || opts.lists_files());
    let has_groups = opts.before_context.is_some() || opts.after_context.is_some();
    let before = opts.before_context.unwrap_or(0);
    let after = opts.after_context.unwrap_or(0);
    // What can become the context of a line that is found later.
    let mut earlier: VecDeque<Line> = VecDeque::new();
    let mut offset = 0;
    let mut left_to_print = 0;
    let mut has_zeros = false;
    // So many bytes ahead have no zeros, or `has_zeros` is true.
    let mut checked = 0;
    let mut bytes = Vec::new();
    for number in 1.. {
        if looks_for_zeros {
            // Not after the line is read, since that would wait for the one behind it.
            let ahead = reader.fill_buf()?;
            has_zeros |= ahead.get(checked..).is_some_and(|new| new.contains(&0));
            checked = checked.max(ahead.len());
        }
        bytes.clear();
        let length = reader.read_until(delimiter, &mut bytes)?;
        // A long line goes on behind what was ahead.
        has_zeros |= looks_for_zeros && length > checked && bytes.contains(&0);
        checked = checked.saturating_sub(length);
        if has_zeros && opts.binary_files == BinaryFiles::WithoutMatch {
            found.count = 0;
            break;
        }
        if length == 0 {
            break;
        }
        if bytes.last() == Some(&delimiter) {
            bytes.pop();
        }
        let line = Line {
            text: names::decode_content(&bytes),
            number,
            offset,
        };
        offset += length;
        let is_selected = matcher.is_match(&line.text) != opts.invert_match;
        let is_full = |count: usize| opts.max_count.is_some_and(|max| count >= max);
        if is_selected && !is_full(found.count) {
            found.count += 1;
            found.end = offset;
            if stops_at_match && !opts.quiet && !opts.lists_files() {
                // Who writes into the pipe would die if nobody read the rest.
                io::copy(reader, &mut io::sink())?;
            }
            if stops_at_match {
                break;
            }
            if is_printed && has_zeros {
                found.is_binary = true;
                break;
            }
            if is_printed {
                if has_groups {
                    printer.print_group_separator(earlier.front().unwrap_or(&line).number);
                }
                for line in earlier.drain(..) {
                    printer.print_line(&line, false, matcher);
                }
                let is_shown = printer.print_line(&line, true, matcher);
                printer.note_match();
                if is_shown {
                    left_to_print = after;
                } else {
                    earlier.push_back(line);
                }
            }
        } else if left_to_print > 0 {
            left_to_print -= 1;
            // As in GNU grep, nothing follows a line that cannot be shown, up to the next one that is found.
            if !printer.print_line(&line, false, matcher) {
                left_to_print = 0;
                earlier.push_back(line);
            }
        } else if is_printed {
            earlier.push_back(line);
        }
        while earlier.len() > before {
            earlier.pop_front();
        }
        if is_full(found.count) && left_to_print == 0 {
            break;
        }
    }
    Ok(())
}
