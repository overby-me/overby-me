//! ConditionXYZ= and AssertXYZ= of units, and [Match] of network configuration.

use crate::apparmor_util::mac_apparmor_use;
use crate::architecture::{Architecture, native_architecture, uname_architecture};
use crate::battery_util::on_ac_power;
use crate::blockdev_util::path_is_encrypted;
use crate::build::PROJECT_VERSION;
use crate::capability_util::{capability_from_name, pidref_get_capability};
use crate::cgroup_util::{
    CGroupMask, cg_get_path, cg_mask_from_string, cg_mask_supported, cg_pid_get_path,
    cg_slice_to_path,
};
use crate::compare_operator::{
    COMPARE_OPERATOR_WITH_FNMATCH_CHARS, CompareOperator, CompareOperatorParseFlags,
    parse_compare_operator, test_order, version_or_fnmatch_compare,
};
use crate::confidential_virt::{ConfidentialVirtualization, detect_confidential_virtualization};
use crate::cpu_set_util::cpus_in_affinity_mask;
use crate::creds_util::{
    credential_name_valid, get_credentials_dir, get_encrypted_credentials_dir,
};
use crate::efi_loader::{efi_measured_os, efi_measured_uki};
use crate::efivars::{is_efi_boot, is_efi_secure_boot};
use crate::env_file::parse_env_file;
use crate::env_util::env_name_is_valid;
use crate::errno::{Errno, Result, strerror};
use crate::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use crate::fileio::{read_full_virtual_file, read_virtual_file, read_virtual_file_at};
use crate::fs_util::access_nofollow;
use crate::glob_util::{fnmatch, glob_exists};
use crate::hmac::hmac_sha256;
use crate::hostname_setup::gethostname_malloc;
use crate::hostname_util::{etc_machine_info, machine_tags_from_string};
use crate::id128::{
    Id128, id128_get_product, sd_id128_from_string, sd_id128_get_boot, sd_id128_get_machine,
};
use crate::ima_util::use_ima;
use crate::initrd_util::{in_first_boot, in_initrd};
use crate::libaudit_util::use_audit;
use crate::limits_util::physical_memory;
use crate::log::{LOG_DEBUG, LOG_WARNING};
use crate::mountpoint_util::path_is_mount_point_full;
use crate::os_util::parse_os_release;
use crate::parse_util::{
    LoadAvg, parse_boolean, parse_size, safe_atou, safe_atou64, store_loadavg_fixed_point,
};
use crate::path_util::{empty_or_root, filename_is_valid, path_is_absolute, path_join};
use crate::percent_util::{parse_permyriad, uint32_scale_from_permyriad};
use crate::pidref::pidref_set_self;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool, proc_cmdline_strv};
use crate::psi_util::{
    PressureType, ResourcePressure, is_pressure_supported, read_resource_pressure,
};
use crate::selinux_util::mac_selinux_use;
use crate::smack_util::mac_smack_use;
use crate::special::SPECIAL_INIT_SCOPE;
use crate::stat_util::{dir_is_empty, is_dir, is_socket, is_symlink, path_is_read_only_fs};
use crate::string_util::{
    WHITESPACE, delete_trailing_chars, in_set, isempty, skip_leading_chars, strnull, strstrip,
};
use crate::time::timespec_load_nsec;
use crate::tomoyo_util::mac_tomoyo_use;
use crate::tpm2_util::{Tpm2Support, tpm2_support_full};
use crate::uid_classification::uid_is_system;
use crate::user_util::{
    NOBODY_USER_NAME, UID_NOBODY, UserCredsFlags, get_user_creds_uid, getusername_malloc, in_gid,
    in_group, parse_gid, parse_uid,
};
use crate::virt::{Virtualization, detect_virtualization, has_cpu_with_flag, running_in_userns};
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, lstat, stat};
use nix::sys::utsname::uname;
use nix::unistd::{AccessFlags, access, geteuid, getuid};
use std::fmt;
use std::os::fd::AsFd;

macro_rules! condition_types {
    ($($variant:ident $name:literal;)*) => {
        string_table! {
            pub enum ConditionType { $($variant = concat!("Condition", $name)),* }
        }

        /// The name of the setting that asserts instead.
        pub fn assert_type_to_string(t: ConditionType) -> &'static str {
            match t { $(ConditionType::$variant => concat!("Assert", $name)),* }
        }
    };
}

condition_types! {
    Architecture "Architecture";
    Firmware "Firmware";
    Virtualization "Virtualization";
    Host "Host";
    Fraction "Fraction";
    KernelCommandLine "KernelCommandLine";
    Version "Version";
    Credential "Credential";
    Security "Security";
    Capability "Capability";
    AcPower "ACPower";
    Memory "Memory";
    Cpus "CPUs";
    Environment "Environment";
    CpuFeature "CPUFeature";
    OsRelease "OSRelease";
    MachineTag "MachineTag";
    MemoryPressure "MemoryPressure";
    CpuPressure "CPUPressure";
    IoPressure "IOPressure";
    NeedsUpdate "NeedsUpdate";
    FirstBoot "FirstBoot";
    PathExists "PathExists";
    PathExistsGlob "PathExistsGlob";
    PathIsDirectory "PathIsDirectory";
    PathIsSymbolicLink "PathIsSymbolicLink";
    PathIsMountPoint "PathIsMountPoint";
    PathIsReadWrite "PathIsReadWrite";
    PathIsEncrypted "PathIsEncrypted";
    PathIsSocket "PathIsSocket";
    DirectoryNotEmpty "DirectoryNotEmpty";
    FileNotEmpty "FileNotEmpty";
    FileIsExecutable "FileIsExecutable";
    User "User";
    Group "Group";
    ControlGroupController "ControlGroupController";
    KernelModuleLoaded "KernelModuleLoaded";
}

