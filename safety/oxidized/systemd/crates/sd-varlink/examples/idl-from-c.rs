//! Turns upstream's interface definitions (`src/shared/varlink-*.c`) into the Rust ones in
//! `src/interfaces`. For moving to a new systemd version:
//!
//! ```text
//! cargo run -p sd-varlink --example idl-from-c -- SYSTEMD-SOURCE-TREE OUTPUT-DIRECTORY
//! ```
//!
//! followed by rustfmt and the test in `tests/interfaces.rs`, which compares the result with what
//! upstream's own program prints.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::fs;
use std::path::Path;

type Error = Box<dyn std::error::Error>;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Ident(String),
    /// The text between the quotes, escapes and all: Rust reads those C uses here the same way.
    Str(String),
    Punct(String),
}

impl Token {
    fn is(&self, p: &str) -> bool {
        matches!(self, Token::Punct(x) if x == p)
    }
}

#[derive(Clone)]
struct Macro {
    /// `None` for one without parentheses.
    parameters: Option<Vec<String>>,
    body: Vec<Token>,
}

fn tokenize(text: &str) -> Result<Vec<Token>, Error> {
    let c: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < c.len() {
        match c[i] {
            x if x.is_whitespace() || x == '\\' => i += 1,
            '/' if c.get(i + 1) == Some(&'*') => {
                i += 2;
                while !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            '/' if c.get(i + 1) == Some(&'/') => {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            }
            '"' => {
                let start = i + 1;
                i = start;
                while c[i] != '"' {
                    i += if c[i] == '\\' { 2 } else { 1 };
                }
                tokens.push(Token::Str(c[start..i].iter().collect()));
                i += 1;
            }
            x if x.is_alphanumeric() || x == '_' => {
                let start = i;
                while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_') {
                    i += 1;
                }
                tokens.push(Token::Ident(c[start..i].iter().collect()));
            }
            '#' if c.get(i + 1) == Some(&'#') => {
                tokens.push(Token::Punct("##".into()));
                i += 2;
            }
            x => {
                tokens.push(Token::Punct(x.into()));
                i += 1;
            }
        }
    }
    Ok(tokens)
}

/// Splits what is between the parentheses at `tokens[*i]` at its commas, and moves `i` past it.
fn arguments(tokens: &[Token], i: &mut usize) -> Result<Vec<Vec<Token>>, Error> {
    if !tokens.get(*i).is_some_and(|t| t.is("(")) {
        return Err(format!("expected '(' at {:?}", tokens.get(*i)).into());
    }
    *i += 1;
    let mut depth = 0;
    let mut list = vec![Vec::new()];
    loop {
        let t = tokens.get(*i).ok_or("unbalanced parentheses")?;
        *i += 1;
        if depth == 0 && t.is(")") {
            break;
        }
        if depth == 0 && t.is(",") {
            list.push(Vec::new());
            continue;
        }
        if t.is("(") {
            depth += 1;
        } else if t.is(")") {
            depth -= 1;
        }
        list.last_mut().ok_or("empty list")?.push(t.clone());
    }
    list.retain(|l| !l.is_empty());
    Ok(list)
}

fn expand(tokens: &[Token], macros: &BTreeMap<String, Macro>) -> Result<Vec<Token>, Error> {
    let mut out: Vec<Token> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        i += 1;
        let Some(m) = (match t {
            Token::Ident(name) => macros.get(name),
            _ => None,
        }) else {
            out.push(t.clone());
            continue;
        };
        let mut body: Vec<Token> = Vec::new();
        if let Some(parameters) = &m.parameters {
            let values = arguments(tokens, &mut i)?;
            for t in &m.body {
                match t {
                    Token::Ident(name)
                        if let Some(k) = parameters.iter().position(|p| p == name) =>
                    {
                        body.extend(values[k].iter().cloned());
                    }
                    t => body.push(t.clone()),
                }
            }
        } else {
            body.extend(m.body.iter().cloned());
        }

        let mut pasted: Vec<Token> = Vec::new();
        let mut body = body.into_iter();
        while let Some(t) = body.next() {
            if t.is("##") {
                match (pasted.pop(), body.next()) {
                    (Some(Token::Ident(a)), Some(Token::Ident(b))) => {
                        pasted.push(Token::Ident(a + &b));
                    }
                    x => return Err(format!("cannot paste {x:?}").into()),
                }
            } else {
                pasted.push(t);
            }
        }
        out.extend(expand(&pasted, macros)?);
    }
    Ok(out)
}

