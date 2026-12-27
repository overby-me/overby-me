//! `src/analyze/analyze-calendar.c`

use sd_basic::ansi_color::{ansi_highlight_blue, ansi_highlight_yellow};
use sd_basic::calendarspec::{
    calendar_spec_from_string_full, calendar_spec_next_usec, calendar_spec_to_string,
};
use sd_basic::time::{USEC_INFINITY, Usec, in_utc_timezone, now};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::format_table::{Cell, CellData, Table};

use crate::analyze::{Args, ret_gather, time_parsing_hint};

fn test_calendar_one(args: &Args, mut n: Usec, p: &str) -> Result {
    let spec = calendar_spec_from_string_full(p, true).inspect_err(|e| {
        log_error_errno!(*e, "Failed to parse calendar specification '{p}'");
        time_parsing_hint(p, false, true, true);
    })?;
    let t = calendar_spec_to_string(&spec);

    let mut table = Table::new_vertical();
    if t != p {
        table.add_many([Cell::field("Original form"), Cell::string(p)]);
    }
    table.add_many([Cell::field("Normalized form"), Cell::string(t)]);

    for i in 0..args.iterations {
        let next = match calendar_spec_next_usec(&spec, n) {
            Ok(next) => next,
            Err(Errno::ENOENT) => {
                if i == 0 {
                    table.add_many([
                        Cell::field("Next elapse"),
                        Cell::string("never").color(ansi_highlight_yellow()),
                    ]);
                }
                break;
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to determine next elapse for '{p}'"
                ));
            }
        };

        let name = if i == 0 {
            "Next elapse".into()
        } else {
            format!("Iteration #{}", i + 1)
        };
        table.add_many([
            Cell::field(name),
            Cell::new(CellData::Timestamp(next)).color(ansi_highlight_blue()),
        ]);
        if !in_utc_timezone() {
            table.add_many([
                Cell::field("(in UTC)"),
                Cell::new(CellData::TimestampUtc(next)),
            ]);
        }
        table.add_many([
            Cell::field("From now"),
            Cell::new(CellData::TimestampRelative(next)),
        ]);
        n = next;
    }

    table.print_or_warn()
}

pub fn verb_calendar(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    // The same base for all expressions.
    let n = if args.base_time == USEC_INFINITY {
        now(libc::CLOCK_REALTIME)
    } else {
        args.base_time
    };

    let mut r = Ok(());
    for (i, p) in argv.iter().enumerate().skip(1) {
        ret_gather(&mut r, test_calendar_one(args, n, p));
        if i + 1 < argv.len() {
            println!();
        }
    }
    r.map(|()| 0)
}
