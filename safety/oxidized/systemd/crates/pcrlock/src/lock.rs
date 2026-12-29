//! The verbs that make .pcrlock files from what is on the system, and those that delete them.

use std::fs::File;
use std::io::{Read, stdin};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat};
use nix::sys::uio::pread;
use sd_basic::blockdev_util::{block_get_originating, get_block_device, get_block_device_fd};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::efi_api::efi_id128_to_guid;
use sd_basic::efivars::{
    EFI_VENDOR_DATABASE_STR, EFI_VENDOR_GLOBAL_STR, efi_get_variable, is_efi_secure_boot,
};
use sd_basic::errno::errno_of;
use sd_basic::fileio::{ReadFullFileFlags, read_full_fd, read_full_file};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::{rmdir_parents, var_tmp_dir};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::memory_util::memeqzero;
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::proc_cmdline::proc_cmdline_bytes;
use sd_basic::sha1::Sha1;
use sd_basic::string_util::{MakeCStringMode, empty_or_dash, make_cstring};
use sd_basic::tmpfile_util::open_tmpfile_unlinkable;
use sd_basic::unit_name::unit_name_escape;
use sd_basic::utf8::utf8_to_utf16;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_notice};
use sd_boot_shared::pe_binary::{pe_hash, uki_hash};
use sd_boot_shared::uki::{UNIFIED_SECTIONS, unified_section_measure};
use sd_device::Device;
use sd_dissect::blockdev_util::block_device_get_whole_disk;
use sd_shared::log_error_synthetic;
use sd_tpm2::pcrextend_util::{pcrextend_file_system_word, pcrextend_machine_id_word};
use sd_tpm2::tpm2_event_log::*;
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::hash::hash;
use sd_tpm2::tss::*;
use sd_varlink::json::{self, Builder, FormatFlags, Value};
use sha2::Digest;

use crate::Args;
use crate::event_log::{
    EventLog, EventLogRecord, EventPayloadValid, event_log_record_parse_variable_data,
    gpt_header_has_signature,
};
use crate::pcrlock_firmware::{le32, le64};
use crate::show::algorithm_name;

const PCRLOCK_SECUREBOOT_POLICY_PATH: &str =
    "/var/lib/pcrlock.d/240-secureboot-policy.pcrlock.d/generated.pcrlock";
const PCRLOCK_FIRMWARE_CODE_EARLY_PATH: &str =
    "/var/lib/pcrlock.d/250-firmware-code-early.pcrlock.d/generated.pcrlock";
const PCRLOCK_FIRMWARE_CONFIG_EARLY_PATH: &str =
    "/var/lib/pcrlock.d/250-firmware-config-early.pcrlock.d/generated.pcrlock";
const PCRLOCK_FIRMWARE_CODE_LATE_PATH: &str =
    "/var/lib/pcrlock.d/550-firmware-code-late.pcrlock.d/generated.pcrlock";
const PCRLOCK_FIRMWARE_CONFIG_LATE_PATH: &str =
    "/var/lib/pcrlock.d/550-firmware-config-late.pcrlock.d/generated.pcrlock";
const PCRLOCK_GPT_PATH: &str = "/var/lib/pcrlock.d/600-gpt.pcrlock.d/generated.pcrlock";
const PCRLOCK_SECUREBOOT_AUTHORITY_PATH: &str =
    "/var/lib/pcrlock.d/620-secureboot-authority.pcrlock.d/generated.pcrlock";
const PCRLOCK_KERNEL_CMDLINE_PATH: &str =
    "/var/lib/pcrlock.d/710-kernel-cmdline.pcrlock.d/generated.pcrlock";
const PCRLOCK_KERNEL_INITRD_PATH: &str =
    "/var/lib/pcrlock.d/720-kernel-initrd.pcrlock.d/generated.pcrlock";
const PCRLOCK_MACHINE_ID_PATH: &str = "/var/lib/pcrlock.d/820-machine-id.pcrlock";
const PCRLOCK_ROOT_FILE_SYSTEM_PATH: &str = "/var/lib/pcrlock.d/830-root-file-system.pcrlock";
const PCRLOCK_FILE_SYSTEM_PATH_PREFIX: &str = "/var/lib/pcrlock.d/840-file-system-";

