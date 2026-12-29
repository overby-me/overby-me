//! `src/sysupdate/sysupdate-config.c`: parsers that several kinds of definitions share.

use sd_basic::Result;
use sd_basic::condition::{Condition, ConditionType};
use sd_basic::conf_log;
use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::ParseContext;
use sd_basic::log::LOG_WARNING;
use sd_basic::specifier::{specifier_printf, system_and_tmp_specifier_table};
use sd_basic::string_util::WHITESPACE;
use sd_basic::web_util::http_url_is_valid;

/// What a file is read into, and what the parsers need to know to expand specifiers in it.
pub struct Definition<'a, T> {
    pub object: &'a mut T,
    pub root: Option<&'a str>,
}

/// `None` if that failed, which was logged then. `complaint` is what the message mentions of the assignment.
pub(crate) fn expand_specifiers(
    c: &ParseContext<'_>,
    root: Option<&str>,
    text: &str,
    max_length: usize,
    complaint: &str,
) -> Option<String> {
    let table = system_and_tmp_specifier_table();
    let r = specifier_printf(text, max_length, &table, root, &());
    if let Err(e) = r {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Failed to expand specifiers in {}=, ignoring: {complaint}",
            c.lvalue
        );
    }
    r.ok()
}

fn parse_url(c: &ParseContext<'_>, root: Option<&str>) -> Option<String> {
    let resolved = expand_specifiers(c, root, c.rvalue, usize::MAX, c.rvalue)?;
    if !http_url_is_valid(&resolved) {
        let ParseContext { lvalue, rvalue, .. } = c;
        conf_log!(
            c,
            LOG_WARNING,
            "{lvalue}= URL is not valid, ignoring: {rvalue}"
        );
        return None;
    }
    Some(resolved)
}

pub fn config_parse_url_specifiers(
    c: &ParseContext<'_>,
    s: &mut Option<String>,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *s = None;
    } else if let Some(url) = parse_url(c, root) {
        *s = Some(url);
    }
    Ok(false)
}

pub fn config_parse_url_specifiers_many(
    c: &ParseContext<'_>,
    s: &mut Vec<String>,
    root: Option<&str>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        s.clear();
    } else {
        s.extend(parse_url(c, root));
    }
    Ok(false)
}

pub fn suggest_on_type_to_string(t: ConditionType) -> &'static str {
    use ConditionType as T;
    match t {
        T::Architecture => "SuggestOnArchitecture",
        T::Firmware => "SuggestOnFirmware",
        T::Virtualization => "SuggestOnVirtualization",
        T::Host => "SuggestOnHost",
        T::Fraction => "SuggestOnFraction",
        T::KernelCommandLine => "SuggestOnKernelCommandLine",
        T::Version => "SuggestOnVersion",
        T::Credential => "SuggestOnCredential",
        T::Security => "SuggestOnSecurity",
        T::OsRelease => "SuggestOnOSRelease",
        T::MachineTag => "SuggestOnMachineTag",
        // No parser makes conditions of other types.
        _ => "n/a",
    }
}

pub fn config_parse_condition(
    c: &ParseContext<'_>,
    list: &mut Vec<Condition>,
    root: Option<&str>,
    condition_type: ConditionType,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        list.retain(|c| c.condition_type != condition_type);
        return Ok(false);
    }

    let skip = |s: &str, mark: char| {
        s.strip_prefix(mark)
            .map(|s| s.trim_start_matches(|c| WHITESPACE.contains(c)).to_string())
    };
    let after_trigger = skip(c.rvalue, '|');
    let trigger = after_trigger.is_some();
    let rvalue = after_trigger.unwrap_or_else(|| c.rvalue.to_string());
    let after_negate = skip(&rvalue, '!');
    let negate = after_negate.is_some();
    let rvalue = after_negate.unwrap_or(rvalue);

    if let Some(resolved) = expand_specifiers(c, root, &rvalue, usize::MAX, &rvalue) {
        list.insert(
            0,
            Condition::new(condition_type, &resolved, trigger, negate),
        );
    }
    Ok(false)
}
