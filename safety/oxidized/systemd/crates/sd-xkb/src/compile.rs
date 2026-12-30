//! `src/xkbcomp/{keymap,keycodes,types,compat,symbols}.c` of libxkbcommon: whether the parts of a keymap are right.
//!
//! What is defined twice, or refers to a key, a type or a symbol that is not there, is no mistake. So only a little of
//! what has been defined is remembered.

use std::fmt::Arguments;

use sd_basic::errno::strerror;

use crate::action;
use crate::ast::{Expr, Include, Merge, Name, Section, Statement, Var, parse_includes};
use crate::context::{Context, FileType, id, lossy};
use crate::expr::{self, Entry, is_name};
use crate::modifiers::{Modifiers, Which};
use crate::parser::parse_file;
use crate::rules::{Components, MAX_LAYOUTS};
use crate::scanner::{Scanner, expand_path};

const MAX_INCLUDE_DEPTH: usize = 15;
const MAX_ERRORS: usize = 10;
/// `XKB_KEYCODE_MAX`
const MAX_KEYCODE: i64 = 0xffff_ffff - 1;
const MAX_LEDS: usize = 32;
/// Symbols or actions of a level.
const MAX_PER_LEVEL: usize = 0xffff;

const REPEAT: &[Entry] = &[
    ("true", 1),
    ("yes", 1),
    ("on", 1),
    ("false", 2),
    ("no", 2),
    ("off", 2),
    ("default", 0),
];

const USE_MODMAP: &[Entry] = &[("LevelOne", 1), ("Level1", 1), ("AnyLevel", 0), ("any", 0)];

/// Whether a group of a key has symbols and actions already.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Group {
    symbols: bool,
    actions: bool,
}

/// What a file and its includes have defined.
#[derive(Default)]
struct Scope {
    errors: usize,
    depth: usize,
    modifiers: Modifiers,
    leds: Vec<Name>,
    /// The layout that the symbols of the file are for.
    group: Option<usize>,
    /// What every key starts with, from `key.symbols = ...`.
    default_groups: Vec<Group>,
}

struct Compiler<'a> {
    ctx: &'a Context<'a>,
}

fn any_of(name: &[u8], texts: &[&str]) -> bool {
    texts.iter().any(|text| is_name(name, text))
}

/// `atoi()`
fn atoi(text: &[u8]) -> i32 {
    let text = text.trim_ascii_start();
    let (is_negative, digits) = match text.split_first() {
        Some((b'-', rest)) => (true, rest),
        Some((b'+', rest)) => (false, rest),
        _ => (false, text),
    };
    let value = digits
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .fold(0i32, |value, b| {
            value.wrapping_mul(10).wrapping_add(i32::from(b - b'0'))
        });
    if is_negative {
        value.wrapping_neg()
    } else {
        value
    }
}

