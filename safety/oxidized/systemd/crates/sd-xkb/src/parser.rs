//! `src/xkbcomp/parser.y` of libxkbcommon, as a recursive descent.
//!
//! Which key symbols there are does not matter for whether a keymap compiles, so names of key symbols are not looked up:
//! C only warns of one that is unknown.

use crate::ast::{Binary, Expr, Merge, Name, Section, Statement, Unary, Var, parse_includes};
use crate::context::{FileType, id};
use crate::lexer::{Keyword, Token, lex};
use crate::scanner::Scanner;

/// Expressions in expressions. The parser of C stops at 10000 states, and nobody needs more than a few.
const MAX_DEPTH: usize = 200;

/// A message was given already.
#[derive(Debug)]
pub struct Invalid;

type Result<T = ()> = std::result::Result<T, Invalid>;

pub struct Parser<'a, 'b> {
    scanner: &'b mut Scanner<'a>,
    token: Token,
    depth: usize,
}

fn sign(b: u8) -> Token {
    Token::Sign(b)
}

/// Keywords that are names in front of a `.`, `=`, `[` or `(` as well.
fn element(keyword: Keyword) -> Option<Name> {
    matches!(
        keyword,
        Keyword::Action
            | Keyword::Interpret
            | Keyword::Type
            | Keyword::Key
            | Keyword::Group
            | Keyword::ModifierMap
            | Keyword::Indicator
            | Keyword::Shape
            | Keyword::Row
            | Keyword::Section
            | Keyword::Text
    )
    .then(|| keyword.name().into())
}

impl<'a, 'b> Parser<'a, 'b> {
    fn new(scanner: &'b mut Scanner<'a>) -> Self {
        let token = lex(scanner);
        Self {
            scanner,
            token,
            depth: 0,
        }
    }

    fn next(&mut self) -> Token {
        let next = lex(self.scanner);
        std::mem::replace(&mut self.token, next)
    }

    fn unexpected<T>(&self) -> Result<T> {
        if self.token != Token::Error {
            self.scanner.error(
                id::INVALID_XKB_SYNTAX,
                format_args!("syntax error, unexpected {}", self.token.name()),
            );
        } else {
            self.scanner.error(
                id::INVALID_XKB_SYNTAX,
                "syntax error, unexpected invalid token",
            );
        }
        Err(Invalid)
    }

    fn is(&self, b: u8) -> bool {
        self.token == sign(b)
    }

    fn take(&mut self, b: u8) -> bool {
        let found = self.is(b);
        if found {
            self.next();
        }
        found
    }

    fn expect(&mut self, b: u8) -> Result {
        if self.take(b) {
            Ok(())
        } else {
            self.unexpected()
        }
    }

    fn take_keyword(&mut self, keyword: Keyword) -> bool {
        let found = self.token == Token::Keyword(keyword);
        if found {
            self.next();
        }
        found
    }

    fn string(&mut self) -> Result<Name> {
        match &mut self.token {
            Token::String(name) => {
                let name = std::mem::take(name);
                self.next();
                Ok(name)
            }
            _ => self.unexpected(),
        }
    }

    fn ident(&mut self) -> Result<Name> {
        let name = match &mut self.token {
            Token::Ident(name) => std::mem::take(name),
            Token::Keyword(Keyword::Default) => b"default".into(),
            _ => return self.unexpected(),
        };
        self.next();
        Ok(name)
    }

    fn key_name(&mut self) -> Result<Name> {
        match &mut self.token {
            Token::KeyName(name) => {
                let name = std::mem::take(name);
                self.next();
                Ok(name)
            }
            _ => self.unexpected(),
        }
    }

    fn integer(&mut self) -> Result<i64> {
        match self.token {
            Token::Integer(value) | Token::Digit(value) => {
                self.next();
                Ok(value)
            }
            _ => self.unexpected(),
        }
    }

    /// `FieldSpec`
    fn field(&mut self) -> Result<Name> {
        if let Token::Keyword(keyword) = self.token
            && let Some(name) = element(keyword)
        {
            self.next();
            return Ok(name);
        }
        self.ident()
    }

    fn is_field(&self) -> bool {
        match self.token {
            Token::Ident(_) | Token::Keyword(Keyword::Default) => true,
            Token::Keyword(keyword) => element(keyword).is_some(),
            _ => false,
        }
    }

