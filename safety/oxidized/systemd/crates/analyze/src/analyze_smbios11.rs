//! `src/analyze/analyze-smbios11.c`

use sd_basic::escape::cescape;
use sd_basic::smbios11::read_smbios11_field;
use sd_basic::{Errno, Result, log_error_errno, log_info};

use crate::analyze::Args;

pub fn verb_smbios11(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let mut n = 0u32;
    for i in 0..=u32::MAX {
        let data = match read_smbios11_field(i, usize::MAX) {
            Err(Errno::ENOENT) => break,
            r => r.map_err(|e| log_error_errno!(e, "Failed to read SMBIOS Type #11 string {i}"))?,
        };
        for s in data.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            println!("{}", cescape(s));
            n += 1;
        }
    }

    if !args.quiet {
        if n == 0 {
            log_info!("No SMBIOS Type #11 strings passed.");
        } else {
            log_info!("\n{n} SMBIOS Type #11 strings passed.");
        }
    }
    Ok(0)
}
