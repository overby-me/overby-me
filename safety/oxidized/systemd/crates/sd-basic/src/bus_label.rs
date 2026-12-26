//! `src/basic/bus-label.c`: names as components of D-Bus object paths.

use crate::hexdecoct::{hexchar, unhexchar};

/// Escapes all that an object path cannot hold, and digits in front. Empty becomes `_`.
pub fn bus_label_escape(s: &str) -> String {
    if s.is_empty() {
        return "_".to_owned();
    }
    let mut r = String::with_capacity(s.len());
    for (i, b) in s.bytes().enumerate() {
        if b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()) {
            r.push(b.into());
        } else {
            r.push('_');
            r.push(hexchar(b >> 4).into());
            r.push(hexchar(b).into());
        }
    }
    r
}

/// Invalid escapes are taken literally. What does not decode to UTF-8 is replaced, and a NUL
/// ends the result, so that neither can pass for a valid name.
pub fn bus_label_unescape(f: &str) -> String {
    if f == "_" {
        return String::new();
    }
    let f = f.as_bytes();
    let mut r = Vec::with_capacity(f.len());
    let mut i = 0;
    while i < f.len() {
        let escape = match f[i..] {
            [b'_', a, b, ..] => unhexchar(a).zip(unhexchar(b)),
            _ => None,
        };
        match escape {
            Some((a, b)) => {
                r.push(a << 4 | b);
                i += 3;
            }
            None => {
                r.push(f[i]);
                i += 1;
            }
        }
    }
    if let Some(nul) = r.iter().position(|b| *b == 0) {
        r.truncate(nul);
    }
    String::from_utf8(r).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
#[path = "tests/bus_label.rs"]
mod tests;
