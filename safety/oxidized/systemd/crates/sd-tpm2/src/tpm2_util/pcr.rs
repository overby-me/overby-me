//! PCR selections, PCR values and what is given on a command line for them, and digests.

use sd_basic::efi_api::efi_get_active_pcr_banks;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::memory_util::memeqbyte;
use sd_basic::string_util::startswith_no_case;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_notice,
};
use sd_shared::log_error_synthetic;

use super::*;
use crate::log_debug_synthetic;
use crate::tss::mu::Marshal;
use crate::tss::*;

pub fn tpm2_tpms_pcr_selection_to_mask(s: &TpmsPcrSelection) -> u32 {
    let n = usize::from(s.size_of_select);
    s.pcr_select[..n]
        .iter()
        .enumerate()
        .fold(0, |mask, (i, b)| mask | u32::from(*b) << (i * 8))
}

pub fn tpm2_tpms_pcr_selection_from_mask(mask: u32, hash: TPM2_ALG_ID) -> TpmsPcrSelection {
    if !tpm2_pcr_mask_valid(mask.into()) {
        log_debug!(
            "PCR mask selections ({:x}) out of range, ignoring.",
            mask & !TPM2_PCRS_MASK
        );
    }
    let [a, b, c, _] = mask.to_le_bytes();
    TpmsPcrSelection {
        hash,
        size_of_select: (TPM2_PCRS_MAX / 8) as u8,
        pcr_select: [a, b, c, 0],
    }
}

pub fn tpm2_tpms_pcr_selection_has_mask(s: &TpmsPcrSelection, mask: u32) -> bool {
    tpm2_tpms_pcr_selection_to_mask(s) & mask == mask
}

pub fn tpm2_tpms_pcr_selection_add_mask(s: &mut TpmsPcrSelection, mask: u32) {
    *s = tpm2_tpms_pcr_selection_from_mask(tpm2_tpms_pcr_selection_to_mask(s) | mask, s.hash);
}

pub fn tpm2_tpms_pcr_selection_sub_mask(s: &mut TpmsPcrSelection, mask: u32) {
    *s = tpm2_tpms_pcr_selection_from_mask(tpm2_tpms_pcr_selection_to_mask(s) & !mask, s.hash);
}

/// # Panics
/// If they are for different hash algorithms.
pub fn tpm2_tpms_pcr_selection_add(a: &mut TpmsPcrSelection, b: &TpmsPcrSelection) {
    assert_eq!(a.hash, b.hash, "different hash algorithms");
    tpm2_tpms_pcr_selection_add_mask(a, tpm2_tpms_pcr_selection_to_mask(b));
}

/// # Panics
/// If they are for different hash algorithms.
pub fn tpm2_tpms_pcr_selection_sub(a: &mut TpmsPcrSelection, b: &TpmsPcrSelection) {
    assert_eq!(a.hash, b.hash, "different hash algorithms");
    tpm2_tpms_pcr_selection_sub_mask(a, tpm2_tpms_pcr_selection_to_mask(b));
}

/// Both must have the same hash algorithm. `b` is empty afterwards.
pub fn tpm2_tpms_pcr_selection_move(a: &mut TpmsPcrSelection, b: &mut TpmsPcrSelection) {
    tpm2_tpms_pcr_selection_add(a, b);
    *b = tpm2_tpms_pcr_selection_from_mask(0, b.hash);
}

pub fn tpm2_tpms_pcr_selection_to_string(s: &TpmsPcrSelection) -> String {
    let mask = tpm2_pcr_mask_to_string(tpm2_tpms_pcr_selection_to_mask(s));
    format!(
        "{}({mask})",
        tpm2_hash_alg_to_string(s.hash).unwrap_or("n/a")
    )
}

pub fn tpm2_tpms_pcr_selection_weight(s: &TpmsPcrSelection) -> usize {
    tpm2_tpms_pcr_selection_to_mask(s).count_ones() as usize
}

pub fn tpm2_tpms_pcr_selection_is_empty(s: &TpmsPcrSelection) -> bool {
    tpm2_tpms_pcr_selection_weight(s) == 0
}

