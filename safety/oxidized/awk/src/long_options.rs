//! The rules of getopt_long(3) for long options, for argument parsers that only know `--name` and `--name=value`.
//! The ports of grep, sed, awk, tar, gzip and xz have the same copy of this file.

use std::process;

pub struct LongOptions {
    pub program: &'static str,
    /// Names, with `=` at the end if there has to be a value and with `=?` if there can be one.
    pub names: &'static [&'static str],
    /// Short options that have a value. If that is the next argument, it is not an option, whatever it looks like.
    pub short_with_value: &'static str,
    /// For programs that take everything after the first operand as operands.
    pub in_order: bool,
    /// Exit status after a mistake.
    pub failure: i32,
}

impl LongOptions {
    /// Writes each option out: a part of a name is enough if no other one starts like that, and a value may be the next
    /// argument.
    pub fn complete(&self, args: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut complete = Vec::new();
        let mut rest = args.into_iter();
        while let Some(arg) = rest.next() {
            if arg == "--" {
                complete.push(arg);
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                complete.push(self.complete_one(long, &mut rest));
                continue;
            }
            let short = arg.strip_prefix('-').unwrap_or_default();
            let value_follows = short
                .find(|c| self.short_with_value.contains(c))
                .is_some_and(|at| at + 1 == short.len());
            let is_operand = short.is_empty();
            complete.push(arg);
            if value_follows {
                complete.extend(rest.next());
            } else if is_operand && self.in_order {
                break;
            }
        }
        complete.extend(rest);
        complete
    }

    fn complete_one(&self, long: &str, rest: &mut impl Iterator<Item = String>) -> String {
        let (name, value) = match long.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (long, None),
        };
        let bare = |option: &str| option.trim_end_matches(['=', '?']).to_string();
        let possible: Vec<&str> = self
            .names
            .iter()
            .copied()
            .filter(|option| option.starts_with(name))
            .collect();
        let exact = possible.iter().copied().find(|option| bare(option) == name);
        let option = match (exact, possible.as_slice()) {
            (Some(option), _) => option,
            (None, &[option]) => option,
            (None, []) => self.fail(&format!("unrecognized option '--{name}'")),
            // Either name will do.
            (None, ["color=?", "colour=?"]) => "color=?",
            (None, several) => {
                let names: Vec<String> =
                    several.iter().map(|o| format!("'--{}'", bare(o))).collect();
                self.fail(&format!(
                    "option '--{name}' is ambiguous; possibilities: {}",
                    names.join(" ")
                ))
            }
        };
        let name = bare(option);
        let value =
            match value {
                Some(_) if !option.contains('=') => {
                    self.fail(&format!("option '--{name}' doesn't allow an argument"))
                }
                None if option.ends_with('=') => Some(rest.next().unwrap_or_else(|| {
                    self.fail(&format!("option '--{name}' requires an argument"))
                })),
                value => value,
            };
        match value {
            Some(value) => format!("--{name}={value}"),
            None => format!("--{name}"),
        }
    }

    fn fail(&self, message: &str) -> ! {
        eprintln!(
            "{0}: {message}\nTry '{0} --help' for more information.",
            self.program
        );
        process::exit(self.failure)
    }
}