/// Splits a file into its macros and everything else.
fn preprocess(text: &str, macros: &mut BTreeMap<String, Macro>) -> Result<String, Error> {
    let mut rest = String::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some(directive) = line.strip_prefix('#') else {
            rest.push_str(line);
            rest.push('\n');
            continue;
        };
        let mut directive = directive.to_owned();
        while directive.ends_with('\\') {
            directive.pop();
            directive.push('\n');
            directive.push_str(lines.next().ok_or("macro ends early")?);
        }
        let Some(definition) = directive.trim_start().strip_prefix("define ") else {
            continue;
        };
        let end = definition
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(definition.len());
        let (name, definition) = definition.split_at(end);
        let tokens = tokenize(definition)?;
        let mut i = 0;
        // Only a parenthesis glued to the name makes it a macro with parameters.
        let parameters = if definition.starts_with('(') {
            Some(
                arguments(&tokens, &mut i)?
                    .into_iter()
                    .filter_map(|p| match p.first() {
                        Some(Token::Ident(name)) => Some(name.clone()),
                        _ => None,
                    })
                    .collect(),
            )
        } else {
            None
        };
        macros.insert(
            name.to_owned(),
            Macro {
                parameters,
                body: tokens[i..].to_vec(),
            },
        );
    }
    Ok(rest)
}

fn ident(tokens: &[Token]) -> Result<&str, Error> {
    match tokens {
        [Token::Ident(s)] => Ok(s),
        t => Err(format!("expected a name, got {t:?}").into()),
    }
}

/// Adjacent strings as one literal, or as a macro for the links with a version in them.
fn text(tokens: &[Token]) -> Result<String, Error> {
    if let [Token::Str(url), Token::Ident(version), Token::Str(page)] = tokens
        && version == "PROJECT_VERSION_STR"
    {
        return match (
            url.strip_prefix("https://www.freedesktop.org/software/systemd/man"),
            page.strip_prefix("/"),
        ) {
            (Some("/"), Some(page)) => Ok(format!("man!(\"{page}\")")),
            (Some(""), None) => Ok(format!("man_without_slashes!(\"{page}\")")),
            _ => Err(format!("unknown link {url}, {page}").into()),
        };
    }
    let text: String = tokens
        .iter()
        .map(|t| match t {
            Token::Str(s) => Ok(s.as_str()),
            t => Err(format!("expected a string, got {t:?}").into()),
        })
        .collect::<Result<_, Error>>()?;
    Ok(format!("\"{text}\""))
}

fn flags(tokens: &[Token]) -> Result<String, Error> {
    let names: Vec<&str> = tokens
        .iter()
        .filter_map(|t| match t {
            Token::Ident(s) => Some(s.strip_prefix("SD_VARLINK_").unwrap_or(s)),
            _ => None,
        })
        .filter(|s| *s != "0")
        .collect();
    Ok(if names.is_empty() {
        "0".to_owned()
    } else {
        names.join(" | ")
    })
}

/// `BootEntryType` as `BOOT_ENTRY_TYPE`, `OOMPolicy` as `OOM_POLICY`.
fn screaming(name: &str) -> String {
    let c: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (i, x) in c.iter().enumerate() {
        let boundary = i > 0
            && x.is_uppercase()
            && (c[i - 1].is_lowercase()
                || c[i - 1].is_ascii_digit()
                || (c[i - 1].is_uppercase() && c.get(i + 1).is_some_and(|n| n.is_lowercase())));
        if boundary {
            out.push('_');
        }
        out.push(if *x == '.' || *x == '-' {
            '_'
        } else {
            x.to_ascii_uppercase()
        });
    }
    out
}

/// Headers with macros that the definitions use, and how the names of those start.
const HEADERS: &[(&str, &str)] = &[
    ("src/shared/bus-polkit.h", "VARLINK_DEFINE_POLKIT_INPUT"),
    ("src/shared/resolve-util.h", "PRIVATE_"),
];