/// The largest PE binary we read from standard input
const PCRLOCK_PE_INPUT_MAX: u64 = 2 * 1024 * 1024 * 1024;

fn digest_json(algorithm: TPM2_ALG_ID, digest: &[u8]) -> Value {
    Builder::new()
        .string("hashAlg", tpm2_hash_alg_to_string(algorithm))
        .hex("digest", digest)
        .build()
}

/// A record of a .pcrlock file, a subset of the TCG's Canonical Event Log.
fn record_json(pcr: u32, digests: Vec<Value>) -> Value {
    Builder::new()
        .unsigned("pcr", pcr)
        .pair("digests", digests)
        .build()
}

#[expect(
    clippy::expect_used,
    reason = "TPM2_HASH_ALGORITHMS has only what hash() can do"
)]
fn make_pcrlock_record(pcr: u32, data: &[u8]) -> Value {
    let digest = |alg| digest_json(alg, &hash(alg, &[data]).expect("one of our own algorithms"));
    record_json(pcr, TPM2_HASH_ALGORITHMS.map(digest).to_vec())
}

fn make_pcrlock_record_from_stream(pcr_mask: u32, f: &mut dyn Read) -> Result<Vec<Value>> {
    let mut sha1 = Sha1::new();
    let (mut sha256, mut sha384, mut sha512) = (
        sha2::Sha256::new(),
        sha2::Sha384::new(),
        sha2::Sha512::new(),
    );
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let data = match f.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => &buffer[..n],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                return Err(log_error_synthetic!(
                    Errno::ENOTRECOVERABLE,
                    "Failed to read file."
                ));
            }
        };
        sha1.process_bytes(data);
        sha256.update(data);
        sha384.update(data);
        sha512.update(data);
    }
    let digests = vec![
        digest_json(TPM2_ALG_SHA1, &sha1.finish()),
        digest_json(TPM2_ALG_SHA256, &sha256.finalize()),
        digest_json(TPM2_ALG_SHA384, &sha384.finalize()),
        digest_json(TPM2_ALG_SHA512, &sha512.finalize()),
    ];
    Ok(pcrs_in_mask(pcr_mask)
        .map(|pcr| record_json(pcr, digests.clone()))
        .collect())
}

fn pcrlock_path<'a>(args: &'a Args, default: Option<&'a str>) -> Option<&'a str> {
    args.pcrlock_path
        .as_deref()
        .or(if args.pcrlock_auto { default } else { None })
}

/// Without a path the file goes to standard output.
fn write_pcrlock(
    args: &Args,
    records: Vec<Value>,
    default_pcrlock_path: Option<&str>,
) -> Result<()> {
    let v = Builder::new().pair("records", records).build();
    let dumped = match pcrlock_path(args, default_pcrlock_path) {
        None => json::dump_stdout(Some(&v), args.json_format_flags),
        Some(p) => {
            let _ = mkdir_parents_label(p, 0o755);
            let mut f = File::create(p)
                .map_err(|e| log_error_errno!(e, "Failed to open {p} for writing"))?;
            let r = json::dump(Some(&v), args.json_format_flags, &mut f);
            if r.is_ok() {
                log_debug!("{p} written.");
            }
            r
        }
    };
    dumped.map_err(|e| log_error_errno!(e, "Failed to output JSON object"))
}

pub fn unlink_pcrlock(args: &Args, default_pcrlock_path: Option<&str>) -> Result<()> {
    let Some(p) = pcrlock_path(args, default_pcrlock_path) else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No .pcrlock path specified, refusing."
        ));
    };
    match nix::unistd::unlink(p) {
        Ok(()) => log_info!("{p} deleted."),
        Err(Errno::ENOENT) => log_info!("{p} already deleted."),
        Err(e) => return Err(log_error_errno!(e, "Failed to delete {p}")),
    }
    let _ = rmdir_parents(p, "/var/lib");
    Ok(())
}

pub fn verb_unlock_simple(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlink_pcrlock(args, None).map(|()| 0)
}

/// Separates two .pcrlock files that both go to the same place.
fn enable_json_sse(args: &mut Args) {
    if (args.pcrlock_path.is_none() && args.pcrlock_auto)
        || args.json_format_flags.contains(FormatFlags::SSE)
    {
        return;
    }
    log_notice!("Enabling JSON_SEQ mode, since writing two .pcrlock files to single output.");
    args.json_format_flags |= FormatFlags::SSE;
}

