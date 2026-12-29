use super::{Kind, Value, as_real, check_strings};
use crate::ansi_color::{
    ANSI_HIGHLIGHT, ANSI_NORMAL, ansi_green, ansi_highlight_blue, ansi_red, colors_enabled, on_tty,
};
use crate::errno::errno_of;
use std::io::Write;

use crate::{Errno, Result};
bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FormatFlags: u32 {
        /// No JSON was asked for. Formatting with this fails.
        const OFF = 1 << 0;
        const NEWLINE = 1 << 1;
        const PRETTY = 1 << 2;
        /// `PRETTY` on a terminal, `NEWLINE` elsewhere.
        const PRETTY_AUTO = 1 << 3;
        const COLOR = 1 << 4;
        /// `COLOR` if [`colors_enabled`] says so.
        const COLOR_AUTO = 1 << 5;
        /// W3C server-sent events.
        const SSE = 1 << 7;
        /// RFC 7464 JSON text sequences.
        const SEQ = 1 << 8;
        const FLUSH = 1 << 9;
        /// Output "[]" if there is no value.
        const EMPTY_ARRAY = 1 << 10;
        /// Output "{}" if there is no value.
        const EMPTY_OBJECT = 1 << 12;
    }
}

impl FormatFlags {
    pub fn enabled(self) -> bool {
        !self.contains(FormatFlags::OFF)
    }
}

struct Formatter<'a> {
    out: String,
    flags: FormatFlags,
    /// Paths of the values to censor, as [`dump_censored`] takes them.
    sensitive: &'a [&'a str],
    path: String,
}

impl Formatter<'_> {
    fn pretty(&self) -> bool {
        self.flags.contains(FormatFlags::PRETTY)
    }

    fn colored(&mut self, color: &str, text: &str) {
        if self.flags.contains(FormatFlags::COLOR) {
            self.out.extend([color, text, ANSI_NORMAL]);
        } else {
            self.out.push_str(text);
        }
    }

    fn string(&mut self, s: &str) {
        let mut escaped = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '"' => escaped.push_str("\\\""),
                '\\' => escaped.push_str("\\\\"),
                '\x08' => escaped.push_str("\\b"),
                '\x0c' => escaped.push_str("\\f"),
                '\n' => escaped.push_str("\\n"),
                '\r' => escaped.push_str("\\r"),
                '\t' => escaped.push_str("\\t"),
                c if c < ' ' => escaped.push_str(&format!("\\u{:04x}", c as u32)),
                c => escaped.push(c),
            }
        }
        self.out.push('"');
        self.colored(ansi_green(), &escaped);
        self.out.push('"');
    }

    /// The elements of an array or object between `open` and `close`.
    fn container<T>(
        &mut self,
        (open, close): (char, char),
        elements: impl ExactSizeIterator<Item = T>,
        prefix: &str,
        mut one: impl FnMut(&mut Self, T, &str),
    ) {
        self.out.push(open);
        if elements.len() > 0 {
            let pretty = self.pretty();
            let prefix2 = if pretty {
                format!("{prefix}\t")
            } else {
                prefix.to_owned()
            };
            for (i, e) in elements.enumerate() {
                if i > 0 {
                    self.out.push(',');
                }
                if pretty {
                    self.out.push('\n');
                    self.out.push_str(&prefix2);
                }
                one(self, e, &prefix2);
            }
            if pretty {
                self.out.push('\n');
                self.out.push_str(prefix);
            }
        }
        self.out.push(close);
    }

    fn value(&mut self, v: &Value, prefix: &str) {
        if self.sensitive.contains(&self.path.as_str()) {
            return self.colored(ansi_red(), "\"<sensitive data>\"");
        }
        match v.kind() {
            Kind::Null => self.colored(ANSI_HIGHLIGHT, "null"),
            Kind::Bool(b) => {
                self.colored(ANSI_HIGHLIGHT, if *b { "true" } else { "false" });
            }
            Kind::Number(n) => {
                let text = if n.is_f64() {
                    format_real(as_real(v).unwrap_or_default())
                } else {
                    n.to_string()
                };
                self.colored(ansi_highlight_blue(), &text);
            }
            Kind::String(s) => self.string(s),
            Kind::Array(a) => self.container(('[', ']'), a.iter(), prefix, |f, e, prefix| {
                f.value(e, prefix);
            }),
            Kind::Object(_) => {
                let fields: Vec<_> = v.fields().collect();
                self.container(
                    ('{', '}'),
                    fields.into_iter(),
                    prefix,
                    |f, (k, e), prefix| {
                        f.string(k);
                        f.out.push_str(if f.pretty() { " : " } else { ":" });

                        let parent = f.path.len();
                        f.path.extend(["/", k]);
                        f.value(e, prefix);
                        f.path.truncate(parent);
                    },
                );
            }
        }
    }
}

