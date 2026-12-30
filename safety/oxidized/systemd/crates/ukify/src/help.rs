//! The help, laid out like that of Python's argparse.

use std::os::fd::{AsFd, BorrowedFd};

use sd_basic::env_util::getenv;
use sd_basic::terminal_util::columns;
use sd_shared::pager::{PagerFlags, pager_open};

use crate::config;
use crate::items::{Action, ITEMS, Item};

/// Where the texts begin, if there is room for them
const HELP_POSITION: usize = 24;
const INDENT: usize = 2;

fn is_dumb() -> bool {
    let is_terminal = |fd: BorrowedFd<'_>| nix::unistd::isatty(fd) == Ok(true);
    !is_terminal(sd_basic::stdio::stdout().as_fd())
        || !is_terminal(std::io::stderr().as_fd())
        || getenv("TERM").is_some_and(|t| t == "dumb")
        || getenv("NO_COLOR").is_some_and(|c| !c.is_empty())
}

fn width(s: &str) -> usize {
    s.chars().count()
}

/// The words, and the parts of those that have a hyphen between letters
fn pieces(text: &str) -> Vec<(&str, bool)> {
    let mut pieces = Vec::new();
    for word in text.split_whitespace() {
        let mut start = 0;
        let mut first = true;
        for (at, _) in word.match_indices('-') {
            let letters = |mut s: Box<dyn Iterator<Item = char> + '_>| {
                s.next().is_some_and(char::is_alphabetic)
                    && s.next().is_some_and(char::is_alphabetic)
            };
            if letters(Box::new(word[..at].chars().rev()))
                && letters(Box::new(word[at + 1..].chars()))
            {
                pieces.push((&word[start..=at], first));
                first = false;
                start = at + 1;
            }
        }
        pieces.push((&word[start..], first));
    }
    pieces
}

fn wrap(text: &str, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for (piece, new_word) in pieces(text) {
        match lines.last_mut() {
            Some(line) if width(line) + usize::from(new_word) + width(piece) <= max => {
                if new_word {
                    line.push(' ');
                }
                line.push_str(piece);
            }
            _ => lines.push(piece.into()),
        }
    }
    lines
}

fn invocation(item: &Item) -> String {
    let names = item.names.join(", ");
    if !matches!(item.action, Action::Value(_)) {
        return names;
    }
    // Only what the user cannot guess is named instead of the choices.
    if item.metavar.is_empty() {
        format!("{names} {{{}}}", item.choices.join(","))
    } else {
        format!("{names} {}", item.metavar)
    }
}

fn format_help(columns: usize, bold: &str, normal: &str) -> String {
    let columns = columns.saturating_sub(2);
    let position = HELP_POSITION.min(columns.saturating_sub(20).max(2 * INDENT));
    let mut out = format!(
        "usage: 
  ukify {bold}build{normal} [--linux=LINUX] [--initrd=INITRD] [options…]
  ukify {bold}genkey{normal} [options…]
  ukify {bold}inspect{normal} FILE… [options…]

Build and sign Unified Kernel Images

options:
"
    );
    for item in ITEMS {
        let mut line = format!("  {}", invocation(item));
        let mut help = wrap(item.help, columns.saturating_sub(position).max(11)).into_iter();
        if width(&line) + INDENT <= position
            && let Some(first) = help.next()
        {
            line.push_str(&" ".repeat(position - width(&line)));
            line.push_str(&first);
        }
        out.push_str(&line);
        out.push('\n');
        for line in help {
            out.push_str(&format!("{}{line}\n", " ".repeat(position)));
        }
    }
    out.push_str("\nconfig file:");
    for line in config::example() {
        out.push_str(&format!("\n  {line}"));
    }
    out.push('\n');
    out
}

pub(crate) fn show() {
    let (bold, normal) = if is_dumb() {
        ("", "")
    } else {
        ("\x1b[0;1;39m", "\x1b[0m")
    };
    let text = format_help(columns() as usize, bold, normal);
    pager_open(PagerFlags::empty());
    print!("{text}");
}