/// The entry for a hash algorithm, after merging later entries for the same one into it.
fn tpml_pcr_selection_get(
    l: &mut TpmlPcrSelection,
    hash: TPM2_ALG_ID,
) -> Option<&mut TpmsPcrSelection> {
    let first = l.iter().position(|s| s.hash == hash)?;
    for i in (first + 1..l.len()).rev() {
        if l[i].hash == hash {
            let duplicate = l.remove(i);
            tpm2_tpms_pcr_selection_add(&mut l[first], &duplicate);
        }
    }
    l.get_mut(first)
}

fn tpml_pcr_selection_cleanup(l: &mut TpmlPcrSelection) {
    let mut i = 0;
    while i < l.len() {
        let hash = l[i].hash;
        tpml_pcr_selection_get(l, hash);
        i += 1;
    }
}

pub fn tpm2_tpml_pcr_selection_to_mask(l: &TpmlPcrSelection, hash: TPM2_ALG_ID) -> u32 {
    l.iter()
        .filter(|s| s.hash == hash)
        .fold(0, |mask, s| mask | tpm2_tpms_pcr_selection_to_mask(s))
}

pub fn tpm2_tpml_pcr_selection_from_mask(mask: u32, hash: TPM2_ALG_ID) -> TpmlPcrSelection {
    vec![tpm2_tpms_pcr_selection_from_mask(mask, hash)]
}

pub fn tpm2_tpml_pcr_selection_has_mask(
    l: &TpmlPcrSelection,
    hash: TPM2_ALG_ID,
    mask: u32,
) -> bool {
    tpm2_tpml_pcr_selection_to_mask(l, hash) & mask == mask
}

/// May merge entries for the same hash algorithm.
///
/// # Panics
/// If there are more hash algorithms than a TPM can have banks.
pub fn tpm2_tpml_pcr_selection_add_tpms_pcr_selection(
    l: &mut TpmlPcrSelection,
    s: &TpmsPcrSelection,
) {
    if tpm2_tpms_pcr_selection_is_empty(s) {
        return;
    }
    if let Some(selection) = tpml_pcr_selection_get(l, s.hash) {
        tpm2_tpms_pcr_selection_add(selection, s);
        return;
    }
    if l.len() >= TPM2_NUM_PCR_BANKS {
        tpml_pcr_selection_cleanup(l);
    }
    assert!(l.len() < TPM2_NUM_PCR_BANKS, "too many PCR banks");
    l.push(*s);
}

/// May merge entries for the same hash algorithm.
pub fn tpm2_tpml_pcr_selection_sub_tpms_pcr_selection(
    l: &mut TpmlPcrSelection,
    s: &TpmsPcrSelection,
) {
    if tpm2_tpms_pcr_selection_is_empty(s) {
        return;
    }
    if let Some(selection) = tpml_pcr_selection_get(l, s.hash) {
        tpm2_tpms_pcr_selection_sub(selection, s);
    }
}

pub fn tpm2_tpml_pcr_selection_add_mask(l: &mut TpmlPcrSelection, hash: TPM2_ALG_ID, mask: u32) {
    tpm2_tpml_pcr_selection_add_tpms_pcr_selection(
        l,
        &tpm2_tpms_pcr_selection_from_mask(mask, hash),
    );
}

pub fn tpm2_tpml_pcr_selection_sub_mask(l: &mut TpmlPcrSelection, hash: TPM2_ALG_ID, mask: u32) {
    tpm2_tpml_pcr_selection_sub_tpms_pcr_selection(
        l,
        &tpm2_tpms_pcr_selection_from_mask(mask, hash),
    );
}

pub fn tpm2_tpml_pcr_selection_add(a: &mut TpmlPcrSelection, b: &TpmlPcrSelection) {
    for s in b {
        tpm2_tpml_pcr_selection_add_tpms_pcr_selection(a, s);
    }
}

pub fn tpm2_tpml_pcr_selection_sub(a: &mut TpmlPcrSelection, b: &TpmlPcrSelection) {
    for s in b {
        tpm2_tpml_pcr_selection_sub_tpms_pcr_selection(a, s);
    }
}

pub fn tpm2_tpml_pcr_selection_to_string(l: &TpmlPcrSelection) -> String {
    let banks: Vec<String> = l
        .iter()
        .filter(|s| !tpm2_tpms_pcr_selection_is_empty(s))
        .map(tpm2_tpms_pcr_selection_to_string)
        .collect();
    format!("[{}]", banks.join(","))
}