/// `printf("%.*e", DECIMAL_DIG, d)`
fn format_real(d: f64) -> String {
    let s = format!("{d:.21e}");
    let (mantissa, exponent) = s.split_once('e').unwrap_or((&s, "0"));
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(digits) => ('-', digits),
        None => ('+', exponent),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

/// The text of a value, `ENOEXEC` if `flags` turn JSON output off. Fails for what
/// [`check_strings`] refuses.
pub fn format(v: &Value, flags: FormatFlags) -> Result<String> {
    format_censored(v, flags, &[])
}

/// Like [`format`], with the values at the paths in `sensitive` replaced: a path is each key on
/// the way to the value with a slash in front, and the empty path is the whole value.
pub fn format_censored(v: &Value, flags: FormatFlags, sensitive: &[&str]) -> Result<String> {
    if !flags.enabled() {
        return Err(Errno::ENOEXEC);
    }
    format_full(v, flags, sensitive)
}

fn format_full(v: &Value, flags: FormatFlags, sensitive: &[&str]) -> Result<String> {
    check_strings(v)?;
    Ok(format_unchecked(v, flags, sensitive))
}

pub(super) fn format_unchecked(v: &Value, mut flags: FormatFlags, sensitive: &[&str]) -> String {
    if flags.contains(FormatFlags::COLOR_AUTO) && colors_enabled() {
        flags |= FormatFlags::COLOR;
    }
    if flags & (FormatFlags::PRETTY_AUTO | FormatFlags::PRETTY) == FormatFlags::PRETTY_AUTO {
        flags |= if on_tty() {
            FormatFlags::PRETTY
        } else {
            FormatFlags::NEWLINE
        };
    }

    let mut f = Formatter {
        out: String::new(),
        flags,
        sensitive,
        path: String::new(),
    };
    if flags.contains(FormatFlags::SSE) {
        f.out.push_str("data: ");
    }
    if flags.contains(FormatFlags::SEQ) {
        f.out.push('\x1e');
    }
    f.value(v, "");
    if flags.intersects(
        FormatFlags::PRETTY | FormatFlags::SEQ | FormatFlags::SSE | FormatFlags::NEWLINE,
    ) {
        f.out.push('\n');
    }
    if flags.contains(FormatFlags::SSE) {
        f.out.push('\n');
    }
    f.out
}

/// Writes a value the way the options of a command line tool ask for.
pub fn dump(v: Option<&Value>, flags: FormatFlags, f: &mut impl Write) -> Result {
    dump_censored(v, flags, f, &[])
}

/// `sd_json_variant_dump()` to standard output, where errors only count with `FLUSH`.
pub fn dump_stdout(v: Option<&Value>, flags: FormatFlags) -> Result {
    let mut text = Vec::new();
    dump(v, flags, &mut text)?;
    let mut stdout = crate::stdio::stdout();
    let r = stdout.write_all(&text);
    if flags.contains(FormatFlags::FLUSH) {
        r.and_then(|()| stdout.flush()).map_err(|e| errno_of(&e))?;
    }
    Ok(())
}

/// [`dump`] with fields censored, see [`format_censored`].
pub fn dump_censored(
    v: Option<&Value>,
    flags: FormatFlags,
    f: &mut impl Write,
    sensitive: &[&str],
) -> Result {
    let empty;
    let v = match v {
        Some(v) => v,
        None if flags.contains(FormatFlags::EMPTY_ARRAY) => {
            empty = Value::from(Vec::<Value>::new());
            &empty
        }
        None if flags.contains(FormatFlags::EMPTY_OBJECT) => {
            empty = Value::from(super::Map::new());
            &empty
        }
        None => return Ok(()),
    };
    f.write_all(format_full(v, flags, sensitive)?.as_bytes())
        .map_err(|e| errno_of(&e))?;
    if flags.contains(FormatFlags::FLUSH) {
        f.flush().map_err(|e| errno_of(&e))?;
    }
    Ok(())
}

/// The argument of `--json=`. `None` for "help", for which the caller prints the choices.
pub fn parse_json_argument(s: &str) -> Result<Option<FormatFlags>> {
    match s {
        "pretty" => Ok(Some(FormatFlags::PRETTY | FormatFlags::COLOR_AUTO)),
        "short" => Ok(Some(FormatFlags::NEWLINE)),
        "off" => Ok(Some(FormatFlags::OFF)),
        "help" => Ok(None),
        _ => Err(Errno::EINVAL),
    }
}
