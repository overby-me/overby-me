//! Lines, names and numbers as GNU grep prints them, with and without colours.

use std::borrow::Cow;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::process;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::args::{BinaryFiles, Options};
use crate::matcher::Matcher;
use crate::names;

/// Codes for the terminal, such as `01;31`. An empty one stands for no colour.
#[derive(Clone)]
pub(crate) struct Colors {
    match_in_selected: String,
    match_in_context: String,
    selected_line: String,
    context_line: String,
    file_name: String,
    line_number: String,
    byte_offset: String,
    separator: String,
    /// With `-v`, the lines without a match have the colour of those with one.
    is_reversed: bool,
    /// What a terminal has to erase, so that a background does not stay behind a tab or the end of the line.
    erase: &'static str,
}

impl Default for Colors {
    fn default() -> Self {
        let color = str::to_string;
        Self {
            match_in_selected: color("01;31"),
            match_in_context: color("01;31"),
            selected_line: String::new(),
            context_line: String::new(),
            file_name: color("35"),
            line_number: color("32"),
            byte_offset: color("32"),
            separator: color("36"),
            is_reversed: false,
            erase: "\x1b[K",
        }
    }
}

impl Colors {
    pub(crate) fn from_environment() -> Self {
        let mut colors = Self::default();
        let is_code = |text: &str| text.chars().all(|c| c == ';' || c.is_ascii_digit());
        if let Ok(code) = std::env::var("GREP_COLOR")
            && !code.is_empty()
        {
            eprintln!(
                "grep: warning: GREP_COLOR='{code}' is deprecated; use GREP_COLORS='mt={code}'"
            );
            if is_code(&code) {
                colors.match_in_selected.clone_from(&code);
                colors.match_in_context = code;
            }
        }
        for part in std::env::var("GREP_COLORS").unwrap_or_default().split(':') {
            let (name, code) = part.split_once('=').unwrap_or((part, ""));
            if !is_code(code) {
                break;
            }
            let field = match name {
                "mt" => {
                    colors.match_in_selected = code.to_string();
                    &mut colors.match_in_context
                }
                "ms" => &mut colors.match_in_selected,
                "mc" => &mut colors.match_in_context,
                "sl" => &mut colors.selected_line,
                "cx" => &mut colors.context_line,
                "fn" => &mut colors.file_name,
                "ln" => &mut colors.line_number,
                "bn" => &mut colors.byte_offset,
                "se" => &mut colors.separator,
                "rv" => {
                    colors.is_reversed = true;
                    continue;
                }
                "ne" => {
                    colors.erase = "";
                    continue;
                }
                _ => continue,
            };
            *field = code.to_string();
        }
        colors
    }

    fn start(&self, code: &str) -> String {
        if code.is_empty() {
            return String::new();
        }
        format!("\x1b[{code}m{}", self.erase)
    }

    fn end(&self, code: &str) -> String {
        if code.is_empty() {
            return String::new();
        }
        format!("\x1b[m{}", self.erase)
    }
}

pub(crate) struct Line {
    pub(crate) text: String,
    /// From 1.
    pub(crate) number: usize,
    pub(crate) offset: usize,
}

/// Between two groups of lines there is a separator, also if they are from different files.
static HAS_PRINTED: AtomicBool = AtomicBool::new(false);

pub(crate) struct Printer<'a> {
    out: Box<dyn Write>,
    opts: &'a Options,
    name: Cow<'a, str>,
    number_width: usize,
    /// The number of the last line that was printed.
    last: Option<usize>,
    /// Something was not printed, since nobody could read it.
    pub(crate) has_hidden_line: bool,
}

impl<'a> Printer<'a> {
    pub(crate) fn new(opts: &'a Options, name: &'a str, size: Option<u64>) -> Self {
        let stdout = io::stdout().lock();
        let is_direct = opts.line_buffered || stdout.is_terminal();
        // As wide as the largest number there can be.
        let largest = size.map_or(i64::MAX as u64, |size| size + u64::from(opts.line_number));
        Self {
            out: if is_direct {
                Box::new(stdout)
            } else {
                Box::new(BufWriter::with_capacity(1 << 15, stdout))
            },
            opts,
            name: Cow::Borrowed(name),
            number_width: if opts.initial_tab {
                largest.to_string().len()
            } else {
                0
            },
            last: None,
            has_hidden_line: false,
        }
    }

    fn colored(&self, code: impl Fn(&Colors) -> &str, text: &str) -> String {
        match &self.opts.colors {
            Some(colors) => {
                let code = code(colors);
                format!("{}{text}{}", colors.start(code), colors.end(code))
            }
            None => text.to_string(),
        }
    }

    fn separator(&self, separator: &str) -> String {
        self.colored(|colors| &colors.separator, separator)
    }

    fn name_and_separator(&self, separator: &str) -> String {
        let name = self.colored(|colors| &colors.file_name, &self.name);
        if self.opts.null_separator {
            name + "\0"
        } else {
            name + &self.separator(separator)
        }
    }