/// The log, and whether it explains the current PCR values.
fn load_event_log(args: &Args) -> Result<EventLog> {
    let mut el = EventLog::new();
    el.add_algorithms_from_environment()?;
    el.load(args, false)?;
    el.read_pcrs()?;
    el.calculate_pcrs()?;
    el.validate_record_hashes()?;
    Ok(el)
}

/// As data of the verbs: code instead of configuration
pub const FIRMWARE_CODE: usize = 1;

fn is_valid(record: &EventLogRecord) -> bool {
    record.event_payload_valid == Some(EventPayloadValid::Yes)
}

/// Where the firmware passes control to the boot loader. Some firmware lacks either this or the separator.
fn is_action_calling_efi_app(record: &EventLogRecord) -> Result<bool> {
    let Some(f) = record
        .firmware
        .as_ref()
        .filter(|f| f.event_type == EV_EFI_ACTION)
    else {
        return Ok(false);
    };
    if record.pcr() != Some(TPM2_PCR_BOOT_LOADER_CODE) || !is_valid(record) {
        return Ok(false);
    }
    make_cstring(&f.payload, MakeCStringMode::AllowTrailingNul)
        .map(|d| d == b"Calling EFI Application from Boot Option")
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to check if event is 'Calling EFI Application from Boot Option' action"
            )
        })
}

fn record_from_log(record: &EventLogRecord, pcr: u32) -> Value {
    record_json(
        pcr,
        record
            .banks
            .iter()
            .map(|b| digest_json(b.algorithm, &b.hash))
            .collect(),
    )
}

/// Locks to what the firmware measured. That includes the PCRs of the boot loader, up to the point where the firmware
/// starts it: some firmware measures programs of its own there.
pub fn lock_firmware(args: &mut Args, is_code: bool) -> Result<()> {
    enable_json_sse(args);
    let (always_mask, separator_mask, early_path, late_path) = if is_code {
        (
            1 << TPM2_PCR_PLATFORM_CODE | 1 << TPM2_PCR_EXTERNAL_CODE,
            1 << TPM2_PCR_BOOT_LOADER_CODE,
            PCRLOCK_FIRMWARE_CODE_EARLY_PATH,
            PCRLOCK_FIRMWARE_CODE_LATE_PATH,
        )
    } else {
        (
            1 << TPM2_PCR_PLATFORM_CONFIG | 1 << TPM2_PCR_EXTERNAL_CONFIG,
            1 << TPM2_PCR_BOOT_LOADER_CONFIG,
            PCRLOCK_FIRMWARE_CONFIG_EARLY_PATH,
            PCRLOCK_FIRMWARE_CONFIG_LATE_PATH,
        )
    };

    let el = load_event_log(args)?;
    el.pcr_mask_checks_out(always_mask | separator_mask)?;

    let (mut early, mut late) = (Vec::new(), Vec::new());
    let (mut separator_seen_mask, mut action_seen_mask) = (0u32, 0u32);
    for record in el.records.iter().filter(|r| r.firmware.is_some()) {
        let Some(pcr) = record.pcr() else { continue };
        let bit = 1 << pcr;
        let before_boot_loader =
            separator_mask & bit != 0 && (separator_seen_mask | action_seen_mask) & bit == 0;
        if always_mask & bit == 0 && !before_boot_loader {
            continue;
        }
        if record.is_firmware_event(EV_SEPARATOR) && is_valid(record) {
            separator_seen_mask |= bit;
        } else if is_action_calling_efi_app(record)? {
            action_seen_mask |= bit;
        } else {
            let records = if separator_seen_mask & bit != 0 {
                &mut late
            } else {
                &mut early
            };
            records.push(record_from_log(record, pcr));
        }
    }
    write_pcrlock(args, early, Some(early_path))?;
    write_pcrlock(args, late, Some(late_path))
}