impl Compiler<'_> {
    fn fail(&self, id: u16, text: Arguments<'_>) -> bool {
        self.ctx.error(id, text);
        false
    }

    fn plain_fail(&self, text: Arguments<'_>) -> bool {
        self.ctx.plain_error(text);
        false
    }

    /// `ProcessIncludeFile()`
    fn find_include(&self, include: &Include, kind: FileType) -> Option<Section> {
        let ctx = self.ctx;
        let name = lossy(&include.file).into_owned();
        let map = include.map.as_deref();
        let directory = kind.directory();
        let expanded = expand_path(ctx, "(unknown)", &include.file, directory)?;
        let path = expanded.as_deref().unwrap_or(&include.file);

        let read = |path: &std::ffi::OsStr| {
            let text = match crate::read_file(path) {
                Ok(text) => text,
                Err(e) => {
                    ctx.plain_error(format_args!(
                        "Couldn't read XKB file {name}: {}",
                        strerror(e)
                    ));
                    return None;
                }
            };
            let section = parse_file(&mut Scanner::new(ctx, &text, &name), map)?;
            if section.kind == kind {
                return Some(section);
            }
            ctx.error(
                id::INVALID_INCLUDED_FILE,
                format_args!(
                    "Include file of wrong type (expected {kind}, got {}); Include file \"{name}\" ignored",
                    section.kind
                ),
            );
            None
        };
        let mut candidate = None;
        if path.starts_with(b"/") {
            let path: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(path);
            if crate::open_file(path).is_ok() {
                candidate = read(path);
            }
        } else if expanded.is_none() {
            // The first one that says that it is the default, or else the first one.
            for path in ctx.find_files(path, kind, true) {
                match read(&path) {
                    Some(section) if map.is_some() || section.is_default => return Some(section),
                    Some(section) => candidate = candidate.or(Some(section)),
                    None => {}
                }
            }
        }
        if candidate.is_none() {
            let map = map.map_or(String::new(), |map| format!("({})", lossy(map)));
            ctx.error(
                id::INVALID_INCLUDED_FILE,
                format_args!("Couldn't process include statement for '{name}{map}'"),
            );
        }
        candidate
    }

    /// The layout that an included file is for: `file:2`, that of the file with the statement, or the first one if
    /// the statement comes from the rules.
    fn group_of(&self, include: &Include, scope: &Scope) -> Option<usize> {
        let Some(modifier) = &include.modifier else {
            return if scope.depth == 0 {
                Some(0)
            } else {
                scope.group
            };
        };
        let number = atoi(modifier).cast_unsigned();
        let group = number.wrapping_sub(1) as usize;
        if group < MAX_LAYOUTS {
            return Some(group);
        }
        self.ctx.error(
            id::UNSUPPORTED_GROUP_INDEX,
            format_args!(
                "Cannot set explicit group to {number} - must be between 1..{MAX_LAYOUTS}; Ignoring group number"
            ),
        );
        scope.group
    }

    /// `HandleInclude...()`
    fn include(&self, includes: &[Include], kind: FileType, scope: &mut Scope) -> bool {
        if scope.depth >= MAX_INCLUDE_DEPTH {
            self.ctx.error(
                id::RECURSIVE_INCLUDE,
                format_args!("Exceeded include depth threshold ({MAX_INCLUDE_DEPTH})"),
            );
            scope.errors += 10;
            return false;
        }
        for include in includes {
            let Some(section) = self.find_include(include, kind) else {
                scope.errors += 10;
                return false;
            };
            let mut inner = Scope {
                depth: scope.depth + 1,
                modifiers: scope.modifiers.clone(),
                group: self.group_of(include, scope),
                ..Scope::default()
            };
            self.file(&section, &mut inner);
            scope.errors += inner.errors;
            if inner.errors > 0 {
                continue;
            }
            scope.modifiers = inner.modifiers;
            for led in inner.leds {
                if !self.add_led(scope, &led) {
                    scope.errors += 1;
                }
            }
        }
        scope.errors == 0
    }

    /// `Handle...File()`
    fn file(&self, section: &Section, scope: &mut Scope) {
        for statement in &section.statements {
            let is_good = match (section.kind, statement) {
                (kind, Statement::Include(_, _, includes)) => self.include(includes, kind, scope),
                (FileType::Keycodes, _) => self.keycodes(statement),
                (
                    FileType::Types | FileType::Compat | FileType::Symbols,
                    Statement::VirtualModifier(_, name, value),
                ) => scope.modifiers.declare(self.ctx, name, value.as_ref()),
                (FileType::Types, _) => self.types(statement, scope),
                (FileType::Compat, _) => self.compat(statement, scope),
                _ => self.symbols(statement, scope),
            };
            if !is_good {
                scope.errors += 1;
            }
            if scope.errors > MAX_ERRORS {
                let what = match section.kind {
                    FileType::Keycodes => "keycodes file",
                    FileType::Types => "keytypes file",
                    FileType::Compat => "compatibility map",
                    _ => "symbols file",
                };
                let text = format!("Abandoning {what} \"{}\"", section.display_name());
                if matches!(section.kind, FileType::Types | FileType::Symbols) {
                    self.ctx.error(id::INVALID_XKB_SYNTAX, text);
                } else {
                    self.ctx.plain_error(text);
                }
                break;
            }
        }
    }

    /// `HandleKeycodesFile()`
    fn keycodes(&self, statement: &Statement) -> bool {
        let ctx = self.ctx;
        match statement {
            Statement::KeyCode(_, _, code) => {
                (0..=MAX_KEYCODE).contains(code)
                    || self.plain_fail(format_args!(
                        "Illegal keycode {code}: must be between 0..{MAX_KEYCODE}; Key ignored"
                    ))
            }
            Statement::Alias(..) => true,
            Statement::Var(var) => {
                let Some((element, field, _)) = lhs(ctx, var) else {
                    return false;
                };
                if let Some(element) = element {
                    let (element, field) = (lossy(element), lossy(field));
                    return self.fail(
                        id::GLOBAL_DEFAULTS_WRONG_SCOPE,
                        format_args!(
                            "Cannot set global defaults for \"{element}\" element; Assignment to \
                             \"{element}.{field}\" ignored"
                        ),
                    );
                }
                any_of(field, &["minimum", "maximum"]) || self.unknown_default(field)
            }
            Statement::LedName(_, number, name) => {
                if !(1..=MAX_LEDS as i64).contains(number) {
                    return self.plain_fail(format_args!(
                        "Illegal indicator index ({number}) specified; must be between 1 .. {MAX_LEDS}; Ignored"
                    ));
                }
                expr::string(ctx, name).is_some()
                    || self.bad_type("indicator", b"name", &number.to_string(), "string")
            }
            _ => self.plain_fail(format_args!(
                "Keycode files may define key and indicator names only; Ignoring {}",
                statement.kind()
            )),
        }
    }

    fn unknown_default(&self, field: &[u8]) -> bool {
        self.fail(
            id::UNKNOWN_DEFAULT_FIELD,
            format_args!(
                "Default defined for unknown field \"{}\"; Ignored",
                lossy(field)
            ),
        )
    }

    /// `ReportBadType()`
    fn bad_type(&self, kind: &str, field: &[u8], name: &str, wanted: &str) -> bool {
        self.fail(
            id::WRONG_FIELD_TYPE,
            format_args!(
                "The {kind} {} field must be a {wanted}; Ignoring illegal assignment in {name}",
                lossy(field)
            ),
        )
    }

    /// `ReportNotArray()`: whether there is no index.
    fn is_plain(&self, kind: &str, field: &[u8], name: &str, index: Option<&Expr>) -> bool {
        index.is_none()
            || self.fail(
                id::WRONG_FIELD_TYPE,
                format_args!(
                    "The {kind} {} field is not an array; Ignoring illegal assignment in {name}",
                    lossy(field)
                ),
            )
    }

    /// `HandleKeyTypesFile()`
    fn types(&self, statement: &Statement, scope: &mut Scope) -> bool {
        let ctx = self.ctx;
        match statement {
            Statement::Type(name, body) => {
                let mut has_modifiers = false;
                let mut is_good = true;
                for var in body {
                    is_good &= self.type_field(name, var, scope, &mut has_modifiers);
                }
                // Counted twice, as in C.
                scope.errors += usize::from(!is_good);
                is_good
            }
            Statement::Var(var) => {
                let Some((element, field, _)) = lhs(ctx, var) else {
                    return false;
                };
                let Some(element) = element else {
                    return self.unknown_default(field);
                };
                if is_name(element, "type") {
                    ctx.error(
                        id::WRONG_STATEMENT_TYPE,
                        "Support for changing the default type has been removed; Statement ignored",
                    );
                    return true;
                }
                let (element, field) = (lossy(element), lossy(field));
                self.fail(
                    id::UNKNOWN_DEFAULT_FIELD,
                    format_args!(
                        "Default defined for unknown element \"{element}\"; Value for field \
                         \"{element}.{field}\" ignored"
                    ),
                )
            }
            _ => self.fail(
                id::WRONG_STATEMENT_TYPE,
                format_args!(
                    "Key type files may not include other declarations; Ignoring {}",
                    statement.kind()
                ),
            ),
        }
    }

    /// `HandleKeyTypeBody()` and `SetKeyTypeField()`
    fn type_field(&self, name: &[u8], var: &Var, scope: &Scope, has_modifiers: &mut bool) -> bool {
        let ctx = self.ctx;
        let name = lossy(name);
        let Some((element, field, index)) = lhs(ctx, var) else {
            return false;
        };
        if let Some(element) = element {
            let is_type = is_name(element, "type");
            let (element, field) = (lossy(element), lossy(field));
            if is_type {
                ctx.error(
                    id::INVALID_SET_DEFAULT_STATEMENT,
                    format_args!(
                        "Support for changing the default type has been removed; Statement \
                         \"{element}.{field}\" ignored."
                    ),
                );
            } else {
                ctx.error(
                    id::GLOBAL_DEFAULTS_WRONG_SCOPE,
                    format_args!(
                        "Cannot set global defaults for \"{element}\" element within a key type statement: move \
                         statements to the global file scope. Assignment to \"{element}.{field}\" ignored."
                    ),
                );
            }
            return is_type;
        }

        let mask = |expr| expr::modifier_mask(ctx, expr, &scope.modifiers, Which::Both);
        let missing_index = |what: &str| {
            self.fail(
                id::EXPECTED_ARRAY_ENTRY,
                format_args!(
                    "Missing subscript for key type {what}; Ignoring illegal assignment in {name}"
                ),
            )
        };
        let bad_index = |what: &str, wanted: &str, number: u16| {
            self.fail(
                number,
                format_args!(
                    "The key type {what} field must be a {wanted}; Ignoring illegal assignment in {name}"
                ),
            )
        };
        if is_name(field, "modifiers") {
            let is_first = !std::mem::replace(has_modifiers, true);
            if index.is_some() {
                return self.plain_fail(format_args!(
                    "The modifiers field of a key type is not an array; Illegal array subscript ignored"
                ));
            }
            if mask(&var.value).is_none() {
                return self.fail(
                    id::UNSUPPORTED_MODIFIER_MASK,
                    format_args!(
                        "Key type mask field must be a modifier mask; Key type definition ignored"
                    ),
                );
            }
            return is_first;
        }
        if is_name(field, "map") {
            let Some(index) = index else {
                return missing_index("map entry");
            };
            if mask(index).is_none() {
                return bad_index("map entry", "modifier mask", id::UNSUPPORTED_MODIFIER_MASK);
            }
            return expr::level(ctx, &var.value).is_some()
                || self.fail(
                    id::UNSUPPORTED_SHIFT_LEVEL,
                    format_args!(
                        "Level specifications in a key type must be integer; Ignoring malformed level \
                         specification"
                    ),
                );
        }
        if is_name(field, "preserve") {
            let Some(index) = index else {
                return missing_index("preserve entry");
            };
            if mask(index).is_none() {
                return bad_index(
                    "preserve entry",
                    "modifier mask",
                    id::UNSUPPORTED_MODIFIER_MASK,
                );
            }
            return mask(&var.value).is_some()
                || self.fail(
                    id::UNSUPPORTED_MODIFIER_MASK,
                    format_args!(
                        "Preserve value in a key type is not a modifier mask; Ignoring preserve in type {name}"
                    ),
                );
        }
        if any_of(field, &["levelname", "level_name"]) {
            let Some(index) = index else {
                return missing_index("level name");
            };
            let Some(level) = expr::level(ctx, index) else {
                return bad_index("level name", "integer", id::UNSUPPORTED_SHIFT_LEVEL);
            };
            return expr::string(ctx, &var.value).is_some()
                || self.fail(
                    id::WRONG_FIELD_TYPE,
                    format_args!(
                        "Non-string name for level {level} in key type {name}; Ignoring illegal level name \
                         definition"
                    ),
                );
        }
        self.fail(
            id::UNKNOWN_FIELD,
            format_args!(
                "Unknown field \"{}\" in key type \"{name}\"; Definition ignored",
                lossy(field)
            ),
        )
    }

    /// `HandleCompatMapFile()`
    fn compat(&self, statement: &Statement, scope: &mut Scope) -> bool {
        let ctx = self.ctx;
        match statement {
            Statement::Interpret(_, matched, body) => {
                if !matched
                    .as_ref()
                    .is_none_or(|matched| self.is_predicate(matched, scope))
                {
                    return self.plain_fail(format_args!(
                        "Couldn't determine matching modifiers; Symbol interpretation ignored"
                    ));
                }
                let mut is_good = true;
                for var in body {
                    is_good &= self.interpret_field(var, scope);
                }
                scope.errors += usize::from(!is_good);
                is_good
            }
            Statement::Group(..) => true,
            Statement::LedMap(_, name, body) => {
                let mut is_good = true;
                for var in body {
                    is_good &= self.led_var(name, var, scope);
                }
                is_good && self.add_led(scope, name)
            }
            Statement::Var(var) => {
                let Some((element, field, index)) = lhs(ctx, var) else {
                    return false;
                };
                match element {
                    None => self.unknown_default(field),
                    Some(element) if is_name(element, "interpret") => {
                        self.set_interpret_field(field, index, &var.value, scope)
                    }
                    Some(element) if is_name(element, "indicator") => {
                        self.led_field("default", field, index, &var.value, scope)
                    }
                    Some(element) => action::check_default(
                        ctx,
                        (element, field, index),
                        &var.value,
                        &scope.modifiers,
                    ),
                }
            }
            _ => self.plain_fail(format_args!(
                "Compat files may not include other types; Ignoring {}",
                statement.kind()
            )),
        }
    }

    /// `ResolveStateAndPredicate()`: `AnyOf(mask)`, `any`, or only the mask.
    fn is_predicate(&self, expr: &Expr, scope: &Scope) -> bool {
        let mask = match expr {
            Expr::Action(name, args) => {
                let names = ["NoneOf", "AnyOfOrNone", "AnyOf", "AllOf", "Exactly"];
                let [mask] = args.as_slice() else {
                    return self.bad_predicate(name);
                };
                if !any_of(name, &names) {
                    return self.bad_predicate(name);
                }
                mask
            }
            Expr::Ident(name) if is_name(name, "any") => return true,
            expr => expr,
        };
        expr::modifier_mask(self.ctx, mask, &scope.modifiers, Which::Real).is_some()
    }

    fn bad_predicate(&self, name: &[u8]) -> bool {
        self.plain_fail(format_args!(
            "Illegal modifier predicate \"{}\"; Ignored",
            lossy(name)
        ))
    }

    fn interpret_field(&self, var: &Var, scope: &Scope) -> bool {
        let Some((element, field, index)) = lhs(self.ctx, var) else {
            return false;
        };
        if let Some(element) = element {
            let (element, field) = (lossy(element), lossy(field));
            return self.plain_fail(format_args!(
                "Cannot set a global default value for \"{element}\" element from within an interpret \
                 statement; Move assignment to \"{element}.{field}\" to the global file scope"
            ));
        }
        self.set_interpret_field(field, index, &var.value, scope)
    }

    /// `SetInterpField()`
    fn set_interpret_field(
        &self,
        field: &[u8],
        index: Option<&Expr>,
        value: &Expr,
        scope: &Scope,
    ) -> bool {
        const KIND: &str = "symbol interpretation";
        let ctx = self.ctx;
        let name = "interpret";
        if is_name(field, "action") {
            if !self.is_plain(KIND, field, name, index) {
                return false;
            }
            let Expr::Actions(actions) = value else {
                return action::check(ctx, value, &scope.modifiers);
            };
            if actions.len() > MAX_PER_LEVEL {
                return self.plain_fail(format_args!(
                    "Interpret has too many actions; expected max {MAX_PER_LEVEL}, got: {}",
                    actions.len()
                ));
            }
            return actions
                .iter()
                .all(|action| action::check(ctx, action, &scope.modifiers));
        }
        let (is_good, wanted) = if any_of(field, &["virtualmodifier", "virtualmod"]) {
            if !self.is_plain(KIND, field, name, index) {
                return false;
            }
            (
                expr::virtual_modifier(ctx, value, &scope.modifiers).is_some(),
                "virtual modifier",
            )
        } else if is_name(field, "repeat") {
            if !self.is_plain(KIND, field, name, index) {
                return false;
            }
            (expr::boolean(ctx, value).is_some(), "boolean")
        } else if is_name(field, "locking") {
            return true;
        } else if any_of(field, &["usemodmap", "usemodmapmods"]) {
            if !self.is_plain(KIND, field, name, index) {
                return false;
            }
            (
                expr::enumeration(ctx, value, USE_MODMAP).is_some(),
                "level specification",
            )
        } else {
            return self.plain_fail(format_args!(
                "Unknown {KIND} field \"{}\"; Ignoring assignment to unknown field",
                lossy(field)
            ));
        };
        is_good || self.bad_type(KIND, field, name, wanted)
    }

    fn led_var(&self, name: &[u8], var: &Var, scope: &Scope) -> bool {
        let Some((element, field, index)) = lhs(self.ctx, var) else {
            return false;
        };
        if let Some(element) = element {
            let (element, field) = (lossy(element), lossy(field));
            return self.fail(
                id::GLOBAL_DEFAULTS_WRONG_SCOPE,
                format_args!(
                    "Cannot set defaults for \"{element}\" element in indicator map; Assignment to \
                     {element}.{field} ignored"
                ),
            );
        }
        self.led_field(&lossy(name), field, index, &var.value, scope)
    }

    /// `SetLedMapField()`
    fn led_field(
        &self,
        name: &str,
        field: &[u8],
        index: Option<&Expr>,
        value: &Expr,
        scope: &Scope,
    ) -> bool {
        const KIND: &str = "indicator map";
        const IGNORED: [&str; 7] = [
            "allowexplicit",
            "driveskbd",
            "driveskeyboard",
            "leddriveskbd",
            "leddriveskeyboard",
            "indicatordriveskbd",
            "indicatordriveskeyboard",
        ];
        let ctx = self.ctx;
        let resolve: (&dyn Fn() -> Option<u32>, &str) = if any_of(field, &["modifiers", "mods"]) {
            (
                &|| expr::modifier_mask(ctx, value, &scope.modifiers, Which::Both),
                "modifier mask",
            )
        } else if is_name(field, "groups") {
            (&|| expr::group_mask(ctx, value), "group mask")
        } else if any_of(field, &["controls", "ctrls"]) {
            (&|| expr::mask(ctx, value, expr::CONTROLS), "controls mask")
        } else if any_of(field, &["whichmodstate", "whichmodifierstate"]) {
            (
                &|| expr::mask(ctx, value, expr::MODIFIER_COMPONENTS),
                "mask of modifier state components",
            )
        } else if is_name(field, "whichgroupstate") {
            (
                &|| expr::mask(ctx, value, expr::GROUP_COMPONENTS),
                "mask of group state components",
            )
        } else if any_of(field, &IGNORED) {
            return true;
        } else if is_name(field, "index") {
            ctx.plain_error("The \"index\" field in indicator statements is unsupported; Ignored");
            return true;
        } else {
            return self.plain_fail(format_args!(
                "Unknown field \"{}\" in map for {name} indicator; Definition ignored",
                lossy(field)
            ));
        };
        let (value, wanted) = resolve;
        self.is_plain(KIND, field, name, index)
            && (value().is_some() || self.bad_type(KIND, field, name, wanted))
    }

    /// `AddLedMap()`
    fn add_led(&self, scope: &mut Scope, name: &Name) -> bool {
        if scope.leds.contains(name) {
            return true;
        }
        if scope.leds.len() >= MAX_LEDS {
            return self.plain_fail(format_args!("Too many LEDs defined (maximum {MAX_LEDS})"));
        }
        scope.leds.push(name.clone());
        true
    }

    /// `HandleSymbolsFile()`
    fn symbols(&self, statement: &Statement, scope: &mut Scope) -> bool {
        match statement {
            Statement::Symbols(_, name, body) => {
                let mut groups = scope.default_groups.clone();
                let mut is_good = true;
                for var in body {
                    is_good &= self.key_var(name, var, scope, &mut groups);
                }
                scope.errors += usize::from(!is_good);
                is_good
            }
            Statement::Var(var) => self.symbols_default(var, scope),
            Statement::ModifierMap(_, name, _) => {
                is_name(name, "none")
                    || scope.modifiers.index(name, Which::Real).is_some()
                    || self.fail(
                        id::INVALID_REAL_MODIFIER,
                        format_args!(
                            "Illegal modifier map definition; Ignoring map for non-modifier \"{}\"",
                            lossy(name)
                        ),
                    )
            }
            _ => self.fail(
                id::WRONG_STATEMENT_TYPE,
                format_args!(
                    "Symbols files may not include other types; Ignoring {}",
                    statement.kind()
                ),
            ),
        }
    }

    /// `HandleGlobalVar()`
    fn symbols_default(&self, var: &Var, scope: &mut Scope) -> bool {
        const IGNORED: [(&[&str], &str); 4] = [
            (
                &["groupswrap", "wrapgroups"],
                "Global \"groupswrap\" not supported; Ignored",
            ),
            (
                &["groupsclamp", "clampgroups"],
                "Global \"groupsclamp\" not supported; Ignored",
            ),
            (
                &["groupsredirect", "redirectgroups"],
                "Global \"groupsredirect\" not supported; Ignored",
            ),
            (
                &["allownone"],
                "Radio groups not supported; Ignoring \"allownone\" specification",
            ),
        ];
        let ctx = self.ctx;
        let Some((element, field, index)) = lhs(ctx, var) else {
            return false;
        };
        if let Some(element) = element {
            if !is_name(element, "key") {
                return action::check_default(
                    ctx,
                    (element, field, index),
                    &var.value,
                    &scope.modifiers,
                );
            }
            let mut groups = Vec::new();
            let is_good = self.key_field("<*>", field, index, &var.value, scope, &mut groups);
            if var.merge == Merge::Replace {
                scope.default_groups = groups;
            } else {
                let len = scope.default_groups.len().max(groups.len());
                scope.default_groups.resize(len, Group::default());
                for (all, new) in scope.default_groups.iter_mut().zip(groups) {
                    all.symbols |= new.symbols;
                    all.actions |= new.actions;
                }
            }
            return is_good;
        }
        if any_of(field, &["name", "groupname"]) {
            return self.group_name(index, &var.value, scope);
        }
        match IGNORED.iter().find(|(names, _)| any_of(field, names)) {
            Some((_, text)) => {
                ctx.error(id::UNSUPPORTED_SYMBOLS_FIELD, text);
                true
            }
            None => self.unknown_default(field),
        }
    }

    /// `SetGroupName()`
    fn group_name(&self, index: Option<&Expr>, value: &Expr, scope: &Scope) -> bool {
        // C only warns of the missing index and of a second group, but both are errors.
        let Some(index) = index else {
            return false;
        };
        let Some(group) = expr::group(self.ctx, index) else {
            return self.fail(
                id::UNSUPPORTED_GROUP_INDEX,
                format_args!(
                    "Illegal index in group name definition; Definition with non-integer array index ignored"
                ),
            );
        };
        if expr::string(self.ctx, value).is_none() {
            return self.fail(
                id::WRONG_FIELD_TYPE,
                format_args!("Group name must be a string; Illegal name for group {group} ignored"),
            );
        }
        scope.group.is_none() || group == 1
    }

    /// `HandleSymbolsBody()`
    fn key_var(&self, name: &[u8], var: &Var, scope: &Scope, groups: &mut Vec<Group>) -> bool {
        let name = format!("<{}>", lossy(name));
        let Some(lhs) = &var.name else {
            let is_actions = matches!(&var.value, Expr::Levels(levels)
                if matches!(levels.first(), Some(Expr::Actions(_))));
            let field: &[u8] = if is_actions { b"actions" } else { b"symbols" };
            return self.key_field(&name, field, None, &var.value, scope, groups);
        };
        let Some((element, field, index)) = expr::lhs(self.ctx, lhs) else {
            return false;
        };
        if let Some(element) = element {
            let (element, field) = (lossy(element), lossy(field));
            return self.fail(
                id::GLOBAL_DEFAULTS_WRONG_SCOPE,
                format_args!(
                    "Cannot set global defaults for \"{element}\" element within a key statement: move statements \
                     to the global file scope. Assignment to \"{element}.{field}\" ignored."
                ),
            );
        }
        self.key_field(&name, field, index, &var.value, scope, groups)
    }

    /// `SetSymbolsField()`
    fn key_field(
        &self,
        name: &str,
        field: &[u8],
        index: Option<&Expr>,
        value: &Expr,
        scope: &Scope,
        groups: &mut Vec<Group>,
    ) -> bool {
        let ctx = self.ctx;
        let starts_with = |text: &str| {
            field
                .get(..text.len())
                .is_some_and(|start| is_name(start, text))
        };
        if is_name(field, "type") {
            return self.key_type(name, index, value, groups);
        }
        if is_name(field, "symbols") {
            return self.key_symbols(name, index, value, groups);
        }
        if is_name(field, "actions") {
            return self.key_actions(name, index, value, scope, groups);
        }
        let (is_good, number, wanted) = if any_of(
            field,
            &["vmods", "virtualmods", "virtualmodifiers"],
        ) {
            (
                expr::modifier_mask(ctx, value, &scope.modifiers, Which::Virtual).is_some(),
                id::UNSUPPORTED_MODIFIER_MASK,
                format!(
                    "Expected a virtual modifier mask, found {}; Ignoring virtual modifiers definition for key {name}",
                    value.kind()
                ),
            )
        } else if any_of(
            field,
            &[
                "locking",
                "lock",
                "locks",
                "radiogroup",
                "permanentradiogroup",
                "allownone",
            ],
        ) || starts_with("overlay")
            || starts_with("permanentoverlay")
        {
            return true;
        } else if any_of(field, &["repeating", "repeats", "repeat"]) {
            (
                expr::enumeration(ctx, value, REPEAT).is_some(),
                id::INVALID_VALUE,
                format!("Illegal repeat setting for {name}; Non-boolean repeat setting ignored"),
            )
        } else if any_of(field, &["groupswrap", "wrapgroups"]) {
            (
                expr::boolean(ctx, value).is_some(),
                id::INVALID_VALUE,
                format!("Illegal groupsWrap setting for {name}; Non-boolean value ignored"),
            )
        } else if any_of(field, &["groupsclamp", "clampgroups"]) {
            (
                expr::boolean(ctx, value).is_some(),
                id::INVALID_VALUE,
                format!("Illegal groupsClamp setting for {name}; Non-boolean value ignored"),
            )
        } else if any_of(field, &["groupsredirect", "redirectgroups"]) {
            (
                expr::group(ctx, value).is_some(),
                id::UNSUPPORTED_GROUP_INDEX,
                format!(
                    "Illegal group index for redirect of key {name}; Definition with non-integer group ignored"
                ),
            )
        } else {
            (
                false,
                id::UNKNOWN_FIELD,
                format!(
                    "Unknown field \"{}\" in a symbol interpretation; Definition ignored",
                    lossy(field)
                ),
            )
        };
        is_good || self.fail(number, format_args!("{wanted}"))
    }

    fn key_type(
        &self,
        name: &str,
        index: Option<&Expr>,
        value: &Expr,
        groups: &mut Vec<Group>,
    ) -> bool {
        if expr::string(self.ctx, value).is_none() {
            return self.fail(
                id::WRONG_FIELD_TYPE,
                format_args!(
                    "The type field of a key symbol map must be a string; Ignoring illegal type definition"
                ),
            );
        }
        let Some(index) = index else {
            return true;
        };
        let Some(group) = expr::group(self.ctx, index) else {
            return self.fail(
                id::UNSUPPORTED_GROUP_INDEX,
                format_args!(
                    "Illegal group index for type of key {name}; Definition with non-integer array index ignored"
                ),
            );
        };
        groups.resize(groups.len().max(group), Group::default());
        true
    }

    /// `GetGroupIndex()`: the group with this index, or the first one that has none of these.
    fn group_index(
        &self,
        name: &str,
        what: &str,
        index: Option<&Expr>,
        groups: &mut Vec<Group>,
        is_defined: fn(&mut Group) -> &mut bool,
    ) -> Option<usize> {
        let i = match index {
            Some(index) => {
                let group = expr::group(self.ctx, index);
                if group.is_none() {
                    self.ctx.error(
                        id::UNSUPPORTED_GROUP_INDEX,
                        format_args!(
                            "Illegal group index for {what} of key {name}\nDefinition with non-integer array \
                             index ignored"
                        ),
                    );
                }
                group? - 1
            }
            None => groups
                .iter_mut()
                .position(|group| !*is_defined(group))
                .unwrap_or(groups.len()),
        };
        if i >= MAX_LAYOUTS {
            self.ctx.error(
                id::UNSUPPORTED_GROUP_INDEX,
                format_args!(
                    "Too many groups of {what} for key {name} (max {MAX_LAYOUTS}); Ignoring {what} defined for \
                     extra groups"
                ),
            );
            return None;
        }
        groups.resize(groups.len().max(i + 1), Group::default());
        Some(i)
    }

    /// `AddSymbolsToKey()`
    fn key_symbols(
        &self,
        name: &str,
        index: Option<&Expr>,
        value: &Expr,
        groups: &mut Vec<Group>,
    ) -> bool {
        let Some(i) = self.group_index(name, "symbols", index, groups, |g| &mut g.symbols) else {
            return false;
        };
        let has_symbols = std::mem::replace(&mut groups[i].symbols, true);
        let group = i + 1;
        let levels = match value {
            Expr::EmptyList => return true,
            Expr::Levels(levels) if matches!(levels.first(), Some(Expr::KeySyms(_))) => levels,
            _ => {
                return self.fail(
                    id::WRONG_FIELD_TYPE,
                    format_args!(
                        "Expected a list of symbols, found {}; Ignoring symbols for group {group} of {name}",
                        value.kind()
                    ),
                );
            }
        };
        if has_symbols {
            return self.fail(
                id::CONFLICTING_KEY_SYMBOLS_ENTRY,
                format_args!(
                    "Symbols for key {name}, group {group} already defined; Ignoring duplicate definition"
                ),
            );
        }
        for (level, symbols) in (1..).zip(levels) {
            if let Expr::KeySyms(symbols) = symbols
                && symbols.len() > MAX_PER_LEVEL
            {
                return self.plain_fail(format_args!(
                    "Key {name} has too many keysyms for group {group}, level {level}; expected max \
                     {MAX_PER_LEVEL}, got: {}",
                    symbols.len()
                ));
            }
        }
        true
    }

    /// `AddActionsToKey()`: an action that is not right is left out, which is no mistake.
    fn key_actions(
        &self,
        name: &str,
        index: Option<&Expr>,
        value: &Expr,
        scope: &Scope,
        groups: &mut Vec<Group>,
    ) -> bool {
        let Some(i) = self.group_index(name, "actions", index, groups, |g| &mut g.actions) else {
            return false;
        };
        let has_actions = std::mem::replace(&mut groups[i].actions, true);
        let group = i + 1;
        // An expression may be the actions of a single level.
        let levels = match value {
            Expr::EmptyList => return true,
            Expr::Actions(_) => std::slice::from_ref(value),
            Expr::Levels(levels) if matches!(levels.first(), Some(Expr::Actions(_))) => levels,
            _ => {
                return self.fail(
                    id::INVALID_EXPRESSION_TYPE,
                    format_args!(
                        "Bad expression type ({}) for action list value; Ignoring actions for group {i} of {name}",
                        value.number()
                    ),
                );
            }
        };
        if has_actions {
            return self.fail(
                id::CONFLICTING_KEY_ACTION,
                format_args!("Actions for key {name}, group {i} already defined"),
            );
        }
        for (level, actions) in (1..).zip(levels) {
            let Expr::Actions(actions) = actions else {
                continue;
            };
            if actions.len() > MAX_PER_LEVEL {
                return self.plain_fail(format_args!(
                    "Key {name} has too many actions for group {group}, level {level}; expected max \
                     {MAX_PER_LEVEL}, got: {}",
                    actions.len()
                ));
            }
            for action in actions {
                if !action::check(self.ctx, action, &scope.modifiers) {
                    self.ctx.error(
                        id::INVALID_VALUE,
                        format_args!(
                            "Illegal action definition for {name}; Action for group {group}/level {level} ignored"
                        ),
                    );
                }
            }
        }
        true
    }
}