    /// Items with commas between them.
    fn list<T>(&mut self, item: impl Fn(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut out = vec![item(self)?];
        while self.take(b',') {
            out.push(item(self)?);
        }
        Ok(out)
    }

    /// The rest of `Lhs`, behind the first name.
    fn lhs(&mut self, first: Name) -> Result<Expr> {
        let second = if self.take(b'.') {
            Some(self.field()?)
        } else {
            None
        };
        if self.take(b'[') {
            let entry = Box::new(self.expr(0)?);
            self.expect(b']')?;
            return Ok(match second {
                Some(field) => Expr::Array(Some(first), field, entry),
                None => Expr::Array(None, first, entry),
            });
        }
        Ok(match second {
            Some(field) => Expr::Field(first, field),
            None => Expr::Ident(first),
        })
    }

    /// `ExprList` and the parenthesis behind it. There may be nothing in front of the first comma.
    fn arguments(&mut self) -> Result<Vec<Expr>> {
        let mut out = Vec::new();
        if !self.is(b')') && !self.is(b',') {
            out.push(self.expr(0)?);
        }
        while self.take(b',') {
            out.push(self.expr(0)?);
        }
        self.expect(b')')?;
        Ok(out)
    }

    fn action(&mut self) -> Result<Expr> {
        let name = self.field()?;
        self.expect(b'(')?;
        Ok(Expr::Action(name, self.arguments()?))
    }

    /// `Expr`, up to an operator that binds less than `level`.
    fn expr(&mut self, level: u8) -> Result<Expr> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.scanner.plain_error("memory exhausted");
            return Err(Invalid);
        }
        let mut left = self.term()?;
        let is_name = matches!(left, Expr::Ident(_) | Expr::Field(..) | Expr::Array(..));
        if is_name && self.take(b'=') {
            // Takes everything that follows.
            let value = self.expr(0)?;
            left = Expr::Binary(Binary::Assign, Box::new(left), Box::new(value));
        }
        loop {
            let (op, op_level) = match self.token {
                Token::Sign(b'+') => (Binary::Add, 1),
                Token::Sign(b'-') => (Binary::Subtract, 1),
                Token::Sign(b'*') => (Binary::Multiply, 2),
                Token::Sign(b'/') => (Binary::Divide, 2),
                _ => break,
            };
            if op_level <= level {
                break;
            }
            self.next();
            let right = self.expr(op_level)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        self.depth -= 1;
        Ok(left)
    }

