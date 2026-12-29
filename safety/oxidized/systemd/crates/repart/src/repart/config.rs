//! The definition files, `repart.d/*.conf`.

use super::types::*;
use crate::arguments::arg;
use nix::unistd::geteuid;
use sd_basic::btrfs_util::BtrfsSubvolFlags;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::conf_parser::*;
use sd_basic::constants::conf_paths;
use sd_basic::copy::CopyFlags;
use sd_basic::env_util::secure_getenv;
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::gpt::*;
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING, SyntaxLocation};
use sd_basic::memory_util::Erased;
use sd_basic::mountpoint_util::fstype_is_ro;
use sd_basic::parse_helpers::{PathSimplifyWarnFlags, path_simplify_and_warn};
use sd_basic::parse_util::{parse_size, safe_atou, safe_atou64};
use sd_basic::path_util::{filename_is_valid, filename_part_is_valid, path_extract_filename};
use sd_basic::specifier::{specifier_printf, system_and_tmp_specifier_table};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, Result, conf_log, conf_log_errno, conf_log_errno_field, log_error_errno};
use sd_shared::cryptsetup_util::dlopen_cryptsetup;
use sd_shared::mkfs_util::mkfs_supports_root_option;
use sd_tpm2::tpm2_util::tpm2_parse_pcr_argument_append;

const PATH_MAX: usize = libc::PATH_MAX as usize;
const DM_NAME_LEN: usize = 128;

/// `log_syntax()` with an error that the message does not repeat. Evaluates to the error.
macro_rules! syntax_error {
    ($at:expr, $errno:expr, $($arg:tt)+) => {{
        conf_log!($at, LOG_ERR, $($arg)+);
        $errno
    }};
}

fn expand(text: &str, max_length: usize) -> Result<String> {
    specifier_printf(
        text,
        max_length,
        &system_and_tmp_specifier_table(),
        arg().root.as_deref(),
        &(),
    )
}

fn simplify(c: &ParseContext<'_>, path: &str) -> Result<String> {
    path_simplify_and_warn(path, PathSimplifyWarnFlags::CHECK_ABSOLUTE, c, c.lvalue)
}

fn config_parse_type(c: &ParseContext<'_>, type_: &mut GptPartitionType) -> Result<bool> {
    let t = gpt_partition_type_from_string(c.rvalue).inspect_err(|e| {
        conf_log_errno_field!(
            c,
            LOG_ERR,
            e,
            "Failed to parse partition type: {}",
            c.rvalue
        );
    })?;
    *type_ = match architecture() {
        Some(a) => gpt_partition_type_override_architecture(t, a),
        None => t,
    };
    Ok(true)
}

/// The empty label is a totally valid one, hence it does not reset the setting as usual.
fn config_parse_label(c: &ParseContext<'_>, label: &mut Option<String>) -> Result<bool> {
    let resolved = match expand(c.rvalue, GPT_LABEL_MAX) {
        Ok(r) => r,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to expand specifiers in Label=, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if !utf8_is_valid(&resolved) {
        conf_log!(
            c,
            LOG_WARNING,
            "Partition label not valid UTF-8, ignoring: {}",
            c.rvalue
        );
        return Ok(false);
    }
    if !gpt_partition_label_valid(&resolved) {
        conf_log!(
            c,
            LOG_WARNING,
            "Partition label too long for GPT table, ignoring: \"{resolved}\" (from \"{}\")",
            c.rvalue
        );
        return Ok(false);
    }
    *label = Some(resolved);
    Ok(true)
}

/// Like [`config_parse_label`], but the LUKS2 superblock limits it in bytes, not UTF-16 code units.
fn config_parse_volume_label(c: &ParseContext<'_>, label: &mut Option<String>) -> Result<bool> {
    let resolved = match expand(c.rvalue, LUKS2_LABEL_MAX) {
        Ok(r) => r,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to expand specifiers in {}=, or result too long for LUKS2 superblock, ignoring: {}",
                c.lvalue,
                c.rvalue
            );
            return Ok(false);
        }
    };
    let flags = StringSafeFlags::ALLOW_EMPTY
        | StringSafeFlags::ALLOW_BACKSLASHES
        | StringSafeFlags::ALLOW_QUOTES
        | StringSafeFlags::ALLOW_GLOBS;
    if !string_is_safe(&resolved, flags) {
        conf_log!(
            c,
            LOG_WARNING,
            "Volume label not valid UTF-8 or contains control characters, ignoring: \"{resolved}\" (from \"{}\")",
            c.rvalue
        );
        return Ok(false);
    }
    *label = Some(resolved);
    Ok(true)
}

fn config_parse_weight(c: &ParseContext<'_>, w: &mut u32) -> Result<bool> {
    let v = match safe_atou(c.rvalue) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse weight value, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    if v > 1000 * 1000 {
        conf_log!(
            c,
            LOG_WARNING,
            "Weight needs to be in range 0…10000000, ignoring: {v}"
        );
        return Ok(false);
    }
    *w = v;
    Ok(true)
}

/// The sign of `ltype` tells in which direction to round.
fn config_parse_size4096(c: &ParseContext<'_>, sz: &mut u64) -> Result<bool> {
    let parsed = parse_size(c.rvalue, 1024).inspect_err(|e| {
        conf_log_errno_field!(c, LOG_ERR, e, "Failed to parse size value: {}", c.rvalue);
    })?;
    *sz = match c.ltype {
        1.. => round_up_size(parsed, 4096),
        0 => parsed,
        _ => round_down_size(parsed, 4096),
    };
    if *sz != parsed {
        conf_log!(
            c,
            LOG_NOTICE,
            "Rounded {}= size {parsed} {} {}, a multiple of 4096.",
            c.lvalue,
            glyph(Glyph::ArrowRight),
            *sz
        );
    }
    Ok(true)
}

