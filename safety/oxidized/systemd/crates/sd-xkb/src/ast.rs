//! `src/xkbcomp/ast.h` and `ast-build.c` of libxkbcommon: what the parser makes of a file.

use crate::context::{Context, FileType, id, lossy};
use crate::rules::is_merge_mode;

pub type Name = Vec<u8>;

/// What happens if something is there already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merge {
    Default,
    Augment,
    Override,
    Replace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binary {
    Add,
    Subtract,
    Multiply,
    Divide,
    Assign,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unary {
    Negate,
    Plus,
    Not,
    Invert,
}

impl Unary {
    pub fn operator(self) -> char {
        match self {
            Self::Negate => '-',
            Self::Plus => '+',
            Self::Not => '!',
            Self::Invert => '~',
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    String(Name),
    Integer(i64),
    Float,
    Boolean(bool),
    KeyName(Name),
    KeySym(u32),
    Ident(Name),
    /// `name(args)`
    Action(Name, Vec<Expr>),
    /// `element.field`
    Field(Name, Name),
    /// `element.field[entry]` or `field[entry]`
    Array(Option<Name>, Name, Box<Expr>),
    /// `[]`
    EmptyList,
    /// The symbols of one level.
    KeySyms(Vec<u32>),
    /// The actions of one level.
    Actions(Vec<Expr>),
    /// `[...]`: all levels, which are [`Expr::KeySyms`] or [`Expr::Actions`].
    Levels(Vec<Expr>),
    Binary(Binary, Box<Expr>, Box<Expr>),
    Unary(Unary, Box<Expr>),
}

impl Expr {
    /// `enum stmt_type`, which some messages have as a number.
    pub fn number(&self) -> u8 {
        match self {
            Self::String(_) => 4,
            Self::Integer(_) => 5,
            Self::Float => 6,
            Self::Boolean(_) => 7,
            Self::KeyName(_) => 8,
            Self::KeySym(_) => 9,
            Self::Ident(_) => 10,
            Self::Action(..) => 11,
            Self::Field(..) => 12,
            Self::Array(..) => 13,
            Self::EmptyList => 14,
            Self::KeySyms(_) => 15,
            Self::Actions(_) => 16,
            Self::Levels(levels) => levels.first().map_or(14, Self::number),
            Self::Binary(op, ..) => match op {
                Binary::Add => 17,
                Binary::Subtract => 18,
                Binary::Multiply => 19,
                Binary::Divide => 20,
                Binary::Assign => 21,
            },
            Self::Unary(op, _) => match op {
                Unary::Not => 22,
                Unary::Negate => 23,
                Unary::Invert => 24,
                Unary::Plus => 25,
            },
        }
    }

    /// `stmt_type_to_string()`
    pub fn kind(&self) -> &'static str {
        match self {
            Self::String(_) => "string literal expression",
            Self::Integer(_) => "integer literal expression",
            Self::Float => "float literal expression",
            Self::Boolean(_) => "boolean literal expression",
            Self::KeyName(_) => "key name expression",
            Self::KeySym(_) => "keysym expression",
            Self::Ident(_) => "identifier expression",
            Self::Action(..) => "action declaration expression",
            Self::Field(..) => "field reference expression",
            Self::Array(..) => "array reference expression",
            Self::EmptyList => "empty list expression",
            Self::KeySyms(_) => "keysym list expression",
            Self::Actions(_) => "action list expression",
            Self::Levels(levels) => levels.first().map_or("empty list expression", Self::kind),
            Self::Binary(op, ..) => match op {
                Binary::Add => "addition expression",
                Binary::Subtract => "subtraction expression",
                Binary::Multiply => "multiplication expression",
                Binary::Divide => "division expression",
                Binary::Assign => "assignment expression",
            },
            Self::Unary(op, _) => match op {
                Unary::Not => "logical negation expression",
                Unary::Negate => "arithmetic negation expression",
                Unary::Invert => "bitwise inversion expression",
                Unary::Plus => "unary plus expression",
            },
        }
    }
}

/// `name = value;`
#[derive(Clone, Debug, PartialEq)]
pub struct Var {
    pub merge: Merge,
    /// Missing for the levels of a key.
    pub name: Option<Expr>,
    pub value: Expr,
}

/// One of the files in an include statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Include {
    pub merge: Merge,
    pub file: Name,
    pub map: Option<Name>,
    /// The layout that the symbols are for.
    pub modifier: Option<Name>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    /// How all of it goes along with what is there, and the text.
    Include(Merge, Name, Vec<Include>),
    KeyCode(Merge, Name, i64),
    /// The alias and the real key.
    Alias(Merge, Name, Name),
    Var(Var),
    Type(Name, Vec<Var>),
    Interpret(u32, Option<Expr>, Vec<Var>),
    VirtualModifier(Merge, Name, Option<Expr>),
    Symbols(Merge, Name, Vec<Var>),
    ModifierMap(Merge, Name, Vec<Expr>),
    /// The group and its modifiers.
    Group(i64, Expr),
    LedMap(Merge, Name, Vec<Var>),
    LedName(Merge, i64, Expr),
}

impl Statement {
    /// `stmt_type_to_string()`
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Include(..) => "include statement",
            Self::KeyCode(..) => "key name definition",
            Self::Alias(..) => "key alias definition",
            Self::Var(_) => "variable definition",
            Self::Type(..) => "key type definition",
            Self::Interpret(..) => "symbol interpretation definition",
            Self::VirtualModifier(..) => "virtual modifiers definition",
            Self::Symbols(..) => "key symbols definition",
            Self::ModifierMap(..) => "modifier map declaration",
            Self::Group(..) => "group declaration",
            Self::LedMap(..) => "indicator map declaration",
            Self::LedName(..) => "indicator name declaration",
        }
    }
}