    fn term(&mut self) -> Result<Expr> {
        let unary = match self.token {
            Token::Sign(b'-') => Some(Unary::Negate),
            Token::Sign(b'+') => Some(Unary::Plus),
            Token::Sign(b'!') => Some(Unary::Not),
            Token::Sign(b'~') => Some(Unary::Invert),
            _ => None,
        };
        if let Some(op) = unary {
            self.next();
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                self.scanner.plain_error("memory exhausted");
                return Err(Invalid);
            }
            let child = self.term()?;
            self.depth -= 1;
            return Ok(Expr::Unary(op, Box::new(child)));
        }
        if self.is_field() {
            let name = self.field()?;
            if self.take(b'(') {
                return Ok(Expr::Action(name, self.arguments()?));
            }
            return self.lhs(name);
        }
        if self.take(b'(') {
            let inner = self.expr(0)?;
            self.expect(b')')?;
            // Not a name any more that could be assigned to.
            return Ok(match inner {
                Expr::Ident(_) | Expr::Field(..) | Expr::Array(..) if self.is(b'=') => {
                    return self.unexpected();
                }
                inner => inner,
            });
        }
        if self.take(b'{') {
            if self.take(b'}') {
                return Ok(Expr::Actions(Vec::new()));
            }
            let actions = self.list(Self::action)?;
            self.expect(b'}')?;
            return Ok(Expr::Actions(actions));
        }
        let term = match &mut self.token {
            Token::String(text) => Expr::String(std::mem::take(text)),
            Token::KeyName(name) => Expr::KeyName(std::mem::take(name)),
            Token::Integer(value) | Token::Digit(value) => Expr::Integer(*value),
            Token::Float => Expr::Float,
            _ => return self.unexpected(),
        };
        self.next();
        Ok(term)
    }

    /// `VarDecl`
    fn var(&mut self, merge: Merge) -> Result<Var> {
        if self.take(b'!') {
            let name = self.ident()?;
            self.expect(b';')?;
            return Ok(Var {
                merge,
                name: Some(Expr::Ident(name)),
                value: Expr::Boolean(false),
            });
        }
        let is_ident = matches!(
            self.token,
            Token::Ident(_) | Token::Keyword(Keyword::Default)
        );
        let name = self.field()?;
        if is_ident && self.take(b';') {
            return Ok(Var {
                merge,
                name: Some(Expr::Ident(name)),
                value: Expr::Boolean(true),
            });
        }
        self.assignment(merge, name)
    }

    /// The rest of a [`Parser::var()`] behind the first name.
    fn assignment(&mut self, merge: Merge, name: Name) -> Result<Var> {
        let name = Some(self.lhs(name)?);
        self.expect(b'=')?;
        let value = self.expr(0)?;
        self.expect(b';')?;
        Ok(Var { merge, name, value })
    }

    /// `{ VarDeclList };`
    fn vars(&mut self) -> Result<Vec<Var>> {
        self.expect(b'{')?;
        let mut out = Vec::new();
        while !self.take(b'}') {
            out.push(self.var(Merge::Default)?);
        }
        self.expect(b';')?;
        Ok(out)
    }

    /// `KeySymLit`
    fn is_key_sym(&self) -> bool {
        matches!(
            self.token,
            Token::Ident(_)
                | Token::Keyword(Keyword::Section)
                | Token::Digit(_)
                | Token::Integer(_)
        )
    }

    /// `ExprKeySymListAppendString()`: a symbol for each character of a string.
    fn string_key_syms(&mut self, out: &mut Vec<u32>) -> Result {
        let Token::String(text) = &self.token else {
            return self.unexpected();
        };
        match str::from_utf8(text) {
            Ok(text) => {
                out.extend(text.chars().map(u32::from));
                self.next();
                Ok(())
            }
            Err(e) => {
                self.scanner.error(
                    id::INVALID_FILE_ENCODING,
                    format_args!(
                        "Cannot convert string to keysyms: Invalid UTF-8 encoding starting at byte position {}.",
                        e.valid_up_to() + 1
                    ),
                );
                Err(Invalid)
            }
        }
    }

    /// `KeySymList` and the brace behind it.
    fn key_sym_list(&mut self, out: &mut Vec<u32>) -> Result {
        loop {
            if let Token::String(_) = self.token {
                self.string_key_syms(out)?;
            } else if self.is_key_sym() {
                out.extend(key_sym(&self.next()));
            } else {
                return self.unexpected();
            }
            if !self.take(b',') {
                return self.expect(b'}');
            }
        }
    }

    /// `KeySym`, which may be a string with a single character.
    fn single_key_sym(&mut self) -> Result<u32> {
        if self.is_key_sym() {
            return Ok(key_sym(&self.next()).unwrap_or(0));
        }
        let Token::String(text) = &self.token else {
            return self.unexpected();
        };
        let error = |parser: &Self, what: &str| {
            parser.scanner.error(
                id::INVALID_FILE_ENCODING,
                format_args!("Cannot convert string to single keysym: {what}"),
            );
            Err(Invalid)
        };
        let Ok(decoded) = str::from_utf8(text) else {
            return error(self, "Invalid UTF-8 encoding.");
        };
        let mut chars = decoded.chars();
        match (chars.next(), chars.next()) {
            (None, _) => {
                self.scanner
                    .plain_error("Cannot convert string to single keysym: empty string.");
                Err(Invalid)
            }
            (Some(c), None) => {
                self.next();
                Ok(c.into())
            }
            _ => error(
                self,
                &format!("Expected a single Unicode code point, got: \"{decoded}\"."),
            ),
        }
    }

    /// `MultiKeySymOrActionList`, behind the bracket: either symbols or actions for each level, not both. Empty braces are
    /// both.
    fn levels(&mut self) -> Result<Expr> {
        let mut levels = Vec::new();
        let mut empty = 0;
        // Nothing may be in front of the first comma.
        if !self.take(b',') && self.take(b']') {
            return Ok(Expr::EmptyList);
        }
        // Until the first level that is not empty decides.
        let is_actions = loop {
            if self.take(b'{') {
                if self.take(b'}') {
                    empty += 1;
                    if self.take(b']') {
                        return Ok(Expr::EmptyList);
                    }
                    self.expect(b',')?;
                    continue;
                }
                let is_actions = self.starts_action();
                levels.push(self.level(is_actions)?);
                break is_actions;
            }
            let is_actions = self.starts_action();
            levels.push(self.flat_level(is_actions)?);
            break is_actions;
        };
        while !self.take(b']') {
            self.expect(b',')?;
            let level = if !self.take(b'{') {
                self.flat_level(is_actions)?
            } else if self.take(b'}') {
                empty_level(is_actions)
            } else {
                self.level(is_actions)?
            };
            levels.push(level);
        }
        let mut all: Vec<_> = (0..empty).map(|_| empty_level(is_actions)).collect();
        all.append(&mut levels);
        Ok(Expr::Levels(all))
    }

    /// Symbols or actions in braces, without the first one.
    fn level(&mut self, is_actions: bool) -> Result<Expr> {
        if is_actions {
            let actions = self.list(Self::action)?;
            self.expect(b'}')?;
            return Ok(Expr::Actions(actions));
        }
        let mut out = Vec::new();
        self.key_sym_list(&mut out)?;
        Ok(Expr::KeySyms(out))
    }

    /// A level with a single symbol or action, or with a string.
    fn flat_level(&mut self, is_actions: bool) -> Result<Expr> {
        if is_actions {
            return Ok(Expr::Actions(vec![self.action()?]));
        }
        if self.is_key_sym() {
            return Ok(Expr::KeySyms(key_sym(&self.next()).into_iter().collect()));
        }
        let mut out = Vec::new();
        self.string_key_syms(&mut out)?;
        Ok(Expr::KeySyms(out))
    }

    /// Whether a name with a parenthesis behind it is next, and no key symbol.
    fn starts_action(&self) -> bool {
        if !self.is_field() {
            return false;
        }
        if !self.is_key_sym() {
            return true;
        }
        let mut ahead = Scanner::new(self.scanner.ctx, self.scanner.text, "");
        // The token itself is behind the scanner already, and so is the next one.
        ahead.pos = self.scanner.pos;
        next_sign(&mut ahead) == Some(b'(')
    }

    /// `SymbolsVarDecl`
    fn symbols_var(&mut self) -> Result<Var> {
        let merge = Merge::Default;
        if self.take(b'[') {
            return Ok(Var {
                merge,
                name: None,
                value: self.levels()?,
            });
        }
        if self.take(b'!') {
            return Ok(Var {
                merge,
                name: Some(Expr::Ident(self.ident()?)),
                value: Expr::Boolean(false),
            });
        }
        let is_ident = matches!(
            self.token,
            Token::Ident(_) | Token::Keyword(Keyword::Default)
        );
        let name = self.field()?;
        if is_ident && (self.is(b',') || self.is(b'}')) {
            return Ok(Var {
                merge,
                name: Some(Expr::Ident(name)),
                value: Expr::Boolean(true),
            });
        }
        let name = Some(self.lhs(name)?);
        self.expect(b'=')?;
        let value = if self.take(b'[') {
            self.levels()?
        } else {
            self.expr(0)?
        };
        Ok(Var { merge, name, value })
    }

    fn virtual_modifier(&mut self, merge: Merge) -> Result<Statement> {
        let name = self.ident()?;
        let value = if self.take(b'=') {
            Some(self.expr(0)?)
        } else {
            None
        };
        Ok(Statement::VirtualModifier(merge, name, value))
    }

    fn merge_mode(&mut self) -> Option<Merge> {
        let merge = match self.token {
            Token::Keyword(Keyword::Include | Keyword::Alternate) => Merge::Default,
            Token::Keyword(Keyword::Augment) => Merge::Augment,
            Token::Keyword(Keyword::Override) => Merge::Override,
            Token::Keyword(Keyword::Replace) => Merge::Replace,
            _ => return None,
        };
        self.next();
        Some(merge)
    }

    /// `Decl` and `VModDecl`: what goes into `out`, which is nothing for the parts of a geometry.
    fn declaration(&mut self, out: &mut Vec<Statement>) -> Result {
        let mode = self.merge_mode();
        let merge = mode.unwrap_or(Merge::Default);
        if mode.is_some()
            && let Token::String(_) = self.token
        {
            let text = self.string()?;
            out.extend(parse_includes(self.scanner.ctx, &text, merge));
            return Ok(());
        }
        match self.token {
            Token::KeyName(_) => {
                let name = self.key_name()?;
                self.expect(b'=')?;
                let code = self.integer()?;
                self.expect(b';')?;
                out.push(Statement::KeyCode(merge, name, code));
                Ok(())
            }
            Token::Keyword(keyword)
                if element(keyword).is_some()
                    || matches!(
                        keyword,
                        Keyword::Alias
                            | Keyword::VirtualModifiers
                            | Keyword::Virtual
                            | Keyword::Outline
                            | Keyword::Solid
                            | Keyword::Logo
                    ) =>
            {
                self.next();
                self.keyword_declaration(keyword, merge, out)
            }
            _ => {
                out.push(Statement::Var(self.var(merge)?));
                Ok(())
            }
        }
    }

    fn keyword_declaration(
        &mut self,
        keyword: Keyword,
        merge: Merge,
        out: &mut Vec<Statement>,
    ) -> Result {
        // `key.repeat = true;` and so on.
        if let Some(name) = element(keyword)
            && (self.is(b'.') || self.is(b'=') || self.is(b'['))
        {
            out.push(Statement::Var(self.assignment(merge, name)?));
            return Ok(());
        }
        let statement = match keyword {
            Keyword::Alias => {
                let alias = self.key_name()?;
                self.expect(b'=')?;
                let real = self.key_name()?;
                self.expect(b';')?;
                Statement::Alias(merge, alias, real)
            }
            Keyword::VirtualModifiers => {
                out.extend(self.list(|p| p.virtual_modifier(merge))?);
                return self.expect(b';');
            }
            Keyword::Interpret => {
                let sym = self.single_key_sym()?;
                let matched = if self.take(b'+') {
                    Some(self.expr(0)?)
                } else {
                    None
                };
                Statement::Interpret(sym, matched, self.vars()?)
            }
            Keyword::Type => Statement::Type(self.string()?, self.vars()?),
            Keyword::Key => {
                let name = self.key_name()?;
                self.expect(b'{')?;
                let body = if self.is(b'}') {
                    Vec::new()
                } else {
                    self.list(Self::symbols_var)?
                };
                self.expect(b'}')?;
                self.expect(b';')?;
                Statement::Symbols(merge, name, body)
            }
            Keyword::ModifierMap => {
                let name = self.ident()?;
                self.expect(b'{')?;
                let keys = self.list(|p| match p.token {
                    Token::KeyName(_) => Ok(Expr::KeyName(p.key_name()?)),
                    _ => Ok(Expr::KeySym(p.single_key_sym()?)),
                })?;
                self.expect(b'}')?;
                self.expect(b';')?;
                Statement::ModifierMap(merge, name, keys)
            }
            Keyword::Group => {
                let group = self.integer()?;
                self.expect(b'=')?;
                let value = self.expr(0)?;
                self.expect(b';')?;
                Statement::Group(group, value)
            }
            Keyword::Indicator if matches!(self.token, Token::String(_)) => {
                Statement::LedMap(merge, self.string()?, self.vars()?)
            }
            Keyword::Indicator => self.led_name(merge)?,
            Keyword::Virtual => {
                if !self.take_keyword(Keyword::Indicator) {
                    return self.unexpected();
                }
                self.led_name(merge)?
            }
            Keyword::Shape
            | Keyword::Section
            | Keyword::Text
            | Keyword::Outline
            | Keyword::Solid
            | Keyword::Logo => return self.geometry(keyword),
            _ => return self.unexpected(),
        };
        out.push(statement);
        Ok(())
    }

    fn led_name(&mut self, merge: Merge) -> Result<Statement> {
        let number = self.integer()?;
        self.expect(b'=')?;
        let name = self.expr(0)?;
        self.expect(b';')?;
        Ok(Statement::LedName(merge, number, name))
    }

    /// Shapes, sections and what else is in a geometry, which is only read to get behind it.
    fn geometry(&mut self, keyword: Keyword) -> Result {
        self.string()?;
        match keyword {
            Keyword::Shape => {
                self.expect(b'{')?;
                self.list(Self::outline)?;
                self.end()
            }
            Keyword::Section => {
                self.expect(b'{')?;
                self.section_item()?;
                while !self.is(b'}') {
                    self.section_item()?;
                }
                self.end()
            }
            _ => self.vars().map(drop),
        }
    }

    /// `};`
    fn end(&mut self) -> Result {
        self.expect(b'}')?;
        self.expect(b';')
    }

    fn outline(&mut self) -> Result {
        if self.is(b'[') {
            return self.coordinates();
        }
        if !self.is(b'{') {
            self.ident()?;
            self.expect(b'=')?;
        }
        // With a brace, an expression would be a list of actions.
        if self.take(b'{') {
            if self.is(b'[') {
                self.list(Self::coordinates)?;
            } else {
                return self.unexpected();
            }
            return self.expect(b'}');
        }
        self.expr(0).map(drop)
    }

    fn coordinates(&mut self) -> Result {
        self.expect(b'[')?;
        for end in *b",]" {
            self.take(b'-');
            match self.token {
                Token::Float | Token::Digit(_) | Token::Integer(_) => self.next(),
                _ => return self.unexpected(),
            };
            self.expect(end)?;
        }
        Ok(())
    }

    fn section_item(&mut self) -> Result {
        let Token::Keyword(keyword) = self.token else {
            return self.var(Merge::Default).map(drop);
        };
        let is_item = matches!(
            keyword,
            Keyword::Overlay | Keyword::Outline | Keyword::Solid | Keyword::Logo
        );
        if element(keyword).is_none() && !is_item {
            return self.var(Merge::Default).map(drop);
        }
        self.next();
        if let Some(name) = element(keyword)
            && (self.is(b'.') || self.is(b'=') || self.is(b'['))
        {
            return self.assignment(Merge::Default, name).map(drop);
        }
        match keyword {
            Keyword::Row => {
                self.expect(b'{')?;
                self.row_item()?;
                while !self.is(b'}') {
                    self.row_item()?;
                }
                self.end()
            }
            Keyword::Indicator => {
                self.string()?;
                self.vars().map(drop)
            }
            Keyword::Overlay => {
                self.string()?;
                self.expect(b'{')?;
                self.list(|p| {
                    p.key_name()?;
                    p.expect(b'=')?;
                    p.key_name()
                })?;
                self.end()
            }
            Keyword::Text | Keyword::Outline | Keyword::Solid | Keyword::Logo => {
                self.geometry(keyword)
            }
            _ => self.unexpected(),
        }
    }

    fn row_item(&mut self) -> Result {
        if !self.take_keyword(Keyword::Keys) {
            return self.var(Merge::Default).map(drop);
        }
        self.expect(b'{')?;
        self.list(|p| {
            if !p.take(b'{') {
                return p.key_name().map(drop);
            }
            if !p.is(b'}') && !p.is(b',') {
                p.expr(0)?;
            }
            while p.take(b',') {
                p.expr(0)?;
            }
            p.expect(b'}')
        })?;
        self.end()
    }

    /// `OptFlags`: whether the section is the default one of the file.
    fn flags(&mut self) -> bool {
        let mut is_default = false;
        while let Token::Keyword(
            keyword @ (Keyword::Partial
            | Keyword::Default
            | Keyword::Hidden
            | Keyword::AlphanumericKeys
            | Keyword::ModifierKeys
            | Keyword::KeypadKeys
            | Keyword::FunctionKeys
            | Keyword::AlternateGroup),
        ) = self.token
        {
            is_default |= keyword == Keyword::Default;
            self.next();
        }
        is_default
    }

    /// `XkbMapConfig` up to the last semicolon, behind which nothing is read yet.
    fn section(&mut self, is_inner: bool) -> Result<Section> {
        let is_default = self.flags();
        let kind = match self.token {
            Token::Keyword(Keyword::XkbKeycodes) => FileType::Keycodes,
            Token::Keyword(Keyword::XkbTypes) => FileType::Types,
            Token::Keyword(Keyword::XkbCompatibility) => FileType::Compat,
            Token::Keyword(Keyword::XkbSymbols) => FileType::Symbols,
            Token::Keyword(Keyword::XkbGeometry) => FileType::Geometry,
            Token::Keyword(Keyword::XkbKeymap | Keyword::XkbSemantics | Keyword::XkbLayout)
                if !is_inner =>
            {
                FileType::Keymap
            }
            _ => return self.unexpected(),
        };
        self.next();
        let name = if let Token::String(_) = self.token {
            Some(escape_name(self.string()?))
        } else {
            None
        };
        self.expect(b'{')?;
        let (mut statements, mut sections) = (Vec::new(), Vec::new());
        while !self.is(b'}') {
            if kind == FileType::Keymap {
                sections.push(self.section(true)?);
                self.next();
            } else {
                self.declaration(&mut statements)?;
            }
        }
        self.next();
        if !self.is(b';') {
            return self.unexpected();
        }
        Ok(Section {
            kind,
            name,
            is_default,
            statements,
            sections,
        })
    }
}

