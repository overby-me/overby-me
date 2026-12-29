//! `src/shared/tpm2-report.c`: attestations of the state of the machine, for others to verify.

use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_debug_errno_field};
use sd_varlink::Varlink;
use sd_varlink::json::{self, Builder, FormatFlags, Value};

use crate::log_debug_synthetic;
use crate::tpm2_util::*;
use crate::tss::hash::hash;
use crate::tss::*;

/// How often we start again if somebody else used the TPM meanwhile.
const REPORT_GENERATE_RETRIES: u32 = 10;

/// What a report covers.
#[derive(Clone, Debug, Default)]
pub struct Tpm2ReportOptions {
    pub pcr_mask: u32,
    pub nv_pcrs: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum Tpm2ReportSubject {
    Pcr,
    /// `authenticated_data` is JSON about the NvPCR, whose digest the attestation has as extra data.
    NvPcr {
        name: String,
        public: TpmsNvPublic,
        authenticated_data: String,
    },
    /// The proof that nothing happened between the other attestations
    SessionAudit,
}

impl Tpm2ReportSubject {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pcr => "pcr",
            Self::NvPcr { .. } => "nvpcr",
            Self::SessionAudit => "session-audit",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Tpm2ReportComponent {
    pub subject: Tpm2ReportSubject,
    pub attestation: TpmsAttest,
    pub signature: TpmtSignature,
}

#[derive(Clone, Debug)]
pub struct Tpm2Report {
    pub event_log: Vec<Value>,
    /// `None` if the report was not signed.
    pub public_key: Option<TpmtPublic>,
    pub components: Vec<Tpm2ReportComponent>,
}

struct NvPCRReportRequest {
    name: String,
    public: TpmsNvPublic,
    handle: Tpm2Handle,
    authenticated_data: String,
}

fn make_nvpcr_report_request(c: &Tpm2Context, name: &str) -> Result<NvPCRReportRequest> {
    if !tpm2_nvpcr_name_is_valid(name) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Attempt to report NvPCR with invalid name '{name}', refusing"
        ));
    }
    let (nv_index, priority) = tpm2_nvpcr_get_index(name).inspect_err(|e| {
        log_debug_errno_field!(e, "Attempt to report invalid NvPCR '{name}'");
    })?;
    // Leaving it out would hide from the verifier that something is missing.
    let (public, _, handle) = tpm2_nv_index_to_handle(c, nv_index, None)
        .and_then(|h| h.ok_or(Errno::ENOENT))
        .inspect_err(|e| {
            log_debug_errno_field!(
                e,
                "Failed to obtain handle and public area for NvPCR '{name}'"
            );
        })?;
    let v = Builder::new()
        .string("name", name)
        .unsigned("priority", priority)
        .build();
    let authenticated_data = json::format(&v, FormatFlags::empty()).inspect_err(|e| {
        log_debug_errno_field!(e, "Failed to make qualifying data for NvPCR '{name}'");
    })?;
    log_debug!("Created NvPCR report request for '{name}', index 0x{nv_index:x}.");
    Ok(NvPCRReportRequest {
        name: name.to_owned(),
        public,
        handle,
        authenticated_data,
    })
}

fn certify_nvpcr(
    c: &Tpm2Context,
    audit_session: &Tpm2Handle,
    key: Option<&Tpm2Handle>,
    n: &NvPCRReportRequest,
) -> Result<Tpm2ReportComponent> {
    log_debug!("Fetching TPM attestation for NvPCR '{}'.", n.name);
    let alg = n.public.name_alg;
    let qualifying_data = hash(alg, &[n.authenticated_data.as_bytes()])
        .ok_or(Errno::EINVAL)
        .and_then(|digest| tpm2_digest_buf_to_data(alg, &digest))
        .inspect_err(|e| {
            log_debug_errno_field!(e, "Failed to create qualifying data for NvPCR attestation");
        })?;
    let (attestation, signature) = tpm2_nv_certify(
        c,
        None,
        None,
        Some(audit_session),
        key,
        &n.public,
        &n.handle,
        Some(&qualifying_data),
    )
    .inspect_err(|e| {
        log_debug_errno_field!(e, "Failed to fetch TPM attestation for NvPCR '{}'", n.name);
    })?;
    let subject = Tpm2ReportSubject::NvPcr {
        name: n.name.clone(),
        public: n.public.clone(),
        authenticated_data: n.authenticated_data.clone(),
    };
    Ok(Tpm2ReportComponent {
        subject,
        attestation,
        signature,
    })
}