pub fn condition_type_to_string(t: ConditionType) -> &'static str {
    t.as_str()
}

pub fn condition_type_from_string(s: &str) -> Option<ConditionType> {
    // The former name.
    if s == "ConditionKernelVersion" {
        Some(ConditionType::Version)
    } else {
        ConditionType::from_string(s)
    }
}

pub fn assert_type_from_string(s: &str) -> Option<ConditionType> {
    // The former name.
    if s == "AssertKernelVersion" {
        return Some(ConditionType::Version);
    }
    ConditionType::ALL
        .iter()
        .copied()
        .find(|t| assert_type_to_string(*t) == s)
}

/// Whether the parameter is a path.
pub fn condition_takes_path(t: ConditionType) -> bool {
    use ConditionType as T;
    matches!(
        t,
        T::PathExists
            | T::PathExistsGlob
            | T::PathIsDirectory
            | T::PathIsSymbolicLink
            | T::PathIsMountPoint
            | T::PathIsReadWrite
            | T::PathIsEncrypted
            | T::PathIsSocket
            | T::DirectoryNotEmpty
            | T::FileNotEmpty
            | T::FileIsExecutable
            | T::NeedsUpdate
    )
}

string_table! {
    pub enum ConditionResult {
        Untested = "untested",
        Succeeded = "succeeded",
        Failed = "failed",
        Error = "error",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    pub condition_type: ConditionType,
    /// It is enough if one of these is true, `|` in the configuration.
    pub trigger: bool,
    /// `!` in the configuration.
    pub negate: bool,
    pub parameter: String,
    /// Of the last test.
    pub result: ConditionResult,
}

impl Condition {
    pub fn new(
        condition_type: ConditionType,
        parameter: &str,
        trigger: bool,
        negate: bool,
    ) -> Self {
        Self {
            condition_type,
            trigger,
            negate,
            parameter: parameter.into(),
            result: ConditionResult::Untested,
        }
    }
}

/// The setting without its name.
impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let trigger = if self.trigger { "|" } else { "" };
        let negate = if self.negate { "!" } else { "" };
        write!(f, "{trigger}{negate}{}", self.parameter)
    }
}

/// `to_string` is [`condition_type_to_string`] or [`assert_type_to_string`].
pub type ConditionToString = fn(ConditionType) -> &'static str;

pub fn condition_dump(
    c: &Condition,
    f: &mut dyn fmt::Write,
    prefix: &str,
    to_string: ConditionToString,
) -> fmt::Result {
    writeln!(
        f,
        "{prefix}\t{}: {c} {}",
        to_string(c.condition_type),
        c.result
    )
}

pub fn condition_dump_list(
    l: &[Condition],
    f: &mut dyn fmt::Write,
    prefix: &str,
    to_string: ConditionToString,
) -> fmt::Result {
    l.iter()
        .try_for_each(|c| condition_dump(c, f, prefix, to_string))
}

type ConditionTestFunc = fn(&Condition, &[String]) -> Result<bool>;

/// Whether one of the assignments is the parameter, or if that is only a name whether it is assigned.
fn has_assignment(l: &[String], parameter: &str) -> bool {
    let equal = parameter.contains('=');
    l.iter().any(|word| match word.strip_prefix(parameter) {
        Some(rest) => rest.is_empty() || (!equal && rest.starts_with('=')),
        None => false,
    })
}

fn condition_test_kernel_command_line(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(has_assignment(&proc_cmdline_strv()?, &c.parameter))
}

