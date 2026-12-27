//! `src/analyze/analyze-fdstore.c`

use nix::fcntl::OFlag;
use sd_basic::fd_util::accmode_to_string;
use sd_basic::unit_name::{UnitNameMangle, unit_name_mangle_with_suffix};
use sd_basic::{Result, log_error_errno, log_info};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;

use crate::analyze::{Args, acquire_bus};

fn dump_fdstore(bus: &Bus, args: &Args, arg: &str) -> Result {
    type Entry<'a> = (&'a str, u32, u32, u32, u64, u32, u32, &'a str, u32);

    let unit = unit_name_mangle_with_suffix(arg, None, UnitNameMangle::GLOB, ".service")
        .map_err(|e| log_error_errno!(e, "Failed to mangle name '{arg}'"))?;
    let reply = bus_call_method(
        bus,
        &BUS_SYSTEMD_MGR,
        "DumpUnitFileDescriptorStore",
        &(unit.as_str(),),
    )
    .map_err(|e| {
        log_error_synthetic!(e.errno(), "Failed to call DumpUnitFileDescriptorStore: {e}")
    })?;
    reply
        .enter_container(b'a', Some("(suuutuusu)"))
        .map_err(bus_log_parse_error)?;

    let mut table = Table::new(&[
        "fdname", "type", "devno", "inode", "rdevno", "path", "flags",
    ]);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_align_percent(3, 100);
    while let Some((fdname, mode, major, minor, inode, rmajor, rminor, path, flags)) =
        reply.read_next::<Entry>().map_err(bus_log_parse_error)?
    {
        let accmode = accmode_to_string(OFlag::from_bits_retain(flags as i32));
        table.add_many([
            Cell::string(fdname),
            Cell::new(CellData::ModeInodeType(mode)),
            Cell::new(CellData::Devnum(libc::makedev(major, minor))),
            Cell::uint(inode),
            Cell::new(CellData::Devnum(libc::makedev(rmajor, rminor))),
            Cell::path(path),
            Cell::opt_string(accmode),
        ]);
    }
    reply.exit_container()?;

    if table.is_empty() && !args.json_format_flags.enabled() {
        log_info!("No file descriptors in fdstore of '{unit}'.");
        return Ok(());
    }
    table.print_with_pager(args.json_format_flags, args.pager_flags, true)
}

pub fn verb_fdstore(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let bus = acquire_bus(args)?;
    for arg in &argv[1..] {
        dump_fdstore(&bus, args, arg)?;
    }
    Ok(0)
}
