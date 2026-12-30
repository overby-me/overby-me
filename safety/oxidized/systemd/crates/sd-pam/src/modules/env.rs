//! `pam_env.c`: variables from /etc/security/pam_env.conf and /etc/environment.

use std::ffi::{CString, c_int};
use std::io::Read;
use std::path::{Path, PathBuf};

use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE};
use sd_basic::pam_util::*;

use super::{Call, account, or_vendor};
use crate::config::Lines;
use crate::dispatch::Choice;
use crate::modutil::AsUser;

struct Options {
    debug: bool,
    conf_file: Option<PathBuf>,
    env_file: Option<PathBuf>,
    read_env: bool,
    user_env_file: String,
    user_read_env: bool,
}

/// `atoi()`
fn is_not_zero(s: &str) -> bool {
    super::strtol(s, 10).0 as c_int != 0
}

fn parse_args(call: &Call) -> Options {
    let mut o = Options {
        debug: false,
        conf_file: None,
        env_file: None,
        read_env: true,
        user_env_file: ".pam_environment".to_owned(),
        user_read_env: false,
    };
    for arg in call.args() {
        let (key, value) = arg.split_once('=').unwrap_or((&arg, ""));
        let has_value = key.len() < arg.len();
        match key {
            "debug" if !has_value => o.debug = true,
            "conffile" | "envfile" | "user_envfile" if has_value && value.is_empty() => {
                let message = format!("{key}= specification missing argument - ignored");
                call.log(LOG_ERR, &message);
            }
            "conffile" if has_value => o.conf_file = Some(value.into()),
            "envfile" if has_value => o.env_file = Some(value.into()),
            "user_envfile" if has_value => value.clone_into(&mut o.user_env_file),
            "readenv" if has_value => o.read_env = is_not_zero(value),
            "user_readenv" if has_value => o.user_read_env = is_not_zero(value),
            _ => call.log(LOG_ERR, &format!("unknown option: {arg}")),
        }
    }
    if o.user_read_env {
        call.log(LOG_DEBUG, "deprecated reading of user environment enabled");
    }
    o
}

/// `read_file()`: a line that goes on is put together without a blank, and one that never ends is the end of the file.
fn read_file(call: &Call, path: &Path) -> Result<Vec<Vec<u8>>, c_int> {
    let Ok(mut file) = std::fs::File::open(path) else {
        call.log(
            LOG_ERR,
            &format!("Unable to open env file: {}", path.display()),
        );
        return Err(PAM_IGNORE);
    };
    let mut contents = Vec::new();
    #[expect(
        clippy::verbose_file_reads,
        reason = "a file that is there but cannot be read is another error"
    )]
    file.read_to_end(&mut contents).map_err(|_e| PAM_ABORT)?;
    let mut lines = Lines::new(&contents, None);
    let mut list = Vec::new();
    while let Ok(Some(line)) = lines.next() {
        list.push(line);
    }
    Ok(list)
}

/// The value of an option, `None` if there is none.
#[derive(Default)]
struct Variable {
    name: Vec<u8>,
    default: Option<Vec<u8>>,
    replacement: Option<Vec<u8>>,
}

fn lossy(b: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(b)
}

fn blank(c: &u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n')
}

/// `_parse_line()`: `NAME DEFAULT=value OVERRIDE="value"`, `None` for a line to leave out.
fn parse_line(call: &Call, line: &[u8]) -> Option<Variable> {
    let ignore = |message: &str| {
        call.log(LOG_ERR, message);
        None
    };
    let end = line.iter().position(blank).unwrap_or(line.len());
    let (name, mut rest) = line.split_at(end);
    let mut v = Variable {
        name: name.to_vec(),
        ..Variable::default()
    };
    // Each pair of quotes also makes a later empty value without quotes one that counts, as in C.
    let mut quoted = 0;
    loop {
        let blanks = rest
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t'))
            .count();
        if blanks == 0 {
            return Some(v);
        }
        rest = &rest[blanks..];
        let (target, after) = if let Some(r) = rest.strip_prefix(b"DEFAULT=") {
            (&mut v.default, r)
        } else if let Some(r) = rest.strip_prefix(b"OVERRIDE=") {
            (&mut v.replacement, r)
        } else {
            return ignore(&format!(
                "Unrecognized Option: {} - ignoring line",
                lossy(rest)
            ));
        };
        let value;
        if let Some(inner) = after.strip_prefix(b"\"") {
            let Some(end) = inner.iter().position(|c| *c == b'"') else {
                return ignore(&format!("Unterminated quoted string: {}", lossy(after)));
            };
            value = &inner[..end];
            rest = &inner[end + 1..];
            if rest.first().is_some_and(|c| !blank(c)) {
                let message = format!("Quotes must cover the entire string: <{}>", lossy(inner));
                return ignore(&message);
            }
            quoted += 1;
        } else {
            let end = after.iter().position(blank).unwrap_or(after.len());
            (value, rest) = after.split_at(end);
        }
        if !value.is_empty() {
            *target = Some(value.to_vec());
        } else if quoted > 0 {
            quoted -= 1;
            *target = Some(Vec::new());
        }
    }
}

