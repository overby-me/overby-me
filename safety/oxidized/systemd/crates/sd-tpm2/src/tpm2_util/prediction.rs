//! Predictions of PCR values, policies made from them, and the policies of systemd-pcrlock that wrap them.

use std::fs::File;

use indexmap::IndexSet;
use nix::fcntl::OFlag;
use sd_basic::creds_util::{
    CREDENTIAL_ENCRYPTED_SIZE_MAX, CredentialFlags, ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY,
    decrypt_credential_and_warn, get_encrypted_system_credentials_dir,
};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full, search_and_fopen};
use sd_basic::hexdecoct::unhexmem;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::time::now;
use sd_basic::user_util::UID_INVALID;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_info, log_warning_errno, log_warning_errno_field,
};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, Builder, DispatchFlags, Value, VariantType};
use std::os::fd::AsFd;

use super::*;
use crate::log_debug_synthetic;
use crate::tss::*;

pub const TPM2_N_HASH_ALGORITHMS: usize = TPM2_HASH_ALGORITHMS.len();

/// How many branches TPM2_PolicyOR() takes.
const POLICY_OR_MAX: usize = 8;

/// The position of an algorithm in `Tpm2PCRPredictionResult::hash`.
pub fn tpm2_hash_algorithm_index(algorithm: TPM2_ALG_ID) -> Option<usize> {
    TPM2_HASH_ALGORITHMS.iter().position(|a| *a == algorithm)
}

/// For fields with the name of a hash algorithm that predictions can have.
pub fn json_dispatch_tpm2_algorithm(
    _name: &str,
    v: &Value,
    flags: DispatchFlags,
    algorithm: &mut TPM2_ALG_ID,
) -> Result<()> {
    let s = v.as_str();
    match s.map(tpm2_hash_alg_from_string) {
        Some(Ok(a)) if tpm2_hash_algorithm_index(a).is_some() => {
            *algorithm = a;
            Ok(())
        }
        _ => {
            json::json_log!(
                v,
                flags,
                "Invalid hash algorithm: {}",
                s.unwrap_or("(null)")
            );
            Err(Errno::EINVAL)
        }
    }
}

/// One value a PCR may have, in all banks. An empty digest means that it is not known for that bank.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Tpm2PCRPredictionResult {
    pub hash: [Tpm2bDigest; TPM2_N_HASH_ALGORITHMS],
}

impl Tpm2PCRPredictionResult {
    pub fn get_hash(&self, alg: TPM2_ALG_ID) -> Option<&Tpm2bDigest> {
        tpm2_hash_algorithm_index(alg)
            .map(|i| &self.hash[i])
            .filter(|h| !h.is_empty())
    }

    pub fn get_hash_mut(&mut self, alg: TPM2_ALG_ID) -> Option<&mut Tpm2bDigest> {
        tpm2_hash_algorithm_index(alg)
            .map(|i| &mut self.hash[i])
            .filter(|h| !h.is_empty())
    }
}

/// The values each PCR may have, in the order in which they were found. `pcrs` is the mask of the PCRs covered.
#[derive(Clone, Debug, Default)]
pub struct Tpm2PCRPrediction {
    pub pcrs: u32,
    pub results: [IndexSet<Tpm2PCRPredictionResult>; TPM2_PCRS_MAX as usize],
}

/// Whether both allow the same values in the bank of `algorithm`.
pub fn tpm2_pcr_prediction_equal(
    a: &Tpm2PCRPrediction,
    b: &Tpm2PCRPrediction,
    algorithm: TPM2_ALG_ID,
) -> bool {
    if a.pcrs != b.pcrs {
        return false;
    }
    let Some(i) = tpm2_hash_algorithm_index(algorithm) else {
        return false;
    };
    let covers = |a: &IndexSet<Tpm2PCRPredictionResult>, b: &IndexSet<Tpm2PCRPredictionResult>| {
        a.iter().all(|x| b.iter().any(|y| x.hash[i] == y.hash[i]))
    };
    a.results
        .iter()
        .zip(&b.results)
        .all(|(a, b)| covers(a, b) && covers(b, a))
}

