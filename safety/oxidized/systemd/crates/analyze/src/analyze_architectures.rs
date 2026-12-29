//! `src/analyze/analyze-architectures.c`

use sd_basic::ansi_color::{ansi_grey, ansi_highlight, ansi_highlight_green};
use sd_basic::architecture::{
    ARCHITECTURE_SECONDARY, Architecture, native_architecture, uname_architecture,
};
use sd_basic::{Errno, Result, log_error_errno_field};
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;

use crate::analyze::Args;

fn add_arch(t: &mut Table, a: Architecture) {
    let (support, color) = if a == native_architecture() {
        ("native", ansi_highlight_green())
    } else if a == uname_architecture() {
        ("uname", ansi_highlight())
    } else if Some(a) == ARCHITECTURE_SECONDARY {
        ("secondary", "")
    } else {
        ("foreign", ansi_grey())
    };
    t.add_many([
        Cell::int(a as i32),
        Cell::string(a.as_str()),
        Cell::string(support).color(color),
    ]);
}

pub fn verb_architectures(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let mut table = Table::new(&["id", "name", "support"]);
    table.hide_column_from_display(&[0]);

    if argv.len() > 1 {
        for arg in &argv[1..] {
            let a = match arg.as_str() {
                "native" => native_architecture(),
                "uname" => uname_architecture(),
                "secondary" => ARCHITECTURE_SECONDARY.ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "No secondary architecture.")
                })?,
                _ => Architecture::from_string(arg).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Architecture \"{arg}\" not known.")
                })?,
            };
            add_arch(&mut table, a);
        }
        table.set_sort(&[0]);
    } else {
        for a in Architecture::ALL {
            add_arch(&mut table, *a);
        }
    }

    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}