fn config_parse_block_size(c: &ParseContext<'_>, blksz: &mut u64) -> Result<bool> {
    let parsed = parse_size(c.rvalue, 1024).inspect_err(|e| {
        conf_log_errno_field!(c, LOG_ERR, e, "Failed to parse size value: {}", c.rvalue);
    })?;
    if !(512..=4096).contains(&parsed) {
        return Err(syntax_error!(
            c,
            Errno::EINVAL,
            "Value not between 512 and 4096: {}",
            c.rvalue
        ));
    }
    if !parsed.is_power_of_two() {
        return Err(syntax_error!(
            c,
            Errno::EINVAL,
            "Value not a power of 2: {}",
            c.rvalue
        ));
    }
    *blksz = parsed;
    Ok(true)
}

/// Without an upper limit: the logical sector sizes file systems support vary greatly.
fn config_parse_fs_sector_size(c: &ParseContext<'_>, fssecsz: &mut u64) -> Result<bool> {
    if c.rvalue.is_empty() {
        *fssecsz = u64::MAX;
        return Ok(true);
    }
    let parsed = parse_size(c.rvalue, 1024).inspect_err(|e| {
        conf_log_errno_field!(c, LOG_ERR, e, "Failed to parse size value: {}", c.rvalue);
    })?;
    if !parsed.is_power_of_two() {
        return Err(syntax_error!(
            c,
            Errno::EINVAL,
            "Value not a power of 2: {}",
            c.rvalue
        ));
    }
    *fssecsz = parsed;
    Ok(true)
}

fn config_parse_fstype(c: &ParseContext<'_>, fstype: &mut Option<String>) -> Result<bool> {
    let mut rvalue = c.rvalue.to_owned();
    if let Some(e) = secure_getenv("SYSTEMD_REPART_OVERRIDE_FSTYPE")
        && e != rvalue
    {
        conf_log!(
            c,
            LOG_NOTICE,
            "Overriding defined file system type '{rvalue}' with '{e}'."
        );
        rvalue = e;
    }
    if !filename_is_valid(&rvalue) {
        // Upstream says "refusing", and goes on.
        conf_log!(
            c,
            LOG_ERR,
            "File system type is not valid, refusing: {rvalue}"
        );
        return Ok(false);
    }
    *fstype = Some(rvalue);
    Ok(true)
}

fn config_parse_copy_files(c: &ParseContext<'_>, partition: &mut Partition) -> Result<bool> {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::DONT_COALESCE_SEPARATORS;
    let rvalue = c.rvalue;
    let mut p = Some(rvalue);

    let source = extract_first_word(&mut p, Some(":"), flags).inspect_err(|e| {
        conf_log_errno_field!(c, LOG_ERR, e, "Failed to extract source path: {rvalue}");
    })?;
    let Some(source) = source else {
        conf_log!(c, LOG_WARNING, "No argument specified: {rvalue}");
        return Ok(false);
    };
    // No target, then it's the same as the source
    let target = extract_first_word(&mut p, Some(":"), flags)
        .inspect_err(|e| {
            conf_log_errno_field!(c, LOG_ERR, e, "Failed to extract target path: {rvalue}");
        })?
        .unwrap_or_else(|| source.clone());
    let options = extract_first_word(&mut p, Some(":"), flags).inspect_err(|e| {
        conf_log_errno_field!(c, LOG_ERR, e, "Failed to extract options: {rvalue}");
    })?;
    if p.is_some_and(|p| !p.is_empty()) {
        return Err(syntax_error!(
            c,
            Errno::EINVAL,
            "Too many arguments: {rvalue}"
        ));
    }

    let mut copy_flags = CopyFlags::HOLES
        | CopyFlags::MERGE
        | CopyFlags::REPLACE
        | CopyFlags::SIGINT
        | CopyFlags::HARDLINKS
        | CopyFlags::ALL_XATTRS
        | CopyFlags::GRACEFUL_WARN
        | CopyFlags::TRUNCATE
        | CopyFlags::RESTORE_DIRECTORY_TIMESTAMPS;
    let mut opts = options.as_deref();
    loop {
        let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::UNESCAPE_SEPARATORS;
        let word = extract_first_word(&mut opts, Some(","), flags).inspect_err(|e| {
            conf_log_errno_field!(
                c,
                LOG_ERR,
                e,
                "Failed to parse CopyFile options: {}",
                options.as_deref().unwrap_or_default()
            );
        })?;
        let Some(word) = word else { break };
        if word.is_empty() {
            continue;
        }
        match word.strip_prefix("fsverity=") {
            Some("copy") => copy_flags |= CopyFlags::PRESERVE_FS_VERITY,
            Some("off") => copy_flags -= CopyFlags::PRESERVE_FS_VERITY,
            Some(_) => conf_log!(c, LOG_WARNING, "fsverity= expects either 'off' or 'copy'."),
            None => conf_log!(
                c,
                LOG_WARNING,
                "Encountered unknown option '{word}', ignoring."
            ),
        }
    }

    let source = match expand(&source, PATH_MAX - 1) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to expand specifiers in CopyFiles= source, ignoring: {rvalue}"
            );
            return Ok(false);
        }
    };
    let Ok(source) = simplify(c, &source) else {
        return Ok(false);
    };
    let Ok(target) = expand(&target, PATH_MAX - 1) else {
        // C prints the result here, which is not set.
        conf_log!(
            c,
            LOG_WARNING,
            "Failed to expand specifiers in CopyFiles= target, ignoring: (null)"
        );
        return Ok(false);
    };
    let Ok(target) = simplify(c, &target) else {
        return Ok(false);
    };

    partition.copy_files.push(CopyFiles {
        source,
        target,
        flags: copy_flags,
    });
    Ok(true)
}

