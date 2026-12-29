//! `src/xkbcomp/rules.c` of libxkbcommon: which components a keyboard layout is made of.
//!
//! A file of rules has groups of names, `! $name = a b c`, includes, `! include FILE`, and sets of rules. The first line
//! of a set, the mapping, says what the values of its rules mean: `! model layout = symbols`. Every rule after it adds
//! something to the components on the right if all values on the left match.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use sd_basic::errno::strerror;

use crate::Names;
use crate::context::{Context, FileType, id, lossy};
use crate::scanner::{Scanner, decimal, expand_path, is_space};

const MAX_INCLUDE_DEPTH: usize = 5;

/// `XKB_MAX_GROUPS`
pub const MAX_LAYOUTS: usize = 32;

/// What joins components: override, augment, replace.
pub fn is_merge_mode(b: u8) -> bool {
    matches!(b, b'+' | b'|' | b'^')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token<'a> {
    EndOfFile,
    EndOfLine,
    Identifier(&'a [u8]),
    GroupName(&'a [u8]),
    Bang,
    Equals,
    Star,
    None,
    Some,
    Any,
    Include,
    /// There was a message already.
    Error,
}

fn is_identifier(b: u8) -> bool {
    b.is_ascii_graphic() && b != b'\\'
}

fn lex<'a>(s: &mut Scanner<'a>) -> Token<'a> {
    loop {
        s.take_while(|b| matches!(b, b' ' | b'\t' | b'\r'));
        if s.take_text(b"//") {
            s.skip_to_eol();
        }
        if s.is_eol() {
            s.take_while(|b| b == b'\n');
            return Token::EndOfLine;
        }
        // Goes on in the next line.
        if !s.take(b'\\') {
            break;
        }
        s.take(b'\r');
        if !s.is_eol() {
            s.error(
                id::INVALID_RULES_SYNTAX,
                "illegal new line escape; must appear at end of line",
            );
            return Token::Error;
        }
        s.next();
    }
    if s.is_eof() {
        return Token::EndOfFile;
    }

    s.token_pos = s.pos;
    for (text, token) in [
        ("!", Token::Bang),
        ("=", Token::Equals),
        ("*", Token::Star),
        ("<none>", Token::None),
        ("<some>", Token::Some),
        ("<any>", Token::Any),
    ] {
        if s.take_text(text.as_bytes()) {
            return token;
        }
    }
    if s.take(b'$') {
        let name = s.take_while(is_identifier);
        if name.is_empty() {
            s.error(
                id::INVALID_RULES_SYNTAX,
                "unexpected character after '$'; expected name",
            );
            return Token::Error;
        }
        return Token::GroupName(name);
    }
    if s.take_text(b"include") {
        return Token::Include;
    }
    let name = s.take_while(is_identifier);
    if name.is_empty() {
        s.error(id::INVALID_RULES_SYNTAX, "unrecognized token");
        return Token::Error;
    }
    Token::Identifier(name)
}

/// What the left side of a rule compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mlvo {
    Model,
    Layout,
    Variant,
    Option,
}

const MLVO: [(Mlvo, &str); 4] = [
    (Mlvo::Model, "model"),
    (Mlvo::Layout, "layout"),
    (Mlvo::Variant, "variant"),
    (Mlvo::Option, "option"),
];

/// The components on the right side of a rule, in this order.
const COMPONENTS: [&str; 5] = ["keycodes", "types", "compat", "symbols", "geometry"];

/// One of the names that somebody has asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Value {
    text: Vec<u8>,
    is_matched: bool,
    /// An option may be for a single layout.
    layout: Option<usize>,
}

impl Value {
    fn new(text: &[u8]) -> Self {
        let start = text.iter().position(|b| !is_space(*b));
        let end = text.iter().rposition(|b| !is_space(*b));
        Self {
            text: start
                .zip(end)
                .map_or(Vec::new(), |(start, end)| text[start..=end].to_vec()),
            ..Self::default()
        }
    }
}