/// `_pam_get_item_byname()`
fn item_by_name(call: &Call, name: &[u8]) -> Option<String> {
    let item = match name {
        b"PAM_USER" | b"HOME" | b"SHELL" => PAM_USER,
        b"PAM_USER_PROMPT" => PAM_USER_PROMPT,
        b"PAM_TTY" => PAM_TTY,
        b"PAM_RUSER" => PAM_RUSER,
        b"PAM_RHOST" => PAM_RHOST,
        _ => {
            call.log(LOG_ERR, &format!("Unknown PAM_ITEM: <{}>", lossy(name)));
            return None;
        }
    };
    let value = call.handle.item_text(item)?;
    if !matches!(name, b"HOME" | b"SHELL") {
        return Some(value);
    }
    let Some(user) = account(&value) else {
        call.log(LOG_ERR, "No such user!?");
        return None;
    };
    Some(if name == b"SHELL" {
        user.shell
    } else {
        user.dir
    })
}

/// `_expand_arg()`: `${VARIABLE}` and `@{ITEM}`, and a backslash in front of what shall be left alone.
fn expand(call: &Call, value: &[u8]) -> Result<Vec<u8>, c_int> {
    let mut expanded = Vec::new();
    let mut rest = value;
    while let Some((&c, after)) = rest.split_first() {
        match c {
            b'\\' => {
                rest = after;
                match after.first() {
                    Some(c @ (b'$' | b'@' | b'\\')) => {
                        expanded.push(*c);
                        rest = &after[1..];
                    }
                    Some(c) => call.log(
                        LOG_ERR,
                        &format!(
                            "Unrecognized escaped character: <{}> - ignoring",
                            lossy(&[*c])
                        ),
                    ),
                    None => call.log(LOG_ERR, "Ignoring backslash at end of string"),
                }
            }
            b'$' | b'@' => {
                let Some(inner) = after.strip_prefix(b"{") else {
                    let message = format!(
                        "Expandable variables must be wrapped in {{}} <{}> - ignoring",
                        lossy(rest)
                    );
                    call.log(LOG_ERR, &message);
                    expanded.push(c);
                    rest = after;
                    continue;
                };
                let Some(end) = inner.iter().position(|c| *c == b'}') else {
                    let message = format!("Unterminated expandable variable: <{}>", lossy(rest));
                    call.log(LOG_ERR, &message);
                    return Err(PAM_ABORT);
                };
                let name = &inner[..end];
                rest = &inner[end + 1..];
                if c == b'@' {
                    expanded.extend(item_by_name(call, name).unwrap_or_default().into_bytes());
                } else {
                    expanded.extend(call.handle.variable(name).unwrap_or_default());
                }
            }
            c => {
                expanded.push(c);
                rest = after;
            }
        }
    }
    Ok(expanded)
}

fn putenv(call: &Call, assignment: &[u8]) -> c_int {
    // There are no NUL bytes in lines.
    CString::new(assignment).map_or(PAM_BUF_ERR, |a| call.handle.putenv(&a))
}

/// `_check_var()` and what follows from it.
fn apply(call: &Call, debug: bool, v: &Variable) -> c_int {
    let expand = |value: &Option<Vec<u8>>| value.as_ref().map(|v| expand(call, v)).transpose();
    let (default, replacement) =
        match expand(&v.default).and_then(|d| Ok((d, expand(&v.replacement)?))) {
            Ok(values) => values,
            Err(e) => return e,
        };
    let Some(value) = replacement.filter(|r| !r.is_empty()).or(default) else {
        if debug {
            call.log(
                LOG_DEBUG,
                &format!("remove variable \"{}\"", lossy(&v.name)),
            );
        }
        return putenv(call, &v.name);
    };
    let assignment = [&v.name[..], b"=", &value].concat();
    let r = putenv(call, &assignment);
    if debug {
        call.log(
            LOG_DEBUG,
            &format!("pam_putenv(\"{}\")", lossy(&assignment)),
        );
    }
    r
}

