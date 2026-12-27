//! systemd-escape: `src/escape/escape-tool.c`

#[macro_use(print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::process::ExitCode;

use sd_basic::path_util::{path_is_absolute, path_is_normalized, path_is_valid};
use sd_basic::unit_def::UnitType;
use sd_basic::unit_name::{
    UnitNameFlags, UnitNameMangle, unit_name_escape, unit_name_is_valid, unit_name_mangle,
    unit_name_path_escape, unit_name_path_unescape, unit_name_replace_instance, unit_name_template,
    unit_name_to_instance, unit_name_unescape,
};
use sd_basic::{Errno, Result, log_error_errno, log_warning};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

/// Longer lines are refused, like by upstream's `read_line()`.
const LONG_LINE_MAX: u64 = 1024 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Action {
    #[default]
    Escape,
    Unescape,
    Mangle,
}

#[derive(Default)]
struct Args {
    action: Action,
    suffix: Option<String>,
    template: Option<String>,
    path: bool,
    instance: bool,
    stdin: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-escape"],
    abstract_: "Escape strings for usage in systemd unit names.",
    argspec: &["STRING…", "--stdin"],
    man_pages: &["systemd-escape(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "suffix",
        "SUFFIX",
        "Unit suffix to append to escaped strings",
    ),
    option_long(
        "template",
        "TEMPLATE",
        "Insert strings as instance into template",
    ),
    option_long("stdin", "", "Read strings from standard input"),
    option_long(
        "instance",
        "",
        "With --unescape, show just the instance part",
    ),
    option("u", "unescape", "", "Unescape strings"),
    option("m", "mangle", "", "Mangle strings"),
    option(
        "p",
        "path",
        "",
        "When escaping/unescaping assume the string is a path",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<String>)>> {
    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "suffix" => {
                if UnitType::from_string(opts.arg()).is_none() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid unit suffix type \"{}\".",
                        opts.arg()
                    ));
                }
                args.suffix = Some(opts.arg().to_string());
            }
            "template" => {
                if !unit_name_is_valid(opts.arg(), UnitNameFlags::TEMPLATE) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Template name {} is not valid.",
                        opts.arg()
                    ));
                }
                args.template = Some(opts.arg().to_string());
            }
            "stdin" => args.stdin = true,
            "instance" => args.instance = true,
            "unescape" => args.action = Action::Unescape,
            "mangle" => args.action = Action::Mangle,
            "path" => args.path = true,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let complaint = if args.stdin && opts.n_args() > 0 {
        "--stdin may not be combined with arguments."
    } else if !args.stdin && opts.n_args() == 0 {
        "Not enough arguments."
    } else if args.template.is_some() && args.suffix.is_some() {
        "--suffix= and --template= may not be combined."
    } else if (args.template.is_some() || args.suffix.is_some()) && args.action == Action::Mangle {
        "--suffix= and --template= are not compatible with --mangle."
    } else if args.suffix.is_some() && args.action == Action::Unescape {
        "--suffix is not compatible with --unescape."
    } else if args.path && args.action == Action::Mangle {
        "--path may not be combined with --mangle."
    } else if args.instance && args.action != Action::Unescape {
        "--instance must be used in conjunction with --unescape."
    } else if args.instance && args.template.is_some() {
        "--instance may not be combined with --template."
    } else {
        return Ok(Some((args, opts.args())));
    };
    Err(log_error_synthetic!(Errno::EINVAL, "{complaint}"))
}

fn escape(args: &Args, input: &str) -> Result<String> {
    let mut e = if args.path {
        let e = unit_name_path_escape(input).map_err(|r| {
            // Say what is wrong with the path, if it is that.
            let problem = if r != Errno::EINVAL {
                None
            } else if !path_is_valid(input) {
                Some("a valid")
            } else if !path_is_absolute(input) {
                Some("an absolute")
            } else if !path_is_normalized(input) {
                Some("a normalized")
            } else {
                None
            };
            match problem {
                Some(p) => {
                    log_error_synthetic!(
                        r,
                        "Input '{input}' is not {p} file system path, failed to escape."
                    )
                }
                None => log_error_errno!(r, "Failed to escape string"),
            }
        })?;
        // Paths that are not normalized are fine, since unescaping gets close enough.
        if !path_is_valid(input) {
            log_warning!(
                "Input '{input}' is not a valid file system path, escaping is likely not going to be reversible."
            );
        } else if !path_is_absolute(input) {
            log_warning!(
                "Input '{input}' is not an absolute file system path, escaping is likely not going to be reversible."
            );
        }
        e
    } else {
        unit_name_escape(input)
    };

    if let Some(template) = &args.template {
        e = unit_name_replace_instance(template, &e)
            .map_err(|r| log_error_errno!(r, "Failed to replace instance"))?;
    } else if let Some(suffix) = &args.suffix {
        e = format!("{e}.{suffix}");
    }
    Ok(e)
}

