//! The connection to a TPM, what it can do, and handles in it.

use std::rc::Rc;

use sd_basic::env_util::secure_getenv;
use sd_basic::path_util::{filename_is_valid, path_is_absolute, path_is_valid};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};

use crate::log_debug_synthetic;
use crate::tss::esys::{Esys, Tr};
use crate::tss::tcti::{self, OpenError, Tcti};
use crate::tss::*;

/// The minimum of the PC Client PTP specification, for TPMs that report nothing plausible.
const FALLBACK_MAX_NV_BUFFER_SIZE: u32 = 512;

const TPM2_CC_FIRST: TPM2_CC = 0x11f;
const TPM2_MAX_CAP_ALGS: u32 = 127;
const TPM2_MAX_CAP_CC: u32 = 256;
const TPM2_MAX_ECC_CURVES: u32 = 508;

struct Inner {
    esys: Esys,
    /// The transport and its parameter
    tcti: (String, String),
    // What is cached here can only change by a reset of the TPM, after which none of our handles are valid either.
    capability_algorithms: Vec<TpmsAlgProperty>,
    capability_commands: Vec<TPMA_CC>,
    capability_ecc_curves: Vec<TPM2_ECC_CURVE>,
    capability_pcrs: TpmlPcrSelection,
    max_nv_buffer_size: u16,
}

/// A connection to a TPM. Clones refer to the same one.
#[derive(Clone)]
pub struct Tpm2Context(Rc<Inner>);

impl Tpm2Context {
    pub fn esys(&self) -> &Esys {
        &self.0.esys
    }

    /// The transport, such as "device", and its parameter.
    pub fn tcti(&self) -> (&str, &str) {
        (&self.0.tcti.0, &self.0.tcti.1)
    }

    pub fn max_nv_buffer_size(&self) -> u16 {
        self.0.max_nv_buffer_size
    }

    pub fn capability_pcrs(&self) -> &TpmlPcrSelection {
        &self.0.capability_pcrs
    }

    pub fn capability_algorithms(&self) -> &[TpmsAlgProperty] {
        &self.0.capability_algorithms
    }
}

/// A handle that is flushed from the TPM when dropped, if it was created that way.
pub struct Tpm2Handle {
    context: Option<Tpm2Context>,
    tr: Tr,
    flush: bool,
}

impl Tpm2Handle {
    /// `flush` is for transient objects and sessions, which are ours.
    pub fn new(context: &Tpm2Context, tr: Tr, flush: bool) -> Self {
        Self {
            context: Some(context.clone()),
            tr,
            flush,
        }
    }

    /// One of the handles that always exist, such as `TPM2_RH_OWNER`.
    pub fn permanent(handle: TPM2_HANDLE) -> Self {
        Self {
            context: None,
            tr: Tr::permanent(handle),
            flush: false,
        }
    }

    pub fn tr(&self) -> &Tr {
        &self.tr
    }
}

impl Drop for Tpm2Handle {
    fn drop(&mut self) {
        if self.flush
            && let Some(c) = &self.context
            && let Err(rc) = c.esys().flush_context(&self.tr)
        {
            log_debug!("Failed to flush TPM handle, ignoring: {rc}");
        }
    }
}

/// The session that authorizes a command, or the authValue as password if there is none.
pub fn session_or_password<'a>(session: Option<&'a Tpm2Handle>, password: &'a Tr) -> &'a Tr {
    session.map_or(password, Tpm2Handle::tr)
}

