//! `src/xkbcomp/expr.c` of libxkbcommon: values of expressions. `None` always means that there was a message.

use crate::ast::{Binary, Expr, Name, Unary};
use crate::context::{Context, id, lossy};
use crate::modifiers::{Modifiers, Which};
use crate::scanner::decimal;

/// `XKB_LEVEL_MAX_IMPL`
const MAX_LEVELS: u32 = 2048;

/// A name and what it stands for.
pub type Entry = (&'static str, u32);

pub const CONTROLS: &[Entry] = &[
    ("RepeatKeys", 1),
    ("Repeat", 1),
    ("AutoRepeat", 1),
    ("SlowKeys", 1 << 1),
    ("BounceKeys", 1 << 2),
    ("StickyKeys", 1 << 3),
    ("MouseKeys", 1 << 4),
    ("MouseKeysAccel", 1 << 5),
    ("AccessXKeys", 1 << 6),
    ("AccessXTimeout", 1 << 7),
    ("AccessXFeedback", 1 << 8),
    ("AudibleBell", 1 << 9),
    ("IgnoreGroupLock", 1 << 12),
    ("all", 0x1fff),
    ("none", 0),
    ("Overlay1", 0),
    ("Overlay2", 0),
];

pub const MODIFIER_COMPONENTS: &[Entry] = &[
    ("base", 1),
    ("latched", 1 << 1),
    ("locked", 1 << 2),
    ("effective", 1 << 3),
    ("compat", 1 << 3),
    ("any", 1 << 3),
    ("none", 0),
];

pub const GROUP_COMPONENTS: &[Entry] = &[
    ("base", 1 << 4),
    ("latched", 1 << 5),
    ("locked", 1 << 6),
    ("effective", 1 << 7),
    ("any", 1 << 7),
    ("none", 0),
];

const BUTTONS: &[Entry] = &[
    ("Button1", 1),
    ("Button2", 2),
    ("Button3", 3),
    ("Button4", 4),
    ("Button5", 5),
    ("default", 0),
];

pub fn is_name(name: &[u8], text: &str) -> bool {
    name.eq_ignore_ascii_case(text.as_bytes())
}

/// `SimpleLookup()`
fn lookup(entries: &[Entry], name: &[u8]) -> Option<u32> {
    entries
        .iter()
        .find(|(entry, _)| is_name(name, entry))
        .map(|(_, value)| *value)
}

/// `Group1` and so on, and other names. An index out of range has a message of its own.
struct Pattern {
    prefix: &'static str,
    max: u32,
    is_mask: bool,
    entries: &'static [Entry],
    id: u16,
}

impl Pattern {
    /// `NamedIntegerPatternLookup()`
    fn lookup(&self, ctx: &Context<'_>, name: &[u8]) -> Option<u32> {
        let number = name
            .get(..self.prefix.len())
            .filter(|prefix| is_name(prefix, self.prefix))
            .and_then(|_| {
                let rest = &name[self.prefix.len()..];
                decimal(rest, u32::MAX.into()).filter(|(_, len)| *len > 0 && *len == rest.len())
            });
        let Some((value, _)) = number else {
            return lookup(self.entries, name);
        };
        let value = value as u32;
        if !(1..=self.max).contains(&value) {
            ctx.error(
                self.id,
                format_args!(
                    "{} index {value} is out of range (1..{})",
                    self.prefix, self.max
                ),
            );
            return None;
        }
        Some(if self.is_mask {
            1 << (value - 1)
        } else {
            value
        })
    }
}

/// How the names in an expression are looked up.
type Lookup<'a> = &'a dyn Fn(&[u8]) -> Option<u32>;

/// The parts of the left side of an assignment: element, field and index.
pub type Lhs<'a> = (Option<&'a Name>, &'a Name, Option<&'a Expr>);

/// `ExprResolveLhs()`
pub fn lhs<'a>(ctx: &Context<'_>, expr: &'a Expr) -> Option<Lhs<'a>> {
    match expr {
        Expr::Ident(field) => Some((None, field, None)),
        Expr::Field(element, field) => Some((Some(element), field, None)),
        Expr::Array(element, field, entry) => Some((element.as_ref(), field, Some(entry))),
        _ => {
            ctx.error(
                id::INVALID_XKB_SYNTAX,
                format_args!("Unexpected operator {} in ResolveLhs", expr.number()),
            );
            None
        }
    }
}

