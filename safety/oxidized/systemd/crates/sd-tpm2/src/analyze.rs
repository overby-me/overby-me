//! What `systemd-analyze` has about TPMs: `analyze-has-tpm2.c`, `analyze-nvpcrs.c`, `analyze-pcrs.c` and
//! `analyze-srk.c` in `src/analyze`. The functions are its verbs, without the name in the arguments.

use std::io::Write;
use std::os::fd::AsFd;
use std::path::Path;

use sd_basic::ansi_color::ansi_grey;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::fileio::read_virtual_file;
use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::memory_util::memeqbyte;
use sd_basic::terminal_util::isatty_safe;
use sd_basic::time::USEC_PER_SEC;
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error_errno, log_error_errno_field, log_notice,
};
use sd_shared::format_table::{Cell, CellData, Table, TableErsatz};
use sd_shared::log_error_synthetic;
use sd_shared::pager::PagerFlags;
use sd_varlink::json::FormatFlags;

use crate::tpm2_util::*;

/// `-j`, `--json=` and `--no-pager`
#[derive(Clone, Copy)]
pub struct OutputOptions {
    pub json_format_flags: FormatFlags,
    pub pager_flags: PagerFlags,
}

pub fn verb_has_tpm2(quiet: bool) -> i32 {
    sd_shared::tpm2_util::verb_has_tpm2_generic(quiet)
}

fn specification_date(info: &Tpm2VendorInfo) -> Option<u64> {
    let year = i32::try_from(info.year)
        .ok()?
        .checked_sub(1900)
        .filter(|y| *y >= 0)?;
    // SAFETY: a structure of integers and a pointer that may be null.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year;
    // The function takes days beyond the end of January.
    tm.tm_mday = i32::try_from(info.day_of_year).ok()?;
    // SAFETY: the pointer is valid.
    let t = unsafe { libc::timegm(&raw mut tm) };
    let usec = (u64::try_from(t).ok()).and_then(|t| t.checked_mul(USEC_PER_SEC));
    if usec.is_none() {
        log_debug_errno_field!(
            Errno::ERANGE,
            "Failed to convert the specification date, ignoring."
        );
    }
    usec
}

pub fn verb_identify_tpm2(o: OutputOptions) -> Result<i32> {
    let c = tpm2_context_new_or_warn(None)?;
    let info = tpm2_get_vendor_info(&c)
        .map_err(|e| log_error_errno!(e, "Failed to acquire TPM2 vendor information"))?;

    let mut table = Table::new_vertical();
    let mut add = |name: &str, cell: Cell| table.add_many([Cell::field(name), cell]);
    if !info.family_indicator.is_empty() {
        add("Family Indicator", Cell::string(&info.family_indicator));
    }
    add("Level", Cell::uint(info.level));
    add(
        "Revision",
        Cell::string(format!("{}.{}", info.revision_major, info.revision_minor)),
    );
    if let Some(ts) = specification_date(&info) {
        add("Specification Date", Cell::new(CellData::TimestampDate(ts)));
    }
    if !info.manufacturer.is_empty() {
        add("Manufacturer", Cell::string(&info.manufacturer));
    }
    if !info.vendor_string.is_empty() {
        add("Vendor String", Cell::string(&info.vendor_string));
    }
    if info.vendor_tpm_type != 0 {
        add(
            "Vendor TPM Type",
            Cell::new(CellData::Uint32Hex0x(info.vendor_tpm_type)),
        );
    }
    let mut firmware = format!(
        "{}.{}",
        info.firmware_version_major, info.firmware_version_minor
    );
    if info.firmware_version2 != 0 {
        firmware += &format!(".{}", info.firmware_version2);
    }
    add("Firmware Version", Cell::string(firmware));
    add(
        "Modalias String",
        Cell::string(tpm2_vendor_info_to_modalias(&info)),
    );
    table.print_with_pager(o.json_format_flags, o.pager_flags, false)?;
    Ok(0)
}

const SYSFS_TPM: &str = "/sys/class/tpm/tpm0";

fn get_pcr_alg() -> Option<&'static str> {
    let alg = ["sha256", "sha384", "sha1"]
        .into_iter()
        .find(|alg| Path::new(&format!("{SYSFS_TPM}/pcr-{alg}/0")).exists());
    if alg.is_none() {
        log_notice!("Kernel does not support reading PCR values.");
    }
    alg
}

fn get_current_pcr(alg: &str, pcr: u32) -> Result<Vec<u8>> {
    let p = format!("{SYSFS_TPM}/pcr-{alg}/{pcr}");
    let (s, _) = read_virtual_file(&p, Some(4096))
        .map_err(|e| log_error_errno!(e, "Failed to read '{p}'"))?;
    let s = String::from_utf8_lossy(&s);
    unhexmem(s.as_bytes()).map_err(|e| log_error_errno!(e, "Failed to decode hex PCR data '{s}'"))
}

fn add_pcr_to_table(table: &mut Table, alg: Option<&str>, pcr: u32) -> Result {
    let mut hash = Cell::empty();
    if let Some(alg) = alg {
        let value = get_current_pcr(alg, pcr)?;
        hash = Cell::string(hexmem(&value));
        // These were never extended.
        if memeqbyte(0, &value) || memeqbyte(0xff, &value) {
            hash = hash.color(ansi_grey());
        }
    }
    table.add_many([
        Cell::uint(pcr),
        Cell::opt_string(tpm2_pcr_index_to_string(pcr)),
        hash,
    ]);
    Ok(())
}