/// The left side of a variable, which only the levels of a key do not have.
fn lhs<'a>(ctx: &Context<'_>, var: &'a Var) -> Option<expr::Lhs<'a>> {
    expr::lhs(ctx, var.name.as_ref()?)
}

/// `XkbFileFromComponents()`, and what comes of it: false after a message.
pub fn compile(ctx: &Context<'_>, components: &Components) -> bool {
    let mut sections = Vec::new();
    for (kind, text) in [
        (FileType::Keycodes, &components.keycodes),
        (FileType::Types, &components.types),
        (FileType::Compat, &components.compat),
        (FileType::Symbols, &components.symbols),
    ] {
        let Some(include) = parse_includes(ctx, text, Merge::Default) else {
            ctx.error(
                id::KEYMAP_COMPILATION_FAILED,
                "Failed to generate parsed XKB file from components",
            );
            return false;
        };
        sections.push(Section {
            kind,
            name: None,
            is_default: false,
            statements: vec![include],
            sections: Vec::new(),
        });
    }
    compile_sections(ctx, &sections)
}

/// `CompileKeymap()`: false after a message.
pub fn compile_sections(ctx: &Context<'_>, sections: &[Section]) -> bool {
    let compiler = Compiler { ctx };
    let mut modifiers = Modifiers::default();
    for kind in [
        FileType::Keycodes,
        FileType::Types,
        FileType::Compat,
        FileType::Symbols,
    ] {
        // Any of them may be missing, and only the first one counts.
        let Some(section) = sections.iter().find(|section| section.kind == kind) else {
            continue;
        };
        let mut scope = Scope {
            modifiers,
            ..Scope::default()
        };
        compiler.file(section, &mut scope);
        if scope.errors > 0 {
            ctx.plain_error(format_args!("Failed to compile {kind}"));
            ctx.error(id::KEYMAP_COMPILATION_FAILED, "Failed to compile keymap");
            return false;
        }
        modifiers = scope.modifiers;
    }
    true
}
