//! The program. All that it does is in the library beside it.

mod sigpipe;

use std::io;
use std::process;

use oxidized_xz::cli::{describe, parse_args};
use oxidized_xz::list::list_files;
use oxidized_xz::names;
use oxidized_xz::options::{Mode, Options};
use oxidized_xz::processor::{Outcome, process_file, process_standard_input};

/// Exit statuses.
const FAILURE: i32 = 1;
const WARNING: i32 = 2;

fn main() {
    sigpipe::restore();
    let mut options = parse_args();
    let packing = options.packing();
    if options.mode == Mode::Compress
        && let Err(problem) = &packing
    {
        eprintln!("xz: {problem}");
        process::exit(FAILURE);
    }

    if options.mode == Mode::List {
        let status = match list_files(&options, &mut io::stdout().lock()) {
            Ok(true) => 0,
            Ok(false) => FAILURE,
            Err(e) => {
                report(&options, "(stdout)", &e);
                FAILURE
            }
        };
        process::exit(status);
    }

    if options.files.is_empty() {
        options.files.push("-".to_string());
    }
    let mut status = 0;
    for file in &options.files {
        let (name, result) = match &file[..] {
            "-" => ("(stdin)".to_string(), process_standard_input(&options)),
            file => (names::printable(file), process_file(file, &options)),
        };
        match result {
            Ok(Outcome::Done) => {}
            Ok(Outcome::Warned) if options.no_warn || status == FAILURE => {}
            Ok(Outcome::Warned) => status = WARNING,
            Err(e) => {
                report(&options, &name, &e);
                status = FAILURE;
            }
        }
    }
    process::exit(status);
}

fn report(options: &Options, name: &str, e: &io::Error) {
    if options.quiet < 2 {
        eprintln!("xz: {name}: {}", describe(e));
    }
}
