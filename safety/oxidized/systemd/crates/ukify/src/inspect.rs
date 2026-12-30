//! What is in an image.

use std::fs;

use sd_basic::json::{Map, Value};
use sd_basic::sha256::sha256_direct_hex;

use crate::error::{Error, Result};
use crate::json::dumps;
use crate::options::Namespace;
use crate::pe::{Pe, Section, strip_zeros};
use crate::python::{self, is_space, repr, rstrip, splitlines};
use crate::section::MULTI_INSTANCE_SECTIONS;

/// What is shown if nobody asks for something else, and whether it is text
const DEFAULT_SECTIONS: [(&str, bool); 16] = [
    (".linux", false),
    (".initrd", false),
    (".ucode", false),
    (".splash", false),
    (".dtb", false),
    (".dtbauto", false),
    (".hwids", false),
    (".efifw", false),
    (".cmdline", true),
    (".osrel", true),
    (".uname", true),
    (".pcrpkey", true),
    (".pcrsig", true),
    (".sbat", true),
    (".sbom", false),
    (".profile", true),
];

/// A NUL in the middle is shown as `\0`.
fn to_text(data: &[u8], name: &str) -> String {
    let shown = strip_zeros(data)
        .split(|b| *b == 0)
        .collect::<Vec<_>>()
        .join(&b"\\0"[..]);
    python::decode(&shown).map_or_else(
        |e| {
            eprintln!("Section {} is not valid text: {}", repr(name), e.message);
            "(not valid UTF-8)".into()
        },
        ToOwned::to_owned,
    )
}

/// None if nobody wants to see it. `force` is for the sections that begin a profile, without which the JSON makes no sense.
fn inspect_section(
    ns: &Namespace,
    pe: &Pe,
    section: &Section,
    name: &str,
    force: bool,
) -> Result<Option<Value>> {
    let config = ns.sections.iter().rfind(|s| s.name == name);
    let default = DEFAULT_SECTIONS.iter().find(|(n, _)| *n == name);
    let show = force || config.is_some() || ns.all || (default.is_some() && ns.sections.is_empty());
    if !show {
        return Ok(None);
    }
    let is_text = match config {
        Some(config) => config.output_mode.as_deref() == Some("text"),
        None => default.is_some_and(|(_, text)| *text),
    };

    let size = section.size();
    let data = pe.section_data(section, Some(size));
    let digest = sha256_direct_hex(data);
    let mut description = Map::new();
    description.insert("size".into(), Value::from(size));
    description.insert("sha256".into(), Value::from(digest.as_str()));
    let text = is_text.then(|| to_text(data, name));
    if let Some(text) = &text {
        description.insert("text".into(), Value::from(text));
    }

    if let Some(path) = config.and_then(|c| c.content.as_deref()) {
        fs::write(path, data).map_err(|e| Error::io(&e, path))?;
    }

    if ns.json == "off" {
        println!("{name}:\n  size: {size} bytes\n  sha256: {digest}");
        if let Some(text) = &text {
            // Only lines with something in them are indented.
            let indented: String = splitlines(rstrip(text), true)
                .into_iter()
                .map(|l| {
                    let indent = if l.chars().all(is_space) { "" } else { "    " };
                    format!("{indent}{l}")
                })
                .collect();
            println!("  text:\n{indented}");
        }
    }
    Ok(Some(Value::from(description)))
}

/// Those that may be there more than once always become a list. For any other this is a mistake, but nothing is left out.
fn add_section(profile: &mut Map, name: &str, description: Value) {
    if MULTI_INSTANCE_SECTIONS.contains(&name) {
        let list = profile
            .entry(name.into())
            .or_insert_with(|| Value::from(Vec::<Value>::new()));
        list.as_array_mut()
            .into_iter()
            .for_each(|l| l.push(description.clone()));
        return;
    }
    let Some(there) = profile.get_mut(name) else {
        profile.insert(name.into(), description);
        return;
    };
    eprintln!(
        "Unexpected duplicate {} section, reporting all instances as a list",
        repr(name)
    );
    if let Some(list) = there.as_array_mut() {
        list.push(description);
    } else {
        let first = std::mem::take(there);
        *there = Value::from(vec![first, description]);
    }
}

/// The sections before the first `.profile` belong to all profiles, and those behind one only to that. So in JSON they are in objects of their
/// own in the list `_profiles`, a name that is too long for a section.
pub fn inspect_sections(ns: &Namespace) -> Result {
    let is_json = ns.json != "off";
    for file in &ns.files {
        let pe = Pe::open(file)?;
        let mut base = Map::new();
        let mut profiles: Vec<Map> = Vec::new();
        for section in pe.sections() {
            let name = section.name()?;
            let is_start = is_json && name == ".profile";
            if is_start {
                profiles.push(Map::new());
            }
            let description = inspect_section(ns, &pe, section, name, is_start)?;
            if let Some(description) = description.filter(|_| is_json) {
                let profile = profiles.last_mut().unwrap_or(&mut base);
                add_section(profile, name, description);
            }
        }
        if is_json {
            if !profiles.is_empty() {
                let profiles: Vec<Value> = profiles.into_iter().map(Value::from).collect();
                base.insert("_profiles".into(), Value::from(profiles));
            }
            let indent = (ns.json == "pretty").then_some(4);
            print!("{}", dumps(&Value::from(base), indent));
        }
    }
    Ok(())
}