/// `split_comma_separated_mlvo()`: values, each with a `!` and the number of a layout behind it if it is an option.
fn split(ctx: &Context<'_>, kind: Mlvo, text: &str) -> Vec<Value> {
    text.as_bytes()
        .split(|b| *b == b',')
        .map(|item| {
            let end = item.iter().position(|b| *b == b'!').unwrap_or(item.len());
            let mut value = Value::new(&item[..end]);
            let Some(specifier) = item.get(end + 1..) else {
                return value;
            };
            let number = decimal(specifier, u32::MAX.into()).filter(|(_, len)| *len > 0);
            if let Some((layout, _)) = number {
                if !(1..=MAX_LAYOUTS as u64).contains(&layout) {
                    ctx.error(
                        id::UNSUPPORTED_GROUP_INDEX,
                        format_args!(
                            "Invalid layout index {layout} for the RMVLO component: \"{}\"",
                            lossy(&value.text)
                        ),
                    );
                } else if kind == Mlvo::Option {
                    value.layout = Some(layout as usize - 1);
                }
            }
            if number.is_none_or(|(_, len)| len != specifier.len()) {
                ctx.error(
                    id::UNSUPPORTED_GROUP_INDEX,
                    format_args!(
                        "Invalid layout index \"{}\" for the RMLVO component \"{}\"; discarding specifier.",
                        lossy(specifier),
                        lossy(&value.text)
                    ),
                );
                value.layout = None;
            }
            value
        })
        .collect()
}

/// `[%i]`, `[1]` and so on behind the name of a value in a mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Index {
    /// None: only if there is a single layout.
    Single,
    First,
    Later,
    Any,
    /// Only if there are several.
    Number(usize),
}

impl Index {
    fn matches(self, layouts: usize) -> bool {
        match self {
            Self::Single => layouts <= 1,
            Self::First | Self::Later | Self::Any => true,
            Self::Number(i) => layouts >= 2 && i < layouts,
        }
    }
}

/// `parse_layout_int_index()`: `[N]`, and its length.
fn layout_number(text: &[u8]) -> Option<(usize, usize)> {
    if text.len() < 3 || text[0] != b'[' {
        return None;
    }
    let (number, len) = decimal(&text[1..], u32::MAX.into())?;
    let is_valid =
        len > 0 && text.get(1 + len) == Some(&b']') && (1..=MAX_LAYOUTS as u64).contains(&number);
    is_valid.then(|| (number as usize - 1, len + 2))
}

/// `extract_mapping_layout_index()`
fn mapping_index(text: &[u8]) -> Option<Index> {
    Some(match text {
        b"[single]" => Index::Single,
        b"[first]" => Index::First,
        b"[later]" => Index::Later,
        b"[any]" => Index::Any,
        _ => {
            let (number, len) = layout_number(text)?;
            if len != text.len() {
                return None;
            }
            Index::Number(number)
        }
    })
}

/// The first line of a set of rules.
#[derive(Default)]
struct Mapping {
    left: Vec<Mlvo>,
    layout: Option<Index>,
    variant: Option<Index>,
    right: Vec<usize>,
    /// The layouts that the rules are tried for, if there may be several.
    range: Option<std::ops::Range<usize>>,
    /// The only layout, if any is mentioned.
    single: Option<usize>,
    /// A bit for each layout that no rule has matched yet. When it is zero, the rest of the rules is skipped.
    candidates: u32,
}

/// What a value of a rule matches.
#[derive(Clone, Copy, Debug)]
enum Pattern<'a> {
    Text(&'a [u8]),
    Group(&'a [u8]),
    /// `*`, which includes an empty model or option, but no empty layout or variant.
    Star,
    None,
    Some,
    Any,
}

#[derive(Default)]
struct Rule<'a> {
    left: Vec<Pattern<'a>>,
    right: Vec<&'a [u8]>,
    skip: bool,
}

/// What the rules for a range of layouts have found, which is only sorted by layout afterwards.
struct Pending {
    component: usize,
    layout: usize,
    text: Vec<u8>,
}