/// An array of objects with a PCR and the values it may have in the bank of `algorithm`.
pub fn tpm2_pcr_prediction_to_json(
    prediction: &Tpm2PCRPrediction,
    algorithm: TPM2_ALG_ID,
) -> Result<Value> {
    let mut array = Vec::new();
    for pcr in pcrs_in_mask(prediction.pcrs) {
        let values: Vec<Value> = prediction.results[pcr as usize]
            .iter()
            .filter_map(|banks| banks.get_hash(algorithm))
            .map(|hash| json::hex(hash))
            .collect();
        if !values.is_empty() {
            array.push(
                Builder::new()
                    .integer("pcr", pcr)
                    .pair("values", values)
                    .build(),
            );
        }
    }
    Ok(array.into())
}

/// Adds what `tpm2_pcr_prediction_to_json()` made to `prediction`.
///
/// # Panics
/// If predictions do not have the hash algorithm, which the caller has to check.
#[expect(clippy::expect_used, reason = "upstream has an assertion there")]
pub fn tpm2_pcr_prediction_from_json(
    prediction: &mut Tpm2PCRPrediction,
    algorithm: TPM2_ALG_ID,
    v: &Value,
) -> Result<()> {
    let alg_index =
        tpm2_hash_algorithm_index(algorithm).expect("a hash algorithm that predictions have");
    let refuse = |why: &str| Err(log_error_synthetic!(Errno::EBADMSG, "{why}"));

    let Some(array) = v.as_array() else {
        return refuse("PCR variant array is not an array.");
    };
    for entry in array {
        let Some(nr) = entry.get("pcr") else {
            return refuse("PCR array entry lacks PCR index field");
        };
        let Some(nr) = json::unsigned(nr).filter(|n| *n < u64::from(TPM2_PCRS_MAX)) else {
            return refuse("PCR array entry PCR index is not an integer in the range 0\u{2026}23");
        };
        let Some(values) = entry.get("values") else {
            return refuse("PCR array entry lacks values field");
        };
        let Some(values) = values.as_array() else {
            return refuse("PCR array entry values field is not an array");
        };
        prediction.pcrs |= 1 << nr;
        for v in values {
            let hash = v
                .as_str()
                .ok_or(Errno::EINVAL)
                .and_then(unhexmem)
                .inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to decode PCR policy array hash value");
                })?;
            if hash.is_empty() {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "PCR policy array hash value is zero."
                ));
            }
            if hash.len() > TPM2B_DIGEST_MAX {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "PCR policy array hash value is too large."
                ));
            }
            let mut banks = Tpm2PCRPredictionResult::default();
            banks.hash[alg_index] = hash;
            // Duplicates are fine.
            prediction.results[nr as usize].insert(banks);
        }
    }
    Ok(())
}

