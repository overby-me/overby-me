//! The policy made from the prediction, and the NV index that has it.
//!
//! The predicted values of the PCRs, with alternatives, are turned into a policy of PolicyPCR and PolicyOR expressions,
//! whose digest is stored in an NV index. What is to be locked, such as the key of a disk, gets a PolicyAuthorizeNV
//! expression that refers to that index, so it can be unlocked with whatever policy the index has at that time. If a
//! component of the boot process changes, there is a new prediction, and writing it to the index makes the old ones
//! void.
//!
//! Everybody may read the index. Writing takes a PIN, made up by us or given by the user, with which the user can also
//! recover. The PIN itself is sealed in the TPM, locked with the same index, so an update is only possible if the
//! current policy is satisfied.
//!
//! The JSON file has what is needed to use all this: how to refer to the index and the storage root key, the sealed
//! PIN, and the prediction. None of that is secret. For root file systems there is a copy for the initrd in the boot
//! partition.

use nix::fcntl::AT_FDCWD;
use sd_basic::ansi_color::{ansi_green, ansi_highlight_cyan, ansi_normal, ansi_red, ansi_yellow};
use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_auto};
use sd_basic::creds_util::{CRED_AES256_GCM_BY_NULL, CredentialFlags, encrypt_credential_and_warn};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::fileio::{WriteStringFileFlags, write_base64_file_at, write_string_file};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_get_max_level};
use sd_basic::memory_util::Erased;
use sd_basic::path_util::{filename_is_valid, path_join};
use sd_basic::recovery_key::make_recovery_key;
use sd_basic::time::{USEC_INFINITY, Usec, format_timespan, now, usec_sub_unsigned};
use sd_basic::user_util::UID_INVALID;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full_errno_field, log_info, log_notice,
};
use sd_boot_shared::boot_entry::boot_entry_token_ensure;
use sd_boot_shared::creds_util::get_global_boot_credentials_path;
use sd_shared::log_error_synthetic;
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::*;
use sd_varlink::json::{self, Builder, FormatFlags};

use crate::event_log::event_log_load_and_process;
use crate::predict::{DEFAULT_PCR_MASK, event_log_reduce_to_safe_pcrs, tpm2_pcr_prediction_run};
use crate::{Args, RecoveryPinMode};

/// How often we try again if a PCR changes while we unseal the PIN.
const PCRLOCK_RETRY_UNSEAL_MAX: u32 = 16;

const INITRD_POLICY_PATH: &str = "/run/systemd/pcrlock.json";
const POLICY_PATH: &str = "/var/lib/systemd/pcrlock.json";

struct Stopwatch(Usec);

impl Stopwatch {
    fn start() -> Self {
        Self(now(libc::CLOCK_MONOTONIC))
    }

    fn elapsed(&self) -> String {
        format_timespan(usec_sub_unsigned(now(libc::CLOCK_MONOTONIC), self.0), 1)
    }
}

/// Returns whether there was one.
fn remove_policy_file(path: &str) -> Result<bool> {
    match nix::unistd::unlink(path) {
        Ok(()) => {
            log_info!("Removed policy file '{path}'.");
            Ok(true)
        }
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(log_error_errno!(e, "Failed to remove policy file '{path}'")),
    }
}

/// The path of the credential, and the name encrypted into it: without the suffix, which PID 1 takes off, and in lower
/// case, as VFAT does not keep the case.
fn determine_boot_policy_file(args: &mut Args) -> Result<Option<(String, String)>> {
    let Some(path) = get_global_boot_credentials_path()? else {
        return Ok(None);
    };
    let machine_id =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to read machine ID"))?;
    boot_entry_token_ensure(None, None, machine_id, false, &mut args.entry_token)?;
    let name = format!(
        "pcrlock.{}",
        args.entry_token.token.as_deref().unwrap_or_default()
    );
    let file_name = format!("{name}.cred");
    if !filename_is_valid(&file_name) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Credential name '{file_name}' would not be a valid file name, refusing."
        ));
    }
    Ok(Some((
        path_join(&[&path, &file_name]),
        name.to_ascii_lowercase(),
    )))
}

