//! `src/login/sysfs-show.c`: the devices of a seat as a tree.

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::path_util::path_startswith;
use sd_basic::string_util::ellipsize;
use sd_basic::{Errno, Result};
use sd_device::{Device, DeviceEnumerator};
use sd_shared::output_mode::OutputFlags;

/// `device_get_seat()`
fn seat_of(d: &Device) -> Result<String> {
    match d.property_value("ID_SEAT") {
        Ok(seat) if !seat.is_empty() => Ok(seat),
        Ok(_) | Err(Errno::ENOENT) => Ok("seat0".into()),
        Err(e) => Err(e),
    }
}

/// The devices from `*i` on that are below `sub`, which are those that follow it.
fn show_sysfs_one(
    seat: &str,
    devices: &[Device],
    i: &mut usize,
    sub: &str,
    prefix: &str,
    n_columns: usize,
    flags: OutputFlags,
) -> Result {
    let max_width = if flags.contains(OutputFlags::FULL_WIDTH) {
        usize::MAX
    } else {
        n_columns.max(10)
    };

    while let Some(d) = devices.get(*i) {
        let sysfs = d.syspath();
        if path_startswith(&sysfs, sub).is_none() {
            return Ok(());
        }
        let sn = seat_of(d)?;
        let (Ok(subsystem), Ok(sysname)) = (d.subsystem(), d.sysname()) else {
            *i += 1;
            continue;
        };
        if sn != seat || !d.has_current_tag("seat") {
            *i += 1;
            continue;
        }

        let name = d
            .sysattr_safe_string("name")
            .or_else(|_| d.sysattr_safe_string("id"))
            .ok();

        // Whether another branch comes after this one.
        let mut more = false;
        for ahead in &devices[*i + 1..] {
            let path = ahead.syspath();
            if path_startswith(&path, sub).is_some()
                && path_startswith(&path, &sysfs).is_none()
                && seat_of(ahead)? == seat
                && ahead.has_current_tag("seat")
            {
                more = true;
                break;
            }
        }

        let k = ellipsize(&sysfs, max_width, 20).ok_or(Errno::ENOMEM)?;
        println!(
            "{prefix}{}{k}",
            glyph(if more {
                Glyph::TreeBranch
            } else {
                Glyph::TreeRight
            })
        );

        let master = if d.has_current_tag("master-of-seat") {
            "[MASTER] "
        } else {
            ""
        };
        let name = name.map(|n| format!(" \"{n}\"")).unwrap_or_default();
        let k = ellipsize(
            &format!("{master}{subsystem}:{sysname}{name}"),
            max_width,
            70,
        )
        .ok_or(Errno::ENOMEM)?;
        let vertical = if more {
            glyph(Glyph::TreeVertical)
        } else {
            "  "
        };
        println!("{prefix}{vertical}{k}");

        *i += 1;
        if *i < devices.len() {
            let n = if n_columns < 2 {
                n_columns
            } else {
                n_columns - 2
            };
            show_sysfs_one(
                seat,
                devices,
                i,
                &sysfs,
                &format!("{prefix}{vertical}"),
                n,
                flags,
            )?;
        }
    }
    Ok(())
}

pub fn show_sysfs(seat: &str, prefix: &str, n_columns: usize, flags: OutputFlags) -> Result {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_tag(if seat == "seat0" { "seat" } else { seat });
    e.scan_devices()?;

    let devices = e.devices();
    if devices.is_empty() {
        println!("{prefix}{}(none)", glyph(Glyph::TreeRight));
        return Ok(());
    }
    show_sysfs_one(seat, &devices, &mut 0, "/", prefix, n_columns, flags)
}