fn wrong_type<T>(ctx: &Context<'_>, expr: &Expr, expected: &str) -> Option<T> {
    ctx.error(
        id::WRONG_FIELD_TYPE,
        format_args!("Found {} where {expected}", expr.kind()),
    );
    None
}

fn no_assignment<T>(ctx: &Context<'_>) -> Option<T> {
    ctx.error(
        id::INVALID_OPERATION,
        "Assignment operator not implemented yet",
    );
    None
}

fn unknown<T>(ctx: &Context<'_>, name: &[u8], kind: &str) -> Option<T> {
    ctx.error(
        id::INVALID_IDENTIFIER,
        format_args!("Identifier \"{}\" of type {kind} is unknown", lossy(name)),
    );
    None
}

fn no_default<T>(ctx: &Context<'_>, element: &[u8], field: &[u8], kind: &str) -> Option<T> {
    ctx.error(
        id::INVALID_EXPRESSION_TYPE,
        format_args!(
            "Default \"{}.{}\" of type {kind} is unknown",
            lossy(element),
            lossy(field)
        ),
    );
    None
}

/// `ExprResolveBoolean()`
pub fn boolean(ctx: &Context<'_>, expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Boolean(value) => Some(*value),
        Expr::Ident(name) => {
            if ["true", "yes", "on"].iter().any(|text| is_name(name, text)) {
                Some(true)
            } else if ["false", "no", "off"]
                .iter()
                .any(|text| is_name(name, text))
            {
                Some(false)
            } else {
                unknown(ctx, name, "boolean")
            }
        }
        Expr::Field(element, field) => no_default(ctx, element, field, "boolean"),
        Expr::Unary(Unary::Invert | Unary::Not, child) => boolean(ctx, child).map(|b| !b),
        Expr::String(_) | Expr::Integer(_) | Expr::Float | Expr::KeyName(_) | Expr::KeySym(_) => {
            wrong_type(ctx, expr, "boolean was expected")
        }
        _ => {
            ctx.error(
                id::INVALID_OPERATION,
                format_args!("{} of boolean values not permitted", expr.kind()),
            );
            None
        }
    }
}

/// `ExprResolveIntegerLookup()`
fn integer_with(ctx: &Context<'_>, expr: &Expr, lookup: Lookup<'_>) -> Option<i64> {
    match expr {
        Expr::Integer(value) => Some(*value),
        Expr::Ident(name) => lookup(name)
            .map(i64::from)
            .or_else(|| unknown(ctx, name, "int")),
        Expr::Field(element, field) => no_default(ctx, element, field, "int"),
        Expr::Binary(Binary::Assign, ..) => no_assignment(ctx),
        Expr::Binary(op, left, right) => {
            let left = integer_with(ctx, left, lookup)?;
            let right = integer_with(ctx, right, lookup)?;
            let ((result, is_wrong), name, sign) = match op {
                Binary::Add => (left.overflowing_add(right), "Addition", '+'),
                Binary::Subtract => (left.overflowing_sub(right), "Subtraction", '-'),
                Binary::Multiply => (left.overflowing_mul(right), "Multiplication", '*'),
                _ if right == 0 => {
                    ctx.error(
                        id::INVALID_OPERATION,
                        format_args!("Cannot divide by zero: {left} / {right}"),
                    );
                    return None;
                }
                _ => return Some(left.wrapping_div(right)),
            };
            if is_wrong {
                ctx.error(
                    id::INTEGER_OVERFLOW,
                    format_args!(
                        "{name} {left} {sign} {right} has an invalid mathematical result: {result}"
                    ),
                );
                return None;
            }
            Some(result)
        }
        Expr::Unary(Unary::Not, _) => {
            ctx.error(
                id::INVALID_OPERATION,
                "The ! operator cannot be applied to an integer",
            );
            None
        }
        Expr::Unary(op, child) => {
            let value = integer_with(ctx, child, lookup)?;
            Some(match op {
                Unary::Negate => value.wrapping_neg(),
                Unary::Invert => !value,
                _ => value,
            })
        }
        Expr::String(_) | Expr::Float | Expr::Boolean(_) | Expr::KeyName(_) | Expr::KeySym(_) => {
            wrong_type(ctx, expr, "an int was expected")
        }
        _ => {
            ctx.error(
                id::UNKNOWN_OPERATOR,
                format_args!("Unknown operator {} in ResolveInteger", expr.number()),
            );
            None
        }
    }
}

