//! `src/analyze/analyze-time.c`

use sd_basic::Result;

use crate::analyze::{Args, acquire_bus};
use crate::analyze_time_data::{acquire_boot_times, pretty_boot_time};

pub fn verb_time(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    let boot = acquire_boot_times(&bus, args, true)?;
    println!("{}", pretty_boot_time(&bus, &boot));
    Ok(0)
}
