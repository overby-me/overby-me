//! Writing settings: to the file of a transient unit, or to drop-ins.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use sd_basic::dropin::drop_in_file;
use sd_basic::errno::errno_of;
use sd_basic::escape::{cescape, shell_escape};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::mkdir::mkdir_p_label;
use sd_basic::path_util::path_join;
use sd_basic::specifier::specifier_escape;
use sd_basic::time::now;
use sd_basic::umask_util::UmaskGuard;
use sd_basic::unit_name::unit_name_to_type;
use sd_bus::Error as BusError;
use sd_bus::names::{BUS_ERROR_UNIT_EXISTS, SD_BUS_ERROR_INVALID_ARGS};

use super::*;
use crate::load_dropin::unit_find_dropin_paths;
use crate::manager::manager_load_unit;

fn unit_drop_in_dir(m: &Manager, u: UnitIdx, flags: UnitWriteFlags) -> Option<&str> {
    if flags.is_noop() {
        None
    } else if m[u].transient {
        m.lookup_paths.transient.as_deref()
    } else if flags.contains(UnitWriteFlags::PERSISTENT) {
        m.lookup_paths.persistent_control.as_deref()
    } else {
        m.lookup_paths.runtime_control.as_deref()
    }
}

/// At most one of the last three flags can be set.
pub fn unit_escape_setting(s: &str, flags: UnitWriteFlags) -> String {
    use UnitWriteFlags as F;

    let mut s = if flags.contains(F::ESCAPE_SPECIFIERS) {
        specifier_escape(s)
    } else {
        s.to_owned()
    };
    if flags.contains(F::ESCAPE_EXEC_SYNTAX_ENV) {
        s = s.replace('$', "$$");
    }
    if flags.intersects(F::ESCAPE_EXEC_SYNTAX_ENV | F::ESCAPE_EXEC_SYNTAX) {
        shell_escape(&s, "\"")
    } else if flags.contains(F::ESCAPE_C) {
        cescape(&s)
    } else {
        s
    }
}

