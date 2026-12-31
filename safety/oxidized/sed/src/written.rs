//! What `w` and `W` write to files.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};

use crate::text::to_os;

/// For each file, whether its last line still lacks a separator. It gets one if another line follows.
#[derive(Default)]
pub struct Written {
    open: HashMap<String, File>,
    owes_separator: HashMap<String, bool>,
}

impl Written {
    /// The bytes that this line adds to the file.
    pub fn line(&mut self, name: &str, text: &[u8], terminated: bool, separator: u8) -> Vec<u8> {
        let owes = self.owes_separator.insert(name.to_string(), !terminated);
        let mut bytes = Vec::with_capacity(text.len() + 2);
        if owes == Some(true) {
            bytes.push(separator);
        }
        bytes.extend_from_slice(text);
        if terminated {
            bytes.push(separator);
        }
        bytes
    }

    pub fn write(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        match name {
            "/dev/stdout" => io::stdout().write_all(bytes),
            "/dev/stderr" => io::stderr().write_all(bytes),
            _ => {
                if !self.open.contains_key(name) {
                    let file = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(to_os(name))?;
                    self.open.insert(name.to_string(), file);
                }
                (&self.open[name]).write_all(bytes)
            }
        }
    }
}
