//! `src/shared/compare-operator.c`.

use std::cmp::Ordering;

use crate::errno::{Errno, Result};
use crate::glob_util::fnmatch;
use crate::string_util::strverscmp_improved;

pub const COMPARE_OPERATOR_CHARS: &str = "!<=>";
pub const COMPARE_OPERATOR_WITH_FNMATCH_CHARS: &str = "!<=>$";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareOperator {
    StringEqual,
    StringUnequal,
    FnmatchEqual,
    FnmatchUnequal,
    // From here on these compare versions.
    LowerOrEqual,
    GreaterOrEqual,
    Lower,
    Greater,
    Equal,
    Unequal,
}

impl CompareOperator {
    /// Upstream's `COMPARE_OPERATOR_IS_STRING()`.
    pub fn is_string(self) -> bool {
        matches!(self, Self::StringEqual | Self::StringUnequal)
    }

    pub fn is_fnmatch(self) -> bool {
        matches!(self, Self::FnmatchEqual | Self::FnmatchUnequal)
    }

    pub fn is_order(self) -> bool {
        !self.is_string() && !self.is_fnmatch()
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct CompareOperatorParseFlags: u32 {
        const ALLOW_FNMATCH = 1 << 0;
        /// "=" and "!=" compare strings rather than versions.
        const EQUAL_BY_STRING = 1 << 1;
        /// "lt", "le" and so on.
        const ALLOW_TEXTUAL = 1 << 2;
    }
}

/// Parses the operator at the beginning of the string and moves behind it.
pub fn parse_compare_operator(
    s: &mut &str,
    flags: CompareOperatorParseFlags,
) -> Option<CompareOperator> {
    use CompareOperator::*;
    use CompareOperatorParseFlags as F;

    // The second column: fail if this one is found but not allowed.
    let table = [
        (FnmatchEqual, F::ALLOW_FNMATCH, "$="),
        (FnmatchUnequal, F::ALLOW_FNMATCH, "!$="),
        (Unequal, F::empty(), "<>"),
        (LowerOrEqual, F::empty(), "<="),
        (GreaterOrEqual, F::empty(), ">="),
        (Lower, F::empty(), "<"),
        (Greater, F::empty(), ">"),
        (Equal, F::empty(), "=="),
        (
            if flags.contains(F::EQUAL_BY_STRING) {
                StringEqual
            } else {
                Equal
            },
            F::empty(),
            "=",
        ),
        (
            if flags.contains(F::EQUAL_BY_STRING) {
                StringUnequal
            } else {
                Unequal
            },
            F::empty(),
            "!=",
        ),
        (Lower, F::ALLOW_TEXTUAL, "lt"),
        (LowerOrEqual, F::ALLOW_TEXTUAL, "le"),
        (Equal, F::ALLOW_TEXTUAL, "eq"),
        (Unequal, F::ALLOW_TEXTUAL, "ne"),
        (GreaterOrEqual, F::ALLOW_TEXTUAL, "ge"),
        (Greater, F::ALLOW_TEXTUAL, "gt"),
    ];
    let (op, needed, rest) = table
        .into_iter()
        .find_map(|(op, needed, text)| Some((op, needed, s.strip_prefix(text)?)))?;
    if !flags.contains(needed) {
        return None;
    }
    *s = rest;
    Some(op)
}

/// `EINVAL` for an operator that is not about order.
pub fn test_order(k: Ordering, op: CompareOperator) -> Result<bool> {
    match op {
        CompareOperator::Lower => Ok(k.is_lt()),
        CompareOperator::LowerOrEqual => Ok(k.is_le()),
        CompareOperator::Equal => Ok(k.is_eq()),
        CompareOperator::Unequal => Ok(k.is_ne()),
        CompareOperator::GreaterOrEqual => Ok(k.is_ge()),
        CompareOperator::Greater => Ok(k.is_gt()),
        _ => Err(Errno::EINVAL),
    }
}

/// For the fnmatch() operators `b` is the pattern.
pub fn version_or_fnmatch_compare(op: CompareOperator, a: &str, b: &str) -> Result<bool> {
    match op {
        CompareOperator::StringEqual => Ok(a == b),
        CompareOperator::StringUnequal => Ok(a != b),
        CompareOperator::FnmatchEqual => Ok(fnmatch(b, a, 0)),
        CompareOperator::FnmatchUnequal => Ok(!fnmatch(b, a, 0)),
        op => test_order(strverscmp_improved(a, b), op),
    }
}

#[cfg(test)]
#[path = "tests/compare_operator.rs"]
mod tests;