pub fn unlock_firmware(args: &Args, is_code: bool) -> Result<()> {
    let (early_path, late_path) = if is_code {
        (
            PCRLOCK_FIRMWARE_CODE_EARLY_PATH,
            PCRLOCK_FIRMWARE_CODE_LATE_PATH,
        )
    } else {
        (
            PCRLOCK_FIRMWARE_CONFIG_EARLY_PATH,
            PCRLOCK_FIRMWARE_CONFIG_LATE_PATH,
        )
    };
    unlink_pcrlock(args, Some(early_path))?;
    // Both are the same if there is a path.
    if args.pcrlock_path.is_some() {
        return Ok(());
    }
    unlink_pcrlock(args, Some(late_path))
}

pub fn verb_lock_firmware(_: &[String], data: usize, args: &mut Args) -> Result<i32> {
    lock_firmware(args, data == FIRMWARE_CODE).map(|()| 0)
}

pub fn verb_unlock_firmware(_: &[String], data: usize, args: &mut Args) -> Result<i32> {
    unlock_firmware(args, data == FIRMWARE_CODE).map(|()| 0)
}

/// The variables of SecureBoot in the order in which they are measured.
const SECUREBOOT_VARIABLES: [(&str, &str, IfMissing); 7] = [
    (EFI_VENDOR_GLOBAL_STR, "SecureBoot", IfMissing::Fail),
    (EFI_VENDOR_GLOBAL_STR, "PK", IfMissing::MeasureEmpty),
    (EFI_VENDOR_GLOBAL_STR, "KEK", IfMissing::MeasureEmpty),
    (EFI_VENDOR_DATABASE_STR, "db", IfMissing::MeasureEmpty),
    (EFI_VENDOR_DATABASE_STR, "dbx", IfMissing::MeasureEmpty),
    (EFI_VENDOR_DATABASE_STR, "dbt", IfMissing::Skip),
    (EFI_VENDOR_DATABASE_STR, "dbr", IfMissing::Skip),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum IfMissing {
    Fail,
    MeasureEmpty,
    Skip,
}

#[expect(clippy::expect_used, reason = "only called with constants")]
fn vendor_id(vendor: &str) -> Id128 {
    sd_id128_from_string(vendor).expect("one of our own constants")
}

/// UEFI_VARIABLE_DATA
fn variable_data(vendor: &str, name: &str, data: &[u8]) -> Vec<u8> {
    let name16 = utf8_to_utf16(name);
    let mut v = efi_id128_to_guid(vendor_id(vendor)).to_vec();
    v.extend((name16.len() as u64).to_le_bytes());
    v.extend((data.len() as u64).to_le_bytes());
    v.extend(name16.iter().flat_map(|c| c.to_le_bytes()));
    v.extend(data);
    v
}

/// Locks to the state of SecureBoot, as the EFI variables have it now.
pub fn lock_secureboot_policy(args: &Args) -> Result<()> {
    let mut records = Vec::new();
    for (vendor, name, if_missing) in SECUREBOOT_VARIABLES {
        let variable = format!("{name}-{vendor}");
        let data = match efi_get_variable(&variable) {
            Ok((_, data)) => data,
            Err(Errno::ENOENT) if if_missing == IfMissing::Skip => continue,
            Err(Errno::ENOENT) if if_missing == IfMissing::MeasureEmpty => {
                log_debug!(
                    "EFI variable {variable} is not set, synthesizing empty variable for measurement."
                );
                Vec::new()
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read EFI variable '{variable}'"
                ));
            }
        };
        let vdata = variable_data(vendor, name, &data);
        records.push(make_pcrlock_record(TPM2_PCR_SECURE_BOOT_POLICY, &vdata));
    }
    write_pcrlock(args, records, Some(PCRLOCK_SECUREBOOT_POLICY_PATH))
}

pub fn unlock_secureboot_policy(args: &Args) -> Result<()> {
    unlink_pcrlock(args, Some(PCRLOCK_SECUREBOOT_POLICY_PATH))
}

pub fn verb_lock_secureboot_policy(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    lock_secureboot_policy(args).map(|()| 0)
}

pub fn verb_unlock_secureboot_policy(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlock_secureboot_policy(args).map(|()| 0)
}

fn is_secureboot_event(record: &EventLogRecord, event_type: u32) -> bool {
    record.is_firmware_event(event_type)
        && record.pcr() == Some(TPM2_PCR_SECURE_BOOT_POLICY)
        && is_valid(record)
}