/// Set by upstream's build system.
const LIBEXECDIR: &str = "/usr/lib/systemd";

const POLKIT: &str = "Controls whether interactive authentication (via polkit) shall be allowed.";

fn fields(list: &[Vec<Token>]) -> Result<String, Error> {
    let mut out = String::new();
    for f in list {
        let Some(Token::Ident(kind)) = f.first() else {
            return Err(format!("not a field: {f:?}").into());
        };
        let a = arguments(f, &mut 1)?;
        let kind = kind.strip_prefix("SD_VARLINK_").ok_or("unknown macro")?;
        if kind == "FIELD_COMMENT" {
            let text = text(&a[0])?;
            if text.trim_start_matches("\"").starts_with(POLKIT) {
                out.push_str("POLKIT_INPUT_COMMENT,\n");
            } else {
                writeln!(out, "comment({text}),")?;
            }
            continue;
        }
        let name = ident(&a[0])?;
        if name == "allowInteractiveAuthentication" {
            out.push_str("POLKIT_INPUT,\n");
            continue;
        }
        let function = match kind.strip_prefix("DEFINE_").ok_or("unknown macro")? {
            "ENUM_VALUE" => {
                writeln!(out, "enum_value(\"{name}\"),")?;
                continue;
            }
            f => f.to_lowercase(),
        };
        let type_name = ident(&a[1])?;
        let field_type = if function.ends_with("_by_type") {
            format!("\"{type_name}\"")
        } else {
            type_name
                .strip_prefix("SD_VARLINK_")
                .ok_or("unknown type")?
                .to_owned()
        };
        writeln!(
            out,
            "{function}(\"{name}\", {field_type}, {}),",
            flags(&a[2])?
        )?;
    }
    Ok(out)
}

/// Moves past a C function or variable: some files have the methods of the interface as well.
fn skip_code(tokens: &[Token], i: &mut usize) {
    let mut depth = 0;
    while let Some(t) = tokens.get(*i) {
        *i += 1;
        if t.is("{") {
            depth += 1;
        } else if t.is("}") {
            depth -= 1;
            if depth == 0 {
                return;
            }
        } else if t.is(";") && depth == 0 {
            return;
        }
    }
}

struct Definition {
    /// What the C name of the symbol becomes, `vl_type_Foo` as `TYPE_FOO`.
    rust_name: String,
    module: String,
    is_static: bool,
}

struct File {
    module: String,
    /// Definitions in the order of the file: the C name, or `None` for the interface.
    items: Vec<(Option<String>, String)>,
    /// C names the interface refers to.
    used: Vec<String>,
    interface: Option<String>,
}

fn convert(
    path: &Path,
    macros: &mut BTreeMap<String, Macro>,
    symbols: &mut Vec<(String, Definition)>,
) -> Result<File, Error> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("bad file name")?;
    let module = screaming(stem).to_lowercase();
    let source = preprocess(&fs::read_to_string(path)?, macros)?;
    let tokens = expand(&tokenize(&source)?, macros)?;

    let mut file = File {
        module: module.clone(),
        items: Vec::new(),
        used: Vec::new(),
        interface: None,
    };
    let mut i = 0;
    let mut is_static = false;
    while i < tokens.len() {
        let Token::Ident(kind) = &tokens[i] else {
            is_static = false;
            i += 1;
            continue;
        };
        i += 1;
        if kind == "static" {
            is_static = true;
            continue;
        }
        let Some(kind) = kind.strip_prefix("SD_VARLINK_DEFINE_") else {
            skip_code(&tokens, &mut i);
            continue;
        };
        let a = arguments(&tokens, &mut i)?;
        let name = ident(&a[0])?;

        if kind == "INTERFACE" {
            let mut out = String::new();
            for s in &a[2..] {
                match s.as_slice() {
                    [amp, Token::Ident(c_name)] if amp.is("&") => {
                        file.used.push(c_name.clone());
                        writeln!(out, "@{c_name}@,")?;
                    }
                    [Token::Ident(kind), ..] => {
                        let function = kind.strip_prefix("SD_VARLINK_").ok_or("unknown macro")?;
                        let text = text(&arguments(s, &mut 1)?[0])?;
                        writeln!(out, "{}({text}),", function.to_lowercase())?;
                    }
                    _ => return Err(format!("unknown symbol {s:?}").into()),
                }
            }
            let rust_name = format!("VL_INTERFACE_{}", screaming(name));
            file.items.push((
                None,
                format!(
                    "pub static {rust_name}: Interface = interface({}, &[\n{out}]);\n",
                    text(&a[1])?
                ),
            ));
            file.interface = Some(rust_name);
            continue;
        }

        let (prefix, function) = match kind {
            "ENUM_TYPE" => ("type", "enum_type"),
            "STRUCT_TYPE" => ("type", "struct_type"),
            "METHOD" => ("method", "method"),
            "METHOD_FULL" => ("method", "method_full"),
            "ERROR" => ("error", "error"),
            _ => return Err(format!("unknown definition {kind}").into()),
        };
        let rust_name = format!("{}_{}", prefix.to_uppercase(), screaming(name));
        let (symbol_flags, list) = if kind == "METHOD_FULL" {
            (format!("{}, ", flags(&a[1])?), &a[2..])
        } else {
            (String::new(), &a[1..])
        };
        let c_name = format!("vl_{prefix}_{name}");
        file.items.push((
            Some(c_name.clone()),
            format!(
                "pub const {rust_name}: Symbol = {function}(\"{name}\", {symbol_flags}&[\n{}]);\n",
                fields(list)?
            ),
        ));
        symbols.push((
            c_name,
            Definition {
                rust_name,
                module: module.clone(),
                is_static,
            },
        ));
    }
    Ok(file)
}