fn write_boot_policy_file(args: &mut Args, json_text: &str) -> Result<()> {
    let Some((file, credential_name)) = determine_boot_policy_file(args)? else {
        log_info!("Did not find XBOOTLDR/ESP partition, not writing boot policy file.");
        return Ok(());
    };
    let encoded = encrypt_credential_and_warn(
        CRED_AES256_GCM_BY_NULL,
        Some(&credential_name),
        now(libc::CLOCK_REALTIME),
        USEC_INFINITY,
        UID_INVALID,
        json_text.as_bytes(),
        CredentialFlags::ALLOW_NULL,
    )
    .map_err(|e| log_error_errno!(e, "Failed to encode policy as credential"))?;
    let flags = WriteStringFileFlags::ATOMIC
        | WriteStringFileFlags::CREATE
        | WriteStringFileFlags::SYNC
        | WriteStringFileFlags::MKDIR_0755
        | WriteStringFileFlags::LABEL;
    write_base64_file_at(AT_FDCWD, &file, &encoded, flags)
        .map_err(|e| log_error_errno!(e, "Failed to write boot policy file to '{file}'"))?;
    log_info!("Written new boot policy to '{file}'.");
    Ok(())
}

/// The recovery PIN if there has to be a new one: from the user, or made up for a new policy.
fn acquire_recovery_pin(mode: RecoveryPinMode, have_old_policy: bool) -> Result<Option<Erased>> {
    if mode == RecoveryPinMode::Query {
        let pin = getenv_steal_erase("PIN")
            .map_err(|e| log_error_errno!(e, "Failed to acquire PIN from environment"))?;
        if let Some(pin) = pin {
            return Ok(Some(pin.into_bytes().into()));
        }
        let req = AskPasswordRequest {
            message: Some("Recovery PIN"),
            keyring: None,
            icon: None,
            id: Some("pcrlock-recovery-pin"),
            credential: Some("pcrlock.recovery-pin"),
            flag_file: None,
            tty_fd: None,
            hup_fd: None,
            until: USEC_INFINITY,
        };
        let pins = ask_password_auto(&req, AskPasswordFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to query for recovery PIN"))?;
        let [pin] = &pins[..] else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Expected a single PIN only."
            ));
        };
        return Ok(Some(pin.as_bytes().to_vec().into()));
    }
    if have_old_policy {
        return Ok(None);
    }
    let pin = make_recovery_key()
        .map_err(|e| log_error_errno!(e, "Failed to generate a randomized recovery PIN"))?;
    if mode == RecoveryPinMode::Show {
        println!(
            "{} Selected recovery PIN is: {}{pin}{}",
            glyph(Glyph::LockAndKey),
            ansi_highlight_cyan(),
            ansi_normal()
        );
    }
    Ok(Some(pin.into_bytes().into()))
}