fn config_parse_exclude_files(
    c: &ParseContext<'_>,
    exclude_files: &mut Vec<String>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        exclude_files.clear();
        return Ok(true);
    }
    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::UNQUOTE) {
            Ok(Some(word)) => word,
            Ok(None) => return Ok(true),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Invalid syntax, ignoring: {}",
                    p.unwrap_or("(null)")
                );
                return Ok(false);
            }
        };
        let resolved = match expand(&word, PATH_MAX - 1) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to expand specifiers in {} path, ignoring: {word}",
                    c.lvalue
                );
                return Ok(false);
            }
        };
        let flags =
            PathSimplifyWarnFlags::CHECK_ABSOLUTE | PathSimplifyWarnFlags::KEEP_TRAILING_SLASH;
        match path_simplify_and_warn(&resolved, flags, c, c.lvalue) {
            Ok(resolved) => exclude_files.push(resolved),
            Err(_) => return Ok(false),
        }
    }
}

fn config_parse_copy_blocks(c: &ParseContext<'_>, partition: &mut Partition) -> Result<bool> {
    if c.rvalue.is_empty() {
        partition.copy_blocks_path = None;
        partition.copy_blocks_auto = false;
        return Ok(true);
    }
    if c.rvalue == "auto" {
        partition.copy_blocks_path = None;
        partition.copy_blocks_auto = true;
        partition.copy_blocks_root = arg().root.clone();
        return Ok(true);
    }
    let d = match expand(c.rvalue, PATH_MAX - 1) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to expand specifiers in CopyBlocks= source path, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let Ok(d) = simplify(c, &d) else {
        return Ok(false);
    };
    partition.copy_blocks_path = Some(d);
    partition.copy_blocks_auto = false;
    partition.copy_blocks_root = arg().root.clone();
    Ok(true)
}

/// The words of a list, whose syntax errors end it with a warning.
fn next_word(c: &ParseContext<'_>, p: &mut Option<&str>) -> Option<String> {
    extract_first_word(p, None, ExtractFlags::UNQUOTE).unwrap_or_else(|e| {
        conf_log_errno_field!(c, LOG_WARNING, e, "Invalid syntax, ignoring: {}", c.rvalue);
        None
    })
}

fn config_parse_make_dirs(c: &ParseContext<'_>, sv: &mut Vec<String>) -> Result<bool> {
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p) {
        let d = match expand(&word, PATH_MAX - 1) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to expand specifiers in MakeDirectories= parameter, ignoring: {word}"
                );
                continue;
            }
        };
        if let Ok(d) = simplify(c, &d)
            && !sv.contains(&d)
        {
            sv.push(d);
        }
    }
    Ok(true)
}

/// The words of a pair separated by a colon, `Err` after a warning.
fn split_pair(c: &ParseContext<'_>, word: &str) -> Result<[Option<String>; 2]> {
    let mut q = Some(word);
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::DONT_COALESCE_SEPARATORS;
    extract_many_words::<2>(&mut q, Some(":"), flags).inspect_err(|e| {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            e,
            "Invalid syntax, ignoring: {}",
            q.unwrap_or("(null)")
        );
    })
}

fn config_parse_make_symlinks(
    c: &ParseContext<'_>,
    sv: &mut Vec<(String, String)>,
) -> Result<bool> {
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p) {
        let (source, target) = match split_pair(c, &word) {
            Ok([Some(source), Some(target)]) => (source, target),
            Ok(_) => {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Missing source or target in {}, ignoring",
                    c.rvalue
                );
                continue;
            }
            Err(_) => continue,
        };
        let resolved_source = match expand(&source, PATH_MAX - 1) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to expand specifiers in MakeSymlinks= source, ignoring: {source}"
                );
                continue;
            }
        };
        let Ok(resolved_source) = simplify(c, &resolved_source) else {
            continue;
        };
        // Not simplified: relative components are to be preserved.
        let resolved_target = match expand(&target, PATH_MAX - 1) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to expand specifiers in MakeSymlinks= target, ignoring: {target}"
                );
                continue;
            }
        };
        sv.push((resolved_source, resolved_target));
    }
    Ok(true)
}

/// `EBADRQC` for an unknown flag.
pub fn subvolume_flags_from_string(s: &str) -> Result<BtrfsSubvolFlags> {
    let mut flags = BtrfsSubvolFlags::empty();
    let mut p = Some(s);
    while let Some(f) =
        extract_first_word(&mut p, Some(","), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        flags |= match f.as_str() {
            "ro" => BtrfsSubvolFlags::RO,
            "nodatacow" => BtrfsSubvolFlags::NODATACOW,
            _ => return Err(Errno::EBADRQC),
        };
    }
    Ok(flags)
}

fn config_parse_subvolumes(
    c: &ParseContext<'_>,
    subvolumes: &mut indexmap::IndexMap<String, BtrfsSubvolFlags>,
) -> Result<bool> {
    let mut p = Some(c.rvalue);
    while let Some(word) = next_word(c, &mut p) {
        let Ok([path, f]) = split_pair(c, &word) else {
            continue;
        };
        let path = path.unwrap_or_default();
        let d = match expand(&path, PATH_MAX - 1) {
            Ok(v) => v,
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to expand specifiers in Subvolumes= parameter, ignoring: {path}"
                );
                continue;
            }
        };
        let Ok(d) = simplify(c, &d) else { continue };
        let flags = subvolumes.entry(d).or_default();
        if let Some(f) = f {
            match subvolume_flags_from_string(&f) {
                Ok(new) => *flags = new,
                Err(Errno::EBADRQC) => conf_log!(
                    c,
                    LOG_WARNING,
                    "Unknown subvolume flag in subvolume, ignoring: {f}"
                ),
                Err(e) => {
                    conf_log_errno_field!(
                        c,
                        LOG_WARNING,
                        e,
                        "Failed to parse subvolume flags, ignoring: {f}"
                    );
                }
            }
        }
    }
    Ok(true)
}

