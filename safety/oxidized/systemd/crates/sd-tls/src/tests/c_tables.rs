//! Tables of vectors in the C sources of curl's tests, whose directory is `$CURL_TESTS/tests`.

use std::collections::VecDeque;

/// One field of a line. Names of constants stay as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Field {
    Text(Vec<u8>),
    Null,
    Other(String),
}

impl Field {
    /// `None` for `NULL`
    pub fn text(&self) -> Option<&[u8]> {
        match self {
            Self::Text(t) => Some(t),
            Self::Null => None,
            Self::Other(o) => panic!("{o} is no string"),
        }
    }

    #[allow(dead_code, reason = "sd-http has this file as well, and needs it")]
    pub fn str(&self) -> &str {
        std::str::from_utf8(self.text().unwrap()).unwrap()
    }

    pub fn other(&self) -> &str {
        match self {
            Self::Other(o) => o,
            _ => panic!("{self:?} is no constant"),
        }
    }

    pub fn is_true(&self) -> bool {
        match self.other() {
            "TRUE" => true,
            "FALSE" => false,
            o => panic!("{o} is no bool"),
        }
    }
}

fn string(c: &mut VecDeque<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        match c.pop_front().unwrap() {
            b'"' => return out,
            b'\\' => {
                let e = c.pop_front().unwrap();
                let mut digits = |n: usize, radix: u32, first: Option<u8>| {
                    let mut v = first.map_or(0, |f| u32::from(f - b'0'));
                    for _ in 0..n {
                        let Some(d) = c.front().and_then(|d| char::from(*d).to_digit(radix)) else {
                            break;
                        };
                        v = v * radix + d;
                        c.pop_front();
                    }
                    v as u8
                };
                out.push(match e {
                    b'x' => digits(2, 16, None),
                    b'0'..=b'7' => digits(2, 8, Some(e)),
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    e => e,
                });
            }
            b => out.push(b),
        }
    }
}

/// The lines of the array that `start` begins, for example `tests[] = `. A line of its own with one word is a comment for us.
pub fn table(file: &str, start: &str) -> Vec<Vec<Field>> {
    let directory = std::env::var("CURL_TESTS").expect("$CURL_TESTS");
    let path = format!("{directory}/tests/{file}");
    let source = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let at = source
        .windows(start.len())
        .position(|w| w == start.as_bytes())
        .unwrap_or_else(|| panic!("no {start} in {path}"));
    let mut c: VecDeque<u8> = source[at + start.len()..].iter().copied().collect();
    let (mut depth, mut lines, mut line) = (0, Vec::new(), Vec::new());
    let mut word = String::new();
    // A string, whose parts can be one after the other
    let mut text: Option<Vec<u8>> = None;
    loop {
        let b = c.pop_front().unwrap();
        match b {
            b'"' => text.get_or_insert_default().extend(string(&mut c)),
            b'/' if c.front() == Some(&b'*') => {
                while !(c.pop_front().unwrap() == b'*' && c.front() == Some(&b'/')) {}
                c.pop_front();
            }
            // #ifdef: curl has all that there is on this system.
            b'#' => {
                let mut directive = Vec::new();
                while let Some(b) = c.pop_front()
                    && b != b'\n'
                {
                    directive.push(b);
                }
                if String::from_utf8_lossy(&directive).contains("_WIN32") {
                    let end = b"#endif";
                    while !c.iter().take(end.len()).eq(end) {
                        c.pop_front();
                    }
                }
            }
            b'{' => {
                depth += 1;
                line = Vec::new();
            }
            b',' | b'}' => {
                if let Some(t) = text.take() {
                    line.push(Field::Text(t));
                } else if word == "NULL" {
                    line.push(Field::Null);
                } else if !word.is_empty() {
                    line.push(Field::Other(word.clone()));
                }
                word.clear();
                if b == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        return lines;
                    }
                    lines.push(std::mem::take(&mut line));
                }
            }
            b if b.is_ascii_whitespace() => {}
            b => word.push(char::from(b)),
        }
    }
}