/// The authValue made from the PIN of the current policy, which the TPM tells us if that is satisfied.
fn unseal_pin(
    tc: &Tpm2Context,
    old_policy: &Tpm2PCRLockPolicy,
    srk_handle: &Tpm2Handle,
    nv_handle: Option<&Tpm2Handle>,
    encryption_session: &Tpm2Handle,
) -> Result<Erased> {
    log_debug!("Retrieving PIN from sealed data.");
    let stopwatch = Stopwatch::start();
    let mut attempt = 0;
    let secret = loop {
        let policy_session =
            tpm2_make_policy_session(tc, Some(srk_handle), Some(encryption_session))
                .map_err(|e| log_error_errno!(e, "Failed to allocate policy session"))?;
        match tpm2_policy_super_pcr(
            tc,
            &policy_session,
            &old_policy.prediction,
            old_policy.algorithm,
        ) {
            Err(Errno::EUCLEAN) if attempt < PCRLOCK_RETRY_UNSEAL_MAX => {
                attempt += 1;
                log_debug!(
                    "Trying again (attempt {attempt}), as PCR values changed while submitting the policy."
                );
                continue;
            }
            Err(e @ Errno::EUCLEAN) => {
                return Err(log_full_errno_field!(
                    LOG_ERR,
                    e,
                    "PCR values kept changing while submitting the policy, giving up after {} attempts. Something on this system extends a PCR continuously.",
                    attempt + 1
                ));
            }
            r => r?,
        }
        let nv_handle = nv_handle.ok_or_else(|| {
            log_error_synthetic!(
                Errno::EINVAL,
                "The policy file refers to no NV index, refusing."
            )
        })?;
        tpm2_policy_authorize_nv(tc, &policy_session, nv_handle)
            .map_err(|e| log_error_errno!(e, "Failed to submit AuthorizeNV policy"))?;
        match tpm2_unseal_data(
            tc,
            &old_policy.pin_public,
            &old_policy.pin_private,
            srk_handle,
            Some(&policy_session),
            Some(encryption_session),
        ) {
            Ok(secret) => break secret,
            Err(Errno::ESTALE) if attempt < PCRLOCK_RETRY_UNSEAL_MAX => {
                attempt += 1;
                log_debug!(
                    "Trying again (attempt {attempt}), as PCR values changed during unlock attempt."
                );
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to unseal PIN")),
        }
    };
    if secret.len() > TPM2B_AUTH_MAX {
        return Err(log_error_synthetic!(
            Errno::E2BIG,
            "Decrypted PIN too large."
        ));
    }
    log_info!("Retrieved PIN from TPM2 in {}.", stopwatch.elapsed());
    Ok(secret)
}

/// The NV index, new or as it was: only with the PIN its contents can be changed.
fn define_nv_index(
    tc: &Tpm2Context,
    encryption_session: &Tpm2Handle,
    pin_handle: &Tpm2Handle,
    requested_nv_index: TPM2_HANDLE,
) -> Result<(TPM2_HANDLE, Tpm2Handle, TpmsNvPublic)> {
    let pin_name = tpm2_get_name(tc, pin_handle)
        .map_err(|e| log_error_errno!(e, "Failed to get name of PIN from TPM2"))?;
    let mut recovery_policy_digest = vec![0; TPM2_SHA256_DIGEST_SIZE];
    tpm2_calculate_policy_signed(&mut recovery_policy_digest, &pin_name)
        .map_err(|e| log_error_errno!(e, "Failed to calculate PolicySigned policy"))?;
    log_debug!("Allocating NV index to write PCR policy to...");
    tpm2_define_policy_nv_index(
        tc,
        Some(encryption_session),
        requested_nv_index,
        Some(&recovery_policy_digest),
    )
    .map_err(|e| match e {
        Errno::EEXIST => {
            log_error_synthetic!(e, "NV index 0x{requested_nv_index:x} already allocated.")
        }
        _ => log_error_errno!(e, "Failed to allocate NV index"),
    })
}

/// Predicts the PCR values and puts a policy for them into the NV index. Without `force` nothing is done if it is the
/// same policy as before, and false returned.
#[expect(clippy::too_many_lines, reason = "one step after the other, as in C")]
pub fn make_policy(
    args: &mut Args,
    force: bool,
    recovery_pin_mode: RecoveryPinMode,
) -> Result<bool> {
    let start = Stopwatch::start();
    let el = event_log_load_and_process(args)?;
    let algorithm = el.primary_algorithm.unwrap_or(TPM2_ALG_SHA256);
    let mut new_prediction = Tpm2PCRPrediction {
        pcrs: if args.pcr_mask != 0 {
            args.pcr_mask
        } else {
            DEFAULT_PCR_MASK
        },
        ..Tpm2PCRPrediction::default()
    };
    event_log_reduce_to_safe_pcrs(args, &el, &mut new_prediction.pcrs)?;
    if !force && new_prediction.pcrs == 0 {
        log_notice!(
            "Set of PCRs to use for policy is empty. Generated policy will not provide any protection in its current form. Proceeding."
        );
    }

    let predict = Stopwatch::start();
    tpm2_pcr_prediction_run(args, &el, &mut new_prediction)?;
    log_debug!("Predicted future PCRs in {}.", predict.elapsed());
    let new_prediction_json = tpm2_pcr_prediction_to_json(&new_prediction, algorithm)?;
    if log_get_max_level() >= LOG_DEBUG {
        let flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO;
        let _ = json::dump(Some(&new_prediction_json), flags, &mut std::io::stderr());
    }

    if args.policy_path.is_none() && args.pcrlock_path.is_some() {
        // What versions until 257 had by mistake
        log_notice!(
            "Specified --pcrlock= option for make-policy command. Please use --policy= instead."
        );
        args.policy_path.clone_from(&args.pcrlock_path);
    }
    let old_policy = tpm2_pcrlock_policy_load(args.policy_path.as_deref())?;
    let have_old_policy = old_policy.is_some();
    let mut policy = old_policy.unwrap_or_default();
    if have_old_policy {
        if args.nv_index != 0 && policy.nv_index != args.nv_index {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Stored policy references different NV index (0x{:x}) than specified (0x{:x}), refusing.",
                policy.nv_index,
                args.nv_index
            ));
        }
        if !force
            && policy.algorithm == algorithm
            && tpm2_pcr_prediction_equal(&policy.prediction, &new_prediction, algorithm)
        {
            log_info!("Prediction is identical to current policy, skipping update.");
            return Ok(false);
        }
    }

    let tc = tpm2_context_new_or_warn(None)?;
    if !tpm2_supports_command(&tc, TPM2_CC_PolicyAuthorizeNV) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM2 does not support PolicyAuthorizeNV command, refusing."
        ));
    }
    if !tpm2_supports_alg(&tc, TPM2_ALG_SHA256) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM2 does not support SHA-256 hash algorithm, refusing."
        ));
    }

    let srk_handle = match tpm2_deserialize(&tc, &policy.srk_handle)
        .map_err(|e| log_error_errno!(e, "Failed to deserialize SRK TR"))?
    {
        Some(h) => h,
        None => {
            let (_, srk) = tpm2_get_or_create_srk(&tc, None)
                .map_err(|e| log_error_errno!(e, "Failed to install SRK"))?;
            srk.handle
        }
    };
    let encryption_session = tpm2_make_encryption_session(&tc, Some(&srk_handle), None)
        .map_err(|e| log_error_errno!(e, "Failed to allocate encryption session"))?;

    let pin = acquire_recovery_pin(recovery_pin_mode, have_old_policy)?;
    let nv_handle = tpm2_deserialize(&tc, &policy.nv_handle)
        .map_err(|e| log_error_errno!(e, "Failed to deserialize NV index TR"))?;
    let auth = match pin {
        Some(pin) => {
            let pin = std::str::from_utf8(&pin).map_err(|_e| Errno::EINVAL);
            pin.and_then(|pin| tpm2_auth_value_from_pin(TPM2_ALG_SHA256, pin))
                .map(Erased::from)
                .map_err(|e| log_error_errno!(e, "Failed to hash PIN"))?
        }
        None => unseal_pin(
            &tc,
            &policy,
            &srk_handle,
            nv_handle.as_ref(),
            &encryption_session,
        )?,
    };

    // As an HMAC key the PIN can be used in PolicySigned.
    let pin_handle = tpm2_hmac_key_from_pin(&tc, Some(&encryption_session), &auth)?;

    let nv_index_stopwatch = Stopwatch::start();
    let mut nv_public = None;
    let (nv_index, nv_handle) = match nv_handle {
        Some(h) => (policy.nv_index, h),
        None => {
            let (index, handle, public) =
                define_nv_index(&tc, &encryption_session, &pin_handle, args.nv_index)?;
            nv_public = Some(public);
            (index, handle)
        }
    };

    let policy_session =
        tpm2_make_policy_session(&tc, Some(&srk_handle), Some(&encryption_session))
            .map_err(|e| log_error_errno!(e, "Failed to allocate policy session"))?;
    tpm2_policy_signed_hmac_sha256(&tc, &policy_session, &pin_handle, &auth)
        .map_err(|e| log_error_errno!(e, "Failed to submit authentication value policy"))?;

    log_debug!("Calculating new PCR policy to write...");
    let mut new_super_pcr_policy_digest = vec![0; TPM2_SHA256_DIGEST_SIZE];
    let pcr_policy = Stopwatch::start();
    tpm2_calculate_policy_super_pcr(&new_prediction, algorithm, &mut new_super_pcr_policy_digest)
        .map_err(|e| log_error_errno!(e, "Failed to calculate super PCR policy"))?;
    log_info!("Calculated new PCR policy in {}.", pcr_policy.elapsed());

    log_debug!("Writing new PCR policy to NV index...");
    tpm2_write_policy_nv_index(
        &tc,
        &policy_session,
        nv_index,
        &nv_handle,
        &new_super_pcr_policy_digest,
    )
    .map_err(|e| log_error_errno!(e, "Failed to write to NV index"))?;
    log_info!("Updated NV index in {}.", nv_index_stopwatch.elapsed());

    // An existing index has the rest already: the serializations, and the sealed PIN.
    if let Some(nv_public) = &nv_public {
        let mut authnv_policy_digest = vec![0; TPM2_SHA256_DIGEST_SIZE];
        tpm2_calculate_policy_authorize_nv(nv_public, &mut authnv_policy_digest)
            .map_err(|e| log_error_errno!(e, "Failed to calculate AuthorizeNV policy"))?;
        let pin_seal = Stopwatch::start();
        log_debug!("Sealing PIN to NV index policy...");
        (policy.pin_public, policy.pin_private) = tpm2_seal_data(
            &tc,
            &auth,
            &srk_handle,
            Some(&encryption_session),
            Some(&authnv_policy_digest),
        )
        .map_err(|e| log_error_errno!(e, "Failed to seal PIN to NV auth policy"))?;
        log_info!("Sealed PIN in {}.", pin_seal.elapsed());
        policy.nv_handle = tpm2_serialize(&tc, &nv_handle)
            .map_err(|e| log_error_errno!(e, "Failed to serialize NV index TR"))?;
        policy.nv_public = tpm2_marshal_nv_public(nv_public);
    }
    if policy.srk_handle.is_empty() {
        policy.srk_handle = tpm2_serialize(&tc, &srk_handle)
            .map_err(|e| log_error_errno!(e, "Failed to serialize SRK index TR"))?;
    }

    let configuration = Builder::new()
        .string("pcrBank", tpm2_hash_alg_to_string(algorithm))
        .pair("pcrValues", new_prediction_json)
        .unsigned("nvIndex", nv_index)
        .base64("nvHandle", &policy.nv_handle)
        .base64("nvPublic", &policy.nv_public)
        .base64("srkHandle", &policy.srk_handle)
        .base64("pinPublic", &policy.pin_public)
        .base64("pinPrivate", &policy.pin_private)
        .build();
    let text = json::format(&configuration, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format new configuration to JSON"))?;

    let default = if in_initrd() {
        INITRD_POLICY_PATH
    } else {
        POLICY_PATH
    };
    let path = args.policy_path.as_deref().unwrap_or(default);
    let flags = WriteStringFileFlags::CREATE
        | WriteStringFileFlags::ATOMIC
        | WriteStringFileFlags::SYNC
        | WriteStringFileFlags::MKDIR_0755
        | WriteStringFileFlags::LABEL;
    write_string_file(path, &text, flags)
        .map_err(|e| log_error_errno!(e, "Failed to write new configuration to '{path}'"))?;
    if args.policy_path.is_none() && !in_initrd() {
        remove_policy_file(INITRD_POLICY_PATH)?;
    }
    log_info!("Written new policy to '{path}' and digest to TPM2 NV index 0x{nv_index:x}.");

    let _ = write_boot_policy_file(args, &text);
    log_info!("Overall time spent: {}", start.elapsed());
    Ok(true)
}