/// The digest of the policy `tpm2_policy_super_pcr()` makes: one PolicyPCR for all PCRs with exactly one value, then
/// for each of the others a PolicyOR of a PolicyPCR per value. The policy so far goes into every branch, so this extends
/// what `pcr_policy` has.
///
/// # Panics
/// If a PCR has more values than a PolicyOR has branches, which `tpm2_pcr_prediction_from_json()` refuses.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn tpm2_calculate_policy_super_pcr(
    prediction: &Tpm2PCRPrediction,
    algorithm: TPM2_ALG_ID,
    pcr_policy: &mut Tpm2bDigest,
) -> Result<()> {
    let mut super_pcr_policy_digest = pcr_policy.clone();

    let mut single_values = Vec::new();
    for pcr in pcrs_in_mask(prediction.pcrs) {
        let results = &prediction.results[pcr as usize];
        if results.len() != 1 {
            continue;
        }
        log_debug!("Including PCR {pcr} in single value PolicyPCR expression");
        if let Some(hash) = results[0].get_hash(algorithm) {
            single_values.push(Tpm2PCRValue {
                index: pcr,
                hash: algorithm,
                value: hash.clone(),
            });
        }
    }
    if !single_values.is_empty() {
        tpm2_calculate_policy_pcr(&single_values, &mut super_pcr_policy_digest)?;
    }

    for pcr in pcrs_in_mask(prediction.pcrs) {
        let results = &prediction.results[pcr as usize];
        if results.len() <= 1 {
            continue;
        }
        if results.len() > POLICY_OR_MAX {
            return Err(log_error_synthetic!(
                Errno::E2BIG,
                "PCR policies with more than 8 alternatives per PCR are currently not supported."
            ));
        }
        let mut variants = Vec::new();
        for hash in results.iter().filter_map(|banks| banks.get_hash(algorithm)) {
            let mut pcr_policy_digest = super_pcr_policy_digest.clone();
            let value = Tpm2PCRValue {
                index: pcr,
                hash: algorithm,
                value: hash.clone(),
            };
            tpm2_calculate_policy_pcr(&[value], &mut pcr_policy_digest)?;
            variants.push(pcr_policy_digest);
            log_debug!(
                "Calculated PCR policy variant {} for PCR {pcr}",
                variants.len()
            );
        }
        assert!(
            (2..=POLICY_OR_MAX).contains(&variants.len()),
            "PolicyOR takes 2 to 8 branches"
        );

        tpm2_calculate_policy_or(&variants, &mut super_pcr_policy_digest)?;
        log_debug!("Combined {} variants in OR policy.", variants.len());
    }

    *pcr_policy = super_pcr_policy_digest;
    Ok(())
}

/// Submits the policy to a fresh session. `EUCLEAN`: a PCR changed meanwhile, the session has to be restarted.
/// `ENOANO`: a PCR has none of the values.
///
/// # Panics
/// Never, unless the number of branches is miscounted.
#[expect(clippy::panic_in_result_fn, reason = "upstream has the same assertion")]
pub fn tpm2_policy_super_pcr(
    c: &Tpm2Context,
    session: &Tpm2Handle,
    prediction: &Tpm2PCRPrediction,
    algorithm: TPM2_ALG_ID,
) -> Result<()> {
    let mut previous_policy_digest = vec![0; TPM2_SHA256_DIGEST_SIZE];

    let mut single_value_pcrs = 0;
    for pcr in pcrs_in_mask(prediction.pcrs) {
        if prediction.results[pcr as usize].len() == 1 {
            log_debug!("Including PCR {pcr} in single value PolicyPCR expression");
            single_value_pcrs |= 1 << pcr;
        }
    }
    if single_value_pcrs != 0 {
        let selection = tpm2_tpml_pcr_selection_from_mask(single_value_pcrs, algorithm);
        previous_policy_digest = tpm2_policy_pcr(c, session, &selection).map_err(|e| match e {
            Errno::EUCLEAN => log_debug_errno_field!(
                e,
                "PCR state changed while submitting the combined PolicyPCR expression, session needs to be restarted."
            ),
            _ => log_error_errno!(e, "Failed to submit PCR policy to TPM"),
        })?;
    }

    for pcr in pcrs_in_mask(prediction.pcrs) {
        let results = &prediction.results[pcr as usize];
        if !(1..=POLICY_OR_MAX).contains(&results.len()) {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Number of variants per PCR not in range 1\u{2026}8"
            ));
        }
        if results.len() == 1 {
            continue;
        }

        log_debug!("Submitting PCR/OR policy for PCR {pcr}");
        let selection = tpm2_tpml_pcr_selection_from_mask(1 << pcr, algorithm);
        tpm2_policy_pcr(c, session, &selection).map_err(|e| match e {
            Errno::EUCLEAN => log_debug_synthetic!(
                e,
                "PCR state changed while submitting the PolicyPCR expression for PCR {pcr}, session needs to be restarted."
            ),
            _ => log_error_errno!(e, "Failed to submit PCR policy to TPM"),
        })?;

        let mut branches = Vec::new();
        for hash in results.iter().filter_map(|banks| banks.get_hash(algorithm)) {
            let mut pcr_policy_digest = previous_policy_digest.clone();
            let value = Tpm2PCRValue {
                index: pcr,
                hash: algorithm,
                value: hash.clone(),
            };
            tpm2_calculate_policy_pcr(&[value], &mut pcr_policy_digest)
                .map_err(|e| log_error_errno!(e, "Failed to calculate PolicyPCR"))?;
            branches.push(pcr_policy_digest);
        }
        assert_eq!(branches.len(), results.len(), "one branch for each value");

        previous_policy_digest = tpm2_policy_or(c, session, &branches).map_err(|e| match e {
            Errno::ENOANO => log_error_synthetic!(
                e,
                "None of the alternative values for PCR {pcr} encoded in policy match the current TPM state. Either the system has been tampered with or the provided policy is incorrect."
            ),
            _ => log_error_errno!(e, "Failed to submit OR policy to TPM"),
        })?;
    }
    Ok(())
}