/// `ExprResolveInteger()`
pub fn integer(ctx: &Context<'_>, expr: &Expr) -> Option<i64> {
    integer_with(ctx, expr, &|_| None)
}

/// `ExprResolveButton()`
pub fn button(ctx: &Context<'_>, expr: &Expr) -> Option<i64> {
    integer_with(ctx, expr, &|name| lookup(BUTTONS, name))
}

/// `ExprResolveGroup()` and `ExprResolveLevel()`: a number from 1 on.
fn index(ctx: &Context<'_>, expr: &Expr, pattern: &Pattern, what: &str) -> Option<usize> {
    let value = integer_with(ctx, expr, &|name| pattern.lookup(ctx, name))?;
    let index = usize::try_from(value)
        .ok()
        .filter(|_| (1..=i64::from(pattern.max)).contains(&value));
    if index.is_none() {
        ctx.error(
            pattern.id,
            format_args!("{what} {value} is out of range (1..{})", pattern.max),
        );
    }
    index
}

fn group_pattern(is_mask: bool) -> Pattern {
    Pattern {
        prefix: "Group",
        max: crate::rules::MAX_LAYOUTS as u32,
        is_mask,
        entries: if is_mask {
            &[("none", 0), ("all", u32::MAX)]
        } else {
            &[]
        },
        id: id::UNSUPPORTED_GROUP_INDEX,
    }
}

/// The first group is 1.
pub fn group(ctx: &Context<'_>, expr: &Expr) -> Option<usize> {
    index(ctx, expr, &group_pattern(false), "Group index")
}

pub fn level(ctx: &Context<'_>, expr: &Expr) -> Option<usize> {
    let pattern = Pattern {
        prefix: "Level",
        max: MAX_LEVELS,
        is_mask: false,
        entries: &[],
        id: id::UNSUPPORTED_SHIFT_LEVEL,
    };
    index(ctx, expr, &pattern, "Shift level")
}

/// `ExprResolveString()`
pub fn string<'a>(ctx: &Context<'_>, expr: &'a Expr) -> Option<&'a Name> {
    match expr {
        Expr::String(text) => return Some(text),
        Expr::Integer(_) | Expr::Float | Expr::Boolean(_) | Expr::KeyName(_) | Expr::KeySym(_) => {
            ctx.error(
                id::WRONG_FIELD_TYPE,
                format_args!("Found {}, expected a string", expr.kind()),
            )
        }
        Expr::Ident(name) => ctx.error(
            id::INVALID_IDENTIFIER,
            format_args!("Identifier \"{}\" of type string not found", lossy(name)),
        ),
        Expr::Field(element, field) => ctx.error(
            id::INVALID_EXPRESSION_TYPE,
            format_args!(
                "Default \"{}.{}\" of type string not found",
                lossy(element),
                lossy(field)
            ),
        ),
        _ => ctx.error(
            id::INVALID_XKB_SYNTAX,
            format_args!("{} of strings not permitted", expr.kind()),
        ),
    }
    None
}

/// `ExprResolveEnum()`
pub fn enumeration(ctx: &Context<'_>, expr: &Expr, entries: &[Entry]) -> Option<u32> {
    let Expr::Ident(name) = expr else {
        ctx.error(
            id::WRONG_FIELD_TYPE,
            format_args!(
                "Found a {} where an enumerated value was expected",
                expr.kind()
            ),
        );
        return None;
    };
    let value = lookup(entries, name);
    if value.is_none() {
        ctx.error(
            id::INVALID_IDENTIFIER,
            format_args!("Illegal identifier {}; expected one of:", lossy(name)),
        );
        for (entry, _) in entries {
            ctx.error(id::INVALID_IDENTIFIER, format_args!("\t{entry}"));
        }
    }
    value
}

