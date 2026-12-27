//! `src/analyze/analyze-image-policy.c`

use sd_basic::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_green, ansi_highlight_magenta_underline,
    ansi_highlight_red, ansi_highlight_yellow, ansi_normal,
};
use sd_basic::gpt::PartitionDesignator;
use sd_basic::image_policy::{
    IMAGE_POLICY_CONFEXT, IMAGE_POLICY_CONFEXT_STRICT, IMAGE_POLICY_CONTAINER, IMAGE_POLICY_HOST,
    IMAGE_POLICY_SERVICE, IMAGE_POLICY_SYSEXT, IMAGE_POLICY_SYSEXT_STRICT,
    PartitionPolicyFlags as F, image_policy_default, image_policy_from_string,
    image_policy_get_exhaustively, image_policy_to_string, partition_policy_flags_to_string,
};
use sd_basic::{Result, log_error_errno};
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::pager::pager_open;

use crate::analyze::Args;

/// Two flags that are both set if the policy does not say anything.
fn tristate_cell(f: F, on: F, off: F) -> Cell {
    match f & (on | off) {
        x if x == on => Cell::boolean(true),
        x if x == off => Cell::boolean(false),
        _ => Cell::empty(),
    }
}

/// Without a designator this is the line for all others.
fn table_add_designator_line(table: &mut Table, d: Option<PartitionDesignator>, f: F) {
    let q = partition_policy_flags_to_string(f & F::USE_MASK, true);
    let t = partition_policy_flags_to_string(f & F::FSTYPE_MASK, true);

    let anything = F::OPEN - F::UNUSED;
    let color = if f & F::USE_MASK == F::IGNORE {
        ansi_grey()
    } else if f.contains(anything) {
        ansi_highlight_yellow()
    } else if f & F::USE_MASK == F::ABSENT {
        ansi_highlight_red()
    } else if !f.contains(F::UNPROTECTED) {
        ansi_highlight_green()
    } else {
        ""
    };

    table.add_many([
        match d {
            None => Cell::string("default").color(ansi_highlight_green()),
            Some(d) => Cell::string(d.as_str()).color(ansi_normal()),
        },
        Cell::string(q).color(color),
        tristate_cell(f, F::READ_ONLY_ON, F::READ_ONLY_OFF),
        tristate_cell(f, F::GROWFS_ON, F::GROWFS_OFF),
        Cell::string(if t.is_empty() { "-".into() } else { t }),
    ]);
}

pub fn verb_image_policy(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    for arg in &argv[1..] {
        // The names with "@" are for debugging and not documented, as the defaults may change.
        let p = match arg.as_str() {
            "@sysext" => IMAGE_POLICY_SYSEXT,
            "@sysext-strict" => IMAGE_POLICY_SYSEXT_STRICT,
            "@confext" => IMAGE_POLICY_CONFEXT,
            "@confext-strict" => IMAGE_POLICY_CONFEXT_STRICT,
            "@container" => IMAGE_POLICY_CONTAINER,
            "@service" => IMAGE_POLICY_SERVICE,
            "@host" => IMAGE_POLICY_HOST,
            _ => image_policy_from_string(arg, false)
                .map_err(|e| log_error_errno!(e, "Failed to parse image policy '{arg}'"))?,
        };
        let p = Some(&p);
        let as_string = image_policy_to_string(p, false);
        let as_string_simplified = image_policy_to_string(p, true);

        pager_open(args.pager_flags);

        let normal = ansi_normal();
        if as_string == as_string_simplified {
            println!(
                "Analyzing policy: {}{as_string}{normal}",
                ansi_highlight_magenta_underline()
            );
        } else {
            println!(
                "Analyzing policy: {}{as_string_simplified}{normal}",
                ansi_highlight()
            );
            println!("       Long form: {}{as_string}{normal}", ansi_grey());
        }

        let mut table = Table::new(&["partition", "mode", "read-only", "growfs", "fstype"]);
        table.set_ersatz_string(TableErsatz::Dash);
        for d in PartitionDesignator::ALL {
            let f = image_policy_get_exhaustively(p, *d);
            table_add_designator_line(&mut table, Some(*d), f);
        }
        table_add_designator_line(&mut table, None, image_policy_default(p));

        println!();
        table.print_or_warn()?;
    }
    Ok(0)
}
