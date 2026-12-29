//! PEM (RFC 7468), as leniently as OpenSSL reads it: with anything around the blocks, and lines of any length

use base64ct::{Base64, Encoding};
use sd_basic::memory_util::Erased;

pub struct Block<'a> {
    /// What comes after BEGIN
    pub label: &'a str,
    /// It begins with lines such as `Proc-Type: 4,ENCRYPTED`, which is how keys were encrypted before PKCS#8.
    pub headers: bool,
    /// In DER, `None` if it is not base64
    pub data: Option<Erased>,
}

/// The blocks of a file, one after the other. One without an end is none.
pub fn blocks(pem: &[u8]) -> impl Iterator<Item = Block<'_>> {
    let mut lines = pem.split(|b| *b == b'\n').map(<[u8]>::trim_ascii_end);
    std::iter::from_fn(move || {
        loop {
            let label = lines
                .by_ref()
                .find_map(|line| label(line, b"-----BEGIN "))?;
            let (mut body, mut headers, mut ended) = (Erased::default(), false, false);
            for line in lines.by_ref() {
                if line.starts_with(b"-----") {
                    ended = self::label(line, b"-----END ") == Some(label);
                    break;
                }
                headers |= line.contains(&b':');
                // Not extend(), which could leave copies of a key behind.
                body = Erased::from([&body[..], line.trim_ascii()].concat());
            }
            if ended {
                return Some(Block {
                    label,
                    headers,
                    data: decode(&body),
                });
            }
        }
    })
}

fn label<'a>(line: &'a [u8], start: &[u8]) -> Option<&'a str> {
    let label = line.strip_prefix(start)?.strip_suffix(b"-----")?;
    std::str::from_utf8(label).ok()
}

/// In constant time as far as the content goes, since it may be a key.
fn decode(body: &[u8]) -> Option<Erased> {
    let mut out = Erased::from(vec![0; body.len().div_ceil(4) * 3]);
    let n = Base64::decode(body, &mut out).ok()?.len();
    Some(Erased::from(out[..n].to_vec()))
}

/// One block, with lines of 64 characters
pub fn encode(label: &str, data: &[u8]) -> Erased {
    let mut text = Erased::from(vec![0; Base64::encoded_len(data)]);
    // The buffer has the size that it says it takes.
    let n = Base64::encode(data, &mut text).map_or(0, str::len);
    let mut out = Vec::with_capacity(n + n / 64 + 2 * label.len() + 40);
    out.extend_from_slice(format!("-----BEGIN {label}-----\n").as_bytes());
    for line in text[..n].chunks(64) {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out.extend_from_slice(format!("-----END {label}-----\n").as_bytes());
    Erased::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_can_be_read() {
        for size in [0, 1, 47, 48, 49, 1000] {
            let data: Vec<u8> = (0..size).map(|i| i as u8).collect();
            let pem = encode("SOME DATA", &data);
            assert!(pem.split(|b| *b == b'\n').all(|l| l.len() <= 64));
            let read: Vec<_> = blocks(&pem).collect();
            assert_eq!(read.len(), 1);
            assert_eq!((read[0].label, read[0].headers), ("SOME DATA", false));
            assert_eq!(read[0].data.as_deref(), Some(&data[..]));
        }
    }

    #[test]
    fn lenient_but_not_too_much() {
        let pem =
            b"text before\r\n-----BEGIN A-----\r\nQUJD\r\n  RA==  \r\n-----END A-----\r\nbetween\n\
            -----BEGIN B-----\nQUJD\n-----END A-----\n\
            -----BEGIN C-----\nQU!D\n-----END C-----\n\
            -----BEGIN D-----\nProc-Type: 4,ENCRYPTED\n\nQUJD\n-----END D-----\n\
            -----BEGIN E-----\nQUJD\n";
        let read: Vec<_> = blocks(pem).collect();
        let labels: Vec<_> = read.iter().map(|b| (b.label, b.headers)).collect();
        assert_eq!(labels, [("A", false), ("C", false), ("D", true)]);
        assert_eq!(read[0].data.as_deref(), Some(&b"ABCD"[..]));
        assert_eq!(read[1].data, None);
    }
}