/// A section of a file.
#[derive(Clone, Debug)]
pub struct Section {
    pub kind: FileType,
    pub name: Option<Name>,
    pub is_default: bool,
    pub statements: Vec<Statement>,
    /// Those of a whole keymap.
    pub sections: Vec<Section>,
}

impl Section {
    /// `safe_map_name()`
    pub fn display_name(&self) -> String {
        self.name
            .as_ref()
            .map_or("(unnamed map)".into(), |name| lossy(name).into_owned())
    }
}

/// `ParseIncludeMap()`: `file(map):modifier`
fn parse_include(item: &[u8], merge: Merge) -> Option<Include> {
    let mut parts = item.splitn(2, |b| *b == b':');
    let name = parts.next().unwrap_or_default();
    let modifier = parts.next().map(<[u8]>::to_vec);
    let mut parts = name.splitn(2, |b| *b == b'(');
    let file = parts.next().unwrap_or_default();
    let map = match parts.next() {
        None => None,
        Some(_) if file.is_empty() => return None,
        Some(rest) => {
            let end = rest.iter().position(|b| *b == b')')?;
            if end + 1 != rest.len() {
                return None;
            }
            Some(rest[..end].to_vec())
        }
    };
    Some(Include {
        merge,
        file: file.to_vec(),
        map,
        modifier,
    })
}

/// `IncludeCreate()`: files with operators between them. `None` after a message, or if there are none.
pub fn parse_includes(ctx: &Context<'_>, text: &[u8], first: Merge) -> Option<Statement> {
    let mut includes = Vec::new();
    let mut merge = first;
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.iter().position(|b| is_merge_mode(*b));
        let Some(include) = parse_include(&rest[..end.unwrap_or(rest.len())], merge) else {
            ctx.error(
                id::INVALID_INCLUDE_STATEMENT,
                format_args!("Illegal include statement \"{}\"; Ignored", lossy(text)),
            );
            return None;
        };
        let operator = end.map(|end| rest[end]);
        rest = end.map_or(&[], |end| &rest[end + 1..]);
        // As in C, an item without a file does not change what the next one does.
        if include.file.is_empty() {
            continue;
        }
        includes.push(include);
        merge = match operator {
            Some(b'|') => Merge::Augment,
            Some(b'^') => Merge::Replace,
            _ => Merge::Override,
        };
    }
    (!includes.is_empty()).then(|| Statement::Include(first, text.to_vec(), includes))
}
