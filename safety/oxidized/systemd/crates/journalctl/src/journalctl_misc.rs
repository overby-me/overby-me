//! `src/journal/journalctl-misc.c`

use std::io::Write;

use sd_basic::format_util::format_bytes;
use sd_basic::id128::{id128_get_machine, sd_id128_from_string};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, log_show_color};
use sd_basic::path_util::path_join;
use sd_basic::syslog_util::log_namespace_name_valid;
use sd_basic::time::{format_timespan, usec_sub_unsigned};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_full, log_notice, log_notice_errno_field,
    log_warning_errno,
};
use sd_journal::journal_verify::journal_file_verify;
use sd_journal::logs_show::{LogId, journal_get_boots, journal_get_log_ids};
use sd_journal::sd_journal::*;
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_full_synthetic;

use crate::journalctl::Args;
use crate::journalctl_util::{
    acquire_journal, acquire_unit, format_timestamp_maybe_utc, journal_acquire_boot,
    journal_boot_has_effect,
};

pub fn action_print_header(args: &Args) -> Result {
    let mut j = acquire_journal(args)?;
    journal_print_header(&mut j);
    Ok(())
}

/// Goes through all files, and returns the first error unless the key itself is wrong.
pub fn action_verify(args: &Args) -> Result {
    let mut j = acquire_journal(args)?;

    log_show_color(true);

    let level = if args.quiet { LOG_DEBUG } else { LOG_INFO };
    let mut ret = Ok(());
    for f in j.files.values_mut() {
        let path = f.path.clone();
        let v = match journal_file_verify(f, args.verify_key.as_deref(), !args.quiet) {
            Err(Errno::EKEYREJECTED) => return Err(Errno::EKEYREJECTED),
            Err(e) => {
                if e == Errno::ENOKEY {
                    log_notice_errno_field!(
                        Errno::ENOKEY,
                        "Journal file {path} has sealing enabled but verification key has not been passed \
                         using --verify-key=."
                    );
                }
                ret = ret.and(Err(log_warning_errno!(e, "FAIL: {path}")));
                continue;
            }
            Ok(v) => v,
        };
        log_full!(level, "PASS: {path}");

        if args.verify_key.is_none() || !f.header.sealed() {
            continue;
        }
        if v.last_validated > 0 {
            log_full!(
                level,
                "=> Validated from {} to {}, final {} entries not sealed.",
                format_timestamp_maybe_utc(args, v.first_contained),
                format_timestamp_maybe_utc(args, v.last_validated),
                format_timespan(usec_sub_unsigned(v.last_contained, v.last_validated), 0)
            );
        } else if v.last_contained > 0 {
            log_full!(
                level,
                "=> No sealing yet, {} of entries not sealed.",
                format_timespan(usec_sub_unsigned(v.last_contained, v.first_contained), 0)
            );
        } else {
            log_full!(level, "=> No sealing yet, no entries in file.");
        }
    }
    ret
}

pub fn action_disk_usage(args: &Args) -> Result {
    let mut j = acquire_journal(args)?;
    let bytes = sd_journal_get_usage(&mut j)
        .map_err(|e| log_error_errno!(e, "Failed to get disk usage"))?;
    println!(
        "Archived and active journals take up {} in the file system.",
        format_bytes(bytes)
    );
    Ok(())
}

fn show_log_ids(args: &Args, ids: &[LogId], name: &str) -> Result {
    let mut table = Table::new(&["idx", name, "first entry", "last entry"]);
    if args.full {
        table.set_width(0);
    }
    table.set_json_field_name(0, "index");
    table.set_sort(&[0]);
    table.set_reverse(0, args.reverse);

    for (i, id) in (0i64..).zip(ids) {
        let index = if args.lines_needs_seek_end() {
            // With --lines=N we only know the index from the end, and got the last one first.
            -i
        } else if args.lines >= 0 {
            // With --lines=+N we only know the index from the start.
            i + 1
        } else {
            i + 1 - ids.len() as i64
        };
        table.add_many([
            Cell::int(index).align_percent(100),
            Cell::new(CellData::Id128(id.id)),
            Cell::new(CellData::Timestamp(id.first_usec)),
            Cell::new(CellData::Timestamp(id.last_usec)),
        ]);
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, !args.quiet)
}

