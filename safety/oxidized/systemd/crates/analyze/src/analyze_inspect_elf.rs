//! `src/analyze/analyze-inspect-elf.c`

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::chase::{ChaseFlags, chase_and_open_full};
use sd_basic::{Result, log_error_errno};
use sd_shared::elf_util::{ElfObject, ElfObjectWants, parse_elf_object};
use sd_shared::format_table::{Cell, Table};
use sd_shared::pager::pager_open;
use sd_varlink::json::{self, Value};

use crate::analyze::Args;

/// Returns the resolved path as well.
pub fn open_and_parse_elf(
    args: &Args,
    filename: &str,
    want: ElfObjectWants,
) -> Result<(String, ElfObject)> {
    let root = args.root.as_deref();
    let flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let (abspath, fd) = chase_and_open_full(filename, root, ChaseFlags::PREFIX_ROOT, flags)
        .map_err(|e| log_error_errno!(e, "Could not open \"{filename}\""))?;
    let object = parse_elf_object(fd.as_fd(), Some(&abspath), root, false, want)
        .map_err(|e| log_error_errno!(e, "Parsing \"{abspath}\" as ELF object failed"))?;
    Ok((abspath, object))
}

fn fill_table(t: &mut Table, abspath: &str, object: &ElfObject) {
    t.add_many([Cell::field("path"), Cell::string(abspath)]);

    let mut coredump = false;
    let modules = object.package_metadata.as_ref().and_then(Value::as_object);
    for (module_name, module) in modules.into_iter().flatten() {
        // These two are about the file itself. The other entries are modules, of which a core file can have many.
        if matches!(module_name.as_str(), "elfType" | "elfArchitecture") {
            coredump |= module_name == "elfType" && module.as_str() == Some("coredump");
            t.add_many([Cell::field(module_name), Cell::opt_string(module.as_str())]);
            continue;
        }

        t.add_many([Cell::empty(), Cell::empty()]);
        // In a core file it is the executable, but otherwise the path once more.
        if abspath != module_name {
            t.add_many([Cell::field("module name"), Cell::string(module_name)]);
        }
        for (field_name, field) in module.as_object().into_iter().flatten() {
            if let Some(field) = field.as_str() {
                t.add_many([Cell::field(field_name), Cell::string(field)]);
            }
        }
    }

    if coredump {
        t.add_many([
            Cell::empty(),
            Cell::empty(),
            Cell::field("stacktrace"),
            Cell::opt_string(object.text.as_deref()),
        ]);
    }
}

pub fn verb_elf_inspection(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    pager_open(args.pager_flags);

    for filename in &argv[1..] {
        let want = ElfObjectWants::TEXT | ElfObjectWants::PACKAGE_METADATA;
        let (abspath, object) = open_and_parse_elf(args, filename, want)?;
        if args.json_format_flags.enabled() {
            let _ = json::dump(
                object.package_metadata.as_ref(),
                args.json_format_flags,
                &mut sd_basic::stdio::stdout(),
            );
        } else {
            let mut t = Table::new_vertical();
            fill_table(&mut t, &abspath, &object);
            t.print_or_warn()?;
        }
    }
    Ok(0)
}