/// Quoted and separated by spaces, e.g. for ExecStart=.
pub fn unit_concat_strv(l: &[String], flags: UnitWriteFlags) -> String {
    l.iter()
        .map(|s| format!("\"{}\"", unit_escape_setting(s, flags)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Puts the section in front of the setting, unless the previous one written
/// to the transient file was in the same section.
fn with_section_header(m: &Manager, u: UnitIdx, private: bool, data: &str) -> Result<String> {
    let section = if private {
        unit_vtable(m, u).private_section.ok_or(Errno::EINVAL)?
    } else {
        "Unit"
    };
    let last = m[u].transient_file.as_ref().and(m[u].last_section_private);
    Ok(match last {
        Some(last) if last == private => data.to_owned(),
        Some(_) => format!("\n[{section}]\n{data}"),
        None => format!("[{section}]\n{data}"),
    })
}

/// Writes `data`, a line of a unit file. `name` is for the drop-in, and
/// replaces an earlier one of the same name.
pub fn unit_write_setting(
    m: &mut Manager,
    u: UnitIdx,
    flags: UnitWriteFlags,
    name: &str,
    data: &str,
) -> Result {
    if flags.is_noop() {
        return Ok(());
    }

    let private = flags.contains(UnitWriteFlags::PRIVATE);
    let mut data = with_section_header(m, u, private, &unit_escape_setting(data, flags))?;

    if let Some(transient) = &mut m[u].transient_file {
        if !data.ends_with('\n') {
            data.push('\n');
        }
        // Errors come up again when unit_load() flushes the file.
        let _ = transient.file.write_all(data.as_bytes());
        m[u].last_section_private = Some(private);
        return Ok(());
    }

    let dir = unit_drop_in_dir(m, u, flags).ok_or(Errno::EINVAL)?;
    let wrapped = format!(
        "# This is a drop-in unit file extension, created via \"systemctl set-property\"\n\
         # or an equivalent operation. Do not edit.\n\
         {data}\n"
    );
    let (unit_dir, path) = drop_in_file(dir, &m[u].id, Some(50), name)?;
    let _ = mkdir_p_label(&unit_dir, 0o755);

    // So that the cache does not have to be built again.
    if let Some(cache) = &mut m.unit_path_cache {
        cache.insert(unit_dir);
    }

    write_string_file(
        &path,
        &wrapped,
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC | WriteStringFileFlags::LABEL,
    )?;

    m[u].dropin_paths = unit_find_dropin_paths(m, u, true)?;
    m[u].dropin_mtime = now(libc::CLOCK_REALTIME);
    Ok(())
}

/// Starts the unit file of a transient unit. [`unit_write_setting`] appends
/// to it until `unit_load()` finishes it.
pub fn unit_make_transient(m: &mut Manager, u: UnitIdx) -> Result {
    if !unit_vtable(m, u).can_transient {
        return Err(Errno::EOPNOTSUPP);
    }

    let dir = m.lookup_paths.transient.as_deref().ok_or(Errno::EINVAL)?;
    let _ = mkdir_p_label(dir, 0o755);
    let path = path_join(&[dir, &m[u].id]);

    let file = {
        let _umask = UmaskGuard::new(0o022);
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o666)
            .open(&path)
            .map_err(|e| errno_of(&e))?
    };
    let mut file = std::io::BufWriter::new(file);
    let _ = file
        .write_all(b"# This is a transient unit file, created programmatically via the systemd API. Do not edit.\n");

    let unit = &mut m[u];
    unit.transient_file = Some(TransientFile { file });
    unit.fragment_path = Some(path);
    unit.source_path = None;
    unit.dropin_paths.clear();
    (unit.fragment_mtime, unit.source_mtime, unit.dropin_mtime) = (0, 0, 0);
    unit.load_state = UnitLoadState::Stub;
    unit.load_error = None;
    unit.transient = true;

    unit_add_to_dbus_queue(m, u);
    unit_add_to_gc_queue(m, u);
    Ok(())
}

pub fn manager_setup_transient_unit(
    m: &mut Manager,
    name: &str,
) -> std::result::Result<UnitIdx, BusError> {
    let refuse = |message| Err(BusError::new(SD_BUS_ERROR_INVALID_ARGS, message));
    let Some(t) = unit_name_to_type(name) else {
        return refuse(format!("Invalid unit name or type: {name}"));
    };
    if !unit_type_vtable(t).can_transient {
        return refuse(format!("Unit type {t} does not support transient units."));
    }

    let u = manager_load_unit(m, Some(name), None)?;
    if !unit_is_pristine(m, u) {
        return Err(BusError::new(
            BUS_ERROR_UNIT_EXISTS,
            format!("Unit {name} was already loaded or has a fragment file."),
        ));
    }
    // Nothing was found and nothing refers to it, so use that object.
    unit_make_transient(m, u)?;
    Ok(u)
}

// As upstream's test-core-unit.c.
#[cfg(test)]
mod tests {
    use super::*;

    const ENV: UnitWriteFlags = UnitWriteFlags::ESCAPE_EXEC_SYNTAX_ENV;
    const EXEC: UnitWriteFlags = UnitWriteFlags::ESCAPE_EXEC_SYNTAX;
    const C: UnitWriteFlags = UnitWriteFlags::ESCAPE_C;

    #[test]
    fn settings_are_escaped_as_asked_for() {
        for (s, expected_exec_env, expected_exec, expected_c) in [
            ("/sbin/sbash", "/sbin/sbash", "/sbin/sbash", "/sbin/sbash"),
            ("$", "$$", "$", "$"),
            ("$$", "$$$$", "$$", "$$"),
            ("'", "'", "'", "\\'"),
            ("\"", "\\\"", "\\\"", "\\\""),
            ("\t", "\\t", "\\t", "\\t"),
            (" ", " ", " ", " "),
            (
                "$;'\"\t\n",
                "$$;'\\\"\\t\\n",
                "$;'\\\"\\t\\n",
                "$;\\'\\\"\\t\\n",
            ),
        ] {
            assert_eq!(unit_escape_setting(s, UnitWriteFlags::empty()), s);
            assert_eq!(unit_escape_setting(s, ENV), expected_exec_env);
            assert_eq!(unit_escape_setting(s, EXEC), expected_exec);
            assert_eq!(unit_escape_setting(s, C), expected_c);
        }
        assert_eq!(
            unit_escape_setting("%n $a", UnitWriteFlags::ESCAPE_SPECIFIERS | ENV),
            "%%n $$a"
        );
    }

    #[test]
    fn lists_are_quoted_and_joined() {
        let concat = |l: &[&str], flags| {
            unit_concat_strv(
                &l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                flags,
            )
        };
        for flags in [UnitWriteFlags::empty(), ENV, EXEC, C] {
            assert_eq!(concat(&["a", "b", "c"], flags), "\"a\" \"b\" \"c\"");
        }

        let dollars = ["a", " ", "$", "$$", ""];
        for flags in [UnitWriteFlags::empty(), EXEC, C] {
            assert_eq!(concat(&dollars, flags), "\"a\" \" \" \"$\" \"$$\" \"\"");
        }
        assert_eq!(concat(&dollars, ENV), "\"a\" \" \" \"$$\" \"$$$$\" \"\"");

        assert_eq!(
            concat(&["\n", " ", "\t"], UnitWriteFlags::empty()),
            "\"\n\" \" \" \"\t\""
        );
        for flags in [ENV, EXEC, C] {
            assert_eq!(concat(&["\n", " ", "\t"], flags), "\"\\n\" \" \" \"\\t\"");
        }
    }
}
