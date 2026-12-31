//! What gawk 5.4 refuses in a pattern, in its words. It is stricter than gawk 5.3 was, and than the crate `regex` is.

use crate::text::raw_char;

const RANGE: &str = "invalid range endpoint";
const INTERVAL: &str = "invalid contents of {}";
const REPEAT: &str = "? * + or {interval} not preceded by valid subpattern";
const BACKSLASH: &str = "invalid trailing backslash";
const LARGEST_COUNT: u32 = 32767;

type Checked<T> = Result<T, &'static str>;

/// The pattern with characters for its `\xHH`, if gawk accepts it. A bracket that is written as `\x5b` opens a class.
pub fn prepare(pattern: &str) -> Checked<String> {
    let mut expanded = String::new();
    let mut rest = pattern;
    while let Some(at) = rest.find('\\') {
        let (before, escape) = rest.split_at(at);
        expanded.push_str(before);
        let digits = escape.strip_prefix("\\x").unwrap_or_default();
        let digits = &digits[..digits
            .bytes()
            .take(2)
            .take_while(u8::is_ascii_hexdigit)
            .count()];
        let length = if let Ok(value) = u8::from_str_radix(digits, 16) {
            expanded.push(if value < 0x80 {
                char::from(value)
            } else {
                raw_char(value)
            });
            2 + digits.len()
        } else {
            let length = escape.chars().take(2).map(char::len_utf8).sum();
            expanded.push_str(&escape[..length]);
            length
        };
        rest = &escape[length..];
    }
    expanded.push_str(rest);
    check(&expanded)?;
    Ok(expanded)
}

fn check(pattern: &str) -> Checked<()> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut groups = 0usize;
    let mut repeatable = false;
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        match c {
            '\\' if i + 1 == chars.len() => return Err(BACKSLASH),
            '*' | '+' | '?' if !repeatable => return Err(REPEAT),
            '{' if is_interval(&chars[i..]) => {
                if !repeatable {
                    return Err(REPEAT);
                }
                i = after_interval(&chars, i + 1)?;
                continue;
            }
            '[' => {
                i = after_class(&chars, i + 1)?;
                repeatable = true;
                continue;
            }
            _ => {}
        }
        match c {
            '(' => groups += 1,
            ')' => groups = groups.saturating_sub(1),
            _ => {}
        }
        repeatable = !matches!(c, '(' | '|');
        i += if c == '\\' { 2 } else { 1 };
    }
    if groups > 0 {
        return Err("unbalanced (");
    }
    Ok(())
}

/// A brace that no number follows stands for itself.
pub fn is_interval(rest: &[char]) -> bool {
    matches!(rest, ['{', digit, ..] if digit.is_ascii_digit())
}

fn number(chars: &[char], mut i: usize) -> Checked<(Option<u32>, usize)> {
    let mut value = None;
    while let Some(digit) = chars.get(i).and_then(|c| c.to_digit(10)) {
        let next = value.unwrap_or(0) * 10 + digit;
        if next > LARGEST_COUNT {
            return Err(INTERVAL);
        }
        value = Some(next);
        i += 1;
    }
    Ok((value, i))
}

fn after_interval(chars: &[char], i: usize) -> Checked<usize> {
    let (least, i) = number(chars, i)?;
    match chars.get(i) {
        None => return Err("unbalanced {"),
        Some('}') => return Ok(i + 1),
        Some(',') => {}
        Some(_) => return Err(INTERVAL),
    }
    let (most, i) = number(chars, i + 1)?;
    if chars.get(i) != Some(&'}') || most.is_some_and(|most| Some(most) < least) {
        return Err(INTERVAL);
    }
    Ok(i + 1)
}

fn after_class(chars: &[char], mut i: usize) -> Checked<usize> {
    if chars.get(i) == Some(&'^') {
        i += 1;
    }
    let first = i;
    loop {
        match chars.get(i..).unwrap_or_default() {
            [] => return Err("unbalanced ["),
            [']', ..] if i > first => return Ok(i + 1),
            ['[', ':', ..] => {
                i = after_name(chars, i + 2)?;
                continue;
            }
            _ => {}
        }
        let (low, next) = element(chars, i)?;
        i = next;
        match chars.get(i..).unwrap_or_default() {
            ['-'] => return Err("unbalanced ["),
            ['-', ']', ..] => continue,
            ['-', '[', ':' | '=', ..] => return Err(RANGE),
            ['-', ..] => {}
            _ => continue,
        }
        let (high, next) = element(chars, i + 1)?;
        i = next;
        if low > high || (chars.get(i) == Some(&'-') && chars.get(i + 1) != Some(&']')) {
            return Err(RANGE);
        }
    }
}

