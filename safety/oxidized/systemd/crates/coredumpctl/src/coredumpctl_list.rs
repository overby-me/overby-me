//! `src/coredump/coredumpctl-list.c`

use sd_basic::stdio::stdout;

use sd_basic::time::USEC_INFINITY;
use sd_basic::{Errno, Result, log_error_errno, log_notice};
use sd_journal::sd_journal::{
    sd_journal_get_realtime_usec, sd_journal_next, sd_journal_previous, sd_journal_seek_head,
    sd_journal_seek_realtime_usec, sd_journal_seek_tail, sd_journal_set_data_threshold,
};
use sd_shared::format_table::{Table, TableErsatz};
use sd_shared::pager::pager_open;

use crate::Args;
use crate::coredumpctl_info::print_entry;
use crate::coredumpctl_journal::{acquire_journal, focus};

pub fn verb_dump_list(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let verb_is_info = argv.first().is_some_and(|v| v == "info");
    let mut j = acquire_journal(args, argv.get(1..).unwrap_or_default())?;

    // For a list the core files themselves, which are likely compressed, need not be read.
    sd_journal_set_data_threshold(&mut j, 4096);

    let mut table = None;
    if !verb_is_info && args.field.is_none() {
        let mut t = Table::new(&[
            "time", "pid", "uid", "gid", "sig", "corefile", "exe", "size",
        ]);
        for column in [1, 2, 3, 7] {
            t.set_align_percent(column, 100);
        }
        t.set_ersatz_string(TableErsatz::Dash);
        table = Some(t);
    } else if !args.json_format_flags.enabled() {
        pager_open(args.pager_flags);
    }

    // "info" without a pattern means -1.
    if (args.rows_max == Some(1) && args.reverse) || (verb_is_info && argv.len() == 1) {
        focus(&mut j)?;
        print_entry(args, &mut stdout(), &mut j, false, table.as_mut())?;
    } else {
        if args.since != USEC_INFINITY && !args.reverse {
            sd_journal_seek_realtime_usec(&mut j, args.since)
        } else if args.until != USEC_INFINITY && args.reverse {
            sd_journal_seek_realtime_usec(&mut j, args.until)
        } else if args.reverse {
            sd_journal_seek_tail(&mut j)
        } else {
            sd_journal_seek_head(&mut j)
        }
        .map_err(|e| log_error_errno!(e, "Failed to seek to date"))?;

        let mut n_found = 0;
        loop {
            let more = if args.reverse {
                sd_journal_previous(&mut j)
            } else {
                sd_journal_next(&mut j)
            }
            .map_err(|e| log_error_errno!(e, "Failed to iterate through journal"))?;
            if !more {
                break;
            }

            if (args.until != USEC_INFINITY && !args.reverse)
                || (args.since != USEC_INFINITY && args.reverse)
            {
                let usec = sd_journal_get_realtime_usec(&mut j)
                    .map_err(|e| log_error_errno!(e, "Failed to determine timestamp"))?;
                if if args.reverse {
                    usec < args.since
                } else {
                    usec > args.until
                } {
                    break;
                }
            }

            print_entry(args, &mut stdout(), &mut j, n_found > 0, table.as_mut())?;
            n_found += 1;
            if args.rows_max.is_some_and(|max| n_found >= max) {
                break;
            }
        }

        if args.field.is_none() && n_found == 0 {
            if !args.quiet {
                log_notice!("No coredumps found.");
            }
            return Err(Errno::ESRCH);
        }
    }

    if let Some(mut t) = table {
        t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    }
    Ok(0)
}