pub fn tpm2_tpml_pcr_selection_weight(l: &TpmlPcrSelection) -> usize {
    l.iter().map(tpm2_tpms_pcr_selection_weight).sum()
}

pub fn tpm2_tpml_pcr_selection_is_empty(l: &TpmlPcrSelection) -> bool {
    tpm2_tpml_pcr_selection_weight(l) == 0
}

/// A PCR, the bank if one is known (0 if not), and the value if one is known (empty if not).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tpm2PCRValue {
    pub index: u32,
    pub hash: TPM2_ALG_ID,
    pub value: Tpm2bDigest,
}

pub fn tpm2_pcr_value_valid(v: &Tpm2PCRValue) -> bool {
    if !tpm2_pcr_index_valid(v.index) {
        log_debug!("PCR index {} invalid.", v.index);
        return false;
    }
    if v.value.is_empty() {
        return true;
    }
    let Ok(size) = tpm2_hash_alg_to_size(v.hash) else {
        return false;
    };
    if v.value.len() != size {
        log_debug!(
            "PCR hash 0x{:x} expected size {size} does not match actual size {}.",
            v.hash,
            v.value.len()
        );
        return false;
    }
    true
}

/// Whether all entries are valid, sorted as `tpm2_sort_pcr_values()` does it, and different PCRs.
pub fn tpm2_pcr_values_valid(values: &[Tpm2PCRValue]) -> bool {
    // As upstream every entry is compared with the first one, not with its predecessor.
    let Some(previous) = values.first() else {
        return true;
    };
    for (i, current) in values.iter().enumerate() {
        if !tpm2_pcr_value_valid(current) {
            return false;
        }
        if i == 0 {
            continue;
        }
        if current.hash < previous.hash {
            log_debug!(
                "PCR values not in ascending order, hash {} is after {}.",
                current.hash,
                previous.hash
            );
            return false;
        }
        if current.hash == previous.hash {
            if current.index < previous.index {
                log_debug!(
                    "PCR values not in ascending order, hash {} index {} is after {}.",
                    current.hash,
                    current.index,
                    previous.index
                );
                return false;
            }
            if current.index == previous.index {
                log_debug!(
                    "PCR values contain duplicates for hash {} index {}.",
                    current.hash,
                    previous.index
                );
                return false;
            }
        }
    }
    true
}

pub fn tpm2_pcr_values_has_any_values(values: &[Tpm2PCRValue]) -> bool {
    values.iter().any(|v| !v.value.is_empty())
}

pub fn tpm2_pcr_values_has_all_values(values: &[Tpm2PCRValue]) -> bool {
    values.iter().all(|v| !v.value.is_empty())
}

/// By hash algorithm, then by index.
pub fn tpm2_sort_pcr_values(values: &mut [Tpm2PCRValue]) {
    values.sort_by_key(|v| (v.hash, v.index));
}

/// The PCRs of one bank, or of all if `hash` is 0.
pub fn tpm2_pcr_values_to_mask(values: &[Tpm2PCRValue], hash: TPM2_ALG_ID) -> Result<u32> {
    if !tpm2_pcr_values_valid(values) {
        return Err(log_debug_synthetic!(Errno::EINVAL, "Invalid PCR values."));
    }
    Ok(values
        .iter()
        .filter(|v| hash == 0 || v.hash == hash)
        .fold(0, |mask, v| mask | 1 << v.index))
}

pub fn tpm2_tpml_pcr_selection_from_pcr_values(
    values: &[Tpm2PCRValue],
) -> Result<(TpmlPcrSelection, Vec<Tpm2bDigest>)> {
    if !tpm2_pcr_values_valid(values) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "PCR values are not valid."
        ));
    }
    let mut selection = TpmlPcrSelection::new();
    for v in values {
        tpm2_tpml_pcr_selection_add_mask(&mut selection, v.hash, 1 << v.index);
    }
    Ok((selection, values.iter().map(|v| v.value.clone()).collect()))
}

/// How many different hash algorithms there are.
pub fn tpm2_pcr_values_hash_count(values: &[Tpm2PCRValue]) -> Result<usize> {
    Ok(tpm2_tpml_pcr_selection_from_pcr_values(values)?.0.len())
}

