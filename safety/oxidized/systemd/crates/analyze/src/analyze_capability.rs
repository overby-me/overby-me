//! `src/analyze/analyze-capability.c`

use sd_basic::capability_util::{
    cap_last_cap, capability_from_name, capability_list_length, capability_to_name,
};
use sd_basic::parse_util::safe_atoux64;
use sd_basic::{Errno, Result, log_error_errno_field};
use sd_shared::format_table::{Cell, Table};
use sd_shared::log_error_synthetic;

use crate::analyze::{Args, CapabilityMode};

fn table_add_capability(table: &mut Table, c: u32) {
    let name = capability_to_name(c).unwrap_or_else(|| "cap_???".into());
    table.add_many([Cell::string(name), Cell::uint(c)]);
}

pub fn verb_capabilities(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let mut table = Table::new(&["name", "number"]);
    table.set_align_percent(1, 100);

    // The last one that either the kernel or we know.
    let last_cap = cap_last_cap().max(capability_list_length() - 1);

    if args.capability == CapabilityMode::Mask {
        let [_, mask] = argv else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Exactly 1 positional argument expected."
            ));
        };
        let cap_mask = safe_atoux64(mask).inspect_err(|e| {
            log_error_errno_field!(e, "Capability mask \"{mask}\" is not valid.");
        })?;
        for c in (0..u64::BITS).filter(|c| cap_mask & (1 << c) != 0) {
            if c > last_cap {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Capability {c} is not known."
                ));
            }
            table_add_capability(&mut table, c);
        }
        table.set_sort(&[1]);
    } else if argv.len() <= 1 {
        for c in 0..=last_cap {
            table_add_capability(&mut table, c);
        }
    } else {
        for name in &argv[1..] {
            let c = capability_from_name(name)
                .ok()
                .filter(|c| *c <= last_cap)
                .ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Capability \"{name}\" is not known.")
                })?;
            table_add_capability(&mut table, c);
        }
        table.set_sort(&[1]);
    }

    table.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)?;
    Ok(0)
}