/// The contents of pcrlock.json.
#[derive(Clone, Debug, Default)]
pub struct Tpm2PCRLockPolicy {
    pub algorithm: TPM2_ALG_ID,
    pub prediction: Tpm2PCRPrediction,
    pub prediction_json: Option<Value>,
    pub nv_index: TPM2_HANDLE,
    pub nv_handle: Vec<u8>,
    pub nv_public: Vec<u8>,
    pub srk_handle: Vec<u8>,
    pub pin_public: Vec<u8>,
    pub pin_private: Vec<u8>,
}

/// Looks for a policy file, "pcrlock.json" unless a name or an absolute path is given.
pub fn tpm2_pcrlock_search_file(path: Option<&str>) -> Result<(File, String)> {
    let path = path.unwrap_or("pcrlock.json");
    let search = ["/run/systemd", "/var/lib/systemd"].map(String::from);
    search_and_fopen(path, None, &search)
        .map_err(|e| log_debug_errno!(e, "Failed to find TPM2 pcrlock policy file '{path}'"))
}

pub fn tpm2_pcrlock_policy_from_json(v: &Value) -> Result<Tpm2PCRLockPolicy> {
    fn prediction_json(
        _: &str,
        v: &Value,
        _: DispatchFlags,
        target: &mut Option<Value>,
    ) -> Result<()> {
        *target = Some(v.clone());
        Ok(())
    }
    // "nvIndex" has no type, since integers may come as strings as well.
    static POLICY_DISPATCH: &[json::DispatchField<Tpm2PCRLockPolicy>] = sd_varlink::dispatch_table! { Tpm2PCRLockPolicy;
        "pcrBank",    VariantType::String, json_dispatch_tpm2_algorithm, algorithm,       json::MANDATORY;
        "pcrValues",  VariantType::Array,  prediction_json,              prediction_json, json::MANDATORY;
        "nvIndex",    _,                   json::dispatch_uint32,        nv_index,        json::MANDATORY;
        "nvHandle",   VariantType::String, json::dispatch_unbase64,      nv_handle,       json::MANDATORY;
        "nvPublic",   VariantType::String, json::dispatch_unbase64,      nv_public,       json::MANDATORY;
        "srkHandle",  VariantType::String, json::dispatch_unbase64,      srk_handle,      json::MANDATORY;
        "pinPublic",  VariantType::String, json::dispatch_unbase64,      pin_public,      json::MANDATORY;
        "pinPrivate", VariantType::String, json::dispatch_unbase64,      pin_private,     json::MANDATORY;
    };

    let mut policy = Tpm2PCRLockPolicy::default();
    json::dispatch(v, POLICY_DISPATCH, DispatchFlags::LOG, &mut policy)?;
    let values = policy.prediction_json.as_ref().ok_or(Errno::ENXIO)?;
    tpm2_pcr_prediction_from_json(&mut policy.prediction, policy.algorithm, values)?;
    Ok(policy)
}