/// The first character of the next token.
fn next_sign(s: &mut Scanner<'_>) -> Option<u8> {
    loop {
        s.take_while(crate::scanner::is_space);
        if s.take_text(b"//") || s.take(b'#') {
            s.skip_to_eol();
        } else if !s.take_text(b"\xe2\x80\x8e") && !s.take_text(b"\xe2\x80\x8f") {
            return (!s.is_eof()).then(|| s.peek());
        }
    }
}

/// `XkbEscapeMapName()`: only letters and digits of Latin-1 and a few signs stay, also before the name is compared.
fn escape_name(mut name: Name) -> Name {
    for b in &mut name {
        let is_legal = b.is_ascii_alphanumeric()
            || b"()*-/?_".contains(b)
            || *b >= 0xc0 && !matches!(*b, 0xd7 | 0xf7);
        if !is_legal {
            *b = b'_';
        }
    }
    name
}

fn empty_level(is_actions: bool) -> Expr {
    if is_actions {
        Expr::Actions(Vec::new())
    } else {
        Expr::KeySyms(Vec::new())
    }
}

/// `KeySymLit`, or nothing for `NoSymbol`. The numbers are made up for names, but the same for the same name.
fn key_sym(token: &Token) -> Option<u32> {
    match token {
        Token::Ident(name)
            if [&b"any"[..], b"nosymbol"]
                .iter()
                .any(|n| name.eq_ignore_ascii_case(n)) =>
        {
            None
        }
        Token::Ident(_) | Token::Keyword(_) => Some(1),
        Token::Digit(value) => Some(u32::from(b'0') + *value as u32),
        Token::Integer(value) => u32::try_from(*value).ok().filter(|value| *value != 0),
        _ => None,
    }
}