/// The names of the components, joined like in an include statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Components {
    pub keycodes: Vec<u8>,
    pub types: Vec<u8>,
    pub compat: Vec<u8>,
    pub symbols: Vec<u8>,
    /// The highest layout that is mentioned in the symbols, but at least 1.
    pub layouts: usize,
}

struct Matcher<'a> {
    ctx: &'a Context<'a>,
    model: Value,
    layouts: Vec<Value>,
    variants: Vec<Value>,
    options: Vec<Value>,
    groups: Vec<(Vec<u8>, Vec<Vec<u8>>)>,
    mapping: Mapping,
    pending: Vec<Pending>,
    components: [Vec<u8>; COMPONENTS.len()],
}

/// `concat_kccgst()`: only something that starts with an operator is added to what is there.
fn join(into: &mut Vec<u8>, from: &[u8]) {
    let Some(first) = from.first() else {
        return;
    };
    if is_merge_mode(*first) || into.is_empty() {
        into.extend_from_slice(from);
    } else if is_merge_mode(into[0]) {
        into.splice(0..0, from.iter().copied());
    }
}

/// `:all` in a value stands for the numbers of all layouts, with what comes before it for each. `text` is what is behind
/// the colon, `start` where the item starts in `out`. Returns how much of the text was taken.
fn expand_all(text: &[u8], out: &mut Vec<u8>, start: Option<usize>, layouts: usize) -> usize {
    let Some(rest) = text.strip_prefix(b"all") else {
        return 0;
    };
    if rest.first().is_some_and(|b| !is_merge_mode(*b)) {
        return 0;
    }
    let item = out[start.unwrap_or(0)..].to_vec();
    out.push(b'1');
    for layout in 2..=layouts.min(MAX_LAYOUTS) {
        if start.is_none() {
            out.push(b'+');
        }
        out.extend_from_slice(&item);
        out.extend_from_slice(layout.to_string().as_bytes());
    }
    3
}

impl<'a> Matcher<'a> {
    /// `matcher_new_from_names()`
    fn new(ctx: &'a Context<'a>, names: &Names<'_>) -> Self {
        let layouts = split(ctx, Mlvo::Layout, names.layout);
        let mut variants = split(ctx, Mlvo::Variant, names.variant);
        let options = split(ctx, Mlvo::Option, names.options);
        if layouts.len() < variants.len() {
            ctx.plain_error(format_args!(
                "Less layouts than variants: \"{}\" vs. \"{}\".",
                names.layout, names.variant
            ));
        }
        variants.resize(layouts.len(), Value::default());
        Self {
            ctx,
            model: Value {
                text: names.model.into(),
                ..Value::default()
            },
            layouts,
            variants,
            options,
            groups: Vec::new(),
            mapping: Mapping::default(),
            pending: Vec::new(),
            components: Default::default(),
        }
    }

    /// `matcher_include()`
    fn include(&mut self, s: &Scanner<'_>, depth: usize, name: &[u8]) {
        if depth >= MAX_INCLUDE_DEPTH {
            s.plain_error(format_args!(
                "maximum include depth ({MAX_INCLUDE_DEPTH}) exceeded; maybe there is an include loop?"
            ));
            return;
        }
        let Some(expanded) = expand_path(self.ctx, s.file_name, name, "rules") else {
            return;
        };
        let path = expanded.as_deref().unwrap_or(name);
        let ctx = self.ctx;
        let mut read = |path: &OsStr| {
            let is_good = self.read(path, depth + 1);
            if !is_good {
                ctx.plain_error(format_args!(
                    "No components returned from included XKB rules \"{}\"",
                    path.display()
                ));
            }
            is_good
        };
        let is_good = if path.starts_with(b"/") {
            let path = OsStr::from_bytes(path);
            std::fs::File::open(path).is_ok() && read(path)
        } else {
            expanded.is_none()
                && ctx
                    .find_files(path, FileType::Rules, true)
                    .any(|path| read(&path))
        };
        if !is_good {
            ctx.plain_error(format_args!(
                "Failed to open included XKB rules \"{}\"",
                lossy(path)
            ));
        }
    }

