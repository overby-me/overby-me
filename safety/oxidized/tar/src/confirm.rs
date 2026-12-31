//! `-w`: the user is asked about each member.

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::process;

use crate::{Args, output};

thread_local! {
    static ANSWERS: RefCell<Option<Box<dyn BufRead>>> = const { RefCell::new(None) };
}

/// Whether the user wants to `action` this one. The end of the answers says no to all that are left.
pub fn is_wanted(action: &str, name: &str, args: &Args) -> bool {
    if !args.interactive {
        return true;
    }
    output::print_text(&format!("{action} {}?", output::quoted(name)));
    let answer = ANSWERS.with_borrow_mut(|answers| {
        let answers = answers.get_or_insert_with(|| open(args));
        let mut answer = Vec::new();
        answers.read_until(b'\n', &mut answer).map(|_| answer)
    });
    let answer = answer.unwrap_or_default();
    if answer.is_empty() {
        output::print_text("\n");
    }
    answer.starts_with(b"y") || answer.starts_with(b"Y")
}

/// Standard input, unless something else comes from there.
fn open(args: &Args) -> Box<dyn BufRead> {
    if !args.uses_stdin {
        return Box::new(io::stdin().lock());
    }
    match File::open("/dev/tty") {
        Ok(terminal) => Box::new(BufReader::new(terminal)),
        Err(e) => {
            eprintln!(
                "tar: /dev/tty: Cannot open: {}",
                crate::describe_open_error(&e)
            );
            eprintln!("tar: Error is not recoverable: exiting now");
            process::exit(2);
        }
    }
}