/// Which of `SECUREBOOT_VARIABLES` was measured
fn secureboot_variable(record: &EventLogRecord) -> Option<usize> {
    if !is_secureboot_event(record, EV_EFI_VARIABLE_DRIVER_CONFIG) {
        return None;
    }
    let (id, name) =
        event_log_record_parse_variable_data(&record.firmware.as_ref()?.payload).ok()?;
    SECUREBOOT_VARIABLES
        .iter()
        .position(|(vendor, n, _)| *n == name && vendor_id(vendor) == id)
}

/// Checks that the measurements into PCR 7 are complete and in the right order.
fn event_log_ensure_secureboot_consistency(el: &EventLog) -> Result<()> {
    let bad =
        |message: std::fmt::Arguments<'_>| Err(log_error_synthetic!(Errno::EBADMSG, "{message}"));
    let description = |r: &EventLogRecord| r.description.clone().unwrap_or_default();
    let mut found: [Option<&EventLogRecord>; SECUREBOOT_VARIABLES.len()] = Default::default();
    let mut authority = false;
    for record in &el.records {
        if is_secureboot_event(record, EV_EFI_VARIABLE_AUTHORITY) {
            authority = true;
            continue;
        }
        let Some(i) = secureboot_variable(record) else {
            continue;
        };
        if authority {
            return bad(format_args!(
                "SecureBoot authority before variable, refusing."
            ));
        }
        if found[i].is_some() {
            return bad(format_args!(
                "Duplicate '{}' record, refusing.",
                description(record)
            ));
        }
        if let Some(later) = found[i + 1..].iter().flatten().next() {
            return bad(format_args!(
                "'{}' record before '{}' record, refusing.",
                description(later),
                description(record)
            ));
        }
        found[i] = Some(record);
    }
    for ((_, name, if_missing), record) in SECUREBOOT_VARIABLES.iter().zip(found) {
        if *if_missing != IfMissing::Skip && record.is_none() {
            return bad(format_args!(
                "Required record '{name}' not found, refusing."
            ));
        }
    }
    Ok(())
}

/// Locks to the certificates that the firmware used so far to validate what it started. That adds little to the policy,
/// and is hard to predict, since the firmware of extension cards has a part in it.
pub fn lock_secureboot_authority(args: &Args) -> Result<()> {
    if !is_efi_secure_boot() {
        log_info!("SecureBoot disabled, not generating authority .pcrlock file.");
        return unlock_secureboot_authority(args);
    }
    let el = load_event_log(args)?;
    el.pcr_mask_checks_out(1 << TPM2_PCR_SECURE_BOOT_POLICY)?;
    event_log_ensure_secureboot_consistency(&el)?;
    let mut records = Vec::new();
    for record in el
        .records
        .iter()
        .filter(|r| is_secureboot_event(r, EV_EFI_VARIABLE_AUTHORITY))
    {
        log_debug!(
            "Locking down authority '{}'.",
            record.description.as_deref().unwrap_or("n/a")
        );
        records.push(record_from_log(record, TPM2_PCR_SECURE_BOOT_POLICY));
    }
    write_pcrlock(args, records, Some(PCRLOCK_SECUREBOOT_AUTHORITY_PATH))
}

pub fn unlock_secureboot_authority(args: &Args) -> Result<()> {
    unlink_pcrlock(args, Some(PCRLOCK_SECUREBOOT_AUTHORITY_PATH))
}

pub fn verb_lock_secureboot_authority(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    lock_secureboot_authority(args).map(|()| 0)
}

pub fn verb_unlock_secureboot_authority(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlock_secureboot_authority(args).map(|()| 0)
}

/// The disk that `path` is, or is on. If that is encrypted or alike, the disk below it.
fn whole_disk_of_path(path: &str) -> Result<Device> {
    let fd = nix::fcntl::open(path, OFlag::O_CLOEXEC | OFlag::O_PATH, Mode::empty())?;
    let st = fstat(&fd)?;
    let devnum = match st.st_mode & libc::S_IFMT {
        libc::S_IFBLK => st.st_rdev,
        libc::S_IFREG | libc::S_IFDIR => get_block_device_fd(fd.as_fd())?.ok_or(Errno::ENOTBLK)?,
        _ => return Err(Errno::ENOTBLK),
    };
    let disk = block_device_get_whole_disk(&Device::new_from_devnum('b', devnum)?)?;
    match block_get_originating(disk.devnum()?, false) {
        Err(Errno::ENOENT) => Ok(disk),
        r => block_device_get_whole_disk(&Device::new_from_devnum('b', r?)?),
    }
}