    /// `matcher_mapping_set_mlvo()`: false if the whole set of rules is to be ignored.
    fn map_left(&mut self, s: &Scanner<'_>, name: &[u8]) -> bool {
        let error = |text: std::fmt::Arguments<'_>| {
            s.error(
                id::INVALID_RULES_SYNTAX,
                format_args!("invalid mapping: {text}"),
            );
            false
        };
        let Some((mlvo, prefix)) = MLVO
            .iter()
            .find(|(_, prefix)| name.starts_with(prefix.as_bytes()))
        else {
            let name = lossy(name);
            return error(format_args!(
                "\"{name}\" is not a valid value here; ignoring rule set"
            ));
        };
        if self.mapping.left.contains(mlvo) {
            return error(format_args!(
                "\"{prefix}\" appears twice on the same line; ignoring rule set"
            ));
        }
        let rest = &name[prefix.len()..];
        let mut index = Index::Single;
        if !rest.is_empty() {
            let Some(number) = mapping_index(rest) else {
                return error(format_args!(
                    "\"{prefix}\" may only be followed by a valid group index; ignoring rule set"
                ));
            };
            if !matches!(mlvo, Mlvo::Layout | Mlvo::Variant) {
                return error(format_args!(
                    "\"{prefix}\" cannot be followed by a group index; ignoring rule set"
                ));
            }
            index = number;
        }
        match mlvo {
            Mlvo::Layout => self.mapping.layout = Some(index),
            Mlvo::Variant => self.mapping.variant = Some(index),
            _ => {}
        }
        if let (Some(layout), Some(variant)) = (self.mapping.layout, self.mapping.variant)
            && layout != variant
        {
            return error(format_args!(
                "\"layout\" index must be the same as the \"variant\" index"
            ));
        }
        self.mapping.left.push(*mlvo);
        true
    }

    /// `matcher_mapping_set_kccgst()`
    fn map_right(&mut self, s: &Scanner<'_>, name: &[u8]) -> bool {
        let error = |text: &str| {
            let name = lossy(name);
            s.error(
                id::INVALID_RULES_SYNTAX,
                format_args!("invalid mapping: \"{name}\" {text}; ignoring rule set"),
            );
            false
        };
        match COMPONENTS.iter().position(|c| c.as_bytes() == name) {
            None => error("is not a valid value here"),
            Some(i) if self.mapping.right.contains(&i) => error("appears twice on the same line"),
            Some(i) => {
                self.mapping.right.push(i);
                true
            }
        }
    }

    /// `matcher_mapping_verify()` and `matcher_mapping_set_layout_bounds()`: false if the rules cannot match.
    fn finish_mapping(&mut self, s: &Scanner<'_>) -> bool {
        for (is_empty, side) in [
            (self.mapping.left.is_empty(), "left"),
            (self.mapping.right.is_empty(), "right"),
        ] {
            if is_empty {
                s.error(
                    id::INVALID_RULES_SYNTAX,
                    format_args!(
                        "invalid mapping: must have at least one value on the {side} hand side; ignoring rule set"
                    ),
                );
                return false;
            }
        }
        // There are as many variants as layouts.
        let layouts = self.layouts.len();
        let index = self.mapping.layout.or(self.mapping.variant);
        if index.is_some_and(|index| !index.matches(layouts)) {
            return false;
        }
        let range = match index {
            None => {
                self.mapping.candidates = 1;
                return true;
            }
            Some(Index::Single | Index::First) => 0..1,
            Some(Index::Number(i)) => i..i + 1,
            Some(Index::Any) => 0..layouts.min(MAX_LAYOUTS),
            Some(Index::Later) => 1..layouts.min(MAX_LAYOUTS),
        };
        self.mapping.candidates = range.clone().fold(0, |bits, i| bits | 1 << i);
        if matches!(index, Some(Index::Any | Index::Later)) {
            self.mapping.range = Some(range);
            self.pending.clear();
        } else {
            self.mapping.single = Some(range.start);
        }
        true
    }

    /// `matcher_append_pending_kccgst()`
    fn finish_range(&mut self) {
        let Some(range) = self.mapping.range.take() else {
            return;
        };
        for component in &self.mapping.right {
            for layout in range.clone() {
                for part in &self.pending {
                    if part.component == *component && part.layout == layout {
                        join(&mut self.components[*component], &part.text);
                    }
                }
            }
        }
    }

    /// `matcher_rule_apply_if_matches()`
    fn apply(&mut self, s: &Scanner<'_>, rule: &Rule<'_>) {
        let mut candidates = self.mapping.candidates;
        let range = self.mapping.range.clone();
        for (mlvo, pattern) in self.mapping.left.clone().iter().zip(&rule.left) {
            let is_matched = match (mlvo, &range) {
                (Mlvo::Model, _) => {
                    matches_and_marks(&self.groups, *pattern, &mut self.model, true)
                }
                (_, None) => self.matches(*mlvo, *pattern, self.mapping.single),
                (_, Some(range)) => {
                    let mut is_matched = false;
                    for i in range.clone() {
                        if candidates & 1 << i == 0 {
                            continue;
                        }
                        if self.matches(*mlvo, *pattern, Some(i)) {
                            is_matched = true;
                        } else {
                            candidates &= !(1 << i);
                        }
                    }
                    is_matched
                }
            };
            if !is_matched {
                return;
            }
        }

        let right = self.mapping.right.clone();
        for layout in range.iter().flat_map(Clone::clone) {
            if candidates & 1 << layout == 0 {
                continue;
            }
            for (component, value) in right.iter().zip(&rule.right) {
                if let Some(text) = self.expand(s, value, Some(layout)) {
                    self.pending.push(Pending {
                        component: *component,
                        layout,
                        text,
                    });
                }
            }
        }
        if range.is_none() {
            for (component, value) in right.iter().zip(&rule.right) {
                if let Some(text) = self.expand(s, value, self.mapping.single) {
                    join(&mut self.components[*component], &text);
                }
            }
        }
        // Several options may match, but only one layout and variant.
        if !self.mapping.left.contains(&Mlvo::Option) {
            self.mapping.candidates &= !candidates;
        }
    }

    /// Whether a value of a rule matches the layout or variant with this number, or any option for this layout.
    fn matches(&mut self, mlvo: Mlvo, pattern: Pattern<'_>, layout: Option<usize>) -> bool {
        let values = match mlvo {
            Mlvo::Model => return false,
            Mlvo::Layout => &mut self.layouts,
            Mlvo::Variant => &mut self.variants,
            Mlvo::Option => {
                return self
                    .options
                    .iter_mut()
                    .filter(|option| option.layout.is_none() || option.layout == layout)
                    .any(|option| matches_and_marks(&self.groups, pattern, option, true));
            }
        };
        layout
            .and_then(|i| values.get_mut(i))
            .is_some_and(|value| matches_and_marks(&self.groups, pattern, value, false))
    }

    /// `append_expanded_kccgst_value()`
    fn expand(&mut self, s: &Scanner<'_>, value: &[u8], layout: Option<usize>) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        // Where the last operator is.
        let mut start = None;
        let mut i = 0;
        while let Some(b) = value.get(i) {
            i += 1;
            match b {
                b':' => {
                    out.push(b':');
                    i += expand_all(&value[i..], &mut out, start, self.layouts.len());
                }
                b'%' => {
                    let Some(len) = self.expand_percent(s, &value[i..], layout, &mut out) else {
                        s.error(
                            id::INVALID_RULES_SYNTAX,
                            "invalid %-expansion in value; not used",
                        );
                        return None;
                    };
                    i += len;
                }
                _ => {
                    if is_merge_mode(*b) {
                        start = Some(out.len());
                    }
                    out.push(*b);
                }
            }
        }
        Some(out)
    }

    /// `expand_rmlvo_in_kccgst_value()`: `%i`, or `%m`, `%l` and `%v` with the number of a layout behind, and in
    /// parentheses or with an operator in front, which are left out if the value is empty. Returns how long it is.
    fn expand_percent(
        &mut self,
        s: &Scanner<'_>,
        text: &[u8],
        layout: Option<usize>,
        out: &mut Vec<u8>,
    ) -> Option<usize> {
        if text.first() == Some(&b'i') && text.get(1).is_none_or(|b| is_merge_mode(*b)) {
            let Some(layout) = layout else {
                s.error(
                    id::RULES_INVALID_LAYOUT_INDEX_PERCENT_EXPANSION,
                    "Invalid %i in %-expansion: there is no corresponding layout nor variant in the MLVO \
                     fields of the rules header.",
                );
                return None;
            };
            out.extend_from_slice((layout + 1).to_string().as_bytes());
            return Some(1);
        }

        let prefix = text
            .first()
            .filter(|b| is_merge_mode(**b) || matches!(**b, b'(' | b'_' | b'-'));
        let suffix = prefix.filter(|b| **b == b'(').map(|_| b')');
        let mut len = usize::from(prefix.is_some());
        let kind = *text.get(len)?;
        len += 1;
        let values = match kind {
            b'm' => std::slice::from_mut(&mut self.model),
            b'l' => &mut self.layouts,
            b'v' => &mut self.variants,
            _ => return None,
        };
        // Without a number, or with a number instead of `%i`, only if there is a single layout, or several.
        let mut number = (values.len() == 1).then_some(0);
        let rest = &text[len..];
        if rest.first() == Some(&b'[') {
            if kind == b'm' {
                s.error(
                    id::INVALID_RULES_SYNTAX,
                    "invalid index in %-expansion; may only index layout or variant",
                );
                return None;
            }
            if rest.starts_with(b"[%i]") {
                number = Some(layout?);
                len += 4;
            } else {
                let (i, n) = layout_number(rest)?;
                number = (values.len() > 1).then_some(i);
                len += n;
            }
        }
        if let Some(suffix) = suffix {
            if text.get(len) != Some(&suffix) {
                return None;
            }
            len += 1;
        }
        if let Some(value) = number.and_then(|i| values.get_mut(i))
            && !value.text.is_empty()
        {
            out.extend(prefix);
            out.extend_from_slice(&value.text);
            out.extend(suffix);
            value.is_matched = true;
        }
        Some(len)
    }

    /// `matcher_match()`: false after a message about what is wrong with the file.
    fn parse(&mut self, s: &mut Scanner<'_>, depth: usize) -> bool {
        let mut token = lex(s);
        loop {
            token = match token {
                Token::Bang => match self.parse_statement(s, depth) {
                    Ok(token) => token,
                    Err(token) => return unexpected(s, token),
                },
                Token::EndOfLine => lex(s),
                Token::EndOfFile => return true,
                token => return unexpected(s, token),
            }
        }
    }

    /// What is behind a `!`. Returns the token after it, or the one that must not be there.
    fn parse_statement<'b>(
        &mut self,
        s: &mut Scanner<'b>,
        depth: usize,
    ) -> Result<Token<'b>, Token<'b>> {
        match lex(s) {
            Token::GroupName(name) => {
                self.groups.push((name.to_vec(), Vec::new()));
                expect(s, Token::Equals)?;
                loop {
                    match lex(s) {
                        Token::Identifier(element) => {
                            let last = self.groups.last_mut();
                            if let Some((_, elements)) = last {
                                elements.push(element.to_vec());
                            }
                        }
                        Token::EndOfLine => return Ok(Token::EndOfLine),
                        token => return Err(token),
                    }
                }
            }
            Token::Include => {
                let Token::Identifier(name) = lex(s).only_identifier()? else {
                    return Ok(Token::Error);
                };
                self.include(s, depth, name);
                expect(s, Token::EndOfLine)?;
                Ok(Token::EndOfLine)
            }
            Token::Identifier(name) => {
                self.mapping = Mapping::default();
                let is_active = self.map_left(s, name);
                self.parse_mapping(s, is_active)?;
                self.parse_rules(s)
            }
            token => Err(token),
        }
    }

    fn parse_mapping<'b>(
        &mut self,
        s: &mut Scanner<'b>,
        mut is_active: bool,
    ) -> Result<(), Token<'b>> {
        loop {
            match lex(s) {
                Token::Identifier(name) => is_active = is_active && self.map_left(s, name),
                Token::Equals => break,
                token => return Err(token),
            }
        }
        loop {
            match lex(s) {
                Token::Identifier(name) => is_active = is_active && self.map_right(s, name),
                Token::EndOfLine => break,
                token => return Err(token),
            }
        }
        if !(is_active && self.finish_mapping(s)) {
            self.mapping.candidates = 0;
        }
        Ok(())
    }

    fn parse_rules<'b>(&mut self, s: &mut Scanner<'b>) -> Result<Token<'b>, Token<'b>> {
        loop {
            let mut token = lex(s);
            match token {
                Token::Bang | Token::EndOfFile => {
                    self.finish_range();
                    return Ok(token);
                }
                Token::EndOfLine => continue,
                _ => {}
            }
            let mut rule = Rule {
                skip: self.mapping.candidates == 0,
                ..Rule::default()
            };
            let too_many = |s: &Scanner<'_>| {
                s.error(
                    id::INVALID_RULES_SYNTAX,
                    "invalid rule: has more values than the mapping line; ignoring rule",
                );
            };
            loop {
                let pattern = match token {
                    Token::Identifier(b"+") | Token::Some => Pattern::Some,
                    Token::Identifier(text) => Pattern::Text(text),
                    Token::GroupName(name) => Pattern::Group(name),
                    Token::Star => Pattern::Star,
                    Token::None => Pattern::None,
                    Token::Any => Pattern::Any,
                    Token::Equals => break,
                    token => return Err(token),
                };
                if !rule.skip && rule.left.len() >= self.mapping.left.len() {
                    too_many(s);
                    rule.skip = true;
                }
                rule.left.push(pattern);
                token = lex(s);
            }
            loop {
                match lex(s) {
                    Token::Identifier(value) => {
                        if !rule.skip && rule.right.len() >= self.mapping.right.len() {
                            too_many(s);
                            rule.skip = true;
                        }
                        rule.right.push(value);
                    }
                    Token::EndOfLine => break,
                    token => return Err(token),
                }
            }
            if rule.skip {
                continue;
            }
            if rule.left.len() == self.mapping.left.len()
                && rule.right.len() == self.mapping.right.len()
            {
                self.apply(s, &rule);
            } else {
                s.error(
                    id::INVALID_RULES_SYNTAX,
                    "invalid rule: must have same number of values as mapping line; ignoring rule",
                );
            }
        }
    }

    /// `read_rules_file()`
    fn read(&mut self, path: &OsStr, depth: usize) -> bool {
        let ctx = self.ctx;
        let name = path.to_string_lossy();
        let text = match crate::read_file(path) {
            Ok(text) => text,
            Err(e) => {
                ctx.plain_error(format_args!(
                    "Couldn't read rules file \"{name}\": {}",
                    strerror(e)
                ));
                return false;
            }
        };
        let mut s = Scanner::new(ctx, &text, &name);
        if !s.check_encoding() {
            s.error(
                id::INVALID_FILE_ENCODING,
                "This could be a file encoding issue. Supported encodings must be backward compatible with ASCII.",
            );
            s.error(
                id::INVALID_FILE_ENCODING,
                "E.g. ISO/CEI 8859 and UTF-8 are supported but UTF-16, UTF-32 and CP1026 are not.",
            );
            return false;
        }
        self.parse(&mut s, depth)
    }

    /// `xkb_resolve_partial_rules()`: files that other packages add.
    fn read_partial(&mut self, name: &str) -> bool {
        let ctx = self.ctx;
        ctx.find_files(name.as_bytes(), FileType::Rules, false)
            .all(|path| self.read_or_complain(&path))
    }

    fn read_or_complain(&mut self, path: &OsStr) -> bool {
        let is_good = self.read(path, 0);
        if !is_good {
            self.ctx.error(
                id::CANNOT_RESOLVE_RMLVO,
                format_args!("Error while parsing XKB rules \"{}\"", path.display()),
            );
        }
        is_good
    }

    fn log_unrecognized(&self) {
        let values = std::iter::once(("model", &self.model))
            .chain(self.layouts.iter().map(|v| ("layout", v)))
            .chain(self.variants.iter().map(|v| ("variant", v)))
            .chain(self.options.iter().map(|v| ("option", v)));
        for (kind, value) in values {
            if !value.is_matched && !value.text.is_empty() {
                self.ctx.error(
                    id::CANNOT_RESOLVE_RMLVO,
                    format_args!(
                        "Unrecognized RMLVO {kind} \"{}\" was ignored",
                        lossy(&value.text)
                    ),
                );
            }
        }
    }
}