/// `None` if there is no policy file.
pub fn tpm2_pcrlock_policy_load(path: Option<&str>) -> Result<Option<Tpm2PCRLockPolicy>> {
    let (mut f, discovered_path) = match tpm2_pcrlock_search_file(path) {
        Err(Errno::ENOENT) => return Ok(None),
        r => r.map_err(|e| log_error_errno!(e, "Failed to load TPM2 pcrlock policy file"))?,
    };
    let v = json::parse_file(&mut f, Some(&discovered_path), json::ParseFlags::empty()).map_err(
        |e| {
            log_error_errno!(
                e.errno,
                "Failed to parse existing pcrlock policy file '{discovered_path}'"
            )
        },
    )?;
    tpm2_pcrlock_policy_from_json(&v).map(Some)
}

fn pcrlock_policy_load_credential(name: &str, data: &[u8]) -> Result<Tpm2PCRLockPolicy> {
    // The name was in lower case when it was encrypted.
    let c = name.to_ascii_lowercase();
    let decoded = decrypt_credential_and_warn(
        Some(&c),
        now(libc::CLOCK_REALTIME),
        UID_INVALID,
        data,
        CredentialFlags::ALLOW_NULL,
    )?;
    if decoded.contains(&0) {
        return Err(log_error_errno_field!(
            Errno::EBADMSG,
            "Credential '{name}' contains embedded NUL byte, refusing."
        ));
    }
    let v = json::parse(&decoded, json::ParseFlags::empty())
        .map_err(|e| log_error_errno!(e.errno, "Failed to parse pcrlock policy"))?;
    tpm2_pcrlock_policy_from_json(&v)
}

/// During boot /var/ is not there yet. For root file systems locked with a pcrlock policy the ESP or XBOOTLDR partition
/// has copies of it as plaintext credentials, possibly those of several installations, which is why the SRK and the NV
/// index of the LUKS2 header are the search key.
pub fn tpm2_pcrlock_policy_from_credentials(
    srk: &[u8],
    nv: &[u8],
) -> Result<Option<Tpm2PCRLockPolicy>> {
    let dp = get_encrypted_system_credentials_dir()
        .map_err(|e| log_error_errno!(e, "Failed to get encrypted system credentials directory"))?;
    let dfd = match nix::fcntl::open(
        dp.as_str(),
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
    ) {
        Err(nix::Error::ENOENT) => {
            log_debug!("No encrypted system credentials passed.");
            return Ok(None);
        }
        r => r.inspect_err(|e| {
            log_error_errno_field!(e, "Failed to open system credentials directory.");
        })?,
    };
    let entries = readdir_all(dfd.as_fd(), RecurseDirFlags::IGNORE_DOT)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate system credentials"))?;
    for d in &entries {
        let name = d.name.to_string_lossy();
        let name = name.as_ref();
        // VFAT does not care about case.
        if !name
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("pcrlock."))
        {
            continue;
        }
        let data = match read_full_file_full(
            dfd.as_fd(),
            name,
            None,
            Some(CREDENTIAL_ENCRYPTED_SIZE_MAX),
            ReadFullFileFlags::UNBASE64 | ReadFullFileFlags::FAIL_WHEN_LARGER,
            None,
        ) {
            Ok(data) => data,
            Err(Errno::ENOENT) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to read credentials file {dp}/{name}, skipping");
                continue;
            }
        };
        let policy = match pcrlock_policy_load_credential(name, &data) {
            Ok(v) => v,
            Err(e) => {
                log_warning_errno_field!(
                    e,
                    "Loading of pcrlock policy from credential '{ENCRYPTED_SYSTEM_CREDENTIALS_DIRECTORY}/{name}' failed, skipping."
                );
                continue;
            }
        };
        if srk == policy.srk_handle && nv == policy.nv_handle {
            return Ok(Some(policy));
        }
    }
    log_info!("No pcrlock policy found among system credentials.");
    Ok(None)
}

#[cfg(test)]
#[path = "../tests/prediction.rs"]
mod tests;