fn config_parse_default_subvolume(
    c: &ParseContext<'_>,
    subvol: &mut Option<String>,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        *subvol = None;
        return Ok(true);
    }
    let p = match expand(c.rvalue, PATH_MAX - 1) {
        Ok(v) => v,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to expand specifiers in DefaultSubvolume= parameter, ignoring: {}",
                c.rvalue
            );
            return Ok(false);
        }
    };
    let Ok(p) = simplify(c, &p) else {
        return Ok(false);
    };
    *subvol = Some(p);
    Ok(true)
}

fn config_parse_gpt_flags(c: &ParseContext<'_>, gpt_flags: &mut u64) -> Result<bool> {
    match safe_atou64(c.rvalue) {
        Ok(flags) => {
            *gpt_flags = flags;
            Ok(true)
        }
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to parse Flags= value, ignoring: {}",
                c.rvalue
            );
            Ok(false)
        }
    }
}

fn config_parse_uuid(c: &ParseContext<'_>, partition: &mut Partition) -> Result<bool> {
    let (uuid, is_set) = match c.rvalue {
        "" => (Id128::NULL, false),
        "null" => (Id128::NULL, true),
        s => match sd_id128_from_string(s) {
            Ok(id) => (id, true),
            Err(e) => {
                conf_log_errno_field!(
                    c,
                    LOG_WARNING,
                    e,
                    "Failed to parse 128-bit ID/UUID, ignoring: {s}"
                );
                return Ok(false);
            }
        },
    };
    (partition.new_uuid, partition.new_uuid_is_set) = (uuid, is_set);
    Ok(true)
}

/// The words of a setting that are separated by colons, the first of which has to be there. `None`
/// after a warning.
fn split_colons<const N: usize>(c: &ParseContext<'_>) -> Option<[Option<String>; N]> {
    let (lvalue, rvalue) = (c.lvalue, c.rvalue);
    let mut q = Some(rvalue);
    let flags =
        ExtractFlags::CUNESCAPE | ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::UNQUOTE;
    let r = extract_many_words::<N>(&mut q, Some(":"), flags);
    let Ok(words) = r else {
        conf_log_errno_field!(
            c,
            LOG_WARNING,
            r,
            "Invalid syntax in {lvalue}=, ignoring: {rvalue}"
        );
        return None;
    };
    if words[0].is_none() {
        conf_log!(
            c,
            LOG_WARNING,
            "Too few arguments in {lvalue}=, ignoring: {rvalue}"
        );
        return None;
    }
    if q.is_some_and(|q| !q.is_empty()) {
        conf_log!(
            c,
            LOG_WARNING,
            "Too many arguments in {lvalue}=, ignoring: {rvalue}"
        );
        return None;
    }
    Some(words)
}

fn config_parse_mountpoint(c: &ParseContext<'_>, p: &mut Partition) -> Result<bool> {
    if c.rvalue.is_empty() {
        p.mountpoints.clear();
        return Ok(true);
    }
    let Some([Some(where_), options]) = split_colons::<2>(c) else {
        return Ok(false);
    };
    let Ok(where_) = simplify(c, &where_) else {
        return Ok(false);
    };
    p.mountpoints.push(PartitionMountPoint { where_, options });
    Ok(true)
}

fn config_parse_encrypted_volume(c: &ParseContext<'_>, p: &mut Partition) -> Result<bool> {
    if c.rvalue.is_empty() {
        p.encrypted_volume = None;
        return Ok(true);
    }
    let Some([volume, keyfile, options, extra]) = split_colons::<4>(c) else {
        return Ok(false);
    };
    let volume = volume.filter(|v| !v.is_empty());
    if let Some(volume) = &volume
        && !filename_is_valid(volume)
    {
        conf_log!(
            c,
            LOG_WARNING,
            "Volume name {volume} is not valid, ignoring"
        );
        return Ok(false);
    }

    let mut fixate_volume_key = false;
    let mut e = extra.as_deref();
    loop {
        let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::UNESCAPE_SEPARATORS;
        match extract_first_word(&mut e, Some(","), flags) {
            Ok(None) => break,
            Ok(Some(word)) if word == "fixate-volume-key" => fixate_volume_key = true,
            Ok(Some(word)) => conf_log!(c, LOG_WARNING, "Unknown extra option '{word}', ignoring"),
            Err(_) => {
                // C prints the word here, which is not set.
                conf_log!(
                    c,
                    LOG_WARNING,
                    "Failed to parse extra options '(null)', ignoring"
                );
                break;
            }
        }
    }

    p.encrypted_volume = Some(PartitionEncryptedVolume {
        name: volume,
        keyfile,
        options,
        fixate_volume_key,
    });
    Ok(true)
}

fn config_parse_tpm2_pcrs(c: &ParseContext<'_>, partition: &mut Partition) -> Result<bool> {
    if c.rvalue.is_empty() {
        partition.tpm2_hash_pcr_values.clear();
        return Ok(true);
    }
    tpm2_parse_pcr_argument_append(c.rvalue, &mut partition.tpm2_hash_pcr_values).map(|_| true)
}

pub fn parse_key_file(filename: &str) -> Result<Erased> {
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET;
    read_full_file_full(AT_FDCWD, filename, None, None, flags, None)
        .map(Erased::from)
        .map_err(|e| log_error_errno!(e, "Failed to read key file '{filename}'"))
}

fn config_parse_key_file(c: &ParseContext<'_>, partition: &mut Partition) -> Result<bool> {
    partition.key = if c.rvalue.is_empty() {
        Erased::default()
    } else {
        parse_key_file(c.rvalue)?
    };
    Ok(true)
}