fn nothing_found(args: &Args, message: &str) -> Errno {
    log_full_synthetic!(
        if args.quiet { LOG_DEBUG } else { LOG_ERR },
        Errno::ENODATA,
        "{message}"
    )
}

pub fn action_list_boots(args: &Args) -> Result {
    let mut j = acquire_journal(args)?;
    let ids = journal_get_boots(&mut j, args.lines_needs_seek_end(), args.max_ids())
        .map_err(|e| log_error_errno!(e, "Failed to determine boots"))?;
    if ids.is_empty() {
        return Err(nothing_found(args, "No boot found."));
    }
    show_log_ids(args, &ids, "boot id")
}

/// The part of a string that `%.*s` prints
fn printf_str(s: &[u8]) -> &[u8] {
    s.split(|b| *b == 0).next().unwrap_or_default()
}

pub fn action_list_fields(args: &Args) -> Result {
    let mut j = acquire_journal(args)?;
    if !journal_boot_has_effect(args, &j) {
        return Ok(());
    }

    sd_journal_set_data_threshold(&mut j, 0);
    let field = args.field.as_deref().unwrap_or_default();
    sd_journal_query_unique(&mut j, field)
        .map_err(|e| log_error_errno!(e, "Failed to query unique data objects"))?;

    let mut out = std::io::BufWriter::new(sd_basic::stdio::stdout());
    let mut n_shown = 0;
    sd_journal_restart_unique(&mut j);
    while let Ok(Some(data)) = sd_journal_enumerate_available_unique(&mut j) {
        if args.lines >= 0 && n_shown >= args.lines {
            break;
        }
        let value = data
            .iter()
            .position(|b| *b == b'=')
            .map_or(&data[..], |eq| &data[eq + 1..]);
        let _ = out
            .write_all(printf_str(value))
            .and_then(|()| out.write_all(b"\n"));
        n_shown += 1;
    }
    let _ = out.flush();
    Ok(())
}

pub fn action_list_field_names(args: &Args) -> Result {
    let mut j = acquire_journal(args)?;
    sd_journal_restart_fields(&mut j);
    while let Ok(Some(field)) = sd_journal_enumerate_fields(&mut j) {
        println!("{field}");
    }
    Ok(())
}

pub fn action_list_invocations(args: &mut Args) -> Result {
    let mut j = acquire_journal(args)?;
    let (unit, type_) = acquire_unit(args, &mut j, "--list-invocations")?;
    journal_acquire_boot(args, &mut j)?;

    let ids = journal_get_log_ids(
        &mut j,
        type_,
        args.boot_id,
        Some(&unit),
        args.lines_needs_seek_end(),
        args.max_ids(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to list invocation id for {unit}"))?;
    if ids.is_empty() {
        return Err(nothing_found(
            args,
            &format!("No invocation ID for {unit} found."),
        ));
    }
    show_log_ids(args, &ids, "invocation id")
}

pub fn action_list_namespaces(args: &Args) -> Result {
    let root = args.root.as_deref();
    let machine =
        id128_get_machine(root).map_err(|e| log_error_errno!(e, "Failed to get machine ID"))?;

    let mut table = Table::new(&["namespace"]);
    table.set_sort(&[0]);

    for dir in ["/var/log/journal", "/run/log/journal"] {
        let path = path_join(&[root.unwrap_or(""), dir]);
        let entries = match std::fs::read_dir(&path) {
            Err(e) => {
                log_debug_errno!(e, "Failed to open directory {path}, ignoring");
                continue;
            }
            Ok(entries) => entries,
        };
        for de in entries {
            let de = de.map_err(|e| log_error_errno!(e, "Failed to iterate through {path}"))?;
            let name = de.file_name();
            let Some((id, namespace)) = name.to_str().and_then(|n| n.split_once('.')) else {
                continue;
            };
            if sd_id128_from_string(id) == Ok(machine) && log_namespace_name_valid(namespace) {
                table.add(Cell::string(namespace));
            }
        }
    }

    if table.is_empty() && !args.json_format_flags.enabled() {
        if !args.quiet {
            log_notice!("No namespaces found.");
        }
        return Ok(());
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, !args.quiet)
}