/// The flag tells whether there is more.
fn get_capability(
    esys: &Esys,
    capability: TPM2_CAP,
    property: u32,
    count: u32,
) -> Result<(bool, TpmuCapabilities)> {
    log_debug!(
        "Getting TPM2 capability 0x{capability:04x} property 0x{property:04x} count {count}."
    );
    let r = esys.get_capability(capability, property, count).map_err(|rc| {
        if rc == Tss2Rc(TPM2_RC_VALUE) {
            return log_debug_synthetic!(
                Errno::ENXIO,
                "Requested TPM2 capability 0x{capability:04x} property 0x{property:04x} apparently doesn't exist: {rc}"
            );
        }
        log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to get TPM2 capability 0x{capability:04x} property 0x{property:04x}: {rc}"
        )
    })?;
    let provided = match r.1 {
        TpmuCapabilities::Algorithms(_) => TPM2_CAP_ALGS,
        TpmuCapabilities::Handles(_) => TPM2_CAP_HANDLES,
        TpmuCapabilities::Command(_) => TPM2_CAP_COMMANDS,
        TpmuCapabilities::AssignedPcr(_) => TPM2_CAP_PCRS,
        TpmuCapabilities::TpmProperties(_) => TPM2_CAP_TPM_PROPERTIES,
        TpmuCapabilities::EccCurves(_) => TPM2_CAP_ECC_CURVES,
    };
    if provided != capability {
        return Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "TPM provided wrong capability: 0x{provided:04x} instead of 0x{capability:04x}."
        ));
    }
    Ok(r)
}

fn get_capability_property(esys: &Esys, property: TPM2_PT) -> Result<u32> {
    let (_, c) = get_capability(esys, TPM2_CAP_TPM_PROPERTIES, property, 1)?;
    match c {
        TpmuCapabilities::TpmProperties(p) if p.first().is_some_and(|p| p.property == property) => {
            Ok(p[0].value)
        }
        _ => Err(log_debug_synthetic!(
            Errno::ENOENT,
            "TPM property 0x{property:04x} does not exist"
        )),
    }
}