/// Parses `INDEX[:HASH[=VALUE]]`: a PCR by number or name, the name of a hash algorithm, and hexadecimal digits with
/// or without "0x". Whether the fields fit together is not checked.
pub fn tpm2_pcr_value_from_string(arg: &str) -> Result<Tpm2PCRValue> {
    let mut p = Some(arg);
    let word = |p: &mut Option<&str>, separator, what| {
        let r = extract_first_word(p, Some(separator), ExtractFlags::empty());
        r.and_then(|w| w.ok_or(Errno::EINVAL))
            .map_err(|e| log_debug_errno!(e, "Could not parse {what} '{}'", p.unwrap_or("(null)")))
    };

    let index = word(&mut p, ":", "pcr value")?;
    let mut value = Tpm2PCRValue {
        index: tpm2_pcr_index_from_string(&index)
            .map_err(|e| log_debug_errno!(e, "Invalid pcr index '{index}'"))?,
        ..Default::default()
    };
    if p.is_none_or(str::is_empty) {
        return Ok(value);
    }

    let hash = word(&mut p, "=", "pcr hash algorithm")?;
    value.hash = tpm2_hash_alg_from_string(&hash)
        .map_err(|e| log_debug_errno!(e, "Invalid pcr hash algorithm '{hash}'"))?;
    let digits = p.unwrap_or_default();
    if !digits.is_empty() {
        let digits = startswith_no_case(digits, "0x").unwrap_or(digits);
        value.value = unhexmem(digits)
            .map_err(|e| log_debug_errno!(e, "Invalid pcr hash value '{digits}'"))?;
        tpm2b_check_size(value.value.len(), TPM2B_DIGEST_MAX, "TPM2B_DIGEST").map_err(|e| {
            log_debug_errno_field!(e, "PCR hash value size {} too large.", value.value.len())
        })?;
    }
    Ok(value)
}

/// The format of `tpm2_pcr_value_from_string()`. Of an unknown hash algorithm neither name nor value is shown.
pub fn tpm2_pcr_value_to_string(v: &Tpm2PCRValue) -> String {
    let mut s = v.index.to_string();
    if v.hash > 0
        && let Some(hash) = tpm2_hash_alg_to_string(v.hash)
    {
        s = format!("{s}:{hash}");
        if !v.value.is_empty() {
            s = format!("{s}={}", hexmem(&v.value));
        }
    }
    s
}

/// Entries as in `tpm2_pcr_value_from_string()`, separated by "," or "+". The result may be invalid.
pub fn tpm2_pcr_values_from_string(arg: &str) -> Result<Vec<Tpm2PCRValue>> {
    let mut p = Some(arg);
    let mut values = Vec::new();
    while let Some(word) =
        extract_first_word(&mut p, Some(",+"), ExtractFlags::empty()).map_err(|e| {
            log_debug_errno!(e, "Could not parse pcr values '{}'", p.unwrap_or("(null)"))
        })?
    {
        values.push(tpm2_pcr_value_from_string(&word)?);
    }
    Ok(values)
}

fn msg_or<'a>(msg: &'a str, default: &'a str) -> &'a str {
    if msg.is_empty() { default } else { msg }
}

/// Without a message the text says what is logged, as for the following functions.
pub fn tpm2_log_debug_tpml_pcr_selection(l: &TpmlPcrSelection, msg: &str) {
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "{}: {}",
            msg_or(msg, "PCR selection"),
            tpm2_tpml_pcr_selection_to_string(l)
        );
    }
}

pub fn tpm2_log_debug_pcr_value(v: &Tpm2PCRValue, msg: &str) {
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "{}: {}",
            msg_or(msg, "PCR value"),
            tpm2_pcr_value_to_string(v)
        );
    }
}

pub fn tpm2_log_debug_buffer(buffer: &[u8], msg: &str) {
    if log_enabled(LOG_DEBUG) && !buffer.is_empty() {
        log_debug!("{}: {}", msg_or(msg, "Buffer"), hexmem(buffer));
    }
}

pub fn tpm2_log_debug_digest(digest: &[u8], msg: &str) {
    tpm2_log_debug_buffer(digest, msg_or(msg, "Digest"));
}