pub fn verb_make_policy(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    make_policy(args, args.force, args.recovery_pin).map(|_| 0)
}

fn undefine_policy_nv_index(policy: &Tpm2PCRLockPolicy) -> Result<()> {
    let tc = tpm2_context_new_or_warn(None)?;
    let srk_handle = tpm2_deserialize(&tc, &policy.srk_handle)
        .map_err(|e| log_error_errno!(e, "Failed to deserialize SRK TR"))?;
    let nv_handle = tpm2_deserialize(&tc, &policy.nv_handle)
        .and_then(|h| h.ok_or(Errno::EINVAL))
        .map_err(|e| log_error_errno!(e, "Failed to deserialize NV TR"))?;
    let encryption_session = tpm2_make_encryption_session(&tc, srk_handle.as_ref(), None)?;
    tpm2_undefine_nv_index(&tc, Some(&encryption_session), policy.nv_index, &nv_handle)?;
    log_info!("Removed NV index 0x{:x}", policy.nv_index);
    Ok(())
}

/// Removes as much as possible and returns the first error.
pub fn remove_policy(args: &mut Args) -> Result<()> {
    let mut ret = Ok(());
    match tpm2_pcrlock_policy_load(args.policy_path.as_deref()) {
        Ok(None) => {
            log_info!("No policy found.");
            return Ok(());
        }
        Err(_) => {
            log_notice!("Failed to load old policy file, assuming it is corrupted, removing.")
        }
        Ok(Some(policy)) => {
            ret = undefine_policy_nv_index(&policy);
            if ret.is_err() {
                log_notice!(
                    "Failed to remove NV index, assuming data out of date, removing policy file."
                );
            }
        }
    }
    match args.policy_path.as_deref() {
        Some(path) => ret = ret.and(remove_policy_file(path).map(drop)),
        None => {
            for path in [POLICY_PATH, INITRD_POLICY_PATH] {
                ret = ret.and(remove_policy_file(path).map(drop));
            }
        }
    }
    let boot = determine_boot_policy_file(args).and_then(|file| match file {
        Some((path, _)) => remove_policy_file(&path).map(drop),
        None => {
            log_info!("Did not find XBOOTLDR/ESP partition, not removing boot policy file.");
            Ok(())
        }
    });
    ret.and(boot)
}

