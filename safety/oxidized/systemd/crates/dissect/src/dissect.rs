//! The part of `src/dissect/dissect.c` that shows what is in an image.

use std::io::Write;
use std::os::fd::AsFd;

use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_basic::format_util::format_bytes;
use sd_basic::glyph_util::glyph_check_mark;
use sd_basic::gpt::PartitionDesignator;
use sd_basic::os_util::ImageClass;
use sd_basic::path_util::path_extract_filename;
use sd_basic::string_util::yes_no;
use sd_basic::strv::{strv_env_pairs_get, strv_split};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_warning_errno_field};
use sd_dissect::dissect_image::{
    DissectImageFlags, DissectedImage, dissected_image_acquire_metadata,
    dissected_image_architecture, dissected_image_is_bootable_os, dissected_image_is_bootable_uefi,
    dissected_image_is_initrd, dissected_image_is_portable, dissected_image_verity_candidate,
    dissected_image_verity_ready, dissected_image_verity_sig_ready,
};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::pager::pager_open;
use sd_varlink::json::{self, Builder, FormatFlags, Value};

use crate::{Args, Opened};

fn strv_pair_print(l: &[String], prefix: &str) {
    let width = prefix.len();
    for (i, pair) in l.as_chunks::<2>().0.iter().enumerate() {
        let shown = if i == 0 { prefix } else { "" };
        println!("{shown:width$} {}={}", pair[0], pair[1]);
    }
}

/// What an extension is for, by default the system and portable services. Empty if it is none.
fn get_extension_scopes(m: &DissectedImage, class: ImageClass) -> Vec<String> {
    let (release_data, field_name) = if class == ImageClass::Confext {
        (&m.confext_release, "CONFEXT_SCOPE")
    } else {
        (&m.sysext_release, "SYSEXT_SCOPE")
    };
    if release_data.is_empty() {
        return Vec::new();
    }
    match strv_env_pairs_get(release_data, field_name) {
        Some(e) => strv_split(e, None),
        None => vec!["system".into(), "portable".into()],
    }
}

fn color_mark_bool(b: bool) -> String {
    let color = if b {
        ansi_highlight_green()
    } else {
        ansi_highlight_red()
    };
    format!("{color}{}{}", glyph_check_mark(b), ansi_normal())
}

fn show_metadata(m: &DissectedImage) {
    if let Some(hostname) = &m.hostname {
        println!("  Hostname: {hostname}");
    }
    if !m.machine_id.is_null() {
        println!("Machine ID: {}", m.machine_id);
    }
    let lists = [
        ("Mach. Info:", &m.machine_info),
        ("OS Release:", &m.os_release),
        ("initrd R.:", &m.initrd_release),
        (" sysext R.:", &m.sysext_release),
        ("confext R.:", &m.confext_release),
    ];
    for (prefix, l) in lists {
        strv_pair_print(l, prefix);
    }
    if m.hostname.is_some() || !m.machine_id.is_null() || lists.iter().any(|(_, l)| !l.is_empty()) {
        println!();
    }

    let mark = |b| color_mark_bool(b);
    println!(
        "    Use As: {} bootable system for UEFI",
        mark(dissected_image_is_bootable_uefi(Some(m)))
    );
    println!(
        "            {} bootable system for container",
        mark(dissected_image_is_bootable_os(Some(m)))
    );
    println!(
        "            {} portable service",
        mark(dissected_image_is_portable(m))
    );
    println!("            {} initrd", mark(dissected_image_is_initrd(m)));
    for class in ImageClass::EXTENSIONS {
        let scopes = get_extension_scopes(m, class);
        for (scope, what) in [
            ("system", "system"),
            ("portable", "portable service"),
            ("initrd", "initrd"),
        ] {
            println!(
                "            {} {class} for {what}",
                mark(scopes.iter().any(|s| s == scope))
            );
        }
    }
    println!();
}

