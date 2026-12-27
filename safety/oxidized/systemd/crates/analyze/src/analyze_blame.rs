//! `src/analyze/analyze-blame.c`

use sd_basic::Result;
use sd_shared::format_table::{Cell, CellData, Table};

use crate::analyze::{Args, acquire_bus};
use crate::analyze_time_data::{acquire_boot_times, acquire_time_data};

pub fn verb_blame(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    let boot = acquire_boot_times(&bus, args, false)?;
    let times = acquire_time_data(&bus, &boot)?;
    if times.is_empty() {
        return Ok(0);
    }

    let mut table = Table::new(&["time", "unit"]);
    table.set_align_percent(0, 100);
    table.set_sort(&[0]);
    table.set_reverse(0, true);
    for u in times.into_iter().filter(|u| u.time > 0) {
        table.add_many([
            Cell::new(CellData::TimespanMsec(u.time)),
            Cell::string(u.name),
        ]);
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, false)?;
    Ok(0)
}
