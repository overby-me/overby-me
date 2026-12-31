//! The options of grep.

use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process;

use crate::long_options::LongOptions;
use crate::names;
use crate::print::{Colors, describe};

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Syntax {
    #[default]
    Basic,
    Extended,
    Fixed,
    Perl,
}

/// What happens with a file that is not text.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum BinaryFiles {
    /// Only a message says that something was found.
    #[default]
    Binary,
    Text,
    WithoutMatch,
}

/// What happens with a directory.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Directories {
    #[default]
    Read,
    Recurse,
    Skip,
}

/// A pattern of `--include` or `--exclude`.
#[derive(Clone)]
pub(crate) struct NamePattern {
    pub(crate) is_include: bool,
    pub(crate) pattern: String,
}

#[derive(Clone, Default)]
pub(crate) struct Options {
    pub(crate) patterns: Vec<String>,
    pub(crate) files: Vec<PathBuf>,
    pub(crate) syntax: Syntax,
    pub(crate) ignore_case: bool,
    pub(crate) invert_match: bool,
    pub(crate) word_regexp: bool,
    pub(crate) line_regexp: bool,
    pub(crate) count: bool,
    pub(crate) files_with_matches: bool,
    pub(crate) files_without_match: bool,
    pub(crate) max_count: Option<usize>,
    pub(crate) only_matching: bool,
    pub(crate) quiet: bool,
    /// Also if the output goes to `/dev/null`: then one match is enough too.
    pub(crate) shows_nothing: bool,
    pub(crate) no_messages: bool,
    pub(crate) line_number: bool,
    pub(crate) with_filename: bool,
    pub(crate) byte_offset: bool,
    pub(crate) null_separator: bool,
    pub(crate) before_context: Option<usize>,
    pub(crate) after_context: Option<usize>,
    pub(crate) group_separator: Option<String>,
    pub(crate) directories: Directories,
    /// Symlinks below a directory are followed.
    pub(crate) dereference: bool,
    pub(crate) skip_devices: bool,
    pub(crate) name_patterns: Vec<NamePattern>,
    pub(crate) excluded_directories: Vec<String>,
    /// The name of standard input.
    pub(crate) label: String,
    pub(crate) colors: Option<Colors>,
    pub(crate) null_data: bool,
    pub(crate) initial_tab: bool,
    pub(crate) binary_files: BinaryFiles,
    pub(crate) line_buffered: bool,
}

impl Options {
    pub(crate) fn lists_files(&self) -> bool {
        self.files_with_matches || self.files_without_match
    }
}

/// Split a pattern string on newlines, as GNU grep does for -e patterns.
pub(crate) fn add_patterns(patterns: &mut Vec<String>, pattern: &str) {
    // The arguments are names of files as well, so they were not read by the locale.
    let pattern = names::decode_content(&names::encode(pattern));
    patterns.extend(pattern.split('\n').map(str::to_string));
}

fn fail(message: &str) -> ! {
    eprintln!("grep: {message}");
    process::exit(2);
}

const LONG_OPTIONS: LongOptions = LongOptions {
    program: "grep",
    short_with_value: "ABCDdefm",
    in_order: false,
    failure: 2,
    names: &[
        "after-context=",
        "basic-regexp",
        "before-context=",
        "binary",
        "binary-files=",
        "byte-offset",
        "color=?",
        "colour=?",
        "context=",
        "count",
        "dereference-recursive",
        "devices=",
        "directories=",
        "exclude=",
        "exclude-dir=",
        "exclude-from=",
        "extended-regexp",
        "file=",
        "files-with-matches",
        "files-without-match",
        "fixed-strings",
        "group-separator=",
        "help",
        "ignore-case",
        "include=",
        "initial-tab",
        "invert-match",
        "label=",
        "line-buffered",
        "line-number",
        "line-regexp",
        "max-count=",
        "no-filename",
        "no-group-separator",
        "no-ignore-case",
        "no-messages",
        "null",
        "null-data",
        "only-matching",
        "perl-regexp",
        "quiet",
        "recursive",
        "regexp=",
        "silent",
        "text",
        "version",
        "with-filename",
        "word-regexp",
    ],
};