impl<'a> Token<'a> {
    fn only_identifier(self) -> Result<Self, Self> {
        match self {
            Self::Identifier(_) => Ok(self),
            token => Err(token),
        }
    }
}

fn expect<'a>(s: &mut Scanner<'a>, wanted: Token<'static>) -> Result<(), Token<'a>> {
    match lex(s) {
        token if token == wanted => Ok(()),
        token => Err(token),
    }
}

fn unexpected(s: &Scanner<'_>, token: Token<'_>) -> bool {
    if token != Token::Error {
        s.error(id::INVALID_RULES_SYNTAX, "unexpected token");
    }
    false
}

/// `match_value_and_mark()`
fn matches_and_marks(
    groups: &[(Vec<u8>, Vec<Vec<u8>>)],
    pattern: Pattern<'_>,
    value: &mut Value,
    star_is_all: bool,
) -> bool {
    let is_empty = value.text.is_empty();
    let is_matched = match pattern {
        Pattern::Text(text) => text == value.text,
        // The first group with that name counts.
        Pattern::Group(name) => groups
            .iter()
            .find(|(group, _)| group == name)
            .is_some_and(|(_, elements)| elements.contains(&value.text)),
        Pattern::Star => star_is_all || !is_empty,
        Pattern::None => is_empty,
        Pattern::Some => !is_empty,
        Pattern::Any => true,
    };
    value.is_matched |= is_matched;
    is_matched
}

