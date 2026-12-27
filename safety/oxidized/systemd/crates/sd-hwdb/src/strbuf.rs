//! `src/basic/strbuf.c`: strings one after the other in a single buffer. A string that is there already, or is the
//! tail of one, is not stored again.

use std::ffi::CStr;

pub struct Strbuf {
    pub buf: Vec<u8>,
    /// Finds stored strings by their last characters. The first one is the root.
    nodes: Vec<Node>,
    pub in_count: usize,
    pub in_len: usize,
    pub dedup_len: usize,
    pub dedup_count: usize,
}

#[derive(Default)]
struct Node {
    value_off: usize,
    value_len: usize,
    /// Ordered by character.
    children: Vec<(u8, usize)>,
}

impl Strbuf {
    pub fn new() -> Self {
        Self {
            buf: vec![0],
            nodes: vec![Node::default()],
            in_count: 0,
            in_len: 0,
            dedup_len: 0,
            dedup_count: 0,
        }
    }

    /// Returns the offset of the string.
    pub fn add_string(&mut self, s: &[u8]) -> usize {
        self.in_count += 1;
        self.in_len += s.len();

        let mut node = 0;
        let mut depth = 0;
        loop {
            let n = &self.nodes[node];
            if n.value_len >= s.len() {
                let off = n.value_off + n.value_len - s.len();
                if depth == s.len() || self.buf[off..].starts_with(s) {
                    self.dedup_len += s.len();
                    self.dedup_count += 1;
                    return off;
                }
            }

            let c = s[s.len() - 1 - depth];
            match n.children.binary_search_by_key(&c, |i| i.0) {
                Ok(i) => node = n.children[i].1,
                Err(i) => {
                    let new = self.nodes.len();
                    self.nodes[node].children.insert(i, (c, new));
                    let value_off = self.buf.len();
                    self.buf.extend_from_slice(s);
                    self.buf.push(0);
                    self.nodes.push(Node {
                        value_off,
                        value_len: s.len(),
                        children: Vec::new(),
                    });
                    return value_off;
                }
            }
            depth += 1;
        }
    }

    /// The string, or the tail of one, at `off`.
    pub fn get(&self, off: usize) -> &[u8] {
        CStr::from_bytes_until_nul(&self.buf[off..]).map_or(&[], CStr::to_bytes)
    }
}
