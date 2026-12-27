//! `src/home/test-homectl-prompts.c`: the prompts of homectl on their own.

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

#[path = "../homectl_prompts.rs"]
mod homectl_prompts;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_basic::{Result, log_info};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use homectl_prompts::{prompt_groups, prompt_shell};

const NO_FLAGS: VerbFlags = VerbFlags::empty();

static CLI: Cli<()> = Cli {
    items: &[
        command(CommandDescription {
            names: &["test-homectl-prompts"],
            abstract_: "Exercise homectl prompt functions in isolation.",
            ..CommandDescription::EMPTY
        }),
        verb(
            verb_groups,
            "groups",
            &["[USER]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Select groups",
        ),
        verb(
            verb_shell,
            "shell",
            &["[USER]"],
            VERB_ANY,
            2,
            NO_FLAGS,
            "Select shell",
        ),
    ],
    options: &[HELP, INTROSPECT_CLI],
};

fn username(args: &[String]) -> &str {
    args.get(1).map_or("test", String::as_str)
}

fn verb_groups(args: &[String], _: usize, (): &mut ()) -> Result<i32> {
    let username = username(args);
    log_info!(
        "groups: {username} → {}",
        prompt_groups(username)?.join(", ")
    );
    Ok(0)
}

fn verb_shell(args: &[String], _: usize, (): &mut ()) -> Result<i32> {
    let username = username(args);
    let shell = prompt_shell(username)?;
    log_info!(
        "shell: {username} → {}",
        shell.as_deref().unwrap_or("(null)")
    );
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    log_set_max_level(LOG_DEBUG);
    let mut opts = CLI.option_parser(argv);
    if let Some(option) = opts.option_parse()? {
        return match option {
            "help" => CLI.command_print_help(None),
            _ => CLI.introspect_cli(FormatFlags::OFF),
        };
    }
    CLI.dispatch_verb(&opts.args(), &mut ())
}

fn main() -> ExitCode {
    main_function(run)
}
