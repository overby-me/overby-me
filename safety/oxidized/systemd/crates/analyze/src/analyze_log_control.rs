//! `src/analyze/analyze-log-control.c`

use sd_basic::Result;
use sd_bus_shared::verb_log_control::verb_log_control_common;

use crate::analyze::{Args, SYSTEMD1, acquire_bus};

pub fn verb_log_control(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    verb_log_control_common(&bus, SYSTEMD1, &argv[0], argv.get(1).map(String::as_str))?;
    Ok(0)
}