sd_basic::config_items! {
    fn partition_lookup(p: &mut Partition) {
        "Partition.Type": config_parse_type => p.type_;
        "Partition.Label": config_parse_label => p.new_label;
        "Partition.VolumeLabel": config_parse_volume_label => p.new_volume_label;
        "Partition.UUID": config_parse_uuid;
        "Partition.Priority": config_parse_int32 => p.priority;
        "Partition.Weight": config_parse_weight => p.weight;
        "Partition.PaddingWeight": config_parse_weight => p.padding_weight;
        "Partition.SizeMinBytes": config_parse_size4096, 1 => p.size_min;
        "Partition.SizeMaxBytes": config_parse_size4096, -1 => p.size_max;
        "Partition.PaddingMinBytes": config_parse_size4096, 1 => p.padding_min;
        "Partition.PaddingMaxBytes": config_parse_size4096, -1 => p.padding_max;
        "Partition.FactoryReset": config_parse_bool => p.factory_reset;
        "Partition.CopyBlocks": config_parse_copy_blocks;
        "Partition.Format": config_parse_fstype => p.format;
        "Partition.CopyFiles": config_parse_copy_files;
        "Partition.ExcludeFiles": config_parse_exclude_files => p.exclude_files_source;
        "Partition.ExcludeFilesTarget": config_parse_exclude_files => p.exclude_files_target;
        "Partition.MakeDirectories": config_parse_make_dirs => p.make_directories;
        "Partition.MakeSymlinks": config_parse_make_symlinks => p.make_symlinks;
        "Partition.Encrypt": |c, p| config_parse_enum_with_default(
            c, &mut p.encrypt, |s| EncryptMode::from_string_with_boolean(s, EncryptMode::KeyFile), EncryptMode::Off);
        "Partition.Verity": |c, p| config_parse_enum_with_default(c, &mut p.verity, VerityMode::from_string, VerityMode::Off);
        "Partition.VerityMatchKey": config_parse_string => p.verity_match_key;
        "Partition.Flags": config_parse_gpt_flags => p.gpt_flags;
        "Partition.ReadOnly": config_parse_tristate => p.read_only;
        "Partition.NoAuto": config_parse_tristate => p.no_auto;
        "Partition.GrowFileSystem": config_parse_tristate => p.growfs;
        "Partition.SplitName": config_parse_string => p.split_name_format;
        "Partition.Minimize": |c, p| config_parse_enum_with_default(
            c, &mut p.minimize, |s| MinimizeMode::from_string_with_boolean(s, MinimizeMode::Best), MinimizeMode::Off);
        "Partition.Subvolumes": config_parse_subvolumes => p.subvolumes;
        "Partition.DefaultSubvolume": config_parse_default_subvolume => p.default_subvolume;
        "Partition.VerityDataBlockSizeBytes": config_parse_block_size => p.verity_data_block_size;
        "Partition.VerityHashBlockSizeBytes": config_parse_block_size => p.verity_hash_block_size;
        "Partition.MountPoint": config_parse_mountpoint;
        "Partition.EncryptedVolume": config_parse_encrypted_volume;
        "Partition.TPM2PCRs": config_parse_tpm2_pcrs;
        "Partition.KeyFile": config_parse_key_file;
        "Partition.Integrity": |c, p| config_parse_enum_with_default(
            c, &mut p.integrity, |s| IntegrityMode::from_string_with_boolean(s, IntegrityMode::Inline), IntegrityMode::Off);
        "Partition.IntegrityAlgorithm": |c, p| config_parse_enum_with_default(
            c, &mut p.integrity_alg, IntegrityAlg::from_string, IntegrityAlg::HmacSha256);
        "Partition.EncryptKDF": |c, p| config_parse_enum_with_default(
            c, &mut p.encrypt_kdf, |s| EncryptKDF::from_string(s).map(Some), None);
        "Partition.Compression": config_parse_string, ConfigParseStringFlags::SAFE_AND_ASCII.bits() => p.compression;
        "Partition.CompressionLevel": config_parse_string, ConfigParseStringFlags::SAFE_AND_ASCII.bits() => p.compression_level;
        "Partition.SupplementFor": config_parse_string => p.supplement_for_name;
        "Partition.AddValidateFS": config_parse_tristate => p.add_validatefs;
        "Partition.FileSystemSectorSize": config_parse_fs_sector_size => p.fs_sector_size;
        "Partition.Discard": config_parse_tristate => p.discard;
        "Partition.BlockDeviceReplace": config_parse_path => p.block_device_replace;
        "Partition.VolumeName": config_parse_string, ConfigParseStringFlags::SAFE.bits() => p.volume_name;
    }
}

/// Complaints about a definition as a whole name its first line.
fn at(path: &str) -> SyntaxLocation<'_> {
    SyntaxLocation {
        unit: None,
        config_file: Some(path),
        config_line: 1,
    }
}

fn partition_finalize_fstype(p: &mut Partition, path: &str) {
    if !p.type_.has_filesystem() {
        return;
    }
    let Some(designator) = p.type_.designator else {
        return;
    };
    let suffix = designator.as_str().to_ascii_uppercase().replace('-', "_");
    let Some(v) = secure_getenv(&format!("SYSTEMD_REPART_OVERRIDE_FSTYPE_{suffix}")) else {
        return;
    };
    if p.format.as_deref() == Some(&v) {
        return;
    }
    conf_log!(
        at(path),
        LOG_NOTICE,
        "Overriding defined file system type '{}' for '{designator}' partition with '{v}'.",
        p.format.as_deref().unwrap_or("(null)")
    );
    p.format = Some(v);
}

impl Partition {
    /// `partition_add_validatefs()`
    pub fn adds_validatefs(&self) -> bool {
        self.add_validatefs.unwrap_or_else(|| {
            self.format
                .as_deref()
                .is_some_and(|f| !matches!(f, "swap" | "vfat"))
        })
    }

    /// `partition_needs_populate()` without the part about supplements, for which see
    /// [`Context::partition_needs_populate`].
    fn needs_populate_itself(&self) -> bool {
        !self.copy_files.is_empty()
            || !self.make_directories.is_empty()
            || !self.make_symlinks.is_empty()
            || self.adds_validatefs()
    }

    fn copies_blocks(&self) -> bool {
        self.copy_blocks_path.is_some() || self.copy_blocks_auto
    }
}