fn after_name(chars: &[char], start: usize) -> Checked<usize> {
    const NAMES: [&str; 12] = [
        "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
        "upper", "xdigit",
    ];
    let length = chars[start..].iter().position(|c| *c == ':');
    let end = length.map(|length| start + length);
    match end {
        Some(end) if chars.get(end + 1) == Some(&']') => {
            let name: String = chars[start..end].iter().collect();
            if NAMES.contains(&name.as_str()) {
                return Ok(end + 2);
            }
        }
        _ => {}
    }
    Err("invalid character class name")
}

/// One character of a class, and where the next one starts.
fn element(chars: &[char], i: usize) -> Checked<(char, usize)> {
    match &chars[i..] {
        ['\\'] => Err(BACKSLASH),
        ['\\', rest @ ..] => {
            let digits = rest.iter().take(3).take_while(|c| c.is_digit(8)).count();
            if digits > 0 {
                let value = rest[..digits]
                    .iter()
                    .fold(0, |value, c| value * 8 + c.to_digit(8).unwrap_or(0));
                return Ok((char::from_u32(value).unwrap_or_default(), i + 1 + digits));
            }
            let c = match rest[0] {
                'a' => '\x07',
                'b' => '\x08',
                'f' => '\x0c',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'v' => '\x0b',
                c => c,
            };
            Ok((c, i + 2))
        }
        ['[', open @ ('.' | '='), c, close, ']', ..] if open == close => Ok((*c, i + 5)),
        ['[', '.' | '=', ..] => Err("invalid collating element"),
        [c, ..] => Ok((*c, i + 1)),
        [] => Err("unbalanced ["),
    }
}

#[cfg(test)]
mod tests {
    use super::check;

    /// Each of these was given to gawk 5.4.1, with this answer.
    #[test]
    fn refuses_what_gawk_refuses() {
        const REPEAT: &str = "? * + or {interval} not preceded by valid subpattern";
        for (pattern, answer) in [
            ("+a", REPEAT),
            ("(*a)", REPEAT),
            ("b|?a", REPEAT),
            ("{2}a", REPEAT),
            ("|{2}", REPEAT),
            ("(", "unbalanced ("),
            ("(a{", "unbalanced ("),
            ("a{2", "unbalanced {"),
            ("a{2,", "invalid contents of {}"),
            ("a{2,1}", "invalid contents of {}"),
            ("a{2b}", "invalid contents of {}"),
            ("a{32768}", "invalid contents of {}"),
            ("[qrs---tuv]", "invalid range endpoint"),
            ("[a-c-e]", "invalid range endpoint"),
            ("[z-a]", "invalid range endpoint"),
            ("[a-[:digit:]]", "invalid range endpoint"),
            ("[[:foo:]]", "invalid character class name"),
            ("[[.ab.]b]", "invalid collating element"),
            ("[a", "unbalanced ["),
            ("[]", "unbalanced ["),
            ("[^[][", "unbalanced ["),
            ("[\\", "invalid trailing backslash"),
            ("a\\", "invalid trailing backslash"),
        ] {
            assert_eq!(check(pattern), Err(answer), "{pattern}");
        }
    }

    #[test]
    fn accepts_what_gawk_accepts() {
        for pattern in [
            "",
            "^+a",
            "(^*a)",
            "a**",
            "a^+b",
            "()+a",
            "a|",
            "|a",
            "()",
            ")",
            ")+",
            "a)",
            "a{",
            "{",
            "{a",
            "a{}",
            "a{,2}",
            "a{2,}",
            "a{2}{3}",
            "a{32767}",
            "^{2}a",
            "$*a",
            "[a-c-]",
            "[--a]",
            "[-a]",
            "[+--]",
            "[]a]",
            "[^]a]",
            "[a\\]b]",
            "[[.a.]b]",
            "[[=a=]]",
            "[[:alpha:]_]",
            "[\\001-\\010]",
            "[\\t-\\r]",
        ] {
            assert_eq!(check(pattern), Ok(()), "{pattern}");
        }
    }
}