pub fn tpm2_log_debug_name(name: &[u8], msg: &str) {
    tpm2_log_debug_buffer(name, msg_or(msg, "Name"));
}

/// Values of PCRs that the TPM does not implement are missing in the result.
pub fn tpm2_pcr_read(c: &Tpm2Context, selection: &TpmlPcrSelection) -> Result<Vec<Tpm2PCRValue>> {
    let mut values = Vec::new();
    let mut remaining = selection.clone();
    while !tpm2_tpml_pcr_selection_is_empty(&remaining) {
        tpm2_log_debug_tpml_pcr_selection(&remaining, "Reading PCR selection");

        // One command returns no more than 8 values.
        let (_, current_read, current_values) = c.esys().pcr_read(&remaining).map_err(|rc| {
            log_debug_synthetic!(Errno::ENOTRECOVERABLE, "Failed to read TPM2 PCRs: {rc}")
        })?;
        tpm2_log_debug_tpml_pcr_selection(&current_read, "Read PCR selection");
        if tpm2_tpml_pcr_selection_is_empty(&current_read) {
            log_debug!("TPM2 refused to read possibly unimplemented PCRs, ignoring.");
            break;
        }

        if tpm2_tpml_pcr_selection_weight(&current_read) != current_values.len() {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "TPM returned a different number of PCR values than it says."
            ));
        }
        let pcrs = current_read.iter().flat_map(|s| {
            pcrs_in_mask(tpm2_tpms_pcr_selection_to_mask(s)).map(|index| (index, s.hash))
        });
        for ((index, hash), value) in pcrs.zip(current_values) {
            let v = Tpm2PCRValue { index, hash, value };
            tpm2_log_debug_pcr_value(&v, "");
            values.push(v);
        }
        let weight = tpm2_tpml_pcr_selection_weight(&remaining);
        tpm2_tpml_pcr_selection_sub(&mut remaining, &current_read);
        if tpm2_tpml_pcr_selection_weight(&remaining) == weight {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "TPM returned none of the PCRs it was asked for."
            ));
        }
    }

    tpm2_sort_pcr_values(&mut values);
    if !tpm2_pcr_values_valid(&values) {
        return Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "PCR values read from TPM are not valid."
        ));
    }
    Ok(values)
}

/// Reads the PCRs of all entries without a value. If no entry has a hash algorithm the best bank is picked, otherwise
/// all must have one.
pub fn tpm2_pcr_read_missing_values(c: &Tpm2Context, values: &mut [Tpm2PCRValue]) -> Result<()> {
    let mut pcr_bank = 0;
    if let Some(first) = values.first() {
        let hash_count = tpm2_pcr_values_hash_count(values)
            .map_err(|e| log_debug_errno!(e, "Could not get hash count from pcr values"))?;
        if hash_count == 1 && first.hash == 0 {
            pcr_bank = tpm2_get_best_pcr_bank(c, tpm2_pcr_values_to_mask(values, 0)?)?;
        }
    }
    for v in values {
        if v.hash == 0 {
            v.hash = pcr_bank;
        }
        if !v.value.is_empty() {
            continue;
        }
        let (selection, _) = tpm2_tpml_pcr_selection_from_pcr_values(std::slice::from_ref(v))?;
        let Some(read) = tpm2_pcr_read(c, &selection)?.into_iter().next() else {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Could not read PCR hash 0x{} index {}",
                v.hash,
                v.index
            ));
        };
        v.value = read.value;
    }
    Ok(())
}

/// Whether at least one of the PCRs was used. There are systems whose firmware does not measure at all, or only into a
/// suboptimal bank, which leaves all bits of the PCRs 0 or 1.
pub(super) fn tpm2_pcr_mask_good(c: &Tpm2Context, bank: TPM2_ALG_ID, mask: u32) -> Result<bool> {
    let values = tpm2_pcr_read(c, &tpm2_tpml_pcr_selection_from_mask(mask, bank))?;
    Ok(values
        .iter()
        .any(|v| !memeqbyte(0x00, &v.value) && !memeqbyte(0xFF, &v.value)))
}

