//! Records from a file, a pipe or standard input, each read when it is asked for.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read};

use crate::text::decode;

pub struct Records {
    source: Box<dyn BufRead>,
    /// Split already, for separators that can only be found in the whole text.
    ready: VecDeque<(String, String)>,
}

impl Records {
    pub fn new(source: impl Read + 'static) -> Self {
        Self {
            source: Box::new(BufReader::new(source)),
            ready: VecDeque::new(),
        }
    }

    pub fn of_stdin() -> Self {
        Self {
            source: Box::new(io::stdin().lock()),
            ready: VecDeque::new(),
        }
    }

    /// The next record and what separated it from the one after it. `RS` can be another one each time.
    pub fn next(
        &mut self,
        separator: &str,
        split: impl Fn(&str, &str) -> (Vec<String>, Vec<String>),
    ) -> io::Result<Option<(String, String)>> {
        if let Some(record) = self.ready.pop_front() {
            return Ok(Some(record));
        }
        let mut text = Vec::new();
        if let &[separator] = separator.as_bytes() {
            self.source.read_until(separator, &mut text)?;
            if text.is_empty() {
                return Ok(None);
            }
            let end = text.pop_if(|last| *last == separator);
            let end = end.map_or(String::new(), |byte| char::from(byte).to_string());
            return Ok(Some((decode(&text), end)));
        }
        self.source.read_to_end(&mut text)?;
        if text.is_empty() {
            return Ok(None);
        }
        let (records, ends) = split(&decode(&text), separator);
        self.ready = records.into_iter().zip(ends).collect();
        Ok(self.ready.pop_front())
    }
}
