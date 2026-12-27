//! What the programs have in common that only serve Varlink clients: `parse_argv()` of `src/report/*-server.c`.

use std::ffi::OsString;

use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::Cli;
use sd_varlink::InvocationFlags;
use sd_varlink::json::FormatFlags;

pub const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

/// Returns whether to serve clients.
pub fn parse_argv(cli: &Cli<()>, argv: Vec<OsString>) -> Result<bool> {
    let mut opts = cli.option_parser(argv);
    if let Some(option) = opts.option_parse()? {
        match option {
            "help" => {
                cli.command_print_help(None)?;
            }
            "version" => sd_shared::build::version(),
            "introspect-cli" => {
                cli.introspect_cli(FormatFlags::OFF)?;
            }
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
        return Ok(false);
    }
    if !opts.args().is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program takes no arguments."
        ));
    }
    let varlink = sd_varlink::invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    if !varlink {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program can only run as a Varlink service."
        ));
    }
    Ok(true)
}