/// The log as systemd-pcrlock has it, in the TCG's Canonical Event Log format.
fn read_event_log() -> Result<Vec<Value>> {
    let mut vl = Varlink::connect_address("/run/systemd/io.systemd.PCRLock")
        .map_err(|e| log_debug_errno!(e, "Failed to connect to pcrlock"))?;
    let replies = vl
        .collect("io.systemd.PCRLock.ReadEventLog", Value::NULL)
        .map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to issue io.systemd.PCRLock.ReadEventLog varlink call"
            )
        })?;
    let record = |mut r: Value| {
        r.get_mut("record").map(Value::take).ok_or_else(|| {
            log_debug_synthetic!(
                Errno::EBADMSG,
                "Reply from io.systemd.PCRLock.ReadEventLog lacks 'record' field."
            )
        })
    };
    replies.into_iter().map(record).collect()
}

/// A quote of the PCRs and an attestation of each NvPCR, in one audit session. If that is still exclusive at the end
/// there were no other commands in between, so all of it is the state at one time. `EBUSY` if it is not.
fn tpm2_generate_report_try(
    c: &Tpm2Context,
    key: Option<&Tpm2Handle>,
    pcrs: &TpmlPcrSelection,
    nv_pcrs: &[NvPCRReportRequest],
    external_data: Option<&[u8]>,
) -> Result<(Vec<Value>, Vec<Tpm2ReportComponent>)> {
    let audit_session = tpm2_make_exclusive_audit_session(c)?;
    let (attestation, signature) = tpm2_quote(c, None, Some(&audit_session), key, None, pcrs)?;
    let mut components = vec![Tpm2ReportComponent {
        subject: Tpm2ReportSubject::Pcr,
        attestation,
        signature,
    }];
    for n in nv_pcrs {
        components.push(certify_nvpcr(c, &audit_session, key, n)?);
    }

    // Before the check of the session: measurements are logged after they were made, so a log with more than we have
    // seen means that the session is not exclusive anymore.
    let event_log = read_event_log()?;

    let (attestation, signature) =
        tpm2_get_session_audit_digest(c, None, None, &audit_session, key, external_data)?;
    match attestation.attested {
        TpmuAttest::SessionAudit {
            exclusive_session: 0,
            ..
        } => {
            return Err(log_debug_synthetic!(
                Errno::EBUSY,
                "Audit session did not remain exclusive"
            ));
        }
        TpmuAttest::SessionAudit { .. } => {}
        _ => {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Unexpected audit session attestation tag 0x{:x}",
                attestation.attested.tag()
            ));
        }
    }
    components.push(Tpm2ReportComponent {
        subject: Tpm2ReportSubject::SessionAudit,
        attestation,
        signature,
    });
    Ok((event_log, components))
}

/// `key` has to be a restricted signing key. `external_data`, a digest with its algorithm, becomes part of what is
/// signed in the session audit.
pub fn tpm2_generate_report(
    c: &Tpm2Context,
    options: &Tpm2ReportOptions,
    key: Option<&Tpm2Handle>,
    external_data: Option<&[u8]>,
) -> Result<Tpm2Report> {
    const RESTRICTED_SIGNING: TPMA_OBJECT = TPMA_OBJECT_RESTRICTED | TPMA_OBJECT_SIGN_ENCRYPT;

    log_debug!("Generating TPM report.");
    let pcr_bank = tpm2_get_best_pcr_bank(c, options.pcr_mask).inspect_err(|r| {
        log_debug_errno_field!(r, "Failed to select PCR bank");
    })?;
    let pcrs = tpm2_tpml_pcr_selection_from_mask(options.pcr_mask, pcr_bank);
    let nv_pcrs = options
        .nv_pcrs
        .iter()
        .map(|name| make_nvpcr_report_request(c, name))
        .collect::<Result<Vec<_>>>()?;

    let public_key = match key {
        None => None,
        Some(key) => {
            let (public, _, _) = tpm2_read_public(c, None, key).inspect_err(|e| {
                log_debug_errno_field!(e, "Failed to read public area of signing key");
            })?;
            // These always have a scheme, so we need not choose one.
            if public.object_attributes & RESTRICTED_SIGNING != RESTRICTED_SIGNING {
                return Err(log_debug_synthetic!(
                    Errno::EINVAL,
                    "Supplied object is not a restricted signing key"
                ));
            }
            Some(public)
        }
    };
    if external_data.map_or(0, <[u8]>::len) > tpm2_max_data_size(c)? {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "External data size larger than supported by the TPM"
        ));
    }

    let mut retries = REPORT_GENERATE_RETRIES;
    loop {
        match tpm2_generate_report_try(c, key, &pcrs, &nv_pcrs, external_data) {
            Err(Errno::EBUSY) if retries > 0 => {
                log_debug!("Audit session lost exclusivity, retrying.");
                retries -= 1;
            }
            Err(e) => return Err(log_debug_errno_field!(e, "Failed to generate TPM report")),
            Ok((event_log, components)) => {
                return Ok(Tpm2Report {
                    event_log,
                    public_key,
                    components,
                });
            }
        }
    }
}