/// Every TPM2 of a PC has at least 24 PCRs in all its enabled banks.
fn tpm2_bank_has24(selection: &TpmsPcrSelection) -> bool {
    let bank = || tpm2_hash_alg_to_string(selection.hash).unwrap_or("n/a");
    if u32::from(selection.size_of_select) < TPM2_PCRS_MAX / 8 {
        log_debug!("Skipping TPM2 PCR bank {} with fewer than 24 PCRs.", bank());
        return false;
    }
    let valid = tpm2_tpms_pcr_selection_has_mask(selection, TPM2_PCRS_MASK);
    if !valid {
        log_debug!(
            "TPM2 PCR bank {} has fewer than 24 PCR bits enabled, ignoring.",
            bank()
        );
    }
    valid
}

fn bank_name(bank: TPM2_ALG_ID) -> &'static str {
    tpm2_hash_alg_to_string(bank).unwrap_or("n/a")
}

fn pcr_bank_preference_to_string(banks: &[TPM2_ALG_ID]) -> String {
    banks
        .iter()
        .map(|b| bank_name(*b))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The banks the firmware measures into, or `None` if it does not tell.
fn firmware_pcr_banks() -> Result<Option<u32>> {
    match efi_get_active_pcr_banks() {
        Err(Errno::ENOENT | Errno::EOPNOTSUPP) => {
            log_debug!(
                "Boot loader didn't set the LoaderTpm2ActivePcrBanks EFI variable or EFI support is unavailable, we have to guess the used PCR banks."
            );
            Ok(None)
        }
        Err(e) => Err(e),
        Ok(u32::MAX) => {
            log_debug!(
                "Boot loader set the LoaderTpm2ActivePcrBanks EFI variable to indicate that the GetActivePcrBanks() API is not available in the firmware. We have to guess the used PCR banks."
            );
            Ok(None)
        }
        Ok(0) => {
            log_debug!(
                "Boot loader set the LoaderTpm2ActivePcrBanks EFI variable to zero to indicate that TPM support is not available in the firmware. We'll have to guess the used PCR banks."
            );
            Ok(None)
        }
        Ok(banks) => Ok(Some(banks)),
    }
}

fn get_best_pcr_bank(c: &Tpm2Context, pcr_mask: u32, banks: &[TPM2_ALG_ID]) -> Result<TPM2_ALG_ID> {
    if let Some(efi_banks) = firmware_pcr_banks()? {
        let bank = names::pcr_bank_from_efi_active(banks, efi_banks).map_err(|e| {
            log_debug_errno_field!(
                e,
                "Firmware reports none of the PCR banks we can use ({}), cannot operate.",
                pcr_bank_preference_to_string(banks)
            )
        })?;
        if bank == TPM2_ALG_SHA1 {
            log_notice!(
                "Firmware reports SHA1 as the best active PCR bank, binding policy to it. This reduces the security level substantially."
            );
        } else {
            log_debug!(
                "Picked best PCR bank {} based on firmware reported banks.",
                bank_name(bank)
            );
        }
        return Ok(bank);
    }

    if pcr_mask == 0 {
        log_debug!(
            "Asked to pick best PCR bank but no PCRs selected we could derive this from. Defaulting to SHA256."
        );
        return Ok(TPM2_ALG_SHA256);
    }

    // The first one that is there counts if none of them has initialized PCRs.
    let mut supported_hash = None;
    let mut hash_with_valid_pcr = None;
    for bank in banks {
        if !tpm2_tpml_pcr_selection_has_mask(c.capability_pcrs(), *bank, TPM2_PCRS_MASK) {
            continue;
        }
        supported_hash.get_or_insert(*bank);
        if tpm2_pcr_mask_good(c, *bank, pcr_mask)? {
            hash_with_valid_pcr = Some(*bank);
            break;
        }
    }

    match (hash_with_valid_pcr, supported_hash) {
        (Some(TPM2_ALG_SHA1), _) => {
            log_notice!(
                "Only the weak SHA1 PCR bank has initialized PCRs, binding policy to it. This reduces the security level substantially."
            );
            Ok(TPM2_ALG_SHA1)
        }
        (Some(bank), Some(supported)) if bank != supported => {
            log_notice!(
                "Preferred {} PCR bank has uninitialized PCRs, binding policy to the {} bank instead.",
                bank_name(supported),
                bank_name(bank)
            );
            Ok(bank)
        }
        (Some(bank), _) => {
            log_debug!(
                "Binding policy to {} PCR bank with initialized PCRs.",
                bank_name(bank)
            );
            Ok(bank)
        }
        (None, Some(supported)) => {
            log_notice!(
                "TPM2 device supports the {} PCR bank but none of the selected PCRs are initialized! Firmware apparently did not measure into any of them. Proceeding anyway, but the PCR policy is effectively unenforced!",
                bank_name(supported)
            );
            Ok(supported)
        }
        (None, None) => Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM2 module supports none of the PCR banks we can use ({}), cannot operate.",
            pcr_bank_preference_to_string(banks)
        )),
    }
}