const GPT_HEADER_SIZE: usize = 92;
const GPT_PARTITION_ENTRY_SIZE: u64 = 128;

/// What the firmware measures of a GPT: the header, the number of partitions as 64 bits, and their entries.
fn gpt_measurement(fd: BorrowedFd<'_>) -> Result<Vec<u8>> {
    let bad =
        |message: std::fmt::Arguments<'_>| Err(log_error_synthetic!(Errno::EBADMSG, "{message}"));
    // Two of the largest sectors, as the header is in the second one.
    let mut h = [0; 2 * 4096];
    let n = pread(fd, &mut h, 0)
        .map_err(|e| log_error_errno!(e, "Failed to read GPT header of block device"))?;
    if n != h.len() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Short read trying to read GPT header."
        ));
    }
    let mut found = [512, 1024, 2048, 4096]
        .into_iter()
        .filter(|size| gpt_header_has_signature(&h[*size..]));
    let Some(sector) = found.next() else {
        return bad(format_args!(
            "Disk does not have GPT partition table, refusing."
        ));
    };
    if found.next().is_some() {
        return Err(log_error_synthetic!(
            Errno::ENOTUNIQ,
            "Disk has partition table for multiple sector sizes, refusing."
        ));
    }

    let p = &h[sector..];
    let (header_size, lba) = (le32(p, 12), le64(p, 72));
    let (n_members, member_size) = (u64::from(le32(p, 80)), u64::from(le32(p, 84)));
    if header_size as usize > sector {
        return bad(format_args!(
            "GPT header size over long ({header_size}), refusing."
        ));
    }
    let Some(start) = lba
        .checked_mul(sector as u64)
        .and_then(|s| i64::try_from(s).ok())
    else {
        return bad(format_args!(
            "Partition table start offset overflow, refusing."
        ));
    };
    if member_size < GPT_PARTITION_ENTRY_SIZE {
        return bad(format_args!("Partition entry size too short, refusing."));
    }
    let members_size = n_members * member_size;
    if members_size > 1024 * 1024 {
        return bad(format_args!("Partition table size too large, refusing."));
    }
    // Block devices may insist on whole sectors.
    let mut members = vec![0; (members_size as usize).next_multiple_of(sector)];
    let n = pread(fd, &mut members, start)
        .map_err(|e| log_error_errno!(e, "Failed to read GPT partition table entries"))?;
    if n != members.len() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Short read while reading GPT partition table entries."
        ));
    }
    let used: Vec<&[u8]> = members[..members_size as usize]
        .chunks_exact(member_size as usize)
        .filter(|entry| !memeqzero(&entry[..16]))
        .collect();
    let mut data = p[..GPT_HEADER_SIZE].to_vec();
    data.extend((used.len() as u64).to_le_bytes());
    data.extend(used.concat());
    Ok(data)
}

pub fn verb_lock_gpt(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let d = whole_disk_of_path(argv.get(1).map_or("/", String::as_str))
        .map_err(|e| log_error_errno!(e, "Failed to determine root block device"))?;
    let fd = d
        .open(OFlag::O_CLOEXEC | OFlag::O_RDONLY | OFlag::O_NOCTTY)
        .map_err(|e| log_error_errno!(e, "Failed to open root block device"))?;
    let record = make_pcrlock_record(TPM2_PCR_BOOT_LOADER_CONFIG, &gpt_measurement(fd.as_fd())?);
    write_pcrlock(args, vec![record], Some(PCRLOCK_GPT_PATH)).map(|()| 0)
}

pub fn verb_unlock_gpt(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlink_pcrlock(args, Some(PCRLOCK_GPT_PATH)).map(|()| 0)
}