pub fn tpm2_get_capability_property(c: &Tpm2Context, property: TPM2_PT) -> Result<u32> {
    get_capability_property(c.esys(), property)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tpm2VendorInfo {
    pub level: u32,
    pub revision_major: u32,
    pub revision_minor: u32,
    pub day_of_year: u32,
    pub year: u32,
    pub vendor_tpm_type: u32,
    pub firmware_version_major: u16,
    pub firmware_version_minor: u16,
    pub firmware_version2: u32,
    pub family_indicator: String,
    pub manufacturer: String,
    pub vendor_string: String,
}

/// A string to match against hwdb, in the style of the kernel's modalias.
pub fn tpm2_vendor_info_to_modalias(info: &Tpm2VendorInfo) -> String {
    format!(
        "fi{}:lv{}:rv{}.{}:sy{}:sd{}:mf{}:vs{}:ty{:x}:fw{}.{}.{}:",
        info.family_indicator,
        info.level,
        info.revision_major,
        info.revision_minor,
        info.year,
        info.day_of_year,
        info.manufacturer,
        info.vendor_string,
        info.vendor_tpm_type,
        info.firmware_version_major,
        info.firmware_version_minor,
        info.firmware_version2
    )
}

/// Drops spaces and NULs at the end, and replaces whatever is no visible ASCII character. What follows a NUL in the
/// middle stays, since it gets replaced as well.
fn mangle_vendor_chars(c: &[u8]) -> String {
    let end = c
        .iter()
        .rposition(|b| !matches!(b, b' ' | 0))
        .map_or(0, |n| n + 1);
    c[..end]
        .iter()
        .map(|b| {
            if b.is_ascii_graphic() {
                char::from(*b)
            } else {
                '_'
            }
        })
        .collect()
}

pub fn tpm2_get_vendor_info(c: &Tpm2Context) -> Result<Tpm2VendorInfo> {
    let (_, capabilities) = get_capability(
        c.esys(),
        TPM2_CAP_TPM_PROPERTIES,
        TPM2_PT_FAMILY_INDICATOR,
        TPM2_PT_FIRMWARE_VERSION_2 - TPM2_PT_FAMILY_INDICATOR + 1,
    )?;
    let TpmuCapabilities::TpmProperties(properties) = capabilities else {
        return Err(Errno::ENOTRECOVERABLE);
    };
    let mut info = Tpm2VendorInfo::default();
    let mut vendor_string = [0; 16];
    for TpmsTaggedProperty { property, value } in properties {
        let mut vendor =
            |n: usize| vendor_string[n * 4..][..4].copy_from_slice(&value.to_be_bytes());
        match property {
            TPM2_PT_FAMILY_INDICATOR => {
                info.family_indicator = mangle_vendor_chars(&value.to_be_bytes())
            }
            TPM2_PT_LEVEL => info.level = value,
            TPM2_PT_REVISION => {
                info.revision_major = value / 100;
                info.revision_minor = value % 100;
            }
            TPM2_PT_DAY_OF_YEAR => info.day_of_year = value,
            TPM2_PT_YEAR => info.year = value,
            TPM2_PT_MANUFACTURER => info.manufacturer = mangle_vendor_chars(&value.to_be_bytes()),
            TPM2_PT_VENDOR_STRING_1 => vendor(0),
            TPM2_PT_VENDOR_STRING_2 => vendor(1),
            TPM2_PT_VENDOR_STRING_3 => vendor(2),
            TPM2_PT_VENDOR_STRING_4 => vendor(3),
            TPM2_PT_VENDOR_TPM_TYPE => info.vendor_tpm_type = value,
            TPM2_PT_FIRMWARE_VERSION_1 => {
                info.firmware_version_major = (value >> 16) as u16;
                info.firmware_version_minor = value as u16;
            }
            TPM2_PT_FIRMWARE_VERSION_2 => info.firmware_version2 = value,
            _ => {}
        }
    }
    info.vendor_string = mangle_vendor_chars(&vendor_string);
    Ok(info)
}

fn command_code(cca: TPMA_CC) -> TPM2_CC {
    cca & TPMA_CC_COMMANDINDEX_MASK
}

/// What to ask for next if there is `more` than what ended with `last`. `None` for a TPM that does not get any further, which would
/// keep us forever.
fn next_property(more: bool, current: u32, last: u32) -> Option<u32> {
    let next = last.checked_add(1).filter(|_| more)?;
    if next <= current {
        log_debug!("TPM bug: says that there is more, but does not tell it.");
        return None;
    }
    Some(next)
}

fn cache_capabilities(esys: Esys, tcti: (String, String)) -> Result<Inner> {
    let mut capability_algorithms = Vec::new();
    let mut current = u32::from(TPM2_ALG_RSA);
    loop {
        let (more, c) = get_capability(&esys, TPM2_CAP_ALGS, current, TPM2_MAX_CAP_ALGS)?;
        let TpmuCapabilities::Algorithms(a) = c else {
            break;
        };
        let Some(last) = a.last() else { break };
        let next = next_property(more, current, u32::from(last.alg));
        capability_algorithms.extend(a);
        let Some(next) = next else { break };
        current = next;
    }

    let mut capability_commands = Vec::new();
    let mut current = TPM2_CC_FIRST;
    loop {
        let (more, c) = get_capability(&esys, TPM2_CAP_COMMANDS, current, TPM2_MAX_CAP_CC)?;
        let TpmuCapabilities::Command(a) = c else {
            break;
        };
        let Some(last) = a.last() else { break };
        let next = next_property(more, current, command_code(*last));
        capability_commands.extend(a);
        let Some(next) = next else { break };
        current = next;
    }

    let mut capability_ecc_curves = Vec::new();
    let mut current = u32::from(TPM2_ECC_NONE);
    loop {
        // ECC is optional, and there are TPMs without that do not return an empty list.
        let (more, c) =
            match get_capability(&esys, TPM2_CAP_ECC_CURVES, current, TPM2_MAX_ECC_CURVES) {
                Err(Errno::ENXIO) => break,
                r => r?,
            };
        let TpmuCapabilities::EccCurves(a) = c else {
            break;
        };
        let Some(last) = a.last() else { break };
        let next = next_property(more, current, u32::from(*last));
        capability_ecc_curves.extend(a);
        let Some(next) = next else { break };
        current = next;
    }

    let (more, c) = get_capability(&esys, TPM2_CAP_PCRS, 0, 1)?;
    if more {
        log_debug!("TPM bug: reported multiple PCR sets; using only first set.");
    }
    let TpmuCapabilities::AssignedPcr(capability_pcrs) = c else {
        return Err(Errno::ENOTRECOVERABLE);
    };

    let mut max_nv_buffer_size = match get_capability_property(&esys, TPM2_PT_NV_BUFFER_MAX) {
        Err(Errno::ENOENT) => {
            log_debug!(
                "TPM bug: didn't report a value for TPM_PT_NV_BUFFER_MAX; using {FALLBACK_MAX_NV_BUFFER_SIZE}."
            );
            FALLBACK_MAX_NV_BUFFER_SIZE
        }
        r => r?,
    };
    if max_nv_buffer_size == 0 || max_nv_buffer_size > u32::from(u16::MAX) {
        log_debug!(
            "TPM bug: reported implausible value for TPM_PT_NV_BUFFER_MAX; using {FALLBACK_MAX_NV_BUFFER_SIZE}."
        );
        max_nv_buffer_size = FALLBACK_MAX_NV_BUFFER_SIZE;
    }

    Ok(Inner {
        esys,
        tcti,
        capability_algorithms,
        capability_commands,
        capability_ecc_curves,
        capability_pcrs,
        max_nv_buffer_size: max_nv_buffer_size as u16,
    })
}

pub fn tpm2_supports_alg(c: &Tpm2Context, alg: TPM2_ALG_ID) -> bool {
    if c.0.capability_algorithms.iter().any(|p| p.alg == alg) {
        return true;
    }
    log_debug!("TPM does not support alg 0x{alg:02x}.");
    false
}

pub fn tpm2_supports_command(c: &Tpm2Context, command: TPM2_CC) -> bool {
    if c.0
        .capability_commands
        .iter()
        .any(|cca| command_code(*cca) == command)
    {
        return true;
    }
    log_debug!("TPM does not support command 0x{command:04x}.");
    false
}

pub fn tpm2_supports_ecc_curve(c: &Tpm2Context, curve: TPM2_ECC_CURVE) -> bool {
    if c.0.capability_ecc_curves.contains(&curve) {
        return true;
    }
    log_debug!("TPM does not support ECC curve 0x{curve:x}.");
    false
}

/// The largest TPM2B_DATA the TPM takes: its largest digest with the identifier of the algorithm.
pub fn tpm2_max_data_size(c: &Tpm2Context) -> Result<usize> {
    let max_digest_size = tpm2_get_capability_property(c, TPM2_PT_MAX_DIGEST)?;
    if max_digest_size > u32::from(u16::MAX) - 2 {
        return Err(log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "TPM bug: reported implausible value for TPM_PT_MAX_DIGEST"
        ));
    }
    Ok(max_digest_size as usize + 2)
}

