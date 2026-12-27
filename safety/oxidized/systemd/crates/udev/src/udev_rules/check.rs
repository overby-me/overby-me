//! The additional checks of "udevadm verify".

use sd_basic::string_util::{GLOB_CHARS, WHITESPACE, strcspn};

use super::parse::NOTICE;
use super::{
    ERROR, LineType, MatchKind, Operator, TokenType, UdevRuleFile, UdevRuleLine, UdevRuleToken,
    WARNING,
};

/// Looks at what is between two tokens: `rest` is what follows the previous one.
pub(super) fn check_token_delimiters(
    file: &UdevRuleFile,
    line_number: u32,
    rest: &str,
    is_first: bool,
) {
    let style = |what: &str| file.log(line_number, NOTICE, None, format_args!("style: {what}"));

    let is_space = |c: char| WHITESPACE.contains(c);
    let token = rest.trim_start_matches(|c| is_space(c) || c == ',');
    let delimiter = &rest[..rest.len() - token.len()];
    let n_comma = delimiter.matches(',').count();
    let (before, after) = delimiter.split_once(',').unwrap_or((delimiter, ""));
    let (ws_before_comma, ws_after_comma) = (before.contains(is_space), after.contains(is_space));

    if is_first {
        if n_comma > 0 {
            style("stray leading comma.");
        }
    } else if token.is_empty() {
        if n_comma > 0 {
            style("stray trailing comma.");
        }
    } else {
        if n_comma == 0 {
            style("a comma between tokens is expected.");
        } else if n_comma > 1 {
            style("more than one comma between tokens.");
        }
        if n_comma > 0 {
            if ws_before_comma {
                style("stray whitespace before comma.");
            }
            if !ws_after_comma {
                style("whitespace after comma is expected.");
            }
        } else if !ws_before_comma {
            style("whitespace between tokens is expected.");
        }
    }
}

pub(super) fn check_tokens_order(file: &UdevRuleFile, line: &UdevRuleLine) {
    let mut tokens = line
        .tokens
        .iter()
        .skip_while(|t| t.r#type != TokenType::MatchResult);
    if tokens.any(|t| t.r#type == TokenType::MatchProgram) {
        file.log(
            line.line_number,
            WARNING,
            None,
            format_args!("Reordering RESULT check after PROGRAM assignment."),
        );
    }
}

fn token_type_and_value_eq(a: &UdevRuleToken, b: &UdevRuleToken) -> bool {
    if a.r#type != b.r#type || a.match_type != b.match_type {
        return false;
    }
    // The value does not matter for these.
    if a.match_type.is_just(MatchKind::Empty) || a.match_type.is_just(MatchKind::Subsystem) {
        return true;
    }
    if a.r#type.has_alternatives() {
        a.alternatives.iter().all(|i| b.alternatives.contains(i))
            && b.alternatives.iter().all(|i| a.alternatives.contains(i))
    } else {
        a.value == b.value
    }
}

fn conflicting_op(a: Operator, b: Operator) -> bool {
    matches!(
        (a, b),
        (Operator::Match, Operator::NoMatch) | (Operator::NoMatch, Operator::Match)
    )
}

/// Whether the tokens are the same except for the operator.
fn tokens_eq(a: &UdevRuleToken, b: &UdevRuleToken) -> bool {
    a.attr_subst_type == b.attr_subst_type && token_type_and_value_eq(a, b) && a.data == b.data
}

/// Whether no value can match both of them.
fn alternatives_conflict(a: &UdevRuleToken, b: &UdevRuleToken) -> bool {
    if a.r#type != b.r#type
        || !a.r#type.has_alternatives()
        || a.op != b.op
        || a.op != Operator::Match
        || a.match_type != b.match_type
        || a.attr_subst_type != b.attr_subst_type
        || a.data != b.data
    {
        return false;
    }
    if a.match_type.is_just(MatchKind::Plain) {
        return !a.alternatives.iter().any(|i| b.alternatives.contains(i));
    }
    if a.match_type.is_just(MatchKind::Glob) {
        // As far as the parts in front of the first special character tell.
        let prefix = |s: &str| strcspn(s, GLOB_CHARS);
        return a.alternatives.iter().all(|i| {
            prefix(i) > 0
                && b.alternatives.iter().all(|j| {
                    let n = prefix(i).min(prefix(j));
                    prefix(j) > 0 && i.as_bytes()[..n] != j.as_bytes()[..n]
                })
        });
    }
    false
}

fn udev_check_conflicts_duplicates(file: &UdevRuleFile, line: &UdevRuleLine) {
    let (mut conflicts, mut duplicates) = (false, false);
    for (n, token) in line.tokens.iter().enumerate() {
        for i in &line.tokens[n + 1..] {
            let is_equal = tokens_eq(token, i);
            let new_duplicates = is_equal && !duplicates && token.op == i.op;
            let new_conflicts = !conflicts
                && if is_equal {
                    conflicting_op(token.op, i.op)
                } else {
                    alternatives_conflict(token, i)
                };
            if new_duplicates {
                duplicates = true;
                file.log(
                    line.line_number,
                    WARNING,
                    None,
                    format_args!("duplicate expressions."),
                );
            }
            if new_conflicts {
                conflicts = true;
                file.log(
                    line.line_number,
                    ERROR,
                    None,
                    format_args!("conflicting match expressions, the line has no effect."),
                );
            }
            if conflicts && duplicates {
                return;
            }
        }
    }
}

pub(super) fn udev_check_rule_line(file: &UdevRuleFile, line: &UdevRuleLine) {
    if line.r#type.contains(LineType::HAS_LABEL) && !line.r#type.contains(LineType::IS_REFERENCED) {
        let label = line.label.as_deref().unwrap_or_default();
        file.log(
            line.line_number,
            NOTICE,
            None,
            format_args!("style: LABEL=\"{label}\" is unused."),
        );
    }
    udev_check_conflicts_duplicates(file, line);
}
