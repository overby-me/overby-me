//! `src/analyze/analyze-dlopen-metadata.c`

use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::elf_util::ElfObjectWants;
use sd_shared::format_table::{Cell, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, FormatFlags, Value};

use crate::analyze::Args;
use crate::analyze_inspect_elf::open_and_parse_elf;

/// `sd_json_variant_strv()`: nothing for null.
fn strv(v: Option<&Value>) -> Result<Vec<String>> {
    match v {
        None => Ok(Vec::new()),
        Some(v) if v.is_null() => Ok(Vec::new()),
        Some(v) => v
            .as_array()
            .and_then(|a| a.iter().map(|s| s.as_str().map(Into::into)).collect())
            .ok_or(Errno::EINVAL),
    }
}

pub fn verb_dlopen_metadata(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let filename = &argv[1];
    let (_, object) = open_and_parse_elf(args, filename, ElfObjectWants::DLOPEN_METADATA)?;
    let metadata = object.dlopen_metadata.ok_or_else(|| {
        log_error_synthetic!(
            Errno::ENODATA,
            "{filename} does not contain any .note.dlopen sections"
        )
    })?;

    if args.json_format_flags.enabled() {
        // C does not look whether that worked either.
        let _ = json::dump(
            Some(&metadata),
            args.json_format_flags,
            &mut sd_basic::stdio::stdout(),
        );
        return Ok(0);
    }

    let mut t = Table::new(&["feature", "description", "soname", "priority"]);
    t.set_ersatz_string(TableErsatz::Na);
    for z in metadata.as_array().into_iter().flatten() {
        let sonames = strv(z.get("soname"))
            .map_err(|e| log_error_errno!(e, "Failed to extract sonames from dlopen metadata"))?;
        let string = |key| Cell::opt_string(z.get(key).and_then(Value::as_str));
        t.add_many([
            string("feature"),
            string("description"),
            Cell::strv_wrapped(sonames),
            string("priority"),
        ]);
    }
    t.print_with_pager(FormatFlags::OFF, args.pager_flags, args.legend)?;
    Ok(0)
}