/// `parse()`: the section of a file with this name, or the default one, or else the first one. `None` after a message, or
/// if there is none.
pub fn parse(scanner: &mut Scanner<'_>, name: Option<&[u8]>) -> Option<Section> {
    let mut first = None;
    loop {
        let mut parser = Parser::new(scanner);
        if parser.token == Token::EndOfFile {
            return first;
        }
        let section = parser.section(false).ok()?;
        // Nothing may follow a whole keymap.
        if section.kind == FileType::Keymap && {
            parser.next();
            parser.token != Token::EndOfFile
        } {
            parser.unexpected::<()>().ok()?;
        }
        match name {
            Some(name) if section.name.as_deref() == Some(name) => return Some(section),
            None if section.is_default => return Some(section),
            None if first.is_none() => first = Some(section),
            _ => {}
        }
    }
}

/// `XkbParseString()`
pub fn parse_file(scanner: &mut Scanner<'_>, name: Option<&[u8]>) -> Option<Section> {
    if !scanner.check_encoding() {
        scanner.error(
            id::INVALID_FILE_ENCODING,
            "This could be a file encoding issue. Supported encodings must be backward compatible with ASCII.",
        );
        scanner.error(
            id::INVALID_FILE_ENCODING,
            "E.g. ISO/CEI 8859 and UTF-8 are supported but UTF-16, UTF-32 and CP1026 are not.",
        );
        return None;
    }
    parse(scanner, name)
}
