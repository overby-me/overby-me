//! systemd-report-sign-tpm2: `src/report/report-sign-tpm2.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4";
}

mod key;
#[path = "../../report/src/varlink_service.rs"]
mod varlink_service;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, CommandDescription, command};
use sd_tpm2::tpm2_report::{
    Tpm2Report, Tpm2ReportComponent, Tpm2ReportOptions, Tpm2ReportSubject, tpm2_generate_report,
};
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::*;
use sd_varlink::interfaces::varlink_io_systemd_report_signer::VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER;
use sd_varlink::json::{self, Builder, DispatchField, Value, VariantType};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{Link, MethodFlags, Server, ServerFlags};

static CLI: Cli<()> = Cli {
    items: &[command(CommandDescription {
        names: &["systemd-report-sign-tpm2"],
        abstract_: "Get an attestation report from a Trusted Platform Module (TPM) that includes the hash of the \
                    system report.",
        man_pages: &["systemd-report-sign-tpm2@.service(8)"],
        ..CommandDescription::EMPTY
    })],
    options: varlink_service::OPTIONS,
};

/// All NvPCRs, and the PCRs that firmware, boot loaders and we ourselves use. PCR 6 has no fixed meaning, and of the
/// one of IMA (10) the report does not have the log.
fn make_default_report_options() -> Result<Tpm2ReportOptions> {
    const PCR_MASK: u32 = 1 << TPM2_PCR_PLATFORM_CODE
        | 1 << TPM2_PCR_PLATFORM_CONFIG
        | 1 << TPM2_PCR_EXTERNAL_CODE
        | 1 << TPM2_PCR_EXTERNAL_CONFIG
        | 1 << TPM2_PCR_BOOT_LOADER_CODE
        | 1 << TPM2_PCR_BOOT_LOADER_CONFIG
        | 1 << TPM2_PCR_SECURE_BOOT_POLICY
        | 1 << TPM2_PCR_KERNEL_INITRD
        | 1 << TPM2_PCR_KERNEL_BOOT
        | 1 << TPM2_PCR_KERNEL_CONFIG
        | 1 << TPM2_PCR_SYSEXTS
        | 1 << TPM2_PCR_SHIM_POLICY
        | 1 << TPM2_PCR_SYSTEM_IDENTITY;
    let nv_pcrs = tpm2_nvpcr_all_names().inspect_err(|e| {
        log_error_errno_field!(e, "Failed to obtain all NvPCR names");
    })?;
    Ok(Tpm2ReportOptions {
        pcr_mask: PCR_MASK,
        nv_pcrs,
    })
}

fn component_to_json(c: &Tpm2ReportComponent) -> Result<Value> {
    let scheme = match &c.signature {
        TpmtSignature::Rsa { sig_alg, hash, .. }
        | TpmtSignature::Ecc {
            sig_alg: sig_alg @ TPM2_ALG_ECDSA,
            hash,
            ..
        } => TpmtScheme::new(*sig_alg, *hash),
        TpmtSignature::Null => TpmtScheme::NULL,
        s => {
            return Err(log_error_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Unsupported signature scheme 0x{:x}",
                s.sig_alg()
            ));
        }
    };
    let mut v = Builder::new().string("type", c.subject.as_str());
    if let Tpm2ReportSubject::NvPcr {
        name,
        public,
        authenticated_data,
    } = &c.subject
    {
        let public = tpm2_tpms_nv_public_to_json(public)
            .map_err(|e| log_error_errno!(e, "Cannot convert NvPCR public area to JSON"))?;
        v = v
            .string("nvpcrName", name.as_str())
            .pair("nvPublic", public)
            .string("authenticatedData", authenticated_data.as_str());
    }
    let attest_info = tpm2_attest_info_to_json(&scheme, &c.attestation)
        .map_err(|e| log_error_errno!(e, "Cannot convert attestation info to JSON"))?;
    let signature = tpm2_tpmt_signature_to_json(&c.signature)
        .map_err(|e| log_error_errno!(e, "Cannot convert signature to JSON"))?;
    let pem = tpm2_tpmt_signature_to_pem(&c.signature)
        .map_err(|e| log_error_errno!(e, "Cannot convert signature to PEM"))?;
    Ok(v.pair("attestInfo", attest_info)
        .pair("signature", signature)
        .string("signaturePEM", pem.as_deref())
        .build())
}

fn reply_report(link: &Link<()>, report: &Tpm2Report, voucher: &[u8]) -> Result {
    let public = report.public_key.as_ref().ok_or(Errno::EINVAL)?;
    let key = tpm2_tpmt_public_to_json(public)
        .map_err(|e| log_error_errno!(e, "Cannot convert public key to JSON"))?;
    let key_pem = tpm2_tpmt_public_to_pem(public)
        .map_err(|e| log_error_errno!(e, "Cannot convert public key to PEM"))?;
    let components = report
        .components
        .iter()
        .map(component_to_json)
        .collect::<Result<Vec<_>>>()?;
    let data = Builder::new()
        .pair("eventLog", report.event_log.clone())
        .pair("publicKey", key)
        .string("publicKeyPEM", key_pem.as_str())
        .base64_non_empty("voucher", voucher)
        .pair("components", components)
        .build();
    link.reply(Builder::new().pair("data", vec![data]))
}

#[derive(Default)]
struct SignRequestParameters {
    digest: Vec<u8>,
    algorithm: Option<String>,
}

fn vl_method_sign(_: &mut (), link: &Link<()>, parameters: &Value, _: MethodFlags) -> Result {
    static DISPATCH_TABLE: &[DispatchField<SignRequestParameters>] = sd_varlink::dispatch_table! {
        SignRequestParameters;
        "digest",    VariantType::String, json::dispatch_unhex,  digest,    json::MANDATORY;
        "algorithm", VariantType::String, json::dispatch_string, algorithm, json::MANDATORY;
    };
    let mut p = SignRequestParameters::default();
    link.dispatch(parameters, DISPATCH_TABLE, &mut p)?;
    let Ok(algorithm) = tpm2_hash_alg_from_string(p.algorithm.as_deref().unwrap_or_default())
    else {
        return link.error_invalid_parameter_name("algorithm");
    };
    let external_data = match tpm2_digest_buf_to_data(algorithm, &p.digest) {
        Err(Errno::EINVAL) => return link.error_invalid_parameter_name("digest"),
        r => r.map_err(|e| log_error_errno!(e, "Failed to marshal digest"))?,
    };

    let options = make_default_report_options()?;
    let c = tpm2_context_new_or_warn(None)?;
    let (key, voucher) = key::acquire_key_handle(&c)
        .map_err(|e| log_error_errno!(e, "Failed to acquire a signing key handle"))?;
    let report = tpm2_generate_report(&c, &options, Some(&key), Some(&external_data))
        .map_err(|e| log_error_errno!(e, "Failed to generate TPM report"))?;
    reply_report(link, &report, &voucher)
}

fn vl_server() -> Result<i32> {
    let vs: Server<()> = varlink_server_new(ServerFlags::ROOT_ONLY | ServerFlags::MYSELF_ONLY);
    vs.add_interface(&VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    vs.bind_method_many(&[("io.systemd.Report.Signer.Sign", vl_method_sign)])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    vs.loop_auto(&mut ())
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if varlink_service::parse_argv(&CLI, argv)? {
        vl_server()
    } else {
        Ok(0)
    }
}

fn main() -> ExitCode {
    main_function(run)
}
