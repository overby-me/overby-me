//! Upstream's `fuzz-bootspec.c` and `fuzz-pe-binary.c`, see `fuzz-harness`.

use crate::bootspec::*;
use crate::pe_binary::*;
use crate::uki::UNIFIED_SECTIONS;
use fuzz_harness::{MemFile, Target};
use sd_basic::escape::{UnescapeFlags, cunescape_bytes};
use sd_basic::log::fuzz_setup_logging;
use sd_basic::stdio::stdout;
use sd_varlink::json::{self, FormatFlags, ParseFlags, Value};
use std::io::Write;
use std::os::fd::AsFd;

/// `config` is loader.conf, `entries` has pairs of a file name and what is in it, `loader` what the boot loader found.
fn load(v: &Value) -> Option<BootConfig> {
    let mut config = BootConfig::default();
    for (key, value) in v.as_object()? {
        match key.as_str() {
            "config" => {
                let _ = boot_loader_read_conf(
                    &mut config,
                    &mut value.as_str()?.as_bytes(),
                    "memstream",
                );
            }
            "entries" => {
                for entry in value.as_array()? {
                    let entry = entry.as_array().filter(|e| !e.is_empty())?;
                    let text = entry.get(1).and_then(Value::as_str);
                    let (Some(id), Some(text)) = (entry[0].as_str(), text) else {
                        continue;
                    };
                    let flags = UnescapeFlags::RELAX | UnescapeFlags::ACCEPT_NUL;
                    if let Ok(text) = cunescape_bytes(text, flags) {
                        let source = BootEntrySource::Esp;
                        let _ = boot_config_load_type1(
                            &mut config,
                            &mut &text[..],
                            "/",
                            source,
                            "/entries",
                            id,
                        );
                    }
                }
            }
            "loader" => {
                let found = json::variant_strv(value).ok()?;
                boot_config_augment_from_loader(&mut config, &found, false);
            }
            _ => return None,
        }
    }
    Some(config)
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_bootspec() {
    fuzz_setup_logging();
    Target::new("fuzz-bootspec").quiet().run(|data| {
        let Some(mut config) = json::parse(data, ParseFlags::empty())
            .ok()
            .and_then(|v| load(&v))
        else {
            return;
        };
        boot_config_finalize(&mut config);
        boot_config_select_special_entries(&mut config, true);
        let _ = show_boot_entries(&config, FormatFlags::OFF);
        let _ = show_boot_entries(&config, FormatFlags::PRETTY);
        let _ = stdout().flush();
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_pe_binary() {
    fuzz_setup_logging();
    Target::new("fuzz-pe-binary").max_len(16 << 20).run(|data| {
        let file = MemFile::new(data);
        let fd = file.as_fd();
        let Ok((pe_header, sections)) = pe_load_headers_and_sections(fd) else {
            return;
        };
        for name in UNIFIED_SECTIONS.iter().chain(&[".sdmagic"]) {
            if let Some(section) = pe_section_table_find(&sections, name) {
                let _ = pe_read_section_data(fd, section, 1 << 20);
                let _ = pe_read_section_text(fd, section, 1 << 20);
            }
        }
        let _ = pe_is_uki(&pe_header, &sections);
        let _ = pe_is_addon(&pe_header, &sections);
        let _ = pe_is_native(&pe_header);
        let _ = pe_header.certificate_table();
        let _ = pe_checksum(fd);
        let _ = pe_hash(fd, "sha256");
        let _ = uki_hash(fd, "sha256");
    });
}
