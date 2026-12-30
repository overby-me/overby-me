//! What `cryptsetup luksDump` prints: `LUKS2_hdr_dump()` and the functions below it.

use std::fmt::Write;

use sd_basic::hexdecoct::unbase64mem;
use sd_luks::json::{self, Object};
use sd_luks::luks2::Luks2;
use sd_luks::luks2::metadata::Metadata;
use serde_json::Value;

/// Without quotes if it is a string
fn show(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

fn get(o: &Object, path: &str) -> String {
    let mut names = path.split('/');
    let first = names.next().and_then(|n| o.get(n));
    show(names.fold(first, |v, n| v?.get(n)))
}

fn hex(base64: &str) -> String {
    let bytes = unbase64mem(base64).unwrap_or_default();
    let lines = bytes.chunks(16).map(|line| {
        let line = line.iter().map(|b| format!("{b:02x} "));
        line.collect::<String>()
    });
    lines.collect::<Vec<_>>().join("\n\t            ")
}

fn list(v: Option<&Value>) -> Vec<String> {
    let items = v.and_then(Value::as_array).into_iter().flatten();
    items.map(|v| show(Some(v))).collect()
}

fn config(out: &mut String, m: &Metadata) {
    let config = m.section("config");
    let flags = list(config.and_then(|c| c.get("flags")));
    let requirements = config.and_then(|c| c.get("requirements")?.get("mandatory"));
    let requirements = list(requirements);
    let all = |l: &[String]| l.iter().map(|f| format!("{f} ")).collect::<String>();
    let none = if flags.is_empty() { "(no flags)" } else { "" };
    let _ = write!(out, "Flags:       \t{}{none}\n", all(&flags));
    if !requirements.is_empty() {
        let _ = write!(out, "Requirements:\t{}\n", all(&requirements));
    }
    out.push('\n');
}

fn segments(out: &mut String, m: &Metadata) {
    out.push_str("Data segments:\n");
    let mut all: Vec<_> = m.all("segments").collect();
    all.sort_by_key(|(id, _)| *id);
    for (id, s) in all {
        let _ = write!(
            out,
            "  {id}: {}\n\toffset: {} [bytes]\n",
            get(s, "type"),
            get(s, "offset")
        );
        let _ = match get(s, "size").as_str() {
            "dynamic" => writeln!(out, "\tlength: (whole device)"),
            size => writeln!(out, "\tlength: {size} [bytes]"),
        };
        let _ = match get(s, "encryption").as_str() {
            "" => writeln!(out, "\tcipher: (no SW encryption)"),
            cipher => writeln!(out, "\tcipher: {cipher}"),
        };
        if s.contains_key("sector_size") {
            let _ = writeln!(out, "\tsector: {} [bytes]", get(s, "sector_size"));
        }
        if let Some(i) = s.get("integrity") {
            let _ = writeln!(out, "\tintegrity: {}", show(i.get("type")));
            if let Some(size) = i.get("key_size").and_then(Value::as_u64) {
                let _ = writeln!(out, "\tintegrity key size: {} [bits]", size * 8);
            }
        }
        let flags = list(s.get("flags"));
        if !flags.is_empty() {
            let _ = writeln!(out, "\tflags : {}", flags.join(", "));
        }
        out.push('\n');
    }
}

fn keyslots(out: &mut String, m: &Metadata) {
    out.push_str("Keyslots:\n");
    let mut all: Vec<_> = m.all("keyslots").collect();
    all.sort_by_key(|(id, _)| *id);
    for (id, k) in all {
        let unbound = if m.slot_is_for(id, None) {
            ""
        } else {
            " (unbound)"
        };
        let bits = |path: &str| get(k, path).parse().unwrap_or(0u64) * 8;
        let _ = writeln!(out, "  {id}: {}{unbound}", get(k, "type"));
        let _ = writeln!(out, "\tKey:        {} bits", bits("key_size"));
        let priority = match m.priority(id) {
            Some(0) => "ignored",
            Some(1) => "normal",
            Some(2) => "preferred",
            _ => "invalid",
        };
        let _ = writeln!(out, "\tPriority:   {priority}");
        let mut line = |name: &str, value: String| {
            let _ = writeln!(out, "\t{name:<12}{value}");
        };
        if get(k, "type") == "luks2" {
            line("Cipher:", get(k, "area/encryption"));
            line("Cipher key:", format!("{} bits", bits("area/key_size")));
            let kdf = get(k, "kdf/type");
            line("PBKDF:", kdf.clone());
            if kdf == "pbkdf2" {
                line("Hash:", get(k, "kdf/hash"));
                line("Iterations:", get(k, "kdf/iterations"));
            } else {
                line("Time cost:", get(k, "kdf/time"));
                line("Memory:", get(k, "kdf/memory"));
                line("Threads:", get(k, "kdf/cpus"));
            }
            line("Salt:", hex(&get(k, "kdf/salt")));
            line("AF stripes:", get(k, "af/stripes"));
            line("AF hash:", get(k, "af/hash"));
        } else {
            line("Mode:", get(k, "mode"));
            line("Direction:", get(k, "direction"));
            line("Resilience:", get(k, "area/type"));
            match get(k, "area/type").as_str() {
                "checksum" => {
                    line("Hash:", get(k, "area/hash"));
                    line(
                        "Hash data:",
                        format!("{} [bytes]", get(k, "area/sector_size")),
                    );
                }
                "datashift" => line(
                    "Shift size:",
                    format!("{}[bytes]", get(k, "area/shift_size")),
                ),
                _ => {}
            }
        }
        line("Area offset:", format!("{} [bytes]", get(k, "area/offset")));
        line("Area length:", format!("{} [bytes]", get(k, "area/size")));
        for (digest, d) in m.all("digests") {
            if json::has(d.get("keyslots"), id) {
                line("Digest ID:", digest.to_string());
            }
        }
    }
}

pub fn header(l: &Luks2) -> String {
    let m = l.metadata();
    let mut out = String::new();
    let or = |s: String, none: &str| {
        if s.is_empty() {
            format!("(no {none})")
        } else {
            s
        }
    };
    let _ = write!(
        out,
        "LUKS header information\nVersion:       \t2\nEpoch:         \t{}\nMetadata area: \t{} [bytes]\n\
         Keyslots area: \t{} [bytes]\nUUID:          \t{}\nLabel:         \t{}\nSubsystem:     \t{}\n",
        l.header.sequence,
        m.metadata_size(),
        m.keyslots_size(),
        or(l.header.uuid(), "UUID"),
        or(l.header.label(), "label"),
        or(l.header.subsystem(), "subsystem"),
    );
    config(&mut out, m);
    segments(&mut out, m);
    keyslots(&mut out, m);
    out.push_str("Tokens:\n");
    let mut all: Vec<_> = m.all("tokens").collect();
    all.sort_by_key(|(id, _)| *id);
    for (id, t) in all {
        let _ = writeln!(out, "  {id}: {}", get(t, "type"));
        if get(t, "type") == "luks2-keyring" {
            let _ = writeln!(out, "\tKey description: {}", get(t, "key_description"));
        }
        for slot in list(t.get("keyslots")) {
            let _ = writeln!(out, "\tKeyslot:    {slot}");
        }
    }
    out.push_str("Digests:\n");
    for (id, d) in m.all("digests") {
        let _ = writeln!(out, "  {id}: {}", get(d, "type"));
        let _ = writeln!(
            out,
            "\tHash:       {}\n\tIterations: {}",
            get(d, "hash"),
            get(d, "iterations")
        );
        let _ = writeln!(
            out,
            "\tSalt:       {}\n\tDigest:     {}",
            hex(&get(d, "salt")),
            hex(&get(d, "digest"))
        );
    }
    out
}