fn main() -> Result<(), Error> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [source, output] = arguments.as_slice() else {
        return Err("usage: idl-from-c SYSTEMD-SOURCE-TREE OUTPUT-DIRECTORY".into());
    };

    let mut paths = Vec::new();
    for directory in ["src/shared", "src/libsystemd/sd-varlink"] {
        for entry in fs::read_dir(Path::new(source).join(directory))? {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            if name.ends_with(".c")
                && (name.starts_with("varlink-io.")
                    || name.starts_with("varlink-org.")
                    || name == "varlink-idl-common.c")
            {
                paths.push(path);
            }
        }
    }
    paths.sort();

    let mut common = BTreeMap::from([(
        "LIBEXECDIR".to_owned(),
        Macro {
            parameters: None,
            body: vec![Token::Str(LIBEXECDIR.into())],
        },
    )]);
    for (header, wanted) in HEADERS {
        let mut macros = BTreeMap::new();
        preprocess(
            &fs::read_to_string(Path::new(source).join(header))?,
            &mut macros,
        )?;
        macros.retain(|name, _| name.starts_with(wanted));
        common.append(&mut macros);
    }

    let mut symbols = Vec::new();
    let mut files = Vec::new();
    for path in &paths {
        let mut macros = common.clone();
        files.push(convert(path, &mut macros, &mut symbols)?);
    }

    let mut modules = String::new();
    let mut all = String::new();
    for file in &files {
        writeln!(modules, "pub mod {};", file.module)?;
        if let Some(interface) = &file.interface {
            writeln!(all, "&{}::{interface},", file.module)?;
        }

        let mut out = String::from("use crate::idl::*;\n");
        let mut body: String = file.items.iter().map(|(_, s)| format!("\n{s}")).collect();
        if body.contains("POLKIT_INPUT") {
            out.push_str("use super::{POLKIT_INPUT, POLKIT_INPUT_COMMENT};\n");
        }
        for c_name in &file.used {
            let definition = symbols
                .iter()
                .find(|(n, d)| n == c_name && d.module == file.module)
                .or_else(|| symbols.iter().find(|(n, d)| n == c_name && !d.is_static))
                .map(|(_, d)| d)
                .ok_or_else(|| format!("{}: no definition of {c_name}", file.module))?;
            if definition.module != file.module {
                writeln!(
                    out,
                    "use super::{}::{};",
                    definition.module, definition.rust_name
                )?;
            }
            body = body.replace(&format!("@{c_name}@"), &definition.rust_name);
        }
        fs::write(
            Path::new(output).join(format!("{}.rs", file.module)),
            out + &body,
        )?;
    }
    println!("{modules}\npub static ALL: &[&Interface] = &[\n{all}];");
    Ok(())
}
