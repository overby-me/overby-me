//! systemd-xdg-autostart-generator: `src/xdg-autostart-generator/xdg-autostart-generator.c`

sd_basic::link_shared_library!();

mod xdg_autostart_service;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::read_dir;
use std::process::ExitCode;

use sd_basic::errno::errno_of;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::path_lookup::xdg_user_config_dir;
use sd_basic::path_util::{hidden_or_backup_file, path_join};
use sd_basic::strv::strv_split;
use sd_basic::{Errno, Result, log_debug, log_full_errno, log_warning, log_warning_errno};
use sd_shared::generator::generator_setup;
use sd_shared::main_func::main_function;

use xdg_autostart_service::{
    XdgAutostartService, xdg_autostart_service_generate_unit, xdg_autostart_service_parse_desktop,
    xdg_autostart_service_translate_name,
};

/// See version 0.6 of the XDG Base Directory Specification.
fn xdg_base_config_dirs() -> Vec<String> {
    std::env::var_os("XDG_CONFIG_DIRS").map_or_else(
        || vec!["/etc/xdg".into()],
        |e| strv_split(&e.to_string_lossy(), Some(":")),
    )
}

/// The first directory with an entry decides about it, also by hiding it.
fn enumerate_xdg_autostart() -> Result<BTreeMap<String, XdgAutostartService>> {
    let mut autostart_dirs = vec![xdg_user_config_dir(Some("/autostart"))?];
    autostart_dirs.extend(
        xdg_base_config_dirs()
            .iter()
            .map(|d| format!("{d}/autostart")),
    );

    let mut all_services = BTreeMap::new();
    for path in &autostart_dirs {
        log_debug!(
            "Scanning autostart directory \"{path}\"{}",
            glyph(Glyph::Ellipsis)
        );
        let d = match read_dir(path) {
            Ok(d) => d,
            Err(e) => {
                let e = errno_of(&e);
                let level = if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_full_errno!(level, e, "Opening {path} failed, ignoring");
                continue;
            }
        };

        for de in d {
            let de = match de {
                Ok(de) => de,
                Err(e) => {
                    log_warning_errno!(e, "Failed to enumerate directory {path}, ignoring");
                    break;
                }
            };
            let file_name = de.file_name();
            let Some(file_name) = file_name.to_str() else {
                log_warning!(
                    "{path}/{}: name is not UTF-8, ignoring.",
                    file_name.display()
                );
                continue;
            };
            if hidden_or_backup_file(file_name) {
                continue;
            }

            match std::fs::metadata(de.path()) {
                Ok(st) if st.is_file() => {}
                Ok(_) => {
                    log_debug!("{path}/{file_name}: not a regular file, ignoring.");
                    continue;
                }
                Err(e) => {
                    log_warning_errno!(e, "{path}/{file_name}: stat() failed, ignoring");
                    continue;
                }
            }

            let name = xdg_autostart_service_translate_name(file_name);
            if all_services.contains_key(&name) {
                log_debug!("{path}/{file_name}: we have already seen \"{name}\", ignoring.");
                continue;
            }
            let fpath = path_join(&[path, file_name]);
            let mut service = xdg_autostart_service_parse_desktop(&fpath);
            service.name.clone_from(&name);
            all_services.insert(name, service);
        }
    }
    Ok(all_services)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    for service in enumerate_xdg_autostart()?.values() {
        let _ = xdg_autostart_service_generate_unit(service, &directories.late);
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