fn build_json(m: &DissectedImage, name: &str) -> Builder {
    fn env_pairs(b: Builder, name: &str, l: &[String]) -> Builder {
        let pairs = l.as_chunks::<2>().0.iter();
        b.strv_env_pair_non_empty(name, pairs.map(|p| (p[0].as_str(), p[1].as_str())))
    }
    let a = dissected_image_architecture(m);
    let mut b = Builder::new()
        .string("name", name)
        .pair_condition(m.image_size != u64::MAX, "size", m.image_size)
        .unsigned("sectorSize", m.sector_size)
        .pair_condition(a.is_some(), "architecture", a.map(|a| a.as_str()))
        .pair_condition(
            !m.image_uuid.is_null(),
            "imageUuid",
            json::uuid(&m.image_uuid.bytes),
        )
        .pair_condition(m.hostname.is_some(), "hostname", m.hostname.as_deref())
        .id128_non_null("machineId", &m.machine_id.bytes);
    b = env_pairs(b, "machineInfo", &m.machine_info);
    b = env_pairs(b, "osRelease", &m.os_release);
    b = env_pairs(b, "initrdRelease", &m.initrd_release);
    b = env_pairs(b, "sysextRelease", &m.sysext_release);
    b = env_pairs(b, "confextRelease", &m.confext_release);

    let sysext_scopes = get_extension_scopes(m, ImageClass::Sysext);
    let confext_scopes = get_extension_scopes(m, ImageClass::Confext);
    let has = |l: &[String], scope: &str| l.iter().any(|s| s == scope);
    b.boolean("useBootableUefi", dissected_image_is_bootable_uefi(Some(m)))
        .boolean(
            "useBootableContainer",
            dissected_image_is_bootable_os(Some(m)),
        )
        .boolean("useInitrd", dissected_image_is_initrd(m))
        .boolean("usePortableService", dissected_image_is_portable(m))
        .boolean("useSystemExtension", has(&sysext_scopes, "system"))
        .boolean("useInitRDSystemExtension", has(&sysext_scopes, "initrd"))
        .boolean(
            "usePortableSystemExtension",
            has(&sysext_scopes, "portable"),
        )
        .boolean("useConfigurationExtension", has(&confext_scopes, "system"))
        .boolean(
            "useInitRDConfigurationExtension",
            has(&confext_scopes, "initrd"),
        )
        .boolean(
            "usePortableConfigurationExtension",
            has(&confext_scopes, "portable"),
        )
}

fn partition_table(args: &Args, m: &DissectedImage) -> Table {
    let mut t = Table::new(&[
        "rw",
        "designator",
        "partition uuid",
        "partition label",
        "fstype",
        "architecture",
        "verity",
        "growfs",
        "node",
        "partno",
    ]);
    t.set_ersatz_string(TableErsatz::Dash);
    t.set_align_percent(9, 100);

    for i in PartitionDesignator::ALL.iter().copied() {
        let p = m.partition(i);
        if !p.found {
            continue;
        }
        let verity = if args.verity_settings.data_path.is_some() {
            Cell::string("external")
        } else if !dissected_image_verity_candidate(m, i) {
            Cell::empty()
        } else if dissected_image_verity_sig_ready(m, i) {
            Cell::string("signed")
        } else {
            Cell::string(yes_no(dissected_image_verity_ready(m, i)))
        };
        t.add_many([
            Cell::string(if p.rw { "rw" } else { "ro" }),
            Cell::string(i.as_str()),
            if p.uuid.is_null() {
                Cell::empty()
            } else {
                Cell::new(CellData::Uuid(p.uuid))
            },
            Cell::opt_string(p.label.as_deref()),
            Cell::opt_string(p.fstype.as_deref()),
            Cell::opt_string(p.architecture.map(|a| a.as_str())),
            verity,
            Cell::boolean(p.growfs),
        ]);
        match p.partno {
            Some(partno) => t.add_many([Cell::opt_string(p.node.as_deref()), Cell::int(partno)]),
            // The file system is the image.
            None => {
                let image = args.image.clone().unwrap_or_default();
                t.add_many([Cell::new(CellData::PathBasename(image)), Cell::empty()]);
            }
        }
    }
    t
}

