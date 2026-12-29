//! `src/shared/parse-argument.c`: the option arguments of programs that talk to a bus.

use sd_basic::hostname_util::machine_spec_valid;
use sd_basic::signal_util::{signal_from_string, signal_to_string};
use sd_basic::{Errno, Result, log_error_errno_field};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;

/// The argument of `--machine=`, the transport then is `BusTransport::Machine`.
pub fn parse_machine_argument(s: &str) -> Result<String> {
    if !machine_spec_valid(s) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid --machine= specified: {s}"
        ));
    }
    Ok(s.into())
}

/// `None` if the signals were listed instead, and there is nothing else to do.
pub fn parse_signal_argument(s: &str) -> Result<Option<i32>> {
    let signals = libc::SIGRTMAX();
    match s {
        "help" => {
            for i in 0..=signals {
                println!("{}", signal_to_string(i));
            }
            Ok(None)
        }
        "list" => {
            let mut table = Table::new(&["signal", "name"]);
            for i in 1..=signals {
                table.add_many([Cell::int(i), Cell::new(CellData::Signal(i))]);
            }
            table.print_or_warn()?;
            Ok(None)
        }
        _ => signal_from_string(s)
            .map(Some)
            .map_err(|e| log_error_errno_field!(e, "Failed to parse signal string \"{s}\".")),
    }
}

/// The function of `src/test/test-parse-argument.c` that is not in sd-shared
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_argument() {
        assert_eq!(parse_signal_argument("help"), Ok(None));
        assert_eq!(parse_signal_argument("list"), Ok(None));
        for s in ["SIGABRT", "ABRT", &libc::SIGABRT.to_string()] {
            assert_eq!(parse_signal_argument(s), Ok(Some(libc::SIGABRT)));
        }
        assert_eq!(parse_signal_argument("SIGNOSUCH"), Err(Errno::EINVAL));
    }
}