fn condition_test_credential(c: &Condition, _: &[String]) -> Result<bool> {
    // Only whether there is one, for now. The syntax would allow for looking at the contents.
    if !credential_name_valid(&c.parameter) {
        return Ok(false);
    }
    for dir in [get_credentials_dir, get_encrypted_credentials_dir] {
        let cd = match dir() {
            Err(Errno::ENXIO) => continue,
            r => r?,
        };
        match access_nofollow(&path_join(&[&cd, &c.parameter]), libc::F_OK) {
            Ok(()) => return Ok(true),
            Err(Errno::ENOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

fn unexpected_end(p: Option<&str>) -> Errno {
    crate::log_debug!("Unexpected end of expression: {}", strnull(p));
    Errno::EINVAL
}

/// The condition is a list of comparisons that all have to be true.
fn condition_test_version_cmp(condition: Option<&str>, ver: &str) -> Result<bool> {
    let mut p = condition;
    let mut first = true;
    let failed = |e: Errno, p: Option<&str>| {
        crate::log_debug_errno!(e, "Failed to parse condition string \"{}\"", strnull(p))
    };
    loop {
        let Some(mut word) =
            extract_first_word(&mut p, None, ExtractFlags::UNQUOTE).map_err(|e| failed(e, p))?
        else {
            return Ok(true);
        };
        let mut s = strstrip(&word);
        let flags =
            CompareOperatorParseFlags::ALLOW_FNMATCH | CompareOperatorParseFlags::EQUAL_BY_STRING;
        let operator =
            parse_compare_operator(&mut s, flags).unwrap_or(CompareOperator::FnmatchEqual);
        s = skip_leading_chars(s, WHITESPACE);
        if s.is_empty() {
            // For compatibility, allow whitespace between operator and value without quotes, but
            // only in the first expression.
            if !first {
                return Err(unexpected_end(p));
            }
            word = extract_first_word(&mut p, None, ExtractFlags::empty())
                .map_err(|e| failed(e, p))?
                .ok_or_else(|| unexpected_end(p))?;
            s = &word;
        }
        if !version_or_fnmatch_compare(operator, ver, s)? {
            return Ok(false);
        }
        first = false;
    }
}

fn libc_version() -> &'static str {
    // SAFETY: only returns the address of a constant.
    let version = unsafe { libc::gnu_get_libc_version() };
    // SAFETY: the constant is terminated, and the C library stays loaded.
    unsafe { std::ffi::CStr::from_ptr(version) }
        .to_str()
        .unwrap_or_default()
}

fn condition_test_version(c: &Condition, _: &[String]) -> Result<bool> {
    if c.parameter.is_empty() {
        return Ok(true);
    }
    let mut p = Some(c.parameter.as_str());
    let separators = format!("{COMPARE_OPERATOR_WITH_FNMATCH_CHARS}{WHITESPACE}");
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::RETAIN_SEPARATORS;
    let word = extract_first_word(&mut p, Some(&separators), flags).map_err(|e| {
        crate::log_debug_errno!(e, "Failed to parse compare predicate \"{}\"", strnull(p))
    })?;
    match word.as_deref() {
        None => {
            crate::log_debug!("Missing right operand in condition: {}", c.parameter);
            Err(Errno::EINVAL)
        }
        Some("systemd") => condition_test_version_cmp(p, &PROJECT_VERSION.to_string()),
        Some("glibc") => condition_test_version_cmp(p, libc_version()),
        word => {
            let release = uname()?.release().to_string_lossy().into_owned();
            condition_test_version_cmp(
                if word == Some("kernel") {
                    p
                } else {
                    Some(&c.parameter)
                },
                &release,
            )
        }
    }
}

fn condition_test_osrelease(c: &Condition, _: &[String]) -> Result<bool> {
    let bad_format = || {
        crate::log_debug!("Failed to parse parameter, key/value format expected.");
        Errno::EINVAL
    };
    let failed = |e: Errno| crate::log_debug_errno!(e, "Failed to parse parameter");

    let mut parameter = Some(c.parameter.as_str());
    while let Some(condition) =
        extract_first_word(&mut parameter, None, ExtractFlags::UNQUOTE).map_err(failed)?
    {
        let mut word = Some(condition.as_str());
        let separators = Some(COMPARE_OPERATOR_WITH_FNMATCH_CHARS);
        let key = extract_first_word(&mut word, separators, ExtractFlags::RETAIN_SEPARATORS)
            .map_err(failed)?;
        let (Some(key), Some(mut word)) = (
            key.filter(|k| env_name_is_valid(k)),
            word.filter(|w| !w.is_empty()),
        ) else {
            return Err(bad_format());
        };
        // os-release does not allow whitespace after the separator, and hence we do not either.
        let flags =
            CompareOperatorParseFlags::ALLOW_FNMATCH | CompareOperatorParseFlags::EQUAL_BY_STRING;
        let operator = parse_compare_operator(&mut word, flags)
            .filter(|_| !word.is_empty() && !in_set(WHITESPACE, word.as_bytes()[0]))
            .ok_or_else(bad_format)?;

        let [actual_value] = parse_os_release(None, [key.as_str()])
            .map_err(|e| crate::log_debug_errno!(e, "Failed to parse os-release"))?;
        // Missing and empty assignments are the same.
        if !version_or_fnmatch_compare(operator, &actual_value.unwrap_or_default(), word)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn condition_test_machine_tag(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(machine_has_tag(etc_machine_info(), &c.parameter))
}

fn machine_has_tag(machine_info: &str, pattern: &str) -> bool {
    let tags = match parse_env_file(machine_info, ["TAGS"]) {
        Ok([tags]) => tags.unwrap_or_default(),
        Err(Errno::ENOENT) => return false,
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read /etc/machine-info, ignoring");
            return false;
        }
    };
    match machine_tags_from_string(&tags, true) {
        Ok(l) => l.iter().any(|i| fnmatch(pattern, i, 0)),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse machine tags '{tags}', ignoring");
            false
        }
    }
}

/// Without an operator at least that much is asked for.
fn parse_quantity(parameter: &str) -> (CompareOperator, &str) {
    let mut p = parameter;
    let operator = parse_compare_operator(&mut p, CompareOperatorParseFlags::empty());
    (operator.unwrap_or(CompareOperator::GreaterOrEqual), p)
}

fn condition_test_memory(c: &Condition, _: &[String]) -> Result<bool> {
    let (operator, p) = parse_quantity(&c.parameter);
    let k = parse_size(p, 1024)
        .map_err(|e| crate::log_debug_errno!(e, "Failed to parse size '{p}'"))?;
    test_order(physical_memory().cmp(&k), operator)
}

fn condition_test_cpus(c: &Condition, _: &[String]) -> Result<bool> {
    let n = cpus_in_affinity_mask()
        .map_err(|e| crate::log_debug_errno!(e, "Failed to determine CPUs in affinity mask"))?;
    let (operator, p) = parse_quantity(&c.parameter);
    let k =
        safe_atou(p).map_err(|e| crate::log_debug_errno!(e, "Failed to parse number of CPUs"))?;
    test_order((n as u64).cmp(&k.into()), operator)
}

fn condition_test_user(c: &Condition, _: &[String]) -> Result<bool> {
    let ids = [getuid().as_raw(), geteuid().as_raw()];
    match c.parameter.as_str() {
        "root" => return Ok(ids.contains(&0)),
        NOBODY_USER_NAME => return Ok(ids.contains(&UID_NOBODY)),
        "@system" => return Ok(ids.into_iter().any(uid_is_system)),
        _ => {}
    }
    if let Ok(id) = parse_uid(&c.parameter) {
        return Ok(ids.contains(&id));
    }
    // PID 1 runs as root, which was looked at already, and must not do NSS lookups.
    if std::process::id() == 1 {
        return Ok(false);
    }
    if getusername_malloc() == c.parameter {
        return Ok(true);
    }
    Ok(
        get_user_creds_uid(&c.parameter, UserCredsFlags::ALLOW_MISSING)
            .is_ok_and(|(_, id)| ids.contains(&id)),
    )
}

fn condition_test_control_group_controller(c: &Condition, _: &[String]) -> Result<bool> {
    match c.parameter.as_str() {
        "v2" => return Ok(true),
        "v1" => return Ok(false),
        _ => {}
    }
    let system_mask = cg_mask_supported()
        .map_err(|e| crate::log_debug_errno!(e, "Failed to determine supported controllers"))?;
    match cg_mask_from_string(&c.parameter) {
        Ok(wanted_mask) if !wanted_mask.is_empty() => Ok(system_mask.contains(wanted_mask)),
        // Unknown controllers do not matter, not even besides valid ones, which goes unnoticed.
        _ => {
            crate::log_debug!("Failed to parse cgroup string: {}", c.parameter);
            Ok(true)
        }
    }
}

fn condition_test_group(c: &Condition, _: &[String]) -> Result<bool> {
    if let Ok(id) = parse_gid(&c.parameter) {
        return in_gid(id);
    }
    // PID 1 must not do NSS lookups.
    if std::process::id() == 1 {
        return Ok(c.parameter == "root");
    }
    Ok(in_group(&c.parameter) == Ok(true))
}

fn condition_test_virtualization(c: &Condition, _: &[String]) -> Result<bool> {
    if c.parameter == "private-users" {
        return running_in_userns();
    }
    let v = detect_virtualization()?;
    if let Ok(b) = parse_boolean(&c.parameter) {
        return Ok(b == (v != Virtualization::None));
    }
    Ok(match c.parameter.as_str() {
        "vm" => v.is_vm(),
        "container" => v.is_container(),
        id => v != Virtualization::None && id == v.as_str(),
    })
}

fn condition_test_architecture_parameter(parameter: &str) -> bool {
    let b = if parameter == "native" {
        Some(native_architecture())
    } else {
        Architecture::from_string(parameter)
    };
    b == Some(uname_architecture())
}

fn condition_test_architecture(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(condition_test_architecture_parameter(&c.parameter))
}

fn condition_test_firmware_devicetree_compatible(dtcarg: &str) -> bool {
    const DTCOMPAT_FILE: &str = "/proc/device-tree/compatible";
    let dtcompat = match read_full_virtual_file(DTCOMPAT_FILE) {
        Ok(d) => d,
        Err(e) => {
            if e != Errno::ENOENT {
                crate::log_debug_errno!(
                    e,
                    "Failed to open '{DTCOMPAT_FILE}', assuming machine is incompatible"
                );
            }
            return false;
        }
    };
    // One or more strings, each of them terminated.
    match dtcompat.last() {
        None => {
            crate::log_debug!("{DTCOMPAT_FILE} has zero length, assuming machine is incompatible");
            false
        }
        Some(0) => dtcompat
            .split(|b| *b == 0)
            .any(|s| !s.is_empty() && s == dtcarg.as_bytes()),
        Some(_) => {
            crate::log_debug!(
                "{DTCOMPAT_FILE} is in an unknown format, assuming machine is incompatible"
            );
            false
        }
    }
}

fn condition_test_firmware_smbios_field(expression: &str) -> Result<bool> {
    let mut p = Some(expression);
    let separators = Some(COMPARE_OPERATOR_WITH_FNMATCH_CHARS);
    let field = extract_first_word(&mut p, separators, ExtractFlags::RETAIN_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let field = delete_trailing_chars(&field, WHITESPACE);
    let mut rest = p.filter(|p| !p.is_empty()).ok_or(Errno::EINVAL)?;
    let flags =
        CompareOperatorParseFlags::ALLOW_FNMATCH | CompareOperatorParseFlags::EQUAL_BY_STRING;
    let operator = parse_compare_operator(&mut rest, flags).ok_or(Errno::EINVAL)?;

    p = Some(rest);
    let expected_value =
        extract_first_word(&mut p, None, ExtractFlags::UNQUOTE)?.ok_or(Errno::EINVAL)?;
    if !isempty(p) {
        return Err(Errno::EINVAL);
    }

    if !filename_is_valid(field) {
        crate::log_debug!("Invalid SMBIOS field name.");
        return Err(Errno::EINVAL);
    }
    let p = format!("/sys/class/dmi/id/{field}");
    let actual_value = match read_virtual_file(&p, None) {
        Ok((v, _)) => String::from_utf8_lossy(&v).into_owned(),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to read {p}");
            return if e == Errno::ENOENT {
                Ok(false)
            } else {
                Err(e)
            };
        }
    };
    version_or_fnmatch_compare(
        operator,
        delete_trailing_chars(&actual_value, WHITESPACE),
        &expected_value,
    )
}

fn condition_test_firmware(c: &Condition, _: &[String]) -> Result<bool> {
    let parameter = c.parameter.as_str();
    if parameter == "device-tree" {
        return Ok(
            match access("/sys/firmware/devicetree/", AccessFlags::F_OK) {
                Ok(()) => true,
                Err(e) => {
                    if e != Errno::ENOENT {
                        crate::log_debug_errno!(
                            e,
                            "Unexpected error when checking for /sys/firmware/devicetree/"
                        );
                    }
                    false
                }
            },
        );
    }
    if let Some(arg) = parameter.strip_prefix("device-tree-compatible(") {
        let Some(dtc_arg) = arg.strip_suffix(')') else {
            crate::log_debug!("Malformed ConditionFirmware={parameter}");
            return Ok(false);
        };
        return Ok(condition_test_firmware_devicetree_compatible(dtc_arg));
    }
    if parameter == "uefi" {
        return Ok(is_efi_boot());
    }
    if let Some(arg) = parameter.strip_prefix("smbios-field(") {
        let Some(smbios_arg) = arg.strip_suffix(')') else {
            crate::log_debug!("Malformed ConditionFirmware={parameter}.");
            return Err(Errno::EINVAL);
        };
        return condition_test_firmware_smbios_field(smbios_arg)
            .map_err(|e| crate::log_debug_errno!(e, "Malformed ConditionFirmware={parameter}"));
    }
    crate::log_debug!("Unsupported Firmware condition \"{parameter}\"");
    Ok(false)
}

fn condition_test_host(c: &Condition, _: &[String]) -> Result<bool> {
    if let Ok(x) = sd_id128_from_string(&c.parameter) {
        type GetId = fn() -> Result<Id128>;
        let ids: [(&str, GetId); 3] = [
            ("machine ID", sd_id128_get_machine),
            ("boot ID", sd_id128_get_boot),
            ("product UUID", id128_get_product),
        ];
        for (name, get_id) in ids {
            match get_id() {
                Ok(y) if x == y => return Ok(true),
                Ok(_) => {}
                Err(e) => {
                    crate::log_debug_errno!(e, "Failed to get {name}, ignoring");
                }
            }
        }
        // Some people set hostnames to UUIDs, so go on with that.
    }
    Ok(fnmatch(
        &c.parameter,
        &gethostname_malloc(),
        libc::FNM_CASEFOLD,
    ))
}

/// Maps a text to a value that is distributed uniformly. It is stable on a machine, but cannot be
/// predicted without knowing its ID, and different texts select independent subsets of machines.
fn condition_fraction_value(machine_id: Id128, text: &str) -> u32 {
    let res = hmac_sha256(machine_id.bytes, text);
    u32::from_le_bytes([res[0], res[1], res[2], res[3]])
}

/// `[TAG ]PERCENT` is true for about that share of all machines, for staged rollouts without any
/// coordination.
fn condition_test_fraction(c: &Condition, _: &[String]) -> Result<bool> {
    let parameter = &c.parameter;
    let mut p = Some(parameter.as_str());
    let failed =
        |e: Errno| crate::log_debug_errno!(e, "Failed to parse ConditionFraction={parameter}");

    let Some(first) = extract_first_word(&mut p, None, ExtractFlags::empty()).map_err(failed)?
    else {
        crate::log_debug!("ConditionFraction= value is empty.");
        return Err(Errno::EINVAL);
    };
    let second = extract_first_word(&mut p, None, ExtractFlags::empty()).map_err(failed)?;
    let (tag, percent) = match second {
        None => (String::new(), first),
        Some(second) if isempty(p) => (first, second),
        Some(_) => {
            crate::log_debug!("ConditionFraction={parameter} has trailing garbage.");
            return Err(Errno::EINVAL);
        }
    };
    let permyriad = parse_permyriad(&percent).map_err(|e| {
        crate::log_debug_errno!(
            e,
            "Failed to parse percentage in ConditionFraction={parameter}"
        )
    })?;
    if permyriad == 0 || permyriad >= 10000 {
        return Ok(permyriad != 0);
    }

    // The prefix keeps this apart from other uses of the machine ID.
    let text = format!("systemd-fraction-{tag}");
    let mid = sd_id128_get_machine().map_err(|e| {
        crate::log_debug_errno!(e, "Failed to get machine ID for ConditionFraction=")
    })?;
    Ok(condition_fraction_value(mid, &text) < uint32_scale_from_permyriad(permyriad))
}

fn condition_test_ac_power(c: &Condition, _: &[String]) -> Result<bool> {
    // If this cannot be determined, assume there is power.
    Ok(on_ac_power().unwrap_or(true) == parse_boolean(&c.parameter)?)
}

/// Whether the kernel has the subsystem and the firmware reports a device. The driver may not be
/// loaded yet when this is asked.
fn has_tpm2() -> bool {
    let wanted = Tpm2Support::SUBSYSTEM | Tpm2Support::FIRMWARE;
    tpm2_support_full(wanted).contains(wanted)
}

fn condition_test_security(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(match c.parameter.as_str() {
        "selinux" => mac_selinux_use(),
        "smack" => mac_smack_use(),
        "apparmor" => mac_apparmor_use(),
        "audit" => use_audit(),
        "ima" => use_ima(),
        "tomoyo" => mac_tomoyo_use(),
        "uefi-secureboot" => is_efi_secure_boot(),
        "tpm2" => has_tpm2(),
        "cvm" => detect_confidential_virtualization() != ConfidentialVirtualization::None,
        "measured-uki" => return efi_measured_uki(LOG_DEBUG),
        "measured-os" => return efi_measured_os(LOG_DEBUG),
        _ => false,
    })
}

fn condition_test_capability(c: &Condition, _: &[String]) -> Result<bool> {
    let value = capability_from_name(&c.parameter).map_err(|_e| Errno::EINVAL)?;
    let q = pidref_get_capability(&pidref_set_self()?)?;
    Ok(q.bounding & (1 << value) != 0)
}

fn condition_test_needs_update(c: &Condition, _: &[String]) -> Result<bool> {
    match proc_cmdline_get_bool("systemd.condition_needs_update", ProcCmdlineFlags::empty()) {
        Ok(Some(b)) => return Ok(b),
        Ok(None) => {}
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "Failed to parse systemd.condition_needs_update= kernel command line argument, ignoring"
            );
        }
    }
    if in_initrd() {
        crate::log_debug!("We are in an initrd, not doing any updates.");
        return Ok(false);
    }

    let parameter = &c.parameter;
    if !path_is_absolute(parameter) {
        crate::log_debug!(
            "Specified condition parameter '{parameter}' is not absolute, assuming an update is needed."
        );
        return Ok(true);
    }
    match path_is_read_only_fs(parameter) {
        Ok(true) => return Ok(false),
        Ok(false) => {}
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "Failed to determine if '{parameter}' is read-only, ignoring"
            );
        }
    }

    // From here on rather run too many update tools than too few.
    let p = format!("{parameter}/.updated");
    let other = match lstat(p.as_str()) {
        Ok(st) => st,
        Err(e) => {
            if e != Errno::ENOENT {
                crate::log_debug_errno!(e, "Failed to stat() '{p}', assuming an update is needed");
            }
            return Ok(true);
        }
    };
    let usr = match lstat("/usr/") {
        Ok(st) => st,
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to stat() /usr/, assuming an update is needed");
            return Ok(true);
        }
    };

    if usr.st_mtime != other.st_mtime {
        return Ok(usr.st_mtime > other.st_mtime);
    }
    // Zero nanoseconds of the file may mean that its file system does not store them, unless those
    // of /usr are zero, too, and hence not later.
    if usr.st_mtime_nsec == 0 || other.st_mtime_nsec > 0 {
        return Ok(usr.st_mtime_nsec > other.st_mtime_nsec);
    }

    let timestamp_str = match parse_env_file(&p, ["TIMESTAMP_NSEC"]) {
        Ok([v]) => v.unwrap_or_default(),
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse timestamp file '{p}', using mtime");
            return Ok(true);
        }
    };
    if timestamp_str.is_empty() {
        crate::log_debug!("No data in timestamp file '{p}', using mtime.");
        return Ok(true);
    }
    match safe_atou64(&timestamp_str) {
        Ok(timestamp) => {
            let mtime = libc::timespec {
                tv_sec: usr.st_mtime,
                tv_nsec: usr.st_mtime_nsec,
            };
            Ok(timespec_load_nsec(&mtime) > timestamp)
        }
        Err(e) => {
            crate::log_debug_errno!(
                e,
                "Failed to parse timestamp value '{timestamp_str}' in file '{p}', using mtime"
            );
            Ok(true)
        }
    }
}

