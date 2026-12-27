//! A tokenizer for a subset of XML (src/shared/xml.c): no entities and no namespaces, but some of the
//! simplifications of HTML5.

use sd_basic::{Errno, Result};

const WHITESPACE: &[char] = &[' ', '\t', '\n', '\r'];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token<'a> {
    End,
    Text(&'a str),
    TagOpen(&'a str),
    TagClose(&'a str),
    /// The end of a tag that has no closing tag.
    TagCloseEmpty,
    AttributeName(&'a str),
    AttributeValue(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    Tag,
    Attribute,
}

pub struct Tokenizer<'a> {
    rest: &'a str,
    state: State,
}

impl<'a> Tokenizer<'a> {
    pub fn new(xml: &'a str) -> Self {
        Self {
            rest: xml,
            state: State::Text,
        }
    }

    /// Everything after `end` in what comes after the next `n` bytes.
    fn skip(&mut self, n: usize, end: &str) -> Result {
        let (_, rest) = self.rest[n..].split_once(end).ok_or(Errno::EINVAL)?;
        self.rest = rest;
        Ok(())
    }

    pub fn next(&mut self) -> Result<Token<'a>> {
        loop {
            if self.rest.is_empty() {
                return Ok(Token::End);
            }

            match self.state {
                State::Text => {
                    let l = self.rest.find('<').unwrap_or(self.rest.len());
                    if l > 0 {
                        let (text, rest) = self.rest.split_at(l);
                        self.rest = rest;
                        return Ok(Token::Text(text));
                    }

                    let b = &self.rest[1..];
                    if b.starts_with("!--") {
                        self.skip(4, "-->")?;
                    } else if b.starts_with('?') {
                        self.skip(2, "?>")?;
                    } else if b.starts_with('!') {
                        self.skip(2, ">")?;
                    } else {
                        let (b, close) = match b.strip_prefix('/') {
                            Some(b) => (b, true),
                            None => (b, false),
                        };
                        let l = b
                            .find(|c| WHITESPACE.contains(&c) || c == '/' || c == '>')
                            .ok_or(Errno::EINVAL)?;
                        let (name, rest) = b.split_at(l);
                        self.rest = rest;
                        self.state = State::Tag;
                        return Ok(if close {
                            Token::TagClose(name)
                        } else {
                            Token::TagOpen(name)
                        });
                    }
                }

                State::Tag => {
                    let b = self.rest.trim_start_matches(WHITESPACE);
                    if b.is_empty() {
                        return Err(Errno::EINVAL);
                    }
                    let l = b
                        .find(|c| WHITESPACE.contains(&c) || matches!(c, '=' | '/' | '>'))
                        .unwrap_or(b.len());
                    if l > 0 {
                        let (name, rest) = b.split_at(l);
                        self.rest = rest;
                        self.state = State::Attribute;
                        return Ok(Token::AttributeName(name));
                    }
                    if let Some(rest) = b.strip_prefix("/>") {
                        self.rest = rest;
                        self.state = State::Text;
                        return Ok(Token::TagCloseEmpty);
                    }
                    self.rest = b.strip_prefix('>').ok_or(Errno::EINVAL)?;
                    self.state = State::Text;
                }

                State::Attribute => {
                    self.state = State::Tag;
                    let Some(c) = self.rest.strip_prefix('=') else {
                        continue;
                    };
                    if let Some(quote) = c.chars().next().filter(|q| matches!(q, '\'' | '"')) {
                        let (value, rest) = c[1..].split_once(quote).ok_or(Errno::EINVAL)?;
                        self.rest = rest;
                        return Ok(Token::AttributeValue(value));
                    }
                    let l = c.find(|c| WHITESPACE.contains(&c) || c == '>').unwrap_or(0);
                    let (value, rest) = c.split_at(l);
                    self.rest = rest;
                    return Ok(Token::AttributeValue(value));
                }
            }
        }
    }
}

/// Whether the token is text that only is there for the looks.
pub fn is_whitespace(t: Token<'_>) -> bool {
    matches!(t, Token::Text(s) if s.chars().all(|c| WHITESPACE.contains(&c)))
}

#[cfg(test)]
mod tests {
    use super::Token::*;
    use super::*;

    // test-xml.c
    #[test]
    fn tokens() {
        let test_one = |xml: &str, expected: &[Token<'_>]| {
            let mut t = Tokenizer::new(xml);
            for e in expected {
                assert_eq!(t.next(), Ok(*e), "{xml}");
            }
            assert_eq!(t.next(), Ok(End), "{xml}");
        };
        test_one("", &[]);
        test_one("<foo></foo>", &[TagOpen("foo"), TagClose("foo")]);
        test_one(
            "<foo waldo=piep meh=\"huhu\"/>",
            &[
                TagOpen("foo"),
                AttributeName("waldo"),
                AttributeValue("piep"),
                AttributeName("meh"),
                AttributeValue("huhu"),
                TagCloseEmpty,
            ],
        );
        test_one(
            "xxxx\n<foo><?xml foo?>     <!-- zzzz -->  </foo>",
            &[
                Text("xxxx\n"),
                TagOpen("foo"),
                Text("     "),
                Text("  "),
                TagClose("foo"),
            ],
        );
    }

    #[test]
    fn errors() {
        for xml in [
            "<",
            "<foo",
            "<!-- x",
            "<?x",
            "<foo ",
            "<foo a='b",
            "<foo / >",
        ] {
            let mut t = Tokenizer::new(xml);
            let r = loop {
                match t.next() {
                    Ok(End) => break Ok(()),
                    Ok(_) => (),
                    Err(e) => break Err(e),
                }
            };
            assert_eq!(r, Err(Errno::EINVAL), "{xml}");
        }
    }
}