/// Up to `max` handles which exist in the TPM, from `start` to the end of the range it belongs to.
pub fn tpm2_get_capability_handles(
    c: &Tpm2Context,
    start: TPM2_HANDLE,
    max: usize,
) -> Result<Vec<TPM2_HANDLE>> {
    let mut max = u32::try_from(max).unwrap_or(u32::MAX);
    let mut handles = Vec::new();
    let mut current = start;
    while max > 0 {
        let (more, capability) = get_capability(c.esys(), TPM2_CAP_HANDLES, current, max)?;
        let TpmuCapabilities::Handles(list) = capability else {
            break;
        };
        let Some(last) = list.last() else { break };
        let next = next_property(more, current, *last);
        max = max.saturating_sub(list.len() as u32);
        handles.extend(list);
        let Some(next) = next else { break };
        current = next;
    }
    Ok(handles)
}

/// Whether something exists under the handle.
pub fn tpm2_get_capability_handle(c: &Tpm2Context, handle: TPM2_HANDLE) -> Result<bool> {
    Ok(tpm2_get_capability_handles(c, handle, 1)?.first() == Some(&handle))
}

/// Whether the TPM supports keys with these parameters.
pub fn tpm2_test_parms(c: &Tpm2Context, parms: &TpmuPublicParms) -> bool {
    match c.esys().test_parms(parms) {
        Ok(()) => true,
        // Which error there is depends on the parameter that the TPM does not like, so any means no.
        Err(rc) => {
            log_debug!("TPM does not support tested parms: {rc}");
            false
        }
    }
}

pub(super) fn tpm2_supports_tpmt_public(c: &Tpm2Context, public: &TpmtPublic) -> bool {
    tpm2_test_parms(c, &public.parameters)
}

