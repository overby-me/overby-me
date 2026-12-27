//! 30-systemd-environment-d-generator: `src/environment-d-generator/environment-d-generator.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::env_file::merge_env_file;
use sd_basic::escape::{ShellEscapeFlags, shell_maybe_quote};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

fn environment_dirs() -> Result<Vec<String>> {
    let mut dirs = conf_paths("environment.d");
    dirs.insert(
        0,
        sd_path_lookup(SdPath::UserConfiguration, Some("environment.d"))?,
    );
    log_debug!(
        "Looking for environment.d files in (higher priority first):\n\t{}",
        dirs.join("\n\t")
    );
    Ok(dirs)
}

fn load_and_print() -> Result {
    let dirs = environment_dirs()?;
    let files = conf_files_list_strv(Some(".conf"), None, ConfFilesFlags::WARN, &dirs)?;

    let mut env = Vec::new();
    for i in &files {
        log_debug!("Reading {i}{}", glyph(Glyph::Ellipsis));
        // Whatever a broken file contains up to the error is better than nothing.
        if merge_env_file(&mut env, i) == Err(Errno::ENOMEM) {
            return Err(Errno::ENOMEM);
        }
    }

    for (name, value) in env.iter().filter_map(|i| i.split_once('=')) {
        println!(
            "{name}={}",
            shell_maybe_quote(value, ShellEscapeFlags::empty())
        );
    }
    Ok(())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if argv.len() > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    load_and_print()
        .map_err(|e| log_error_errno!(e, "Failed to load environment.d"))
        .map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}
