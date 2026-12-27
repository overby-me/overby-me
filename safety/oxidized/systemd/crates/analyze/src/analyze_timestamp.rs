//! `src/analyze/analyze-timestamp.c`

use sd_basic::ansi_color::ansi_highlight_blue;
use sd_basic::time::{USEC_PER_SEC, in_utc_timezone, parse_timestamp};
use sd_basic::{Result, log_error_errno};
use sd_shared::format_table::{Cell, CellData, Table};

use crate::analyze::{Args, ret_gather, time_parsing_hint};

fn test_timestamp_one(p: &str) -> Result {
    let usec = parse_timestamp(p).inspect_err(|e| {
        log_error_errno!(*e, "Failed to parse \"{p}\"");
        time_parsing_hint(p, true, false, true);
    })?;

    let mut table = Table::new_vertical();
    table.add_many([
        Cell::field("Original form"),
        Cell::string(p),
        Cell::field("Normalized form"),
        Cell::new(CellData::Timestamp(usec)).color(ansi_highlight_blue()),
    ]);
    if !in_utc_timezone() {
        table.add_many([
            Cell::field("(in UTC)"),
            Cell::new(CellData::TimestampUtc(usec)),
        ]);
    }

    let (seconds, rest) = (usec / USEC_PER_SEC, usec % USEC_PER_SEC);
    let unix = if rest == 0 {
        format!("@{seconds}")
    } else {
        format!("@{seconds}.{rest:06}")
    };
    table.add_many([
        Cell::field("UNIX seconds"),
        Cell::string(unix),
        Cell::field("From now"),
        Cell::new(CellData::TimestampRelative(usec)),
    ]);
    table.print_or_warn()
}

pub fn verb_timestamp(argv: &[String], _data: usize, _args: &mut Args) -> Result<i32> {
    let mut r = Ok(());
    for (i, arg) in argv.iter().enumerate().skip(1) {
        if i > 1 {
            println!();
        }
        ret_gather(&mut r, test_timestamp_one(arg));
    }
    r.map(|()| 0)
}
