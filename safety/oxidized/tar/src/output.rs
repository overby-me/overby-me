//! What tar prints. Its names come in the form of names.rs, and so its own `println!` and `eprintln!` are here.

use std::io::{self, Write};
use std::process;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::names;

macro_rules! println {
    () => { $crate::output::print_line("") };
    ($($arg:tt)*) => { $crate::output::print_line(&format!($($arg)*)) };
}

/// A name in a message has no strange bytes in any style of `--quoting-style`.
macro_rules! eprintln {
    ($($arg:tt)*) => { std::eprintln!("{}", $crate::output::without_raw_bytes(&format!($($arg)*))) };
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Literal,
    /// As in a string of C.
    C,
    /// The same without the quotes around it.
    Escape,
}

static STYLE: OnceLock<Style> = OnceLock::new();
static HAS_REPORTED: AtomicBool = AtomicBool::new(false);

/// A message about something that is missing in the archive now, which `has_reported` tells the end of the program.
pub fn report(problem: &str) {
    eprintln!("tar: {problem}");
    HAS_REPORTED.store(true, Ordering::Relaxed);
}

pub fn has_reported() -> bool {
    HAS_REPORTED.load(Ordering::Relaxed)
}

/// False if it is not one of those that this port has.
pub fn set_style(name: &str) -> bool {
    let style = match name {
        "literal" => Style::Literal,
        "c" => Style::C,
        "escape" => Style::Escape,
        _ => return false,
    };
    STYLE.set(style).is_ok()
}

pub fn print_line(line: &str) {
    let line = [&names::encode(line)[..], b"\n"].concat();
    if io::stdout().write_all(&line).is_err() {
        eprintln!("tar: stdout: write error");
        process::exit(2);
    }
}

/// Without the end of a line.
pub fn print_text(text: &str) {
    let mut output = io::stdout().lock();
    if output
        .write_all(&names::encode(text))
        .and_then(|()| output.flush())
        .is_err()
    {
        eprintln!("tar: stdout: write error");
        process::exit(2);
    }
}

pub fn warn(problem: &str) {
    eprintln!("tar: warning: {problem}");
}

/// A name as it is in a list.
pub fn listed(name: &str) -> String {
    match STYLE.get().unwrap_or(&Style::Escape) {
        Style::Literal => name.to_string(),
        Style::Escape => escaped(name, ""),
        Style::C => format!("\"{}\"", escaped(name, "\"")),
    }
}

/// A name in a sentence.
pub fn quoted(name: &str) -> String {
    let (start, end) = if names::is_utf8_locale() {
        ('‘', '’')
    } else {
        ('\'', '\'')
    };
    format!("{start}{}{end}", listed(name))
}

pub fn without_raw_bytes(text: &str) -> String {
    if names::has_raw_bytes(text) {
        let octal = |c: char| names::has_raw_bytes(c.encode_utf8(&mut [0; 4]));
        text.chars()
            .map(|c| if octal(c) { in_octal(c) } else { c.to_string() })
            .collect()
    } else {
        text.to_string()
    }
}

fn escaped(name: &str, special: &str) -> String {
    let mut text = String::with_capacity(name.len());
    for c in name.chars() {
        let letter = match c {
            '\x07' => 'a',
            '\x08' => 'b',
            '\x0c' => 'f',
            '\n' => 'n',
            '\r' => 'r',
            '\t' => 't',
            '\x0b' => 'v',
            c if c == '\\' || special.contains(c) => c,
            _ => {
                let is_shown = !c.is_control()
                    && (c.is_ascii() || names::is_utf8_locale())
                    && !names::has_raw_bytes(c.encode_utf8(&mut [0; 4]));
                if is_shown {
                    text.push(c);
                } else {
                    text += &in_octal(c);
                }
                continue;
            }
        };
        text.extend(['\\', letter]);
    }
    text
}

fn in_octal(c: char) -> String {
    let bytes = names::encode(c.encode_utf8(&mut [0; 4]));
    bytes.iter().map(|byte| format!("\\{byte:03o}")).collect()
}
