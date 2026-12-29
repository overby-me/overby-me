//! `src/shared/parse-argument.c`: option arguments, with a message about what
//! is wrong with them.

use sd_basic::ansi_color::looks_like_ansi_color_code;
use sd_basic::parse_util::{parse_boolean, parse_tristate_full};
use sd_basic::path_util::{empty_or_root, path_make_absolute_cwd, path_simplify};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_varlink::json::FormatFlags;

use crate::log_error_synthetic;

/// `optname` is only for the message, e.g. "--quiet=". An option whose
/// argument was left out is true.
pub fn parse_boolean_argument(optname: &str, s: Option<&str>) -> Result<bool> {
    let Some(s) = s else { return Ok(true) };
    parse_boolean(s).map_err(|e| {
        log_error_errno_field!(e, "Failed to parse boolean argument to '{optname}': {s}")
    })
}

/// None stands for "auto".
pub fn parse_tristate_argument_with_auto(optname: &str, s: &str) -> Result<Option<bool>> {
    parse_tristate_full(s, Some("auto")).map_err(|e| {
        log_error_errno_field!(e, "Failed to parse tristate argument to '{optname}': {s}")
    })
}

/// An absolute, simplified path, or None if the argument is empty. With
/// `suppress_root` that includes "/".
pub fn parse_path_argument(path: &str, suppress_root: bool) -> Result<Option<String>> {
    if path.is_empty() {
        return Ok(None);
    }
    let p = path_make_absolute_cwd(path)
        .map_err(|e| log_error_errno!(e, "Failed to parse path \"{path}\" and make it absolute"))?;
    let p = path_simplify(&p);
    Ok((!(suppress_root && empty_or_root(Some(&p)))).then_some(p))
}

/// None if the argument was "help", which has been answered.
pub fn parse_json_argument(s: &str) -> Result<Option<FormatFlags>> {
    match s {
        "pretty" => Ok(Some(FormatFlags::PRETTY | FormatFlags::COLOR_AUTO)),
        "short" => Ok(Some(FormatFlags::NEWLINE)),
        "off" => Ok(Some(FormatFlags::OFF)),
        "help" => {
            println!("pretty\nshort\noff");
            Ok(None)
        }
        _ => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Unknown argument to --json= switch: {s}"
        )),
    }
}

/// The parameters of an ANSI sequence, or nothing to have no color.
pub fn parse_background_argument(s: &str) -> Result<String> {
    if !s.is_empty() && !looks_like_ansi_color_code(s) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid --background= argument: {s}"
        ));
    }
    Ok(s.to_string())
}

#[cfg(test)]
#[path = "tests/parse_argument.rs"]
mod tests;