/// The option with one letter for a long one, if there is any.
fn short_for(name: &str) -> Option<char> {
    Some(match name {
        "after-context" => 'A',
        "before-context" => 'B',
        "context" => 'C',
        "devices" => 'D',
        "extended-regexp" => 'E',
        "fixed-strings" => 'F',
        "basic-regexp" => 'G',
        "perl-regexp" => 'P',
        "with-filename" => 'H',
        "files-without-match" => 'L',
        "dereference-recursive" => 'R',
        "initial-tab" => 'T',
        "binary" => 'U',
        "version" => 'V',
        "null" => 'Z',
        "text" => 'a',
        "byte-offset" => 'b',
        "count" => 'c',
        "directories" => 'd',
        "regexp" => 'e',
        "file" => 'f',
        "no-filename" => 'h',
        "ignore-case" => 'i',
        "files-with-matches" => 'l',
        "max-count" => 'm',
        "line-number" => 'n',
        "only-matching" => 'o',
        "quiet" | "silent" => 'q',
        "recursive" => 'r',
        "no-messages" => 's',
        "invert-match" => 'v',
        "word-regexp" => 'w',
        "line-regexp" => 'x',
        "null-data" => 'z',
        _ => return None,
    })
}

fn read_file(path: &str) -> String {
    let mut content = Vec::new();
    let result = if path == "-" {
        io::stdin().lock().read_to_end(&mut content).map(drop)
    } else {
        std::fs::read(names::to_path(path)).map(|read| content = read)
    };
    if let Err(e) = result {
        fail(&format!("{}: {}", names::printable(path), describe(&e)));
    }
    names::decode_content(&content)
}

/// The largest one stands for all that are larger.
fn number(text: &str) -> Option<i64> {
    let digits = text.trim_start().trim_start_matches(['+', '-']);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let is_negative = text.trim_start().starts_with('-');
    let number: i64 = digits.parse().unwrap_or(i64::MAX);
    Some(if is_negative { -number } else { number })
}

fn context_length(text: &str) -> usize {
    match number(text).map(usize::try_from) {
        Some(Ok(length)) => length,
        _ => fail(&format!("{text}: invalid context length argument")),
    }
}

/// What a single option says about something that others say as well, until all of them are read.
#[derive(Default)]
struct Choices {
    syntax: Option<Syntax>,
    context: Option<usize>,
    with_filename: Option<bool>,
    has_pattern: bool,
    color: Color,
}

#[derive(Default, PartialEq)]
enum Color {
    #[default]
    Never,
    Always,
    OnTerminal,
}

