mod cli;
mod compress;
mod decompress;
mod list;
mod long_options;
mod names;
mod ops;
mod replacement;
mod sigpipe;
mod unlzw;
mod unpack;
mod util;

use std::process;

fn main() {
    sigpipe::restore();
    let opts = cli::parse_args();

    let exit_code = if opts.files.is_empty() || (opts.files.len() == 1 && opts.files[0] == "-") {
        ops::run_stdio(&opts)
    } else {
        ops::run_files(&opts)
    };

    process::exit(exit_code);
}