fn mask_of(ctx: &Context<'_>, value: i64) -> Option<u32> {
    let mask = u32::try_from(value).ok();
    if mask.is_none() {
        let sign = if value < 0 { "-" } else { "" };
        ctx.plain_error(format_args!(
            "Mask {sign}{:#x} is out of range (0..0xffffffff)",
            value.unsigned_abs()
        ));
    }
    mask
}

/// `ExprResolveMaskLookup()`
fn mask_with(ctx: &Context<'_>, expr: &Expr, lookup: Lookup<'_>) -> Option<u32> {
    match expr {
        Expr::Integer(value) => mask_of(ctx, *value),
        Expr::Ident(name) => lookup(name).or_else(|| unknown(ctx, name, "int")),
        Expr::Field(element, field) => no_default(ctx, element, field, "int"),
        Expr::Array(..) | Expr::Action(..) => {
            let what = if let Expr::Array(..) = expr {
                "array reference"
            } else {
                "function use"
            };
            ctx.error(
                id::WRONG_FIELD_TYPE,
                format_args!("Unexpected {what} in mask expression; Expression Ignored"),
            );
            None
        }
        Expr::Binary(Binary::Assign, ..) => no_assignment(ctx),
        Expr::Binary(op, left, right) => {
            let left = mask_with(ctx, left, lookup)?;
            let right = mask_with(ctx, right, lookup)?;
            let name = match op {
                Binary::Add => return Some(left | right),
                Binary::Subtract => return Some(left & !right),
                Binary::Divide => "divide",
                _ => "multiply",
            };
            ctx.error(
                id::INVALID_OPERATION,
                format_args!("Cannot {name} masks; Illegal operation ignored"),
            );
            None
        }
        Expr::Unary(op, child) => {
            let value = integer_with(ctx, child, lookup)?;
            if *op == Unary::Invert {
                return mask_of(ctx, value).map(|mask| !mask);
            }
            ctx.error(
                id::INVALID_OPERATION,
                format_args!(
                    "The '{}' unary operator cannot be used with a mask",
                    op.operator()
                ),
            );
            None
        }
        Expr::String(_) | Expr::Float | Expr::Boolean(_) | Expr::KeyName(_) | Expr::KeySym(_) => {
            wrong_type(ctx, expr, "a mask was expected")
        }
        _ => {
            ctx.error(
                id::UNKNOWN_OPERATOR,
                format_args!("Unknown operator type {} in ResolveMask", expr.number()),
            );
            None
        }
    }
}

/// `ExprResolveMask()`
pub fn mask(ctx: &Context<'_>, expr: &Expr, entries: &[Entry]) -> Option<u32> {
    mask_with(ctx, expr, &|name| lookup(entries, name))
}

/// `ExprResolveGroupMask()`
pub fn group_mask(ctx: &Context<'_>, expr: &Expr) -> Option<u32> {
    let pattern = group_pattern(true);
    mask_with(ctx, expr, &|name| pattern.lookup(ctx, name))
}

/// `ExprResolveModMask()`
pub fn modifier_mask(
    ctx: &Context<'_>,
    expr: &Expr,
    modifiers: &Modifiers,
    which: Which,
) -> Option<u32> {
    mask_with(ctx, expr, &|name| {
        if is_name(name, "all") {
            Some(0xff)
        } else if is_name(name, "none") {
            Some(0)
        } else {
            modifiers.index(name, which).map(|i| 1 << i)
        }
    })
}

/// `ExprResolveMod()` for a virtual modifier
pub fn virtual_modifier(ctx: &Context<'_>, expr: &Expr, modifiers: &Modifiers) -> Option<usize> {
    let Expr::Ident(name) = expr else {
        ctx.error(
            id::WRONG_FIELD_TYPE,
            format_args!(
                "Cannot resolve virtual modifier: found {} where a virtual modifier name was expected",
                expr.kind()
            ),
        );
        return None;
    };
    let index = modifiers.index(name, Which::Virtual);
    if index.is_none() {
        ctx.error(
            id::UNDECLARED_VIRTUAL_MODIFIER,
            format_args!(
                "Cannot resolve virtual modifier: \"{}\" was not previously declared",
                lossy(name)
            ),
        );
    }
    index
}