fn acquire_stdin_pe_fd() -> Result<OwnedFd> {
    let too_large = || {
        log_error_synthetic!(
            Errno::EFBIG,
            "PE/UKI binary from stdin is larger than the maximum supported size of {}.",
            format_bytes(PCRLOCK_PE_INPUT_MAX)
        )
    };
    let stdin = stdin();
    let st = fstat(stdin.as_fd()).map_err(|e| log_error_errno!(e, "Failed to stat stdin"))?;
    if st.st_mode & libc::S_IFMT == libc::S_IFREG {
        if st.st_size as u64 > PCRLOCK_PE_INPUT_MAX {
            return Err(too_large());
        }
        return stdin
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| log_error_errno!(e, "Failed to duplicate stdin"));
    }

    // Reading a PE binary takes seeking.
    let td = var_tmp_dir()
        .map_err(|e| log_error_errno!(e, "Failed to determine temporary directory"))?;
    let fd = open_tmpfile_unlinkable(Some(&td), OFlag::O_RDWR | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create temporary file for PE binary"))?;
    let more = copy_bytes(
        stdin.as_fd(),
        fd.as_fd(),
        PCRLOCK_PE_INPUT_MAX + 1,
        CopyFlags::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to copy PE binary from stdin to temporary file"))?;
    if more { Err(too_large()) } else { Ok(fd) }
}

fn acquire_pe_fd(path: Option<&String>) -> Result<OwnedFd> {
    let Some(path) = path else {
        return acquire_stdin_pe_fd();
    };
    nix::fcntl::open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))
}

/// The Authenticode hash of a PE binary, with which the firmware measures what it starts.
fn pe_digests(fd: BorrowedFd<'_>) -> Result<Vec<Value>> {
    TPM2_HASH_ALGORITHMS
        .iter()
        .map(|alg| {
            let name = algorithm_name(*alg);
            let hash =
                pe_hash(fd, name).map_err(|e| log_error_errno!(e, "Failed to hash PE binary"))?;
            Ok(digest_json(*alg, &hash))
        })
        .collect()
}

pub fn verb_lock_pe(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let fd = acquire_pe_fd(argv.get(1))?;
    if args.pcr_mask == 0 {
        args.pcr_mask = 1 << TPM2_PCR_BOOT_LOADER_CODE;
    }
    let digests = pe_digests(fd.as_fd())?;
    let records = pcrs_in_mask(args.pcr_mask)
        .map(|pcr| record_json(pcr, digests.clone()))
        .collect();
    write_pcrlock(args, records, None).map(|()| 0)
}

/// Locks to a unified kernel image: as PE binary, and to its sections, which systemd-stub measures: first the name and
/// then the contents.
pub fn verb_lock_uki(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if args.pcr_mask != 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "PCR not configurable for UKI lock down."
        ));
    }
    let fd = acquire_pe_fd(argv.get(1))?;
    let mut records = vec![record_json(
        TPM2_PCR_BOOT_LOADER_CODE,
        pe_digests(fd.as_fd())?,
    )];
    let mut section_hashes = Vec::new();
    for alg in TPM2_HASH_ALGORITHMS {
        let name = algorithm_name(alg);
        let hashes = uki_hash(fd.as_fd(), name)
            .map_err(|e| log_error_errno!(e, "Failed to UKI hash PE binary"))?;
        section_hashes.push((alg, hashes));
    }
    for (i, section) in UNIFIED_SECTIONS
        .iter()
        .enumerate()
        .filter(|(i, _)| unified_section_measure(*i))
    {
        let digests: Vec<Value> = section_hashes
            .iter()
            .filter_map(|(alg, hashes)| Some(digest_json(*alg, hashes[i].as_ref()?)))
            .collect();
        if digests.is_empty() {
            continue;
        }
        let name = format!("{section}\0");
        records.push(make_pcrlock_record(TPM2_PCR_KERNEL_BOOT, name.as_bytes()));
        records.push(record_json(TPM2_PCR_KERNEL_BOOT, digests));
    }
    write_pcrlock(args, records, None).map(|()| 0)
}

pub fn verb_lock_machine_id(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let word = pcrextend_machine_id_word()?;
    let record = make_pcrlock_record(TPM2_PCR_SYSTEM_IDENTITY, word.as_bytes());
    write_pcrlock(args, vec![record], Some(PCRLOCK_MACHINE_ID_PATH)).map(|()| 0)
}

pub fn verb_unlock_machine_id(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlink_pcrlock(args, Some(PCRLOCK_MACHINE_ID_PATH)).map(|()| 0)
}

