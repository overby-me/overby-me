//! `src/shared/id128-print.c`.

use std::io::Write;

use crate::ansi_color::{ansi_highlight, ansi_normal};
use crate::errno::Result;
use crate::id128::{Id128, sd_id128_randomize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Id128PrettyPrintMode {
    #[default]
    Id128,
    Uuid,
    Pretty,
}

/// Makes a link of a URL and a text, i.e. `terminal_urlify()`.
pub type Urlify<'a> = &'a dyn Fn(&str, &str) -> String;

fn print(text: &str) {
    let _ = crate::stdio::stdout().write_all(text.as_bytes());
}

fn sample(name: &str, id: Id128, urlify: Urlify<'_>) -> String {
    let (on, off) = (ansi_highlight(), ansi_normal());
    let man_link = urlify("man:systemd-id128(1)", "systemd-id128(1)");
    let mod_link = urlify("https://docs.python.org/3/library/uuid.html", "uuid");
    let bytes: Vec<_> = id.bytes.iter().map(|b| format!("{b:02x}")).collect();
    let uuid = id.to_uuid_string();
    format!(
        "As string:\n{on}{id}{off}\n\n\
         As UUID:\n{on}{uuid}{off}\n\n\
         As {man_link} macro:\n{on}#define {name} SD_ID128_MAKE({}){off}\n\n\
         As Python constant:\n>>> import {mod_link}\n>>> {on}{name} = uuid.UUID('{id}'){off}\n",
        bytes.join(",")
    )
}

/// All the ways to write down the ID.
pub fn id128_pretty_print_sample(name: &str, id: Id128, urlify: Urlify<'_>) {
    print(&sample(name, id, urlify));
}

pub fn id128_pretty_print(id: Id128, mode: Id128PrettyPrintMode, urlify: Urlify<'_>) {
    match mode {
        Id128PrettyPrintMode::Id128 => print(&format!("{id}\n")),
        Id128PrettyPrintMode::Uuid => print(&format!("{}\n", id.to_uuid_string())),
        Id128PrettyPrintMode::Pretty => id128_pretty_print_sample("XYZ", id, urlify),
    }
}

/// Prints a new random ID.
pub fn id128_print_new(mode: Id128PrettyPrintMode, urlify: Urlify<'_>) -> Result {
    id128_pretty_print(sd_id128_randomize(), mode, urlify);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // As printed by `systemd-id128 show --pretty`.
    #[test]
    fn test_sample() {
        let id = Id128::make("4f68bce3e8cd4db196e7fbcaf984b709");
        let (on, off) = (ansi_highlight(), ansi_normal());
        assert_eq!(
            sample("ROOT_X86_64", id, &|_, text| text.into()),
            format!(
                "As string:\n{on}4f68bce3e8cd4db196e7fbcaf984b709{off}\n\n\
                 As UUID:\n{on}4f68bce3-e8cd-4db1-96e7-fbcaf984b709{off}\n\n\
                 As systemd-id128(1) macro:\n{on}#define ROOT_X86_64 SD_ID128_MAKE(\
                 4f,68,bc,e3,e8,cd,4d,b1,96,e7,fb,ca,f9,84,b7,09){off}\n\n\
                 As Python constant:\n>>> import uuid\n\
                 >>> {on}ROOT_X86_64 = uuid.UUID('4f68bce3e8cd4db196e7fbcaf984b709'){off}\n"
            )
        );
    }
}