fn unescape(args: &Args, input: &str) -> Result<String> {
    let mut name = input.to_string();
    if args.template.is_some() || args.instance {
        let (_, instance) = unit_name_to_instance(input)
            .map_err(|r| log_error_errno!(r, "Failed to extract instance"))?;
        name = instance.filter(|i| !i.is_empty()).ok_or_else(|| {
            log_error_synthetic!(Errno::EINVAL, "Unit {input} is missing the instance name.")
        })?;

        let template = unit_name_template(input)
            .map_err(|r| log_error_errno!(r, "Failed to extract template"))?;
        if let Some(expected) = args.template.as_ref().filter(|t| **t != template) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unit {input} template {template} does not match specified template {expected}."
            ));
        }
    }

    if args.path {
        unit_name_path_unescape(&name)
    } else {
        unit_name_unescape(&name)
    }
    .map_err(|r| log_error_errno!(r, "Failed to unescape string"))
}

fn process_one(args: &Args, input: &str) -> Result<String> {
    match args.action {
        Action::Escape => escape(args, input),
        Action::Unescape => unescape(args, input),
        Action::Mangle => unit_name_mangle(input, UnitNameMangle::empty())
            .map_err(|r| log_error_errno!(r, "Failed to mangle name")),
    }
}

fn read_line(stdin: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = Vec::new();
    let n = stdin
        .take(LONG_LINE_MAX + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| log_error_errno!(e, "Failed to read from standard input"))?;
    if n == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    } else if n as u64 > LONG_LINE_MAX {
        return Err(log_error_synthetic!(
            Errno::ENOBUFS,
            "Input line from standard input is too long, refusing."
        ));
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let Some((args, strings)) = parse_argv(argv)? else {
        return Ok(0);
    };

    if args.stdin {
        let mut stdin = std::io::stdin().lock();
        while let Some(line) = read_line(&mut stdin)? {
            println!("{}", process_one(&args, &line)?);
        }
        return Ok(0);
    }

    // What was escaped before the first failure is still printed.
    for (i, input) in strings.iter().enumerate() {
        let e = process_one(&args, input)?;
        print!("{}{e}", if i > 0 { " " } else { "" });
        let _ = std::io::stdout().flush();
    }
    println!();
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors of TEST-74-AUX-UTILS.escape.
    #[test]
    fn strings_escape_and_unescape() {
        let (escape, unescape) = (
            Args::default(),
            Args {
                action: Action::Unescape,
                ..Args::default()
            },
        );
        for (plain, escaped) in [
            ("", ""),
            ("hello", "hello"),
            ("hello-world", r"hello\x2dworld"),
            ("/this/is/a/path/a b c", r"-this-is-a-path-a\x20b\x20c"),
            ("template@🐍", r"template\x40\xf0\x9f\x90\x8d"),
        ] {
            assert_eq!(process_one(&escape, plain).as_deref(), Ok(escaped));
            assert_eq!(process_one(&unescape, escaped).as_deref(), Ok(plain));
        }
    }

    #[test]
    fn paths_escape_and_unescape() {
        let escape = Args {
            path: true,
            ..Args::default()
        };
        let unescape = Args {
            path: true,
            action: Action::Unescape,
            ..Args::default()
        };
        for (plain, escaped) in [("/", "-"), ("/hello/world", "hello-world")] {
            assert_eq!(process_one(&escape, plain).as_deref(), Ok(escaped));
            assert_eq!(process_one(&unescape, escaped).as_deref(), Ok(plain));
        }
        assert_eq!(
            process_one(&escape, "/../.././../.././foo").as_deref(),
            Ok("foo")
        );
        for bad in ["/../hello/..", ".", ".."] {
            assert_eq!(process_one(&escape, bad), Err(Errno::EINVAL), "{bad}");
        }
    }

    #[test]
    fn suffix_and_template() {
        let suffix = Args {
            suffix: Some("mount".into()),
            path: true,
            ..Args::default()
        };
        assert_eq!(
            process_one(&suffix, "/srv/my data").as_deref(),
            Ok(r"srv-my\x20data.mount")
        );

        let template = Args {
            template: Some("hello@.service".into()),
            ..Args::default()
        };
        assert_eq!(
            process_one(&template, "hello").as_deref(),
            Ok("hello@hello.service")
        );
        assert!(process_one(&template, "").is_err());

        let unescape = Args {
            action: Action::Unescape,
            ..template
        };
        assert_eq!(
            process_one(&unescape, "hello@a-b.service").as_deref(),
            Ok("a/b")
        );
        for bad in ["@hello.service", "hello@.service", "other@x.service"] {
            assert!(process_one(&unescape, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn instances_are_unescaped() {
        let args = Args {
            action: Action::Unescape,
            instance: true,
            ..Args::default()
        };
        assert_eq!(
            process_one(&args, r"hello@\x20\x20what.service").as_deref(),
            Ok("  what")
        );
        assert!(process_one(&args, "hello.service").is_err());
    }

    #[test]
    fn mangling() {
        let args = Args {
            action: Action::Mangle,
            ..Args::default()
        };
        for (plain, mangled) in [
            ("hello-world", "hello-world.service"),
            ("/mount/this", "mount-this.mount"),
            (
                "daily-existential-crisis .timer",
                r"daily-existential-crisis\x20.timer",
            ),
            (
                "trailing-whitespace.mount ",
                r"trailing-whitespace.mount\x20.service",
            ),
        ] {
            assert_eq!(process_one(&args, plain).as_deref(), Ok(mangled));
        }
        assert!(process_one(&args, "").is_err());
    }
}
