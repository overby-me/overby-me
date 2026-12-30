//! Whether there is a keyboard layout: the part of libxkbcommon 1.13.2 that compiles a keymap from the names of rules,
//! model, layout, variant and options, with the files of xkeyboard-config.
//!
//! Only the verdict comes out of it, which is all that systemd-localed asks for. So everything that can make a keymap
//! fail is there, and what C only warns of, or what only matters for typing with the keymap, is not. Files are looked
//! for in the same places, and errors have the messages of the library, but not in every detail: what is wrong with
//! the syntax of a file does not say what would have been right.

mod action;
mod ast;
mod compile;
mod context;
mod expr;
mod lexer;
mod modifiers;
mod parser;
mod rules;
mod scanner;

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use sd_basic::Errno;
use sd_basic::errno::errno_of;

pub use context::Paths;
use context::{Context, id};

/// `struct xkb_rule_names`. What is empty has a default, but the options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Names<'a> {
    pub rules: &'a str,
    pub model: &'a str,
    pub layout: &'a str,
    pub variant: &'a str,
    pub options: &'a str,
}

/// More than a hundred times the largest file there is.
const FILE_SIZE_MAX: u64 = 32 * 1024 * 1024;

/// A name may lead to a device or a pipe, which nobody should wait for.
fn open_file(path: impl AsRef<Path>) -> std::io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

/// `map_file()` with the errors of its mmap(): an empty file is one as well.
fn read_file(path: &OsStr) -> Result<Vec<u8>, Errno> {
    let file = open_file(path).map_err(|e| errno_of(&e))?;
    let metadata = file.metadata().map_err(|e| errno_of(&e))?;
    match metadata.len() {
        0 => Err(Errno::EINVAL),
        _ if !metadata.is_file() => Err(Errno::ENODEV),
        FILE_SIZE_MAX.. => Err(Errno::EFBIG),
        size => {
            let mut text = Vec::new();
            file.take(size)
                .read_to_end(&mut text)
                .map_err(|e| errno_of(&e))?;
            Ok(text)
        }
    }
}

/// `xkb_keymap_new_from_names()`: whether a keymap comes out of it. `EINVAL` if there is none with these names, after
/// messages for `log`, and `EOPNOTSUPP` if there are no files to make one from.
pub fn check_names<'a>(names: &Names<'a>, paths: Paths, log: &dyn Fn(String)) -> Result<(), Errno> {
    let or = |name: &'a str, default: &'a str| if name.is_empty() { default } else { name };
    let names = Names {
        rules: or(names.rules, "evdev"),
        model: or(names.model, "pc105"),
        layout: or(names.layout, "us"),
        // Without a layout, that of the default one is meant.
        variant: if names.layout.is_empty() {
            ""
        } else {
            names.variant
        },
        options: names.options,
    };
    let ctx = Context::new(paths, log);
    if !ctx.has_includes() {
        return Err(Errno::EOPNOTSUPP);
    }
    let Some(components) = rules::components(&ctx, &names) else {
        ctx.error(
            id::KEYMAP_COMPILATION_FAILED,
            format_args!(
                "Couldn't look up rules '{}', model '{}', layout '{}', variant '{}', options '{}'",
                names.rules, names.model, names.layout, names.variant, names.options
            ),
        );
        return Err(Errno::EINVAL);
    };
    if compile::compile(&ctx, &components) {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

#[cfg(test)]
#[path = "tests/library.rs"]
mod library_tests;

#[cfg(test)]
#[path = "tests/cases.rs"]
mod cases;

#[cfg(test)]
#[path = "tests/keymaps.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