/// `_parse_config_file()`. It is the last line that decides about the result, unless an error ends it all.
fn parse_config_file(call: &Call, debug: bool, file: Option<&Path>) -> Result<(), c_int> {
    let file = file.map_or_else(|| call.settings("pam_env.conf"), Path::to_owned);
    let mut good = true;
    for line in read_file(call, &file)? {
        good = match parse_line(call, &line) {
            None => false,
            Some(v) => match apply(call, debug, &v) {
                PAM_SUCCESS => true,
                PAM_BAD_ITEM => false,
                _ => return Err(PAM_ABORT),
            },
        };
    }
    if good { Ok(()) } else { Err(PAM_ABORT) }
}

/// Takes away the quotes around the value, and what is in front of a value that begins with one.
fn unquote(line: &[u8]) -> Vec<u8> {
    let quote = |c: &u8| matches!(c, b'"' | b'\'');
    let Some(at) = line.iter().position(|c| *c == b'=').map(|i| i + 1) else {
        return line.to_vec();
    };
    let (name, value) = line.split_at(at);
    let Some(inner) = value
        .strip_prefix(b"\"")
        .or_else(|| value.strip_prefix(b"'"))
    else {
        return line.to_vec();
    };
    // Others stay, but not the one at the end.
    let inner = match inner.split_last() {
        Some((last, before)) if quote(last) => before,
        _ => inner,
    };
    [name, inner].concat()
}

/// `_parse_env_file()`: lines like those of a shell, without most of what a shell does with them.
fn parse_env_file(call: &Call, debug: bool, file: Option<&Path>) -> Result<(), c_int> {
    let file = file.unwrap_or(Path::new("/etc/environment")).to_owned();
    let vendor = &call.handle.directories.vendor;
    let file = or_vendor(file, vendor.as_ref().map(|v| v.join("environment")));
    let lines = match read_file(call, &file) {
        Err(PAM_IGNORE) => return Ok(()),
        r => r?,
    };
    for line in lines {
        let start = line.iter().position(|c| !blank(c)).unwrap_or(line.len());
        let line = &line[start..];
        let line = line.strip_prefix(b"export ").unwrap_or(line);
        let line = line.split(|c| *c == b'\n').next().unwrap_or_default();
        let ignore = |what: &str| {
            let message = format!("{what} '{}' in {}', ignoring", lossy(line), file.display());
            call.log(LOG_ERR, &message);
        };
        if line.first() == Some(&b'=') {
            ignore("missing key name");
            continue;
        }
        let name = line.split(|c| *c == b'=').next().unwrap_or_default();
        if name
            .iter()
            .any(|c| !c.is_ascii_alphanumeric() && *c != b'_')
        {
            ignore("non-alphanumeric key");
            continue;
        }
        let assignment = unquote(line);
        if name.len() == assignment.len() && call.handle.variable(name).is_none() {
            continue;
        }
        match putenv(call, &assignment) {
            PAM_SUCCESS => {}
            e => return Err(e),
        }
        if debug {
            call.log(
                LOG_DEBUG,
                &format!("pam_putenv(\"{}\")", lossy(&assignment)),
            );
        }
    }
    Ok(())
}

pub(super) fn run(call: &Call) -> Result<(), c_int> {
    match call.choice {
        Choice::CloseSession => return Ok(()),
        Choice::Account => {
            call.log(LOG_NOTICE, "pam_sm_acct_mgmt called inappropriately");
            return Err(PAM_SERVICE_ERR);
        }
        Choice::SetCred | Choice::OpenSession => {}
    }
    let o = parse_args(call);
    parse_config_file(call, o.debug, o.conf_file.as_deref())?;
    if o.read_env {
        parse_env_file(call, o.debug, o.env_file.as_deref())?;
    }
    if !o.user_read_env {
        return Ok(());
    }

    let user = item_by_name(call, b"PAM_USER").and_then(|u| account(&u));
    let Some(user) = user else {
        call.log(LOG_ERR, "No such user!?");
        return Ok(());
    };
    let path = PathBuf::from(format!("{}/{}", user.dir, o.user_env_file));
    if nix::sys::stat::stat(&path).is_err() {
        return Ok(());
    }
    let as_user = AsUser::become_user(call.handle, &user).map_err(|_e| PAM_SESSION_ERR)?;
    let r = parse_config_file(call, o.debug, Some(&path));
    if as_user.end().is_err() {
        return Err(PAM_SESSION_ERR);
    }
    match r {
        Err(PAM_IGNORE) => Ok(()),
        r => r,
    }
}