/// The .pcrlock file for a file system, named after its mount point like units are.
fn pcrlock_file_system_path(normalized_path: &str) -> String {
    match normalized_path.strip_prefix('/').filter(|p| !p.is_empty()) {
        None => PCRLOCK_ROOT_FILE_SYSTEM_PATH.into(),
        Some(p) => format!(
            "{PCRLOCK_FILE_SYSTEM_PATH_PREFIX}{}.pcrlock",
            unit_name_escape(p)
        ),
    }
}

pub fn verb_lock_file_system(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut paths = Vec::new();
    match argv.get(1) {
        Some(path) => paths.push(path.as_str()),
        None => {
            paths.push("/");
            let a = get_block_device("/")
                .map_err(|e| log_error_errno!(e, "Failed to get device of root file system"))?;
            let b = get_block_device("/var")
                .map_err(|e| log_error_errno!(e, "Failed to get device of /var/ file system"))?;
            if a != b {
                paths.push("/var");
            }
            enable_json_sse(args);
        }
    }
    for p in paths {
        let (word, normalized_path) = pcrextend_file_system_word(p)?;
        let record = make_pcrlock_record(TPM2_PCR_SYSTEM_IDENTITY, word.as_bytes());
        write_pcrlock(
            args,
            vec![record],
            Some(&pcrlock_file_system_path(&normalized_path)),
        )?;
    }
    Ok(0)
}

pub fn verb_unlock_file_system(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let paths = argv.get(1).map_or(vec!["/", "/var"], |p| vec![p]);
    for p in paths {
        let chased = chase(p, None, ChaseFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to normal path '{p}'"))?;
        unlink_pcrlock(args, Some(&pcrlock_file_system_path(&chased.path)))?;
    }
    Ok(0)
}

pub fn verb_lock_kernel_cmdline(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let cmdline = match argv.get(1) {
        None => proc_cmdline_bytes(),
        Some(p) if empty_or_dash(p) => {
            read_full_fd(stdin().as_fd(), None, None, ReadFullFileFlags::empty())
        }
        Some(p) => read_full_file(p),
    };
    let cmdline = cmdline
        .and_then(|c| {
            if c.contains(&0) {
                Err(Errno::EBADMSG)
            } else {
                Ok(c)
            }
        })
        .map_err(|e| log_error_errno!(e, "Failed to read cmdline"))?;
    let end = cmdline
        .iter()
        .rposition(|c| *c != b'\n')
        .map_or(0, |i| i + 1);
    // The kernel measures it as it got it: in UTF-16, with the NUL at its end. An overlong NUL ends it as well.
    let data: Vec<u8> = utf8_to_utf16(&cmdline[..end])
        .into_iter()
        .take_while(|c| *c != 0)
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let record = make_pcrlock_record(TPM2_PCR_KERNEL_INITRD, &data);
    write_pcrlock(args, vec![record], Some(PCRLOCK_KERNEL_CMDLINE_PATH)).map(|()| 0)
}

pub fn verb_unlock_kernel_cmdline(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlink_pcrlock(args, Some(PCRLOCK_KERNEL_CMDLINE_PATH)).map(|()| 0)
}

fn open_or_stdin(path: Option<&String>) -> Result<Box<dyn Read>> {
    match path {
        None => Ok(Box::new(stdin())),
        Some(p) => File::open(p)
            .map(|f| Box::new(f) as Box<dyn Read>)
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to open '{p}'")),
    }
}

pub fn verb_lock_kernel_initrd(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut f = open_or_stdin(argv.get(1))?;
    let records = make_pcrlock_record_from_stream(1 << TPM2_PCR_KERNEL_INITRD, &mut f)?;
    write_pcrlock(args, records, Some(PCRLOCK_KERNEL_INITRD_PATH)).map(|()| 0)
}

pub fn verb_unlock_kernel_initrd(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    unlink_pcrlock(args, Some(PCRLOCK_KERNEL_INITRD_PATH)).map(|()| 0)
}

pub fn verb_lock_raw(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if args.pcr_mask == 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No PCR specified, refusing."
        ));
    }
    let mut f = open_or_stdin(argv.get(1))?;
    let records = make_pcrlock_record_from_stream(args.pcr_mask, &mut f)?;
    write_pcrlock(args, records, None).map(|()| 0)
}

#[cfg(test)]
#[path = "tests/lock.rs"]
mod tests;
