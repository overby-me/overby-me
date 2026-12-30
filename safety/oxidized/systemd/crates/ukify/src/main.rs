//! ukify, see the library of this crate.

sd_basic::link_shared_library!();

// For genkey only
sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4";
}

use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use sd_shared::main_func::main_function_with_positive_failure;
use ukify::{Namespace, Result, Verb};

fn run(args: Vec<OsString>) -> Result {
    let mut args = args.into_iter();
    let program = args.next().unwrap_or_default();
    let prog = Path::new(&program).file_name().unwrap_or_default();
    let Some(mut ns) = Namespace::parse(&prog.to_string_lossy(), args)? else {
        return Ok(());
    };
    ns.apply_config()?;
    ns.finalize()?;
    if ns.summary {
        sd_basic::println!("{}", ukify::summary(&ns));
        return Ok(());
    }
    match ns.verb {
        Verb::Build => {
            ns.check_inputs()?;
            ukify::make_uki(&mut ns)
        }
        Verb::Genkey => {
            ukify::check_cert_and_keys_nonexistent(&ns)?;
            ukify::generate_keys(&ns)
        }
        Verb::Inspect => ukify::inspect_sections(&ns),
    }
}

fn main() -> ExitCode {
    main_function_with_positive_failure(|args| {
        Ok(match run(args) {
            Ok(()) => 0,
            Err(e) => {
                sd_basic::eprintln!("{e}");
                e.exit_status().into()
            }
        })
    })
}
