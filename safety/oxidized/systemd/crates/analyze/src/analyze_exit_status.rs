//! `src/analyze/analyze-exit-status.c`

use sd_basic::exit_status::{
    ExitStatusClass, exit_status_class, exit_status_from_string, exit_status_to_string,
};
use sd_basic::{Result, log_error_errno_field};
use sd_shared::format_table::{Cell, Table};

use crate::analyze::Args;

fn name_of(status: i32) -> Option<&'static str> {
    exit_status_to_string(status, ExitStatusClass::FULL)
}

pub fn verb_exit_status(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let mut table = Table::new(&["name", "status", "class"]);
    table.set_align_percent(1, 100);

    let mut add = |status: i32| {
        table.add_many([
            Cell::string(name_of(status).unwrap_or("-")),
            Cell::int(status),
            Cell::string(exit_status_class(status).unwrap_or("-")),
        ]);
    };
    if argv.len() > 1 {
        for arg in &argv[1..] {
            let status = exit_status_from_string(arg).inspect_err(|e| {
                log_error_errno_field!(e, "Invalid exit status \"{arg}\".");
            })?;
            add(status.into());
        }
    } else {
        (0..=u8::MAX)
            .map(i32::from)
            .filter(|i| name_of(*i).is_some())
            .for_each(add);
    }

    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}