    /// What is before the text of a line, or of a match in it.
    fn head(&self, line: &Line, separator: &str, start: usize, is_empty: bool) -> String {
        let opts = self.opts;
        let mut head = String::new();
        if opts.with_filename {
            head += &self.name_and_separator(separator);
        }
        let width = self.number_width;
        if opts.line_number {
            let number = format!("{:>width$}", line.number);
            head += &self.colored(|colors| &colors.line_number, &number);
            head += &self.separator(separator);
        }
        if opts.byte_offset {
            let before = names::encode(&line.text[..start]).len();
            let offset = format!("{:>width$}", line.offset + before);
            head += &self.colored(|colors| &colors.byte_offset, &offset);
            head += &self.separator(separator);
        }
        if opts.initial_tab && !head.is_empty() && !is_empty {
            head.push('\t');
        }
        head
    }

    /// A line that was looked for, or one near it. False if nobody could read it: then it is left out.
    pub(crate) fn print_line(&mut self, line: &Line, is_selected: bool, matcher: &Matcher) -> bool {
        let opts = self.opts;
        let can_be_read = opts.binary_files == BinaryFiles::Text
            || !names::is_utf8_locale()
            || !names::has_raw_bytes(&line.text);
        if !can_be_read {
            self.has_hidden_line = true;
            return false;
        }
        let end = if opts.null_data { "\0" } else { "\n" };
        let separator = if is_selected { ":" } else { "-" };
        let has_match = is_selected != opts.invert_match;
        let mut text = String::new();
        if opts.only_matching {
            let matches = if has_match {
                matcher.find_matches(&line.text)
            } else {
                Vec::new()
            };
            for (from, to) in matches.into_iter().filter(|(from, to)| from < to) {
                text += &self.head(line, separator, from, false);
                let found = &line.text[from..to];
                text += &self.colored(|colors| colors.of_match(is_selected), found);
                text += end;
            }
        } else {
            text += &self.head(line, separator, 0, line.text.is_empty());
            match &opts.colors {
                Some(colors) => {
                    let matches = if has_match {
                        matcher.find_matches(&line.text)
                    } else {
                        Vec::new()
                    };
                    let is_reversed = colors.is_reversed && opts.invert_match;
                    let code = if is_selected != is_reversed {
                        &colors.selected_line
                    } else {
                        &colors.context_line
                    };
                    text += &colors.paint(&line.text, &matches, code, colors.of_match(is_selected));
                }
                None => text += &line.text,
            }
            text += end;
        }
        self.write(&text);
        self.last = Some(line.number);
        true
    }

    /// Before a group of lines that starts with this one.
    pub(crate) fn print_group_separator(&mut self, first: usize) {
        let is_adjacent = self.last.is_some_and(|last| last + 1 == first);
        if !is_adjacent
            && HAS_PRINTED.load(Ordering::Relaxed)
            && let Some(separator) = &self.opts.group_separator
        {
            let separator = self.separator(separator) + "\n";
            self.write(&separator);
        }
    }

    pub(crate) fn note_match(&self) {
        HAS_PRINTED.store(true, Ordering::Relaxed);
    }

    pub(crate) fn print_count(&mut self, count: usize) {
        let name = if self.opts.with_filename {
            self.name_and_separator(":")
        } else {
            String::new()
        };
        self.write(&format!("{name}{count}\n"));
    }

    pub(crate) fn print_name(&mut self) {
        let end = if self.opts.null_separator { "\0" } else { "\n" };
        let name = self.colored(|colors| &colors.file_name, &self.name);
        self.write(&(name + end));
    }

    fn write(&mut self, text: &str) {
        let result = self.out.write_all(&names::encode(text));
        check(result);
    }

    pub(crate) fn finish(mut self) {
        check(self.out.flush());
    }
}

/// There is no point in looking for more if nobody gets it.
fn check(result: io::Result<()>) {
    if let Err(e) = result {
        eprintln!("grep: write error: {}", describe(&e));
        process::exit(2);
    }
}

/// Without the number that Rust adds.
pub(crate) fn describe(e: &io::Error) -> String {
    let text = e.to_string();
    text.split(" (os error")
        .next()
        .unwrap_or_default()
        .to_string()
}

impl Colors {
    fn of_match(&self, is_selected: bool) -> &str {
        if is_selected {
            &self.match_in_selected
        } else {
            &self.match_in_context
        }
    }

    fn paint(&self, text: &str, matches: &[(usize, usize)], line: &str, found: &str) -> String {
        let mut result = String::new();
        let mut end = 0;
        if !found.is_empty() {
            for (from, to) in matches.iter().filter(|(from, to)| from < to) {
                if *from < end {
                    continue;
                }
                result += &self.start(line);
                result += &text[end..*from];
                result += &self.start(found);
                result += &text[*from..*to];
                result += &self.end(found);
                end = *to;
            }
        }
        // A carriage return at the end has no colour.
        let rest = text[end..].trim_end_matches('\r');
        if !rest.is_empty() {
            result += &self.start(line);
            result += rest;
            result += &self.end(line);
        }
        result + &text[end + rest.len()..]
    }
}
