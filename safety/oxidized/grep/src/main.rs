mod args;
mod files;
mod glob;
mod grep;
mod long_options;
mod matcher;
mod names;
mod posix;
mod print;
mod sigpipe;

use std::process;

use args::parse_args;
use files::search_files;
use matcher::build_matcher;

fn main() {
    sigpipe::restore();
    let opts = parse_args();
    let matcher = build_matcher(&opts);
    // Nothing can be found then, so nothing is read either.
    let is_futile = opts.max_count == Some(0)
        || opts.invert_match
            && !opts.word_regexp
            && !opts.line_regexp
            && opts.patterns.iter().any(String::is_empty);
    if is_futile && !opts.files_without_match {
        process::exit(1);
    }
    let (mut has_match, mut had_error) = (false, false);
    search_files(&opts, &matcher, |outcome| {
        has_match |= outcome.has_match;
        had_error |= outcome.had_error;
        !(opts.quiet && has_match)
    });
    // With `-q` a match counts more than an error.
    process::exit(match (has_match, had_error) {
        (true, true) if opts.quiet => 0,
        (_, true) => 2,
        (true, false) => 0,
        (false, false) => 1,
    });
}