/// Checks a definition, and fills in what follows from its settings.
#[expect(
    clippy::too_many_lines,
    reason = "a list of independent checks, in the order in which upstream reports them"
)]
fn partition_verify_definition(p: &mut Partition, path: &str) -> Result {
    macro_rules! refuse {
        ($($arg:tt)+) => { return Err(syntax_error!(at(path), Errno::EINVAL, $($arg)+)) };
    }
    use PartitionDesignator as D;
    let encrypted = p.encrypt != EncryptMode::Off;

    if p.size_min != u64::MAX && p.size_max != u64::MAX && p.size_min > p.size_max {
        refuse!("SizeMinBytes= larger than SizeMaxBytes=, refusing.");
    }
    if p.padding_min != u64::MAX && p.padding_max != u64::MAX && p.padding_min > p.padding_max {
        refuse!("PaddingMinBytes= larger than PaddingMaxBytes=, refusing.");
    }
    if p.type_.uuid.is_null() {
        refuse!("Type= not defined, refusing.");
    }
    if p.copies_blocks() && (p.format.is_some() || p.needs_populate_itself()) {
        refuse!(
            "Format=/CopyFiles=/MakeDirectories=/MakeSymlinks= and CopyBlocks= cannot be combined, refusing."
        );
    }
    if p.block_device_replace.is_some() && (p.format.is_some() || p.needs_populate_itself()) {
        refuse!(
            "Format=/CopyFiles=/MakeDirectories=/MakeSymlinks= and BlockDeviceReplace= cannot be combined, refusing."
        );
    }
    if p.copies_blocks() && p.block_device_replace.is_some() {
        refuse!("CopyBlocks= and BlockDeviceReplace= cannot be combined, refusing.");
    }
    if p.block_device_replace.is_some() && arg().offline == Some(true) {
        refuse!("BlockDeviceReplace= is incompatible with --offline=yes, refusing.");
    }
    if let Some(name) = &p.volume_name {
        if !filename_is_valid(name) {
            refuse!("VolumeName= has an invalid filename value, refusing.");
        }
        if name.len() > DM_NAME_LEN - 1 {
            refuse!("VolumeName= is too long, refusing.");
        }
        if !encrypted {
            refuse!("VolumeName= requires Encrypt= to be enabled, refusing.");
        }
        if p.block_device_replace.is_none() {
            refuse!("VolumeName= requires BlockDeviceReplace= to be set, refusing.");
        }
    }
    if p.needs_populate_itself() && p.format.as_deref() == Some("swap") {
        refuse!(
            "Format=swap and CopyFiles=/MakeDirectories=/MakeSymlinks= cannot be combined, refusing."
        );
    }

    if p.format.is_none() {
        if p.type_.designator == Some(D::Swap) {
            p.format = Some("swap".into());
        } else if p.needs_populate_itself()
            || (encrypted && !p.copies_blocks() && p.block_device_replace.is_none())
        {
            let vfat = matches!(p.type_.designator, Some(D::Esp | D::Xbootldr));
            p.format = Some(if vfat { "vfat" } else { "ext4" }.into());
        }
    }
    if p.format.as_deref() == Some("empty") {
        p.format = None;
        if p.no_auto.is_none() && p.type_.knows_no_auto() {
            p.no_auto = Some(true);
        }
        p.new_label.get_or_insert_with(|| "_empty".into());
    }

    if p.minimize != MinimizeMode::Off && p.format.is_none() && p.verity != VerityMode::Hash {
        refuse!("Minimize= can only be enabled if Format= or Verity=hash are set.");
    }
    if p.minimize == MinimizeMode::Best
        && p.verity != VerityMode::Hash
        && p.format
            .as_deref()
            .is_some_and(|f| !fstype_is_ro(f) && f != "btrfs")
    {
        refuse!(
            "Minimize=best can only be used with read-only filesystems, btrfs, or Verity=hash."
        );
    }
    if p.needs_populate_itself()
        && !p.format.as_deref().is_some_and(mkfs_supports_root_option)
        && !geteuid().is_root()
    {
        return Err(syntax_error!(
            at(path),
            Errno::EPERM,
            "Need to be root to populate {} filesystems with CopyFiles=/MakeDirectories=/MakeSymlinks=.",
            p.format.as_deref().unwrap_or("(null)")
        ));
    }
    if let Some(format) = p.format.as_deref().filter(|f| fstype_is_ro(f))
        && !p.needs_populate_itself()
    {
        refuse!("Cannot format {format} filesystem without source files, refusing.");
    }

    if p.verity != VerityMode::Off || encrypted {
        dlopen_cryptsetup(LOG_DEBUG).map_err(|e| {
            conf_log_errno!(
                at(path),
                LOG_ERR,
                e,
                "libcryptsetup not found, Verity=/Encrypt= are not supported"
            )
        })?;
    }
    let verity = p.verity;
    if verity != VerityMode::Off && p.verity_match_key.is_none() {
        refuse!("VerityMatchKey= must be set if Verity={verity}.");
    }
    if verity == VerityMode::Off && p.verity_match_key.is_some() {
        refuse!("VerityMatchKey= can only be set if Verity= is not \"{verity}\".");
    }
    if matches!(verity, VerityMode::Hash | VerityMode::Sig) {
        if p.format.is_some() || p.needs_populate_itself() {
            refuse!(
                "CopyFiles=/Format=/MakeDirectories=/MakeSymlinks= cannot be used with Verity={verity}."
            );
        }
        // Later we check that the whole verity set uses the same kind of CopyBlocks=. Hence "auto"
        // is going to be correct, and only paths may result in a broken setup.
        if p.copy_blocks_path.is_some() {
            conf_log!(
                at(path),
                LOG_DEBUG,
                "CopyBlocks= with Verity={verity} bypasses dm-verity hash/signature computation; repart cannot verify the resulting setup is correct."
            );
        }
        if encrypted {
            refuse!("Encrypting verity hash/signature partitions is not supported.");
        }
    }
    if verity == VerityMode::Sig && (p.size_min != u64::MAX || p.size_max != u64::MAX) {
        refuse!("SizeMinBytes=/SizeMaxBytes= cannot be used with Verity={verity}.");
    }
    if p.integrity == IntegrityMode::Inline && !encrypted {
        refuse!("Integrity=inline requires Encrypt=.");
    }
    if let Some(d) = &p.default_subvolume
        && !p.subvolumes.contains_key(d)
    {
        refuse!("DefaultSubvolume= must be one of the paths in Subvolumes=.");
    }
    if let Some(name) = &p.supplement_for_name {
        if !filename_part_is_valid(name) {
            refuse!("SupplementFor= is an invalid filename: {name}");
        }
        if p.copies_blocks() || encrypted || verity != VerityMode::Off {
            refuse!("SupplementFor= cannot be combined with CopyBlocks=/Encrypt=/Verity=");
        }
    }
    if !encrypted && p.discard == Some(true) {
        conf_log!(
            at(path),
            LOG_WARNING,
            "Discard=yes has no effect with Encrypt=off."
        );
    }
    if !encrypted && p.encrypt_kdf.is_some() {
        conf_log!(
            at(path),
            LOG_WARNING,
            "EncryptKDF= has no effect with Encrypt=off."
        );
    }
    if encrypted && p.integrity == IntegrityMode::Inline && p.discard == Some(true) {
        refuse!("Integrity=inline is incompatible with Discard=yes.");
    }

    // Verity partitions are read only, let's imply the flag hence, unless configured otherwise.
    let verity_type = p.type_.designator.is_some_and(|d| {
        partition_designator_is_verity_hash(d) || partition_designator_is_verity_sig(d)
    });
    if (verity_type || matches!(verity, VerityMode::Data | VerityMode::Sig))
        && p.read_only.is_none()
    {
        p.read_only = Some(true);
    }
    if p.type_.knows_growfs() && p.read_only != Some(true) {
        p.growfs = Some(true);
    }
    match p.split_name_format.as_deref() {
        None => p.split_name_format = Some("%t".into()),
        Some("-") => p.split_name_format = None,
        Some(_) => {}
    }
    partition_finalize_fstype(p, path);
    Ok(())
}

