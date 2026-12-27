//! `src/analyze/analyze-timespan.c`

use sd_basic::ansi_color::ansi_highlight;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::time::{USEC_PER_SEC, parse_time};
use sd_basic::{Result, log_error_errno};
use sd_shared::format_table::{Cell, CellData, Table};

use crate::analyze::{Args, time_parsing_hint};

pub fn verb_timespan(argv: &[String], _data: usize, _args: &mut Args) -> Result<i32> {
    for (i, input) in argv.iter().enumerate().skip(1) {
        let usecs = parse_time(input, USEC_PER_SEC).inspect_err(|e| {
            log_error_errno!(*e, "Failed to parse time span '{input}'");
            time_parsing_hint(input, true, true, false);
        })?;

        let mut table = Table::new_vertical();
        table.add_many([
            Cell::field("Original"),
            Cell::string(input),
            Cell::field(format!("{}s", glyph(Glyph::Mu))),
            Cell::uint(usecs),
            Cell::field("Human"),
            Cell::new(CellData::Timespan(usecs)).color(ansi_highlight()),
        ]);
        table.print_or_warn()?;

        if i + 1 < argv.len() {
            println!();
        }
    }
    Ok(0)
}