impl Options {
    fn set_short(&mut self, option: char, value: &str, choices: &mut Choices) {
        let mut syntax = |new: Syntax| match choices.syntax.replace(new) {
            Some(old) if old != new => fail("conflicting matchers specified"),
            _ => {}
        };
        match option {
            'E' => syntax(Syntax::Extended),
            'F' => syntax(Syntax::Fixed),
            'G' => syntax(Syntax::Basic),
            'P' => syntax(Syntax::Perl),
            'A' => self.after_context = Some(context_length(value)),
            'B' => self.before_context = Some(context_length(value)),
            'C' => choices.context = Some(context_length(value)),
            'D' => match value {
                "read" => self.skip_devices = false,
                "skip" => self.skip_devices = true,
                _ => fail("unknown devices method"),
            },
            'H' => choices.with_filename = Some(true),
            'h' => choices.with_filename = Some(false),
            'I' => self.binary_files = BinaryFiles::WithoutMatch,
            'L' => (self.files_with_matches, self.files_without_match) = (false, true),
            'l' => (self.files_with_matches, self.files_without_match) = (true, false),
            'T' => self.initial_tab = true,
            // There is nothing to do for it on Linux.
            'U' => {}
            'V' => {
                println!("grep (oxidized-grep) {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            'Z' => self.null_separator = true,
            'a' => self.binary_files = BinaryFiles::Text,
            'b' => self.byte_offset = true,
            'c' => self.count = true,
            'd' => {
                self.directories = match value {
                    "read" => Directories::Read,
                    "recurse" => Directories::Recurse,
                    "skip" => Directories::Skip,
                    _ => fail(&format!("invalid argument '{value}' for '--directories'")),
                }
            }
            'e' => {
                add_patterns(&mut self.patterns, value);
                choices.has_pattern = true;
            }
            'f' => {
                self.patterns
                    .extend(read_file(value).lines().map(str::to_string));
                choices.has_pattern = true;
            }
            'i' | 'y' => self.ignore_case = true,
            'm' => match number(value) {
                // One below zero stands for no limit.
                Some(count) => self.max_count = usize::try_from(count).ok(),
                None => fail("invalid max count"),
            },
            'n' => self.line_number = true,
            'o' => self.only_matching = true,
            'q' => self.quiet = true,
            'R' | 'r' => {
                self.directories = Directories::Recurse;
                self.dereference = option == 'R';
            }
            's' => self.no_messages = true,
            'v' => self.invert_match = true,
            'w' => self.word_regexp = true,
            'x' => self.line_regexp = true,
            'z' => self.null_data = true,
            _ => {
                eprintln!("grep: invalid option -- '{option}'");
                eprintln!("Try 'grep --help' for more information.");
                process::exit(2);
            }
        }
    }

    fn set_long(&mut self, name: &str, value: &str, choices: &mut Choices) {
        if let Some(option) = short_for(name) {
            return self.set_short(option, value, choices);
        }
        let mut add_name = |is_include, pattern: &str| {
            let pattern = pattern.to_string();
            self.name_patterns.push(NamePattern {
                is_include,
                pattern,
            });
        };
        match name {
            "binary-files" => {
                self.binary_files = match value {
                    "binary" => BinaryFiles::Binary,
                    "text" => BinaryFiles::Text,
                    "without-match" => BinaryFiles::WithoutMatch,
                    _ => fail("unknown binary-files type"),
                }
            }
            "color" | "colour" => {
                choices.color = match &value.to_lowercase()[..] {
                    "always" | "yes" | "force" => Color::Always,
                    "never" | "no" | "none" => Color::Never,
                    "" | "auto" | "tty" | "if-tty" => Color::OnTerminal,
                    _ => {
                        print_usage();
                        process::exit(0);
                    }
                }
            }
            "exclude" => add_name(false, value),
            "include" => add_name(true, value),
            "exclude-from" => read_file(value)
                .lines()
                .for_each(|line| add_name(false, line)),
            "exclude-dir" => self
                .excluded_directories
                .push(value.trim_end_matches('/').to_string()),
            "group-separator" => self.group_separator = Some(value.to_string()),
            "no-group-separator" => self.group_separator = None,
            "label" => self.label = value.to_string(),
            "line-buffered" => self.line_buffered = true,
            "no-ignore-case" => self.ignore_case = false,
            "help" => {
                print_usage();
                process::exit(0);
            }
            _ => fail(&format!("unrecognized option '--{name}'")),
        }
    }
}

pub(crate) fn parse_args() -> Options {
    let args: Vec<String> = LONG_OPTIONS.complete(names::arguments());
    let mut opts = Options {
        label: "(standard input)".to_string(),
        group_separator: Some("--".to_string()),
        ..Options::default()
    };
    let mut choices = Choices::default();
    match args.first().and_then(|name| name.rsplit('/').next()) {
        Some("egrep") => choices.syntax = Some(Syntax::Extended),
        Some("fgrep") => choices.syntax = Some(Syntax::Fixed),
        _ => {}
    }
    let mut operands = Vec::new();
    let mut rest = args.into_iter().skip(1);
    while let Some(arg) = rest.next() {
        if arg == "--" {
            operands.extend(rest);
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = long.split_once('=').unwrap_or((long, ""));
            opts.set_long(name, value, &mut choices);
            continue;
        }
        let Some(short) = arg.strip_prefix('-').filter(|short| !short.is_empty()) else {
            operands.push(arg);
            continue;
        };
        let mut digits = String::new();
        for (at, option) in short.char_indices() {
            if option.is_ascii_digit() {
                digits.push(option);
                choices.context = Some(context_length(&digits));
                continue;
            }
            digits.clear();
            if !LONG_OPTIONS.short_with_value.contains(option) {
                opts.set_short(option, "", &mut choices);
                continue;
            }
            let attached = &short[at + option.len_utf8()..];
            let value = Some(attached.to_string()).filter(|value| !value.is_empty());
            let Some(value) = value.or_else(|| rest.next()) else {
                eprintln!("grep: option requires an argument -- '{option}'");
                eprintln!("Try 'grep --help' for more information.");
                process::exit(2);
            };
            opts.set_short(option, &value, &mut choices);
            break;
        }
    }
    let mut operands = operands.into_iter();
    if !choices.has_pattern {
        let Some(pattern) = operands.next() else {
            eprintln!("Usage: grep [OPTION]... PATTERNS [FILE]...");
            eprintln!("Try 'grep --help' for more information.");
            process::exit(2);
        };
        add_patterns(&mut opts.patterns, &pattern);
    }
    opts.files = operands.map(|name| names::to_path(&name)).collect();
    finish(&mut opts, &choices);
    opts
}

/// What follows from several options together.
fn finish(opts: &mut Options, choices: &Choices) {
    opts.syntax = choices.syntax.unwrap_or_default();
    if opts.patterns.is_empty() {
        // An empty file with patterns fits nothing, and an empty pattern everything.
        opts.patterns.push(String::new());
        opts.invert_match = !opts.invert_match;
        (opts.word_regexp, opts.line_regexp) = (false, false);
    }
    opts.after_context = opts.after_context.or(choices.context);
    opts.before_context = opts.before_context.or(choices.context);
    let output = io::stdout()
        .as_fd()
        .try_clone_to_owned()
        .map(std::fs::File::from);
    let output = output.and_then(|file| file.metadata());
    let null = std::fs::metadata("/dev/null");
    let is_null = matches!((output, null), (Ok(output), Ok(null)) if output.rdev() == null.rdev() && output.rdev() != 0);
    opts.shows_nothing = opts.quiet || is_null;
    // Of these three the first one counts: `-q`, the names of files, `-c`.
    if opts.shows_nothing {
        (opts.files_with_matches, opts.files_without_match) = (false, false);
    }
    opts.count &= !opts.shows_nothing && !opts.lists_files();
    let is_recursive = opts.directories == Directories::Recurse;
    let is_only_file =
        opts.files.len() < 2 && !opts.files.first().is_some_and(|file| file.is_dir());
    opts.with_filename = choices.with_filename.unwrap_or(match opts.files.len() {
        0 => is_recursive,
        1 => is_recursive && !is_only_file,
        _ => true,
    });
    let has_colors = match choices.color {
        Color::Never => false,
        Color::Always => true,
        Color::OnTerminal => {
            io::stdout().is_terminal() && std::env::var("TERM").is_ok_and(|term| term != "dumb")
        }
    };
    if has_colors {
        opts.colors = Some(Colors::from_environment());
    }
}

pub(crate) fn print_usage() {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut err = false;
    macro_rules! outln {
        () => { if !err && writeln!(out).is_err() { err = true; } };
        ($($arg:tt)*) => { if !err && writeln!(out, $($arg)*).is_err() { err = true; } }
    }
    outln!("Usage: grep [OPTION]... PATTERN [FILE]...");
    outln!("Search for PATTERN in each FILE or standard input.");
    outln!();
    outln!("Pattern selection:");
    outln!("  -E, --extended-regexp     PATTERN is an extended regular expression");
    outln!("  -F, --fixed-strings       PATTERN is a set of newline-separated strings");
    outln!("  -G, --basic-regexp        PATTERN is a basic regular expression (default)");
    outln!("  -P, --perl-regexp         PATTERN is a Perl regular expression");
    outln!("  -e, --regexp=PATTERN      use PATTERN for matching");
    outln!("  -f, --file=FILE           obtain PATTERN from FILE");
    outln!("  -i, --ignore-case         ignore case distinctions");
    outln!("  -w, --word-regexp         match only whole words");
    outln!("  -x, --line-regexp         match only whole lines");
    outln!();
    outln!("Output control:");
    outln!("  -c, --count               print only a count of matching lines per FILE");
    outln!("  -l, --files-with-matches  print only names of FILEs with matches");
    outln!("  -L, --files-without-match print only names of FILEs without matches");
    outln!("  -m, --max-count=NUM       stop after NUM matches");
    outln!("  -n, --line-number         print line number with output lines");
    outln!("  -o, --only-matching       show only the part of a line matching PATTERN");
    outln!("  -q, --quiet, --silent     suppress all normal output");
    outln!("  -v, --invert-match        select non-matching lines");
    outln!("  -H, --with-filename       print the file name for each match");
    outln!("  -h, --no-filename         suppress the file name prefix");
    outln!("  -b, --byte-offset         print the byte offset with output lines");
    outln!("  -Z, --null                print 0 byte after FILE name");
    outln!("  -r, -R, --recursive       search directories recursively");
    outln!("  -A, --after-context=NUM   print NUM lines of trailing context");
    outln!("  -B, --before-context=NUM  print NUM lines of leading context");
    outln!("  -C, --context=NUM         print NUM lines of output context");
    if err || out.flush().is_err() {
        drop(out);
        eprintln!(
            "grep: write error: {}",
            describe(&io::Error::last_os_error())
        );
        process::exit(2);
    }
}