fn condition_test_first_boot(c: &Condition, _: &[String]) -> Result<bool> {
    let b = parse_boolean(&c.parameter)?;
    Ok((in_first_boot() == Ok(true)) == b)
}

fn condition_test_environment(c: &Condition, env: &[String]) -> Result<bool> {
    Ok(has_assignment(env, &c.parameter))
}

fn condition_test_path_exists(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(access(c.parameter.as_str(), AccessFlags::F_OK).is_ok())
}

fn condition_test_path_exists_glob(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(glob_exists(&c.parameter) == Ok(true))
}

fn condition_test_path_is_directory(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(is_dir(&c.parameter, true) == Ok(true))
}

fn condition_test_path_is_symbolic_link(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(is_symlink(&c.parameter) == Ok(true))
}

fn condition_test_path_is_mount_point(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(path_is_mount_point_full(&c.parameter, None, libc::AT_SYMLINK_FOLLOW) == Ok(true))
}

fn condition_test_path_is_read_write(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(!matches!(
        path_is_read_only_fs(&c.parameter),
        Ok(true) | Err(Errno::ENOENT)
    ))
}

fn condition_test_cpufeature(c: &Condition, _: &[String]) -> Result<bool> {
    let feature = match c.parameter.split_once('.') {
        Some((cpu_arch, _)) if !condition_test_architecture_parameter(cpu_arch) => {
            return Ok(false);
        }
        Some((_, feature)) => feature,
        None => &c.parameter,
    };
    Ok(has_cpu_with_flag(&feature.to_ascii_lowercase()))
}

