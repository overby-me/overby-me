//! `fscanf(f, "%i %lu %lu %ms")`, which is how systemd-fsck reads the progress that fsck reports on a pipe.

use std::io::{self, Read};

pub enum Error {
    Read(io::Error),
    /// There is something else than expected.
    Parse,
}

/// Pass, how far it is, how far it goes, and the device.
pub type Report = (i32, u64, u64, Vec<u8>);

/// Reads no further than it has to, since the next report may take a while.
pub struct Scanner<R> {
    input: io::BufReader<R>,
    peeked: Option<u8>,
    eof: bool,
}

impl<R: Read> Scanner<R> {
    pub fn new(input: R) -> Self {
        Self {
            input: io::BufReader::new(input),
            peeked: None,
            eof: false,
        }
    }

    fn peek(&mut self) -> Result<Option<u8>, Error> {
        if self.peeked.is_none() && !self.eof {
            let mut b = [0];
            // Not read_exact(), which hides EINTR.
            match self.input.read(&mut b).map_err(Error::Read)? {
                0 => self.eof = true,
                _ => self.peeked = Some(b[0]),
            }
        }
        Ok(self.peeked)
    }

    /// The next byte if it is one of those, else it stays.
    fn next_if(&mut self, f: impl FnOnce(u8) -> bool) -> Result<Option<u8>, Error> {
        match self.peek()? {
            Some(b) if f(b) => {
                self.peeked = None;
                Ok(Some(b))
            }
            _ => Ok(None),
        }
    }

    fn skip_whitespace(&mut self) -> Result<(), Error> {
        while self.next_if(is_space)?.is_some() {}
        Ok(())
    }

    /// The sign and the digits. For `%i` the prefix says what base it is.
    fn number(&mut self, any_base: bool) -> Result<Option<(bool, u64)>, Error> {
        self.skip_whitespace()?;
        let negative = self.next_if(|b| matches!(b, b'+' | b'-'))? == Some(b'-');
        let mut found = false;
        let mut base = 10;
        if any_base && self.next_if(|b| b == b'0')?.is_some() {
            found = true;
            base = 8;
            if self.next_if(|b| b.eq_ignore_ascii_case(&b'x'))?.is_some() {
                found = false;
                base = 16;
            }
        }
        let mut n: u64 = 0;
        while let Some(b) = self.next_if(|b| char::from(b).is_digit(base))? {
            found = true;
            let digit = char::from(b).to_digit(base).unwrap_or_default();
            n = n
                .saturating_mul(u64::from(base))
                .saturating_add(u64::from(digit));
        }
        Ok(found.then_some((negative, n)))
    }

    fn word(&mut self) -> Result<Vec<u8>, Error> {
        self.skip_whitespace()?;
        let mut word = Vec::new();
        while let Some(b) = self.next_if(|b| !is_space(b))? {
            word.push(b);
        }
        Ok(word)
    }

    fn report(&mut self) -> Result<Option<Report>, Error> {
        let Some((negative, pass)) = self.number(true)? else {
            return Ok(None);
        };
        // What does not fit into a long is the closest that does, of which the lower half is taken.
        let pass = if negative {
            0i64.saturating_sub_unsigned(pass) as i32
        } else {
            i64::try_from(pass).unwrap_or(i64::MAX) as i32
        };
        let mut unsigned = || -> Result<Option<u64>, Error> {
            Ok(self
                .number(false)?
                .map(|(negative, n)| if negative { n.wrapping_neg() } else { n }))
        };
        let Some(cur) = unsigned()? else {
            return Ok(None);
        };
        let Some(max) = unsigned()? else {
            return Ok(None);
        };
        let device = self.word()?;
        Ok((!device.is_empty()).then_some((pass, cur, max, device)))
    }

    /// None at the end, even if it comes in the middle of a report.
    pub fn next_report(&mut self) -> Result<Option<Report>, Error> {
        match self.report()? {
            Some(report) => Ok(Some(report)),
            None if self.eof => Ok(None),
            None => Err(Error::Parse),
        }
    }
}

/// isspace()
fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(s: &str) -> (Vec<Report>, &'static str) {
        let mut scanner = Scanner::new(s.as_bytes());
        let mut reports = Vec::new();
        loop {
            match scanner.next_report() {
                Ok(Some(r)) => reports.push(r),
                Ok(None) => return (reports, "end"),
                Err(Error::Read(_)) => return (reports, "read error"),
                Err(Error::Parse) => return (reports, "parse error"),
            }
        }
    }

    #[test]
    fn reports_of_e2fsck() {
        let sda = || b"/dev/sda1".to_vec();
        assert_eq!(
            scan("1 0 5 /dev/sda1\n1 5 5 /dev/sda1\n"),
            (vec![(1, 0, 5, sda()), (1, 5, 5, sda())], "end")
        );
        // The whitespace in between may be missing where it is clear what is meant.
        assert_eq!(
            scan(" 0x10\n5\t6/dev/sda1"),
            (vec![(16, 5, 6, sda())], "end")
        );
        assert_eq!(
            scan("-010 -1 +6 /dev/sda1 "),
            (vec![(-8, u64::MAX, 6, sda())], "end")
        );
    }

    #[test]
    fn what_is_no_report() {
        assert_eq!(scan(""), (vec![], "end"));
        assert_eq!(scan("1 2"), (vec![], "end"));
        assert_eq!(scan("1 2 3 "), (vec![], "end"));
        assert_eq!(scan("fsck\n"), (vec![], "parse error"));
        assert_eq!(scan("1 a 3 /dev/sda1\n"), (vec![], "parse error"));
        assert_eq!(scan("1 0x5 3 /dev/sda1\n"), (vec![], "parse error"));
    }
}