pub fn verb_remove_policy(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    remove_policy(args).map(|()| 0)
}

/// The exit status has a bit for everything that is missing.
pub fn verb_is_supported(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut s = tpm2_support();
    if s == Tpm2Support::FULL {
        let tc = tpm2_context_new_or_warn(None)?;
        let yes_no = |b| if b { "yes" } else { "no" };
        s.set(
            Tpm2Support::AUTHORIZE_NV,
            tpm2_supports_command(&tc, TPM2_CC_PolicyAuthorizeNV),
        );
        log_debug!(
            "PolicyAuthorizeNV supported: {}",
            yes_no(s.contains(Tpm2Support::AUTHORIZE_NV))
        );
        s.set(Tpm2Support::SHA256, tpm2_supports_alg(&tc, TPM2_ALG_SHA256));
        log_debug!(
            "SHA-256 supported: {}",
            yes_no(s.contains(Tpm2Support::SHA256))
        );
    }
    if !args.quiet {
        let (color, answer) = if s == Tpm2Support::FULL | Tpm2Support::API_PCRLOCK {
            (ansi_green(), "yes")
        } else if s.contains(Tpm2Support::FULL) {
            (ansi_red(), "obsolete")
        } else if s.is_empty() {
            (ansi_red(), "no")
        } else {
            (ansi_yellow(), "partial")
        };
        println!("{color}{answer}{}", ansi_normal());
    }
    Ok((!s & Tpm2Support::API_PCRLOCK).bits() as i32)
}