fn condition_test_path_is_encrypted(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(path_is_encrypted(&c.parameter).unwrap_or_else(|e| {
        if e != Errno::ENOENT {
            crate::log_debug_errno!(e, "Failed to determine if '{}' is encrypted", c.parameter);
        }
        false
    }))
}

fn condition_test_path_is_socket(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(is_socket(&c.parameter) == Ok(true))
}

fn condition_test_directory_not_empty(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(!matches!(
        dir_is_empty(&c.parameter, true),
        Ok(true) | Err(Errno::ENOENT | Errno::ENOTDIR)
    ))
}

fn condition_test_file_not_empty(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(stat(c.parameter.as_str())
        .is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_size > 0))
}

fn condition_test_file_is_executable(c: &Condition, _: &[String]) -> Result<bool> {
    Ok(stat(c.parameter.as_str())
        .is_ok_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_mode & 0o111 != 0))
}

/// `[SLICE:]VALUE[/TIMESPAN]`, by default for the whole system and the average of five minutes.
fn condition_test_psi(c: &Condition, _: &[String]) -> Result<bool> {
    if is_pressure_supported() == Ok(false) {
        crate::log_debug!("Pressure Stall Information (PSI) is not supported, skipping.");
        return Ok(true);
    }
    let parameter = &c.parameter;
    let failed =
        |e: Errno| crate::log_debug_errno!(e, "Failed to parse condition parameter {parameter}");
    let malformed = || {
        crate::log_debug!("Failed to parse condition parameter {parameter}.");
        Errno::EINVAL
    };

    let (pressure_type, required_mask) = match c.condition_type {
        ConditionType::MemoryPressure => ("memory", CGroupMask::MEMORY),
        ConditionType::CpuPressure => ("cpu", CGroupMask::CPU),
        _ => ("io", CGroupMask::IO),
    };

    let mut p = Some(parameter.as_str());
    let words = extract_many_words(&mut p, Some(":"), ExtractFlags::empty()).map_err(failed)?;
    let (value, pressure_path, preferred_pressure_type) = match words {
        [None, _] => return Err(failed(Errno::EINVAL)),
        [Some(first), None] => {
            // For the whole system "full" is reported for the CPU, but not defined.
            let preferred = if c.condition_type == ConditionType::CpuPressure {
                PressureType::Some
            } else {
                PressureType::Full
            };
            (first, format!("/proc/pressure/{pressure_type}"), preferred)
        }
        [Some(first), Some(second)] => {
            let slice = strstrip(&first);
            let mask = cg_mask_supported().map_err(|e| {
                crate::log_debug_errno!(e, "Failed to get supported cgroup controllers")
            })?;
            if !mask.contains(required_mask) {
                crate::log_debug!(
                    "Cgroup {pressure_type} controller not available, skipping PSI condition check."
                );
                return Ok(true);
            }
            let mut slice_path = cg_slice_to_path(slice).map_err(|e| {
                crate::log_debug_errno!(e, "Cannot determine slice \"{slice}\" cgroup path")
            })?;

            // For the manager of a user the slice is below its own cgroup.
            let root_scope = cg_pid_get_path(std::process::id() as libc::pid_t)
                .map_err(|e| crate::log_debug_errno!(e, "Failed to get root cgroup path"))?;
            let root_scope = root_scope
                .strip_suffix(&format!("/{SPECIAL_INIT_SCOPE}"))
                .unwrap_or(&root_scope);
            if !empty_or_root(Some(root_scope)) {
                slice_path = path_join(&[root_scope, &slice_path]);
            }
            (
                second,
                cg_get_path(&slice_path, Some(&format!("{pressure_type}.pressure"))),
                PressureType::Full,
            )
        }
    };

    let mut p = Some(value.as_str());
    let average: fn(&ResourcePressure) -> LoadAvg;
    let limit =
        match extract_many_words(&mut p, Some("/"), ExtractFlags::empty()).map_err(failed)? {
            [None, _] => return Err(failed(Errno::EINVAL)),
            [Some(third), None] => {
                average = |p| p.avg300;
                third
            }
            [Some(third), Some(fourth)] => {
                let timespan = skip_leading_chars(&fourth, WHITESPACE);
                average = if timespan.starts_with("10sec") {
                    |p| p.avg10
                } else if timespan.starts_with("1min") {
                    |p| p.avg60
                } else if timespan.starts_with("5min") {
                    |p| p.avg300
                } else {
                    return Err(malformed());
                };
                third
            }
        };
    let limit = parse_permyriad(strstrip(&limit)).map_err(|e| {
        crate::log_full_errno_field!(LOG_DEBUG, e, "Failed to parse permyriad: {parameter}")
    })? as u64;
    let limit = store_loadavg_fixed_point(limit / 100, limit % 100).map_err(|e| {
        crate::log_full_errno_field!(LOG_DEBUG, e, "Failed to parse loadavg: {parameter}")
    })?;

    let mut r = read_resource_pressure(&pressure_path, preferred_pressure_type);
    // "full" was added later for the CPU.
    if r == Err(Errno::ENODATA) && preferred_pressure_type == PressureType::Full {
        r = read_resource_pressure(&pressure_path, PressureType::Some);
    }
    match r {
        Ok(pressure) => Ok(average(&pressure) <= limit),
        // The cgroup does not exist, since /proc/pressure does.
        Err(Errno::ENOENT) => {
            crate::log_debug!("\"{pressure_path}\" not found, skipping PSI check.");
            Ok(true)
        }
        Err(e) => Err(crate::log_debug_errno!(
            e,
            "Error parsing pressure from {pressure_path}"
        )),
    }
}