pub fn dissect(args: &Args, o: Opened) -> Result<i32> {
    let Opened {
        mut m,
        d,
        userns_fd,
    } = o;
    let image = args.image.as_deref().unwrap_or_default();
    let bn = path_extract_filename(image).map_err(|e| {
        log_error_errno!(e, "Failed to extract file name from image path '{image}'")
    })?;
    let as_json = args.json_format_flags.enabled();
    if args
        .json_format_flags
        .intersects(FormatFlags::OFF | FormatFlags::PRETTY | FormatFlags::PRETTY_AUTO)
    {
        pager_open(args.pager_flags);
    }

    if !as_json {
        println!(" File Name: {}{bn}{}", ansi_highlight(), ansi_normal());
        println!("      Size: {}", format_bytes(m.image_size));
        println!(" Sec. Size: {}", m.sector_size);
        println!(
            "     Arch.: {}",
            dissected_image_architecture(&m).map_or("n/a", |a| a.as_str())
        );
        if !m.image_uuid.is_null() {
            println!("Image UUID: {}", m.image_uuid.to_uuid_string());
        }
        if let Some(name) = m.image_name.as_ref().filter(|n| **n != bn) {
            println!("Image Name: {name}");
        }
        println!();
        // What follows may take a while.
        let _ = sd_basic::stdio::stdout().flush();
    }

    let userns_fd = userns_fd.as_ref().map(|fd| fd.as_fd());
    let mut b = Builder::new();
    match dissected_image_acquire_metadata(&mut m, userns_fd, DissectImageFlags::empty()) {
        Ok(()) if as_json => b = build_json(&m, &bn),
        Ok(()) => show_metadata(&m),
        Err(e) => match e {
            Errno::ENXIO => {
                log_error_errno_field!(Errno::ENXIO, "No root partition discovered.");
                return Err(e);
            }
            Errno::EUCLEAN => {
                log_error_errno_field!(Errno::EUCLEAN, "File system check of image failed.");
                return Err(e);
            }
            Errno::EMEDIUMTYPE => {
                log_warning_errno_field!(
                    Errno::EMEDIUMTYPE,
                    "Not a valid OS image, no os-release file included. Proceeding anyway."
                );
            }
            Errno::EUNATCH => {
                log_warning_errno_field!(
                    Errno::EUNATCH,
                    "OS image is encrypted, proceeding without showing OS image metadata."
                );
            }
            Errno::EBUSY => {
                log_warning_errno_field!(
                    Errno::EBUSY,
                    "OS image is currently in use, proceeding without showing OS image metadata."
                );
            }
            e => return Err(log_error_errno!(e, "Failed to acquire image metadata")),
        },
    }

    let mut t = partition_table(args, &m);
    if as_json {
        let v: Value = b.pair("mounts", t.to_json()).build();
        let _ = json::dump(
            Some(&v),
            args.json_format_flags,
            &mut sd_basic::stdio::stdout(),
        );
        return Ok(0);
    }
    // A loop device of our own is gone by the time that anybody could use it.
    if d.is_none_or(|d| d.created) {
        t.hide_column_from_display(&[8]);
    }
    t.set_header(args.legend);
    t.print_or_warn()?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_of_extensions() {
        let mut m = DissectedImage::default();
        let scopes = |m: &_| get_extension_scopes(m, ImageClass::Sysext);
        assert!(scopes(&m).is_empty());
        m.sysext_release = vec!["ID".into(), "x".into()];
        assert_eq!(scopes(&m), ["system", "portable"]);
        m.sysext_release
            .extend(["SYSEXT_SCOPE".into(), "initrd".into()]);
        assert_eq!(scopes(&m), ["initrd"]);
        assert!(get_extension_scopes(&m, ImageClass::Confext).is_empty());
    }
}