/// The bank to bind a policy with these PCRs to.
pub fn tpm2_get_best_pcr_bank(c: &Tpm2Context, pcr_mask: u32) -> Result<TPM2_ALG_ID> {
    get_best_pcr_bank(c, pcr_mask, &names::TPM2_PCR_BANK_PREFERENCE)
}

/// The bank an old enrollment that does not tell was bound to.
pub fn tpm2_get_best_pcr_bank_legacy(c: &Tpm2Context, pcr_mask: u32) -> Result<TPM2_ALG_ID> {
    get_best_pcr_bank(c, pcr_mask, &names::TPM2_PCR_BANK_PREFERENCE_LEGACY)
}

/// The banks to measure into: those with initialized PCRs, or all if there is none.
pub fn tpm2_get_good_pcr_banks(c: &Tpm2Context, pcr_mask: u32) -> Result<Vec<TPM2_ALG_ID>> {
    if let Some(efi_banks) = firmware_pcr_banks()? {
        let good: Vec<_> = TPM2_HASH_ALGORITHMS
            .into_iter()
            .filter(|hash| efi_banks & (1 << hash) != 0)
            .collect();
        log_debug!(
            "Found {} initialized TPM2 banks reported by firmware.",
            good.len()
        );
        return Ok(good);
    }

    let (mut good, mut fallback) = (Vec::new(), Vec::new());
    for selection in c.capability_pcrs() {
        if !tpm2_bank_has24(selection) {
            continue;
        }
        if tpm2_pcr_mask_good(c, selection.hash, pcr_mask)? {
            good.push(selection.hash);
        } else {
            fallback.push(selection.hash);
        }
    }
    if !good.is_empty() {
        log_debug!("Found {} fully initialized TPM2 banks.", good.len());
        return Ok(good);
    }
    if !fallback.is_empty() {
        log_debug!(
            "Found {} enabled but un-initialized TPM2 banks.",
            fallback.len()
        );
    }
    Ok(fallback)
}

pub fn tpm2_get_good_pcr_banks_strv(c: &Tpm2Context, pcr_mask: u32) -> Result<Vec<String>> {
    tpm2_get_good_pcr_banks(c, pcr_mask)?
        .into_iter()
        .map(|a| {
            tpm2_hash_alg_to_string(a)
                .map(str::to_owned)
                .ok_or_else(|| {
                    log_debug_synthetic!(
                        Errno::ENOTRECOVERABLE,
                        "TPM2 operates with unknown PCR algorithm, can't measure."
                    )
                })
        })
        .collect()
}

/// A digest and the algorithm in front, which is what a TPM takes as qualifying data.
pub fn tpm2_digest_buf_to_data(alg: TPM2_ALG_ID, digest: &[u8]) -> Result<Tpm2bData> {
    if tpm2_hash_alg_to_size(alg) != Ok(digest.len()) {
        return Err(log_debug_synthetic!(Errno::EINVAL, "Invalid digest size"));
    }
    let mut data = Vec::new();
    TpmtHa {
        hash_alg: alg,
        digest: digest.to_vec(),
    }
    .marshal(&mut data);
    Ok(data)
}