/// Whether the module is loaded and its initialization complete.
fn condition_test_kernel_module_loaded(c: &Condition, _: &[String]) -> Result<bool> {
    let normalized = c.parameter.replace('-', "_");
    if !filename_is_valid(&normalized) {
        crate::log_debug!(
            "Kernel module name '{normalized}' is not valid, hence reporting it to not be loaded."
        );
        return Ok(false);
    }
    let p = path_join(&["/sys/module/", &normalized]);
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let dir_fd = match nix::fcntl::open(p.as_str(), flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(e @ Errno::ENOENT) => {
            crate::log_full_errno_field!(
                LOG_DEBUG,
                e,
                "'{p}/' does not exist, kernel module '{normalized}' not loaded."
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(crate::log_debug_errno!(
                e,
                "Failed to open directory '{p}/'"
            ));
        }
    };
    let initstate = match read_virtual_file_at(dir_fd.as_fd(), "initstate", None) {
        Ok((v, _)) => String::from_utf8_lossy(&v).into_owned(),
        Err(e @ Errno::ENOENT) => {
            crate::log_full_errno_field!(
                LOG_DEBUG,
                e,
                "'{p}/' exists but '{p}/initstate' does not, kernel module '{normalized}' is built-in, hence loaded."
            );
            return Ok(true);
        }
        Err(e) => return Err(crate::log_debug_errno!(e, "Failed to open '{p}/initstate'")),
    };
    let initstate = delete_trailing_chars(&initstate, WHITESPACE);
    if initstate != "live" {
        crate::log_debug!(
            "Kernel module '{normalized}' is reported as '{initstate}', hence not loaded."
        );
        return Ok(false);
    }
    crate::log_debug!("Kernel module '{normalized}' detected as loaded.");
    Ok(true)
}

fn condition_test_impl(c: &mut Condition, env: &[String], test: ConditionTestFunc) -> Result<bool> {
    let r = test(c, env).map(|b| b != c.negate);
    c.result = match r {
        Ok(true) => ConditionResult::Succeeded,
        Ok(false) => ConditionResult::Failed,
        Err(_) => ConditionResult::Error,
    };
    r
}

/// For the types that make sense in network configuration; `EINVAL` for others.
fn condition_test_net(c: &mut Condition, env: &[String]) -> Result<bool> {
    use ConditionType as T;
    let test = match c.condition_type {
        T::KernelCommandLine => condition_test_kernel_command_line,
        T::Version => condition_test_version,
        T::Credential => condition_test_credential,
        T::Virtualization => condition_test_virtualization,
        T::Host => condition_test_host,
        T::Architecture => condition_test_architecture,
        T::Firmware => condition_test_firmware,
        T::MachineTag => condition_test_machine_tag,
        _ => |_: &Condition, _: &[String]| Err(Errno::EINVAL),
    };
    condition_test_impl(c, env, test)
}

/// Tests the condition and remembers the result in it. `env` is what ConditionEnvironment= is about.
pub fn condition_test(c: &mut Condition, env: &[String]) -> Result<bool> {
    use ConditionType as T;
    let test = match c.condition_type {
        T::PathExists => condition_test_path_exists,
        T::PathExistsGlob => condition_test_path_exists_glob,
        T::PathIsDirectory => condition_test_path_is_directory,
        T::PathIsSymbolicLink => condition_test_path_is_symbolic_link,
        T::PathIsMountPoint => condition_test_path_is_mount_point,
        T::PathIsReadWrite => condition_test_path_is_read_write,
        T::PathIsEncrypted => condition_test_path_is_encrypted,
        T::PathIsSocket => condition_test_path_is_socket,
        T::DirectoryNotEmpty => condition_test_directory_not_empty,
        T::FileNotEmpty => condition_test_file_not_empty,
        T::FileIsExecutable => condition_test_file_is_executable,
        T::KernelCommandLine => condition_test_kernel_command_line,
        T::Version => condition_test_version,
        T::Credential => condition_test_credential,
        T::Virtualization => condition_test_virtualization,
        T::Security => condition_test_security,
        T::Capability => condition_test_capability,
        T::Host => condition_test_host,
        T::Fraction => condition_test_fraction,
        T::AcPower => condition_test_ac_power,
        T::Architecture => condition_test_architecture,
        T::Firmware => condition_test_firmware,
        T::NeedsUpdate => condition_test_needs_update,
        T::FirstBoot => condition_test_first_boot,
        T::User => condition_test_user,
        T::Group => condition_test_group,
        T::ControlGroupController => condition_test_control_group_controller,
        T::Cpus => condition_test_cpus,
        T::Memory => condition_test_memory,
        T::Environment => condition_test_environment,
        T::CpuFeature => condition_test_cpufeature,
        T::OsRelease => condition_test_osrelease,
        T::MachineTag => condition_test_machine_tag,
        T::MemoryPressure | T::CpuPressure | T::IoPressure => condition_test_psi,
        T::KernelModuleLoaded => condition_test_kernel_module_loaded,
    };
    condition_test_impl(c, env, test)
}

/// Gets level, error and the complete message, in which the error is described already.
pub type ConditionLogger<'a> = &'a mut dyn FnMut(i32, Option<Errno>, &str);

fn condition_test_list_impl(
    l: &mut [Condition],
    env: &[String],
    to_string: ConditionToString,
    mut logger: Option<ConditionLogger<'_>>,
    tester: fn(&mut Condition, &[String]) -> Result<bool>,
) -> Result<bool> {
    let (mut non_trigger_error, mut trigger_error) = (None, None);
    let (mut has_trigger, mut trigger_success) = (false, false);
    for c in l {
        has_trigger |= c.trigger;
        let r = tester(c, env);
        if let Some(logger) = &mut logger {
            let name = to_string(c.condition_type);
            match r {
                Ok(_) => logger(LOG_DEBUG, None, &format!("{name}={c} {}.", c.result)),
                Err(e) => {
                    let message =
                        format!("Couldn't determine result for {name}={c}: {}", strerror(e));
                    logger(LOG_WARNING, Some(e), &message);
                }
            }
        }
        match r {
            Err(e) if c.trigger => trigger_error = trigger_error.or(Some(e)),
            Err(e) => non_trigger_error = non_trigger_error.or(Some(e)),
            Ok(false) if !c.trigger => return Ok(false),
            Ok(b) => trigger_success |= c.trigger && b,
        }
    }
    let (error, result) = if !has_trigger || trigger_success {
        (non_trigger_error, true)
    } else {
        (trigger_error, false)
    };
    error.map_or(Ok(result), Err)
}

/// Whether all conditions apply that are no triggers, and one of the triggers if there are any. An
/// error counts only if the others do not settle the matter. Conditions that follow a failed one
/// are not tested.
pub fn condition_test_list(
    l: &mut [Condition],
    env: &[String],
    to_string: ConditionToString,
    logger: Option<ConditionLogger<'_>>,
) -> Result<bool> {
    condition_test_list_impl(l, env, to_string, logger, condition_test)
}

/// Like [`condition_test_list`], for the types that make sense in network configuration.
pub fn condition_test_list_net(
    l: &mut [Condition],
    env: &[String],
    to_string: ConditionToString,
    logger: Option<ConditionLogger<'_>>,
) -> bool {
    condition_test_list_impl(l, env, to_string, logger, condition_test_net) == Ok(true)
}

#[cfg(test)]
#[path = "tests/condition.rs"]
mod tests;