/// All PCRs, or those that are named.
pub fn verb_pcrs(pcrs: &[String], o: OutputOptions) -> Result<i32> {
    let mut alg = None;
    if tpm2_is_mostly_supported() {
        alg = get_pcr_alg();
    } else {
        log_notice!("System lacks sufficient TPM2 support, not showing PCR state.");
    }

    let mut table = Table::new(&["nr", "name", alg.unwrap_or("-")]);
    table.set_align_percent(0, 100);
    table.set_ersatz_string(TableErsatz::Dash);
    if alg.is_none() {
        table.set_display(&[0, 1]);
    }
    if pcrs.is_empty() {
        for pcr in 0..TPM2_PCRS_MAX {
            add_pcr_to_table(&mut table, alg, pcr)?;
        }
    } else {
        for arg in pcrs {
            let pcr = tpm2_pcr_index_from_string(arg).inspect_err(|e| {
                log_error_errno_field!(e, "PCR index \"{arg}\" not known.");
            })?;
            add_pcr_to_table(&mut table, alg, pcr)?;
        }
        table.set_sort(&[0]);
    }
    table.print_with_pager(o.json_format_flags, o.pager_flags, true)?;
    Ok(0)
}

fn add_nvpcr_to_table(table: &mut Table, c: Option<&Tpm2Context>, name: &str) -> Result {
    let (value, nv_index, priority) = match c {
        Some(c) => tpm2_nvpcr_read(c, None, name)
            .map_err(|e| log_error_errno!(e, "Failed to read NvPCR '{name}'"))?,
        None => {
            let (nv_index, priority) = tpm2_nvpcr_get_index(name)
                .map_err(|e| log_error_errno!(e, "Failed to get NV index of NvPCR '{name}'"))?;
            (Vec::new(), nv_index, priority)
        }
    };
    table.add_many([
        Cell::string(name),
        Cell::new(CellData::Uint32Hex0x(nv_index)),
        Cell::uint(priority),
        Cell::opt_string((!value.is_empty()).then(|| hexmem(&value))),
    ]);
    Ok(())
}

/// All NvPCRs, or those that are named.
pub fn verb_nvpcrs(names: &[String], o: OutputOptions) -> Result<i32> {
    let have_tpm2 = tpm2_is_mostly_supported();
    if !have_tpm2 {
        log_notice!("System lacks full TPM2 support, not showing NvPCR state.");
    }

    let mut table = Table::new(&["name", "nvindex", "priority", "value"]);
    table.set_align_percent(1, 100);
    table.set_align_percent(2, 100);
    table.set_ersatz_string(TableErsatz::Dash);
    table.set_sort(&[2, 0]);
    if !have_tpm2 {
        table.hide_column_from_display(&[3]);
    }

    let all;
    let names = if names.is_empty() {
        let flags = ConfFilesFlags::REGULAR
            | ConfFilesFlags::BASENAME
            | ConfFilesFlags::FILTER_MASKED
            | ConfFilesFlags::TRUNCATE_SUFFIX
            | ConfFilesFlags::WARN;
        all = conf_files_list_strv(Some(".nvpcr"), None, flags, &conf_paths("nvpcr"))
            .map_err(|e| log_error_errno!(e, "Failed to find .nvpcr files"))?;
        &all
    } else {
        names
    };
    let mut context = None;
    for name in names {
        if have_tpm2 && context.is_none() {
            context = Some(tpm2_context_new_or_warn(None)?);
        }
        add_nvpcr_to_table(&mut table, context.as_ref(), name)?;
    }

    if table.is_empty() && !o.json_format_flags.enabled() {
        log_notice!("No NvPCRs defined.");
    } else {
        table
            .print_with_pager(o.json_format_flags, o.pager_flags, true)
            .map_err(|e| log_error_errno!(e, "Failed to output table"))?;
    }
    Ok(0)
}

/// Writes the public key of the SRK to standard output, as a TPM2B_PUBLIC.
pub fn verb_srk() -> Result<i32> {
    let c = tpm2_context_new_or_warn(None)?;
    let srk = tpm2_get_srk(&c, None)
        .map_err(|e| log_error_errno!(e, "Failed to get SRK"))?
        .ok_or_else(|| log_error_synthetic!(Errno::ENOENT, "No SRK stored so far."))?;
    if isatty_safe(sd_basic::stdio::stdout().as_fd()) {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Refusing to write binary data to TTY, please redirect output to file."
        ));
    }
    let mut out = sd_basic::stdio::stdout();
    out.write_all(&tpm2_marshal_public(&srk.public))
        .and_then(|()| out.flush())
        .map_err(|e| log_error_errno!(e, "Failed to write SRK to stdout"))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_of_specifications() {
        let date = |year, day_of_year| {
            specification_date(&Tpm2VendorInfo {
                year,
                day_of_year,
                ..Default::default()
            })
        };
        assert_eq!(date(2019, 32), Some(1_548_979_200 * USEC_PER_SEC));
        assert_eq!(date(1899, 1), None);
        assert_eq!(date(1960, 1), None);
        // More microseconds than there are numbers
        assert_eq!(date(2_000_000, 1), None);
        assert_eq!(date(u32::MAX, 1), None);
    }
}