/// Hashes the data into the digest. With `extend` the current digest comes first, which has to have the right size.
/// Without that and without data the digest becomes all zeroes. Knows SHA256 only.
pub fn tpm2_digest_many(
    alg: TPM2_ALG_ID,
    digest: &mut Tpm2bDigest,
    data: &[&[u8]],
    extend: bool,
) -> Result<()> {
    if alg != TPM2_ALG_SHA256 {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Hash algorithm not supported: 0x{alg:x}"
        ));
    }
    if extend && digest.len() != TPM2_SHA256_DIGEST_SIZE {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Digest size 0x{:x}, require 0x{TPM2_SHA256_DIGEST_SIZE:x}",
            digest.len()
        ));
    }
    if !extend && data.is_empty() {
        *digest = vec![0; TPM2_SHA256_DIGEST_SIZE];
        return Ok(());
    }
    let mut parts = Vec::with_capacity(data.len() + 1);
    if extend {
        parts.push(digest.as_slice());
    }
    parts.extend_from_slice(data);
    *digest = hash::hash(alg, &parts).ok_or(Errno::EOPNOTSUPP)?;
    Ok(())
}

pub fn tpm2_digest_many_digests(
    alg: TPM2_ALG_ID,
    digest: &mut Tpm2bDigest,
    data: &[Tpm2bDigest],
    extend: bool,
) -> Result<()> {
    let parts: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    tpm2_digest_many(alg, digest, &parts, extend)
}

pub fn tpm2_digest_buffer(
    alg: TPM2_ALG_ID,
    digest: &mut Tpm2bDigest,
    data: &[u8],
    extend: bool,
) -> Result<()> {
    tpm2_digest_many(alg, digest, &[data], extend)
}

pub fn tpm2_digest_rehash(alg: TPM2_ALG_ID, digest: &mut Tpm2bDigest) -> Result<()> {
    tpm2_digest_many(alg, digest, &[], true)
}

/// All zeroes.
pub fn tpm2_digest_init(alg: TPM2_ALG_ID) -> Result<Tpm2bDigest> {
    let mut digest = Tpm2bDigest::new();
    tpm2_digest_many(alg, &mut digest, &[], false)?;
    Ok(digest)
}

/// The first hash algorithm that is given counts for all entries without one.
fn tpm2_pcr_values_apply_default_hash_alg(values: &mut [Tpm2PCRValue]) {
    if let Some(default) = values.iter().map(|v| v.hash).find(|h| *h != 0) {
        for v in values.iter_mut().filter(|v| v.hash == 0) {
            v.hash = default;
        }
    }
}

fn finish_pcr_argument(mut values: Vec<Tpm2PCRValue>) -> Result<Vec<Tpm2PCRValue>> {
    tpm2_pcr_values_apply_default_hash_alg(&mut values);
    tpm2_sort_pcr_values(&mut values);
    if !tpm2_pcr_values_valid(&values) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Parsed PCR values are not valid."
        ));
    }
    Ok(values)
}

/// Parses a command line argument in the format of `tpm2_pcr_values_from_string()`. The result is sorted and valid.
/// This and the following two log errors, as all `parse_*_argument()` do.
pub fn tpm2_parse_pcr_argument(arg: &str) -> Result<Vec<Tpm2PCRValue>> {
    let values = tpm2_pcr_values_from_string(arg)
        .map_err(|e| log_error_errno!(e, "Could not parse PCR values from '{arg}'"))?;
    finish_pcr_argument(values)
}

/// Adds to `values`. The hash algorithm of either side becomes the default of the other if that has none.
pub fn tpm2_parse_pcr_argument_append(arg: &str, values: &mut Vec<Tpm2PCRValue>) -> Result<()> {
    let mut more = tpm2_parse_pcr_argument(arg)?;
    more.extend_from_slice(values);
    *values = finish_pcr_argument(more)?;
    Ok(())
}

/// For options that take PCRs only, without bank and value. An empty argument clears the mask, otherwise bits are
/// added. `None` means that the option was not used before.
pub fn tpm2_parse_pcr_argument_to_mask(arg: &str, mask: &mut Option<u32>) -> Result<()> {
    let values = tpm2_parse_pcr_argument(arg)?;
    if values.is_empty() {
        *mask = Some(0);
        return Ok(());
    }
    for v in &values {
        if v.hash != 0 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Not expecting hash algorithm specification in PCR mask value, refusing: {arg}"
            ));
        }
        if !v.value.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Not expecting hash value specification in PCR mask value, refusing: {arg}"
            ));
        }
    }
    let new_mask = tpm2_pcr_values_to_mask(&values, 0)
        .map_err(|e| log_error_errno!(e, "Could not get pcr values mask"))?;
    *mask = Some(mask.unwrap_or(0) | new_mask);
    Ok(())
}