/// `find_verity_sibling()` returns these two as errors.
enum NoSibling {
    Missing,
    NotUnique,
}

fn check_cross_def_ranges_valid(a: (u64, u64), b: (u64, u64)) -> bool {
    let ((a_min, a_max), (b_min, b_max)) = (a, b);
    if (a_min == u64::MAX && b_min == u64::MAX) || (a_max == u64::MAX && b_max == u64::MAX) {
        return true;
    }
    let or_zero = |v: u64| if v == u64::MAX { 0 } else { v };
    or_zero(a_min).max(or_zero(b_min)) <= a_max.min(b_max)
}

impl Context {
    /// `partition_needs_populate()`
    pub fn partition_needs_populate(&self, p: &Partition) -> bool {
        p.needs_populate_itself()
            || (p.suppressing_supplement
                && p.supplemented_by
                    .is_some_and(|s| self.partitions[s].needs_populate_itself()))
    }

    /// Returns `None` if the type of the partition is filtered out.
    fn partition_read_definition(&self, path: &str, dirs: &[&str]) -> Result<Option<Partition>> {
        let mut p = Partition::new();
        p.definition_path = Some(path.to_owned());

        let filename = path_extract_filename(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename from path '{path}'"))?;
        let root = if self.definitions.is_empty() {
            arg().root.as_deref()
        } else {
            None
        };
        let files = config_parse_many_full(
            &[path.to_owned()],
            dirs,
            &format!("{filename}.d"),
            root,
            None,
            Some(&["Partition"]),
            &config_item_perf_lookup(partition_lookup),
            ConfigParseFlags::WARN,
            &mut p,
        )?;
        p.drop_in_files = files.dropin_files;

        if partition_type_exclude(&p.type_) {
            return Ok(None);
        }
        partition_verify_definition(&mut p, path)?;
        Ok(Some(p))
    }

    fn find_verity_sibling(
        &self,
        id: PartitionId,
        mode: VerityMode,
    ) -> std::result::Result<PartitionId, NoSibling> {
        let key = &self.partitions[id].verity_match_key;
        let mut found = self.order.iter().copied().filter(|&q| {
            q != id
                && self.partitions[q].verity == mode
                && self.partitions[q].verity_match_key == *key
        });
        let s = found.next().ok_or(NoSibling::Missing)?;
        match found.next() {
            Some(_) => Err(NoSibling::NotUnique),
            None => Ok(s),
        }
    }

    fn supplement_find_target(&self, supplement: PartitionId) -> Result<PartitionId> {
        let s = &self.partitions[supplement];
        let name = s.supplement_for_name.as_deref().unwrap_or_default();
        for &id in &self.order {
            if id == supplement {
                continue;
            }
            let p = &self.partitions[id];
            let path = p.definition();
            let filename = path_extract_filename(path).map_err(|e| {
                log_error_errno!(e, "Failed to extract filename from path '{path}'")
            })?;
            if filename.strip_suffix(".conf") != Some(name) {
                continue;
            }
            if p.supplement_for_name.is_some() {
                return Err(syntax_error!(
                    at(s.definition()),
                    Errno::EINVAL,
                    "SupplementFor= target is itself configured as a supplement."
                ));
            }
            if let Some(other) = p.supplemented_by.filter(|_| p.suppressing_supplement) {
                return Err(syntax_error!(
                    at(s.definition()),
                    Errno::EINVAL,
                    "SupplementFor= target already has a supplement defined: {}",
                    self.partitions[other].definition()
                ));
            }
            return Ok(id);
        }
        Err(syntax_error!(
            at(s.definition()),
            Errno::EINVAL,
            "Couldn't find target partition for SupplementFor={name}"
        ))
    }

    pub fn context_read_definitions(&mut self) -> Result {
        self.context_notify(ProgressPhase::LoadingDefinitions, None, None);

        let default_dirs = conf_paths("repart.d");
        let definitions = self.definitions.clone();
        let own = !definitions.is_empty();
        let dirs: Vec<&str> = if own { &definitions } else { &default_dirs }
            .iter()
            .map(String::as_str)
            .collect();
        let files = conf_files_list_strv(
            Some(".conf"),
            if own { None } else { arg().root.as_deref() },
            ConfFilesFlags::REGULAR
                | ConfFilesFlags::FILTER_MASKED
                | ConfFilesFlags::WARN
                | ConfFilesFlags::DONT_PREFIX_ROOT,
            &dirs,
        )
        .map_err(|e| log_error_errno!(e, "Failed to enumerate *.conf files"))?;

        for f in &files {
            if let Some(p) = self.partition_read_definition(f, &dirs)? {
                self.append(p);
            }
        }

        self.link_verity_siblings()?;
        self.verify_verity_sets()?;
        self.link_supplements()
    }

    /// Each configured verity hash/data partition needs a matching verity data/hash partition.
    fn link_verity_siblings(&mut self) -> Result {
        for id in self.ids() {
            let p = &self.partitions[id];
            if p.verity == VerityMode::Off {
                continue;
            }
            let (verity, path) = (p.verity, p.definition().to_owned());
            let key = p.verity_match_key.clone().unwrap_or_default();

            for &mode in &VerityMode::ALL[1..] {
                if verity == mode || self.partitions[id].siblings[mode as usize].is_some() {
                    continue;
                }
                let q = match self.find_verity_sibling(id, mode) {
                    Ok(q) => q,
                    Err(NoSibling::Missing) if mode == VerityMode::Sig => continue,
                    Err(NoSibling::Missing) => {
                        return Err(syntax_error!(
                            at(&path),
                            Errno::EINVAL,
                            "Missing verity {mode} partition for verity {verity} partition with VerityMatchKey={key}."
                        ));
                    }
                    Err(NoSibling::NotUnique) => {
                        return Err(syntax_error!(
                            at(&path),
                            Errno::EINVAL,
                            "Multiple verity {mode} partitions found for verity {verity} partition with VerityMatchKey={key}."
                        ));
                    }
                };
                let (a, b) = (self.partitions[id].priority, self.partitions[q].priority);
                if a != b {
                    return Err(syntax_error!(
                        at(&path),
                        Errno::EINVAL,
                        "Priority mismatch ({a} != {b}) for verity sibling partitions with VerityMatchKey={key}."
                    ));
                }
                self.partitions[id].siblings[mode as usize] = Some(q);
            }
        }
        Ok(())
    }

    fn verify_verity_sets(&self) -> Result {
        for p in self.iter() {
            if !matches!(p.verity, VerityMode::Hash | VerityMode::Sig) {
                continue;
            }
            let verity = p.verity;
            for &mode in &VerityMode::ALL[1..verity as usize] {
                let q = &self.partitions[p.sibling(mode)?];
                if p.copy_blocks_auto && !q.copy_blocks_auto {
                    return Err(syntax_error!(
                        at(p.definition()),
                        Errno::EINVAL,
                        "CopyBlocks=auto set with Verity={verity} but Verity={mode} partition does not set CopyBlocks=auto."
                    ));
                }
                if p.copy_blocks_path.is_some() && q.copy_blocks_path.is_none() {
                    return Err(syntax_error!(
                        at(p.definition()),
                        Errno::EINVAL,
                        "CopyBlocks= set with Verity={verity} but Verity={mode} partition does not set CopyBlocks=."
                    ));
                }
            }
        }

        for p in self.iter() {
            if p.verity != VerityMode::Hash || p.minimize == MinimizeMode::Off {
                continue;
            }
            let dp = &self.partitions[p.sibling(VerityMode::Data)?];
            if dp.minimize == MinimizeMode::Off && !dp.copies_blocks() {
                return Err(syntax_error!(
                    at(p.definition()),
                    Errno::EINVAL,
                    "Minimize= set for verity hash partition but data partition does not set CopyBlocks= or Minimize=."
                ));
            }
            // The hash covers the ciphertext, whose volume key is generated when the final image is
            // built, hence it cannot be calculated before.
            if dp.encrypt != EncryptMode::Off {
                return Err(syntax_error!(
                    at(p.definition()),
                    Errno::EINVAL,
                    "Minimize= cannot be set for verity hash partitions whose data partition is encrypted, use SizeMaxBytes= on the data partition instead."
                ));
            }
        }
        Ok(())
    }

    fn link_supplements(&mut self) -> Result {
        for id in self.ids() {
            if self.partitions[id].supplement_for_name.is_none() {
                continue;
            }
            let target = self.supplement_find_target(id)?;
            let (p, tgt) = (&self.partitions[id], &self.partitions[target]);
            let refuse =
                |message: &str| syntax_error!(at(p.definition()), Errno::EINVAL, "{message}");

            if tgt.copies_blocks()
                || tgt.encrypt != EncryptMode::Off
                || tgt.verity != VerityMode::Off
            {
                return Err(refuse(
                    "SupplementFor= target uses CopyBlocks=/Encrypt=/Verity=",
                ));
            }
            if !check_cross_def_ranges_valid((p.size_min, p.size_max), (tgt.size_min, tgt.size_max))
            {
                return Err(refuse(
                    "SizeMinBytes= larger than SizeMaxBytes= when merged with SupplementFor= target.",
                ));
            }
            if !check_cross_def_ranges_valid(
                (p.padding_min, p.padding_max),
                (tgt.padding_min, tgt.padding_max),
            ) {
                return Err(refuse(
                    "PaddingMinBytes= larger than PaddingMaxBytes= when merged with SupplementFor= target.",
                ));
            }

            self.partitions[id].supplement_for = Some(target);
            self.partitions[target].supplemented_by = Some(id);
            self.partitions[target].suppressing_supplement = true;
        }
        Ok(())
    }
}