/// The highest number of a layout behind a colon.
fn explicit_layouts(symbols: &[u8]) -> usize {
    symbols
        .split(|b| *b == b':')
        .skip(1)
        .filter_map(|rest| {
            let (number, len) = decimal(rest, u32::MAX.into())?;
            let is_end = rest.get(len).is_none_or(|b| is_merge_mode(*b));
            (len > 0 && is_end && number <= MAX_LAYOUTS as u64).then_some(number as usize)
        })
        .fold(1, usize::max)
}

/// `xkb_components_from_rules_names()`
pub fn components(ctx: &Context<'_>, names: &Names<'_>) -> Option<Components> {
    let mut matcher = Matcher::new(ctx, names);
    let rules = names.rules;
    let mut files = ctx.find_files(rules.as_bytes(), FileType::Rules, true);
    let Some(path) = files.next() else {
        ctx.error(
            id::CANNOT_RESOLVE_RMLVO,
            format_args!("Cannot load XKB rules \"{rules}\""),
        );
        return None;
    };
    if !matcher.read_partial(&format!("{rules}.pre"))
        || !matcher.read_or_complain(&path)
        || !matcher.read_partial(&format!("{rules}.post"))
    {
        return None;
    }
    let [keycodes, types, compat, symbols, _] = matcher.components.clone();
    if [&keycodes, &types, &compat, &symbols]
        .iter()
        .any(|c| c.is_empty())
    {
        ctx.error(
            id::CANNOT_RESOLVE_RMLVO,
            format_args!("No components returned from XKB rules \"{rules}\""),
        );
        return None;
    }
    matcher.log_unrecognized();
    let layouts = explicit_layouts(&symbols);
    Some(Components {
        keycodes,
        types,
        compat,
        symbols,
        layouts,
    })
}