pub(super) fn tpm2_supports_tpmt_sym_def(c: &Tpm2Context, sym: &TpmtSymDef) -> bool {
    tpm2_test_parms(c, &TpmuPublicParms::SymCipher { sym: *sym })
}

fn open_tcti(device: &str) -> Result<(Box<dyn Tcti>, &str, &str)> {
    let (driver, param) = if let Some((driver, param)) = device.split_once(':') {
        if driver.is_empty() {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "TPM2 driver name is empty, refusing."
            ));
        }
        (driver, param)
    } else if path_is_absolute(device) && path_is_valid(device) {
        ("device", device)
    } else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "Invalid TPM2 driver string, refusing."
        ));
    };
    log_debug!("Using TPM2 TCTI driver '{driver}' with device '{param}'.");
    if !filename_is_valid(&format!("libtss2-tcti-{driver}.so.0")) {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "TPM2 driver name '{driver}' not valid, refusing."
        ));
    }

    let tcti = tcti::open(driver, param).map_err(|e| match e {
        OpenError::NoModule => Errno::ENOPKG,
        OpenError::BadModule => Errno::ENOTRECOVERABLE,
        OpenError::Failed(rc) => log_debug_synthetic!(
            Errno::ENOTRECOVERABLE,
            "Failed to initialize TCTI context: {}",
            Tss2Rc(rc)
        ),
    })?;
    Ok((tcti, driver, param))
}

/// Connects to a TPM: "DRIVER:PARAMETER", or the path of a device node. Without one $SYSTEMD_TPM2_DEVICE counts, and
/// then /dev/tpmrm0.
pub fn tpm2_context_new(device: Option<&str>) -> Result<Tpm2Context> {
    let from_env = secure_getenv("SYSTEMD_TPM2_DEVICE").filter(|_| device.is_none());
    // An empty string in the environment leaves the choice to the TSS.
    let (tcti, driver, param) = if from_env.as_deref() == Some("") {
        let tcti = tcti::open_any().map_err(|rc| {
            log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to initialize TPM context: {rc}"
            )
        })?;
        (tcti, "", "")
    } else {
        // Not tpm2-abrmd: it is a service, and early at boot that ends in a deadlock.
        let device = device.or(from_env.as_deref());
        open_tcti(device.unwrap_or("device:/dev/tpmrm0"))?
    };

    let esys = Esys::new(tcti);
    match esys.startup(TPM2_SU_CLEAR) {
        Err(Tss2Rc(TPM2_RC_INITIALIZE)) => log_debug!("TPM already started up."),
        Ok(()) => log_debug!("TPM successfully started up."),
        Err(rc) => {
            return Err(log_debug_synthetic!(
                Errno::ENOTRECOVERABLE,
                "Failed to start up TPM: {rc}"
            ));
        }
    }

    let context = cache_capabilities(esys, (driver.to_owned(), param.to_owned()))
        .map(|c| Tpm2Context(Rc::new(c)))
        .map_err(|e| log_debug_errno!(e, "Failed to cache TPM capabilities"))?;

    // Encryption of sessions needs these.
    if !tpm2_supports_alg(&context, TPM2_ALG_AES) {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM does not support AES."
        ));
    }
    if !tpm2_supports_alg(&context, TPM2_ALG_CFB) {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM does not support CFB."
        ));
    }
    if !tpm2_supports_tpmt_sym_def(&context, &TpmtSymDef::AES_128_CFB) {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "TPM does not support AES-128-CFB."
        ));
    }
    Ok(context)
}

pub fn tpm2_context_new_or_warn(device: Option<&str>) -> Result<Tpm2Context> {
    tpm2_context_new(device).map_err(|e| match e {
        Errno::EOPNOTSUPP => sd_basic::log_error_errno_field!(
            e,
            "TPM device not usable as it does not support the required functionality (AES-128-CFB missing?)."
        ),
        Errno::ENOPKG => sd_basic::log_error_errno_field!(e, "TPM TCTI driver not available."),
        Errno::ENOENT => sd_basic::log_error_errno_field!(e, "TPM device not found."),
        _ => log_error_errno!(e, "Failed to create TPM2 context"),
    })
}

#[cfg(test)]
#[path = "../tests/context.rs"]
pub(crate) mod tests;
