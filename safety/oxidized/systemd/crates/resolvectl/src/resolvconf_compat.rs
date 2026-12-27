//! `src/resolve/resolvconf-compat.c`: the command line of the resolvconf(8) of various distributions and of openresolv.

use std::ffi::OsString;

use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::log::{LOG_DEBUG, SyntaxLocation};
use sd_basic::string_util::first_word;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_syntax};
use sd_shared::build::version;
use sd_shared::log_error_synthetic;
use sd_shared::options::{
    HELP, INTROSPECT_CLI, Opt, VERSION, option_long, option_namespace, option_short,
};
use sd_shared::verbs::CommandDescription;
use sd_varlink::json::FormatFlags;

use crate::{CLI, Context, ExecutionMode};

pub const COMMAND: CommandDescription = CommandDescription {
    names: &["resolvconf"],
    abstract_: "Register DNS server and domain configuration with systemd-resolved.",
    argspec: &["-a INTERFACE <FILE", "-d INTERFACE"],
    footer: "This is a compatibility alias for the resolvectl(1) tool, providing native \
        command line compatibility with the resolvconf(8) tool of various Linux \
        distributions and BSD systems. Some options supported by other implementations \
        are not supported and are ignored: -m, -u. Various options supported by other \
        implementations are not supported and will cause the invocation to fail: \
        -I, -i, -l, -R, -r, -v, -V, --enable-updates, --disable-updates, \
        --updates-are-enabled.",
    man_pages: &["resolvectl(1)"],
    option_namespace: Some("resolvconf"),
    ..CommandDescription::EMPTY
};

pub const OPTIONS: &[Opt] = &[
    option_namespace("resolvconf"),
    HELP,
    VERSION,
    option_short("a", "", "Register per-interface DNS server and domain data"),
    option_short(
        "d",
        "",
        "Unregister per-interface DNS server and domain data",
    ),
    option_short("p", "", "Do not use this interface as default route"),
    option_short("f", "", "Ignore if specified interface does not exist"),
    // This and -p are inventions of openresolv, as are -m and those that are not supported.
    option_short("x", "", "Send DNS traffic preferably over this interface"),
    option_short("m", "ARG", ""),
    option_short("u", "", ""),
    option_short("I", "", ""),
    option_short("i", "ARG", ""),
    option_short("l", "ARG", ""),
    option_short("R", "", ""),
    option_short("r", "ARG", ""),
    option_short("v", "", ""),
    option_short("V", "", ""),
    // These are Debian's.
    option_long("enable-updates", "", ""),
    option_long("disable-updates", "", ""),
    option_long("updates-are-enabled", "", ""),
    INTROSPECT_CLI,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupType {
    Regular,
    Private,
    Exclusive,
}

fn extract_words(string: &str, flags: ExtractFlags, words: &mut Vec<String>) -> Result {
    let mut string = Some(string);
    while let Some(word) = extract_first_word(&mut string, None, flags)? {
        words.push(word);
    }
    Ok(())
}

fn parse_nameserver(c: &mut Context, string: &str) -> Result {
    extract_words(string, ExtractFlags::empty(), &mut c.set_dns)
}

fn parse_search_domain(c: &mut Context, string: &str) -> Result {
    extract_words(string, ExtractFlags::UNQUOTE, &mut c.set_domain)
}

fn parse_stdin(
    c: &mut Context,
    input: &mut dyn std::io::BufRead,
    lookup_type: LookupType,
) -> Result {
    let mut n = 0;
    while let Some(line) = read_stripped_line(input, LONG_LINE_MAX)
        .map_err(|e| log_error_errno!(e, "Failed to read from stdin"))?
    {
        n += 1;
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }

        if let Some(a) = first_word(&line, "nameserver") {
            parse_nameserver(c, a)
                .map_err(|e| log_error_errno!(e, "Failed to parse resolv.conf nameserver line"))?;
            continue;
        }

        if let Some(a) = first_word(&line, "domain").or_else(|| first_word(&line, "search")) {
            parse_search_domain(c, a).map_err(|e| {
                log_error_errno!(e, "Failed to parse resolv.conf domain/search line")
            })?;
            continue;
        }

        let at = SyntaxLocation {
            config_file: Some("stdin"),
            config_line: n,
            unit: None,
        };
        log_syntax!(at, LOG_DEBUG, "Ignoring resolv.conf line: {line}");
    }

    match lookup_type {
        LookupType::Regular => {}
        LookupType::Private => c.disable_default_route = true,
        // Names without a suffix are preferably routed to this interface, which is about what the original -x does.
        LookupType::Exclusive => c.set_domain.push("~.".into()),
    }

    if c.set_dns.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No DNS servers specified, refusing operation."
        ));
    }
    if c.set_domain.is_empty() {
        // Clears those that there are.
        c.set_domain.push(String::new());
    }
    Ok(())
}

/// False if there is nothing left to do.
pub fn resolvconf_parse_argv(argv: Vec<OsString>, c: &mut Context) -> Result<bool> {
    let mut lookup_type = LookupType::Regular;
    // As openresolv does.
    if std::env::var_os("IF_EXCLUSIVE").is_some() {
        lookup_type = LookupType::Exclusive;
    }
    if std::env::var_os("IF_PRIVATE").is_some() {
        lookup_type = LookupType::Private;
    }

    let mut mode = None;
    let mut opts = CLI.option_parser(argv).namespace("resolvconf");
    while let Some(option) = opts.option_parse()? {
        match option {
            "help" => {
                return CLI
                    .command_print_help_name("resolvconf", None)
                    .map(|_| false);
            }
            "version" => {
                version();
                return Ok(false);
            }
            "a" => mode = Some(ExecutionMode::SetLink),
            "d" => mode = Some(ExecutionMode::RevertLink),
            "p" => lookup_type = LookupType::Private,
            "f" => c.ifindex_permissive = true,
            "x" => lookup_type = LookupType::Exclusive,
            "m" => log_debug!("Switch -{option} ignored."),
            // It should update all subscribers, and there are none.
            "u" => {
                log_info!("Switch -{option} ignored.");
                return Ok(false);
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| false),
            "enable-updates" | "disable-updates" | "updates-are-enabled" => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Switch --{option} not supported."
                ));
            }
            _ => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Switch -{option} not supported."
                ));
            }
        }
    }

    c.mode = mode.ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Expected either -a or -d on the command line."
        )
    })?;

    let [interface] = &opts.args()[..] else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected interface name as argument."
        ));
    };
    if !c.ifname_mangle_full(interface, true)? {
        return Ok(false);
    }

    if c.mode == ExecutionMode::SetLink {
        parse_stdin(c, &mut std::io::stdin().lock(), lookup_type)?;
    }
    Ok(true)
}

#[cfg(test)]
#[path = "tests/resolvconf_compat.rs"]
mod tests;
