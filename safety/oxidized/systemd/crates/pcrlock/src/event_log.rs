//! The measurements of the firmware and of userspace, the PCRs calculated from them, and the components they belong to.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;

use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv};
use sd_basic::efi_api::efi_guid_to_id128;
use sd_basic::env_util::secure_getenv;
use sd_basic::escape::cescape;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_full_file;
use sd_basic::format_util::format_bytes;
use sd_basic::hexdecoct::unhexmem;
use sd_basic::id128::Id128;
use sd_basic::lock_util::{LockType, lock_generic};
use sd_basic::path_util::{path_extract_filename, path_join};
use sd_basic::string_util::{
    MakeCStringMode, StringSafeFlags, make_cstring, string_has_cc, string_is_safe,
};
use sd_basic::utf8::utf16_to_utf8;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_info, log_notice, log_notice_errno_field, log_warning,
    log_warning_errno, log_warning_errno_field,
};
use sd_shared::log_error_synthetic;
use sd_tpm2::tpm2_event_log::*;
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::hash::hash;
use sd_tpm2::tss::*;
use sd_varlink::json::{self, ParseFlags, Value};

use crate::Args;
use crate::pcrlock_firmware::{
    array_at, le32, le64, validate_firmware_event, validate_firmware_header,
};

/// Where systemd-stub and systemd-boot say what they measured in an EV_EVENT_TAG, `src/fundamental/tpm2-pcr.h`.
const LOADER_CONF_EVENT_TAG_ID: u32 = 0xf5bc582a;
const DEVICETREE_ADDON_EVENT_TAG_ID: u32 = 0x6c46f751;
const SMBIOS_TYPE1_EVENT_TAG_ID: u32 = 0xd5cb7cbc;
const SMBIOS_TYPE2_EVENT_TAG_ID: u32 = 0xe0d47bc8;
const SMBIOS_TYPE11_EVENT_TAG_ID: u32 = 0xc0b3bd23;

pub const N_PCRS: usize = TPM2_PCRS_MAX as usize;

pub struct EventLogRecordBank {
    pub algorithm: TPM2_ALG_ID,
    pub hash: Tpm2bDigest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventPayloadValid {
    Yes,
    No,
    DontKnow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeasuredInto {
    Pcr(u32),
    NvIndex(TPM2_HANDLE),
}

pub struct FirmwareEventData {
    pub event_type: u32,
    pub payload: Vec<u8>,
}

pub struct EventLogRecord {
    pub register: MeasuredInto,
    pub source: Option<Rc<str>>,
    pub description: Option<String>,
    /// Of events in the format of the "TCG PC Client Platform Firmware Profile Specification"
    pub firmware: Option<FirmwareEventData>,
    /// Of events that systemd makes in userspace
    pub userspace_event_type: Option<Tpm2UserspaceEventType>,
    pub userspace_content: Option<Value>,
    /// Whether the hash is the one of the data, `None` if nobody looked.
    pub event_payload_valid: Option<EventPayloadValid>,
    /// The components that have a variant with this record
    pub mapped: Vec<usize>,
    pub banks: Vec<EventLogRecordBank>,
}

impl EventLogRecord {
    fn new(register: MeasuredInto) -> Self {
        Self {
            register,
            source: None,
            description: None,
            firmware: None,
            userspace_event_type: None,
            userspace_content: None,
            event_payload_valid: None,
            mapped: Vec::new(),
            banks: Vec::new(),
        }
    }

    pub fn pcr(&self) -> Option<u32> {
        match self.register {
            MeasuredInto::Pcr(pcr) => Some(pcr),
            MeasuredInto::NvIndex(_) => None,
        }
    }

    pub fn is_firmware_event(&self, event_type: u32) -> bool {
        self.firmware
            .as_ref()
            .is_some_and(|f| f.event_type == event_type)
    }

    pub fn find_bank(&self, algorithm: TPM2_ALG_ID) -> Option<&EventLogRecordBank> {
        self.banks.iter().find(|b| b.algorithm == algorithm)
    }

    fn add_bank(&mut self, algorithm: TPM2_ALG_ID, hash: &[u8]) -> Result<()> {
        let add = || {
            if self.find_bank(algorithm).is_some() {
                return Err(Errno::EEXIST);
            }
            if hash.len() > TPM2B_DIGEST_MAX {
                return Err(Errno::E2BIG);
            }
            Ok(EventLogRecordBank {
                algorithm,
                hash: hash.to_vec(),
            })
        };
        let bank =
            add().map_err(|e| log_error_errno!(e, "Failed to add bank to event log record"))?;
        // In front, as output has them in this order.
        self.banks.insert(0, bank);
        Ok(())
    }

    /// The EV_IPL events of systemd-stub. Anybody uses this type for anything, but only we use these PCRs.
    fn is_stub(&self) -> bool {
        self.is_firmware_event(EV_IPL)
            && matches!(
                self.pcr(),
                Some(TPM2_PCR_KERNEL_BOOT | TPM2_PCR_KERNEL_CONFIG | TPM2_PCR_SYSEXTS)
            )
    }
}

/// Text in UTF-16, up to the first NUL.
fn utf16_text(b: &[u8]) -> String {
    let mut s = utf16_to_utf8(b);
    s.truncate(s.find('\0').unwrap_or(s.len()));
    s
}

/// UEFI_VARIABLE_DATA up to the name
const VARIABLE_DATA_HEADER_SIZE: usize = 32;

/// The offset of the value in an UEFI_VARIABLE_DATA, `None` if the sizes in it do not add up.
fn variable_data_offset(payload: &[u8]) -> Option<usize> {
    let header = payload.get(..VARIABLE_DATA_HEADER_SIZE)?;
    let name_size = le64(header, 16).checked_mul(2)?;
    let offset = usize::try_from(name_size)
        .ok()?
        .checked_add(VARIABLE_DATA_HEADER_SIZE)?;
    let size = usize::try_from(le64(header, 24))
        .ok()?
        .checked_add(offset)?;
    (size == payload.len()).then_some(offset)
}

/// The vendor and the name of the EFI variable that was measured.
pub fn event_log_record_parse_variable_data(payload: &[u8]) -> Result<(Id128, String)> {
    let refuse = |why: &str| {
        log_debug!("{why}");
        Err(Errno::EBADMSG)
    };
    if payload.len() < VARIABLE_DATA_HEADER_SIZE {
        return refuse("EFI variable field too short.");
    }
    let Some(offset) = variable_data_offset(payload) else {
        return refuse("EFI variable data has wrong size.");
    };
    let name = utf16_text(&payload[VARIABLE_DATA_HEADER_SIZE..offset]);
    if !string_is_safe(&name, StringSafeFlags::ALLOW_GLOBS) {
        return refuse("Unsafe EFI variable string in record.");
    }
    Ok((efi_guid_to_id128(array_at(payload, 0)), name))
}

fn describe_event_tag(mut left: &[u8]) -> Description {
    if left.is_empty() {
        log_warning!("Empty tagged PC client event, ignoring.");
        return Description::Invalid(None);
    }
    let mut parts = Vec::new();
    let invalid =
        |parts: Vec<String>| Description::Invalid(Some(parts.join(", ")).filter(|s| !s.is_empty()));
    while !left.is_empty() {
        let Some((header, rest)) = left.split_at_checked(8) else {
            log_warning!("Tagged PC client event too short, ignoring.");
            return invalid(parts);
        };
        let id = le32(header, 0);
        let Some((data, next)) = rest.split_at_checked(le32(header, 4) as usize) else {
            log_warning!("Tagged PC client event data too short, ignoring.");
            return invalid(parts);
        };
        // Where the data is always the same, there is no point in showing it.
        parts.push(match id {
            INITRD_EVENT_TAG_ID => "Linux: initrd".to_owned(),
            LOAD_OPTIONS_EVENT_TAG_ID => "Linux: kernel command line".to_owned(),
            LOADER_CONF_EVENT_TAG_ID => "systemd-boot: loader.conf".to_owned(),
            DEVICETREE_ADDON_EVENT_TAG_ID => {
                format!(
                    "systemd-stub: devicetree addon {}",
                    cescape(utf16_text(data))
                )
            }
            SMBIOS_TYPE1_EVENT_TAG_ID => "systemd: SMBIOS system information (type 1)".to_owned(),
            SMBIOS_TYPE2_EVENT_TAG_ID => {
                "systemd: SMBIOS baseboard information (type 2)".to_owned()
            }
            SMBIOS_TYPE11_EVENT_TAG_ID => "systemd: SMBIOS OEM strings (type 11)".to_owned(),
            _ => format!("Tag 0x{id:x}: {}", cescape(data)),
        });
        left = next;
    }
    Description::Text(parts.join(", "))
}

/// UEFI_IMAGE_LOAD_EVENT up to the device path
const IMAGE_LOAD_HEADER_SIZE: usize = 32;

enum Description {
    Text(String),
    /// Nothing worth showing, so show the data as it is.
    Raw,
    /// With the part that made sense, if there is one. A warning was logged.
    Invalid(Option<String>),
}

/// The last file name in the device path of an image that was loaded.
fn describe_image_load(payload: &[u8]) -> Description {
    let Some((header, path)) = payload.split_at_checked(IMAGE_LOAD_HEADER_SIZE) else {
        log_warning!("Device path too short, ignoring.");
        return Description::Invalid(None);
    };
    if le64(header, 24) != path.len() as u64 {
        log_warning!("Device path size does not match, ignoring.");
        return Description::Invalid(None);
    }
    // Not invalid, some versions of shim do this: https://github.com/rhboot/shim/issues/642
    if path.is_empty() {
        return Description::Text("File: <unspecified>".into());
    }

    let mut file = None;
    let (mut left, mut end) = (path, false);
    while !left.is_empty() {
        if end {
            log_warning!("Garbage after device path end, ignoring.");
            return Description::Invalid(None);
        }
        let element = left
            .get(..4)
            .map(|h| usize::from(u16::from_le_bytes([h[2], h[3]])))
            .filter(|length| *length >= 4)
            .and_then(|length| left.split_at_checked(length));
        let Some((element, next)) = element else {
            log_warning!("Device path element too short, ignoring.");
            return Description::Invalid(None);
        };
        match (element[0], element[1]) {
            (4, 4) => file = Some(utf16_text(&element[4..])),
            (0x7f, 0xff) => end = true,
            (t, sub) => {
                log_debug!("Ignoring device path element type=0x{t:02x} subtype=0x{sub:02x}")
            }
        }
        left = next;
    }
    if !end {
        log_warning!("Garbage after device path end, ignoring.");
        return Description::Invalid(None);
    }
    file.map_or(Description::Raw, |f| {
        Description::Text(format!("File: {f}"))
    })
}

fn describe_gpt(payload: &[u8]) -> Description {
    const SIZE: usize = 92;
    if payload.len() < SIZE {
        log_warning!("GPT measurement too short, ignoring.");
        return Description::Invalid(None);
    }
    if !gpt_header_has_signature(payload) {
        log_warning!("GPT measurement does not cover a GPT partition table header, ignoring.");
        return Description::Invalid(None);
    }
    let guid = efi_guid_to_id128(array_at(payload, 56));
    Description::Text(format!("GPT: disk {}", guid.to_uuid_string()))
}

/// `header` is at least as long as a GptHeader.
pub fn gpt_header_has_signature(header: &[u8]) -> bool {
    header.starts_with(b"EFI PART")
        && le32(header, 8) == 0x0001_0000
        && (92..=4096).contains(&le32(header, 12))
        && le64(header, 24) == 1
}

/// A text for people, as far as we understand the event.
fn describe_firmware_event(
    record: &EventLogRecord,
    event_type: u32,
    payload: &[u8],
) -> Result<Description> {
    use StringSafeFlags as Safe;
    Ok(match event_type {
        EV_EFI_VARIABLE_DRIVER_CONFIG
        | EV_EFI_VARIABLE_BOOT
        | EV_EFI_VARIABLE_BOOT2
        | EV_EFI_VARIABLE_AUTHORITY => match event_log_record_parse_variable_data(payload) {
            Ok((id, name)) => {
                let kind = if event_type == EV_EFI_VARIABLE_AUTHORITY {
                    "Authority"
                } else {
                    "Variable"
                };
                Description::Text(format!("{kind}: {name}-{}", id.to_uuid_string()))
            }
            Err(e) => {
                log_warning_errno_field!(e, "EFI variable data invalid, ignoring.");
                Description::Invalid(None)
            }
        },
        EV_SEPARATOR => {
            let Ok(value) = payload.try_into().map(u32::from_le_bytes) else {
                log_warning!("EFI separator field has wrong size, ignoring.");
                return Ok(Description::Invalid(None));
            };
            match value {
                0 | u32::MAX => Description::Text(format!("Separator: Success (0x{value:02x})")),
                1 => Description::Text("Separator: Error (0x01)".into()),
                _ => {
                    log_warning!("Unexpected separator payload {value}, ignoring.");
                    Description::Invalid(None)
                }
            }
        }
        EV_EFI_ACTION => {
            let action = make_cstring(payload, MakeCStringMode::AllowTrailingNul).map_err(|e| {
                log_error_errno!(e, "Failed to make C string from EFI action string")
            })?;
            let flags = Safe::ALLOW_GLOBS | Safe::ALLOW_EMPTY | Safe::ALLOW_BACKSLASHES;
            match std::str::from_utf8(action) {
                Ok(action) if string_is_safe(action, flags) => {
                    Description::Text(format!("Action: {action}"))
                }
                _ => {
                    log_warning!("Unsafe EFI action string in record, ignoring.");
                    Description::Invalid(None)
                }
            }
        }
        EV_EFI_GPT_EVENT => describe_gpt(payload),
        EV_IPL if record.is_stub() => {
            let text = utf16_text(payload);
            if string_has_cc(&text, "") {
                log_warning!("Unsafe EFI action string in record, ignoring.");
                Description::Invalid(None)
            } else {
                Description::Text(format!("String: {text}"))
            }
        }
        EV_EVENT_TAG => describe_event_tag(payload),
        EV_EFI_PLATFORM_FIRMWARE_BLOB => {
            if payload.len() != 16 {
                log_warning!("EV_EFI_PLATFORM_FIRMWARE_BLOB of wrong size, ignoring.");
                return Ok(Description::Invalid(None));
            }
            let (base, length) = (le64(payload, 0), le64(payload, 8));
            Description::Text(format!("Blob: {} @ 0x{base:x}", format_bytes(length)))
        }
        EV_EFI_BOOT_SERVICES_APPLICATION
        | EV_EFI_BOOT_SERVICES_DRIVER
        | EV_EFI_RUNTIME_SERVICES_DRIVER => describe_image_load(payload),
        _ => Description::Raw,
    })
}

fn event_log_record_extract_firmware_description(
    record: &mut EventLogRecord,
    raw: bool,
) -> Result<()> {
    let Some(FirmwareEventData {
        event_type,
        payload,
    }) = &record.firmware
    else {
        return Ok(());
    };
    let description = if raw {
        Description::Raw
    } else {
        describe_firmware_event(record, *event_type, payload)?
    };
    match description {
        Description::Text(s) => record.description = Some(s),
        Description::Raw => record.description = Some(format!("Raw: {}", cescape(payload))),
        // So that nobody tries to make sense of it.
        Description::Invalid(partial) => {
            record.description = partial;
            record.event_payload_valid = Some(EventPayloadValid::No);
        }
    }
    Ok(())
}

/// Reads a record in the format of our log, which is also the one of .pcrlock files. The latter have the PCR and the
/// digests only.
fn event_log_record_parse_json(j: &Value) -> Result<EventLogRecord> {
    let bad = |why: &str| log_error_synthetic!(Errno::EBADMSG, "{why}");
    if !j.is_object() {
        return Err(bad("record object is not an object."));
    }

    let register = match (j.get("pcr"), j.get("nv_index")) {
        (Some(_), Some(_)) => {
            return Err(bad(
                "Both 'pcr' and 'nv_index' field found in TPM measurement log file entry.",
            ));
        }
        (Some(pcr), None) => {
            let u = json::unsigned(pcr).ok_or_else(|| bad("'pcr' field is not an integer."))?;
            if u >= u64::from(TPM2_PCRS_MAX) {
                return Err(bad("'pcr' field is out of range."));
            }
            MeasuredInto::Pcr(u as u32)
        }
        (None, Some(nv_index)) => {
            let u = json::unsigned(nv_index)
                .ok_or_else(|| bad("'nv_index' field is not an integer."))?;
            if u >= u64::from(u32::MAX) {
                return Err(bad("'nv_index' field is out of range."));
            }
            MeasuredInto::NvIndex(u as u32)
        }
        (None, None) => {
            return Err(bad(
                "Neither 'pcr' nor 'nv_index' field found in TPM measurement log file entry.",
            ));
        }
    };
    let mut record = EventLogRecord::new(register);

    let digests = j
        .get("digests")
        .ok_or_else(|| bad("'digests' field missing from TPM measurement log file entry."))?
        .as_array()
        .ok_or_else(|| bad("'digests' field is not an array."))?;
    for k in digests {
        let a = k
            .get("hashAlg")
            .ok_or_else(|| bad("'digests' field element lacks 'hashAlg' field."))?;
        let a = a
            .as_str()
            .ok_or_else(|| bad("'hashAlg' field is not a string."))?;
        let algorithm = match tpm2_hash_alg_from_string(a) {
            Ok(algorithm) => algorithm,
            Err(e) => {
                log_debug_errno!(e, "Unsupported hash '{a}' in userspace event log, ignoring");
                continue;
            }
        };
        let h = k
            .get("digest")
            .ok_or_else(|| bad("'digests' field lacks 'digest' field."))?;
        let hash = h
            .as_str()
            .ok_or(Errno::EINVAL)
            .and_then(unhexmem)
            .map_err(|e| log_error_errno!(e, "Failed to decode digest"))?;
        record.add_bank(algorithm, &hash)?;
    }

    let content_type = match j.get("content_type") {
        None => {
            log_debug!("'content_type' missing from TPM measurement log file entry, ignoring.");
            return Ok(record);
        }
        Some(x) => x
            .as_str()
            .ok_or_else(|| bad("'content_type' field is not a string."))?,
    };
    if content_type != "systemd" {
        return Ok(record);
    }
    let content = j
        .get("content")
        .ok_or_else(|| bad("'content' field missing from TPM measurement log file entry."))?;
    if !content.is_object() {
        return Err(bad("'content' sub-object is not an object."));
    }
    if let Some(y) = content.get("string") {
        let s = y
            .as_str()
            .ok_or_else(|| bad("'string' field is not a string."))?;
        record.description = Some(s.to_owned());
    }
    if let Some(y) = content.get("eventType") {
        let s = y
            .as_str()
            .ok_or_else(|| bad("'eventType' field is not a string."))?;
        record.userspace_event_type = Tpm2UserspaceEventType::from_string(s);
        if record.userspace_event_type.is_none() {
            log_debug_errno_field!(
                Errno::EINVAL,
                "Unknown userspace event type '{s}', ignoring."
            );
        }
    }
    record.userspace_content = Some(content.clone());
    Ok(record)
}

#[derive(Clone, Default)]
pub struct EventLogRegisterBank {
    pub observed: Tpm2bDigest,
    pub calculated: Tpm2bDigest,
}

#[derive(Default)]
pub struct EventLogRegister {
    pub n_measurements: u32,
    /// All measurements belong to components.
    pub fully_recognized: bool,
    /// In the order of `EventLog::algorithms`
    pub banks: Vec<EventLogRegisterBank>,
}

impl EventLogRegister {
    pub fn checks_out(&self) -> bool {
        self.banks.iter().all(|b| b.calculated == b.observed)
    }
}

pub struct EventLogComponentVariant {
    pub id: String,
    pub path: String,
    pub records: Vec<EventLogRecord>,
}

impl EventLogComponentVariant {
    /// The PCRs it is measured into
    fn pcrs(&self) -> u32 {
        self.records
            .iter()
            .filter_map(EventLogRecord::pcr)
            .fold(0, |mask, pcr| mask | 1 << pcr)
    }
}

/// Something that is measured at boot, in one of several variants.
pub struct EventLogComponent {
    pub id: String,
    pub variants: Vec<EventLogComponentVariant>,
}

impl EventLogComponent {
    pub fn pcrs(&self) -> u32 {
        self.variants.iter().fold(0, |mask, v| mask | v.pcrs())
    }
}

pub struct EventLog {
    pub records: Vec<EventLogRecord>,
    /// Sorted
    pub algorithms: Vec<TPM2_ALG_ID>,
    /// The user chose them, so do not add what we find.
    algorithms_locked: bool,
    /// The algorithm by which components are recognized, which is also the PCR bank of policies
    pub primary_algorithm: Option<TPM2_ALG_ID>,
    startup_locality: Option<u8>,
    pub registers: [EventLogRegister; N_PCRS],
    pub components: Vec<EventLogComponent>,
    /// PCRs of components that are not in the log
    pub missing_component_pcrs: u32,
    /// PCRs of any component
    pub has_component_pcrs: u32,
}

/// What a PCR has after a reset. The last byte of PCR 0 is the locality the TPM was started from.
fn initial_pcr_state(pcr: u32, size: usize, startup_locality: Option<u8>) -> Tpm2bDigest {
    let mut state = vec![if (17..=22).contains(&pcr) { 0xff } else { 0 }; size];
    if pcr == 0 {
        state[size - 1] = startup_locality.unwrap_or(0);
    }
    state
}

impl EventLog {
    pub fn new() -> Self {
        Self {
            records: Vec::new(),
            algorithms: Vec::new(),
            algorithms_locked: false,
            primary_algorithm: None,
            startup_locality: None,
            registers: std::array::from_fn(|_| EventLogRegister::default()),
            components: Vec::new(),
            missing_component_pcrs: 0,
            has_component_pcrs: 0,
        }
    }

    pub fn initial_pcr_state(&self, pcr: u32, size: usize) -> Tpm2bDigest {
        initial_pcr_state(pcr, size, self.startup_locality)
    }

    fn add_algorithm(&mut self, algorithm: TPM2_ALG_ID) {
        if self.algorithms_locked {
            return;
        }
        if let Err(i) = self.algorithms.binary_search(&algorithm) {
            self.algorithms.insert(i, algorithm);
        }
    }

    pub fn add_algorithms_from_environment(&mut self) -> Result<()> {
        let Some(e) = secure_getenv("SYSTEMD_TPM2_HASH_ALGORITHMS") else {
            return Ok(());
        };
        let mut e = Some(e.as_str());
        while let Some(word) = extract_first_word(&mut e, Some(":"), ExtractFlags::empty())? {
            let algorithm = tpm2_hash_alg_from_string(&word).inspect_err(|e| {
                log_error_errno_field!(e, "Unknown hash algorithm '{word}'.");
            })?;
            self.add_algorithm(algorithm);
        }
        self.algorithms_locked = !self.algorithms.is_empty();
        Ok(())
    }

    fn add_record(&mut self, record: EventLogRecord) {
        for bank in &record.banks {
            self.add_algorithm(bank.algorithm);
        }
        self.records.push(record);
    }

    /// `keep_no_action` is for events that were not measured, but tell something about the others.
    fn load_firmware(&mut self, args: &Args, keep_no_action: bool) -> Result<()> {
        let path = tpm2_firmware_log_path();
        let buf = match read_full_file(&path) {
            Err(Errno::ENOENT) => {
                log_notice_errno_field!(
                    Errno::ENOENT,
                    "No '{path}' file, assuming TPM without firmware support."
                );
                return Ok(());
            }
            r => r.map_err(|e| log_error_errno!(e, "Failed to open TPM2 event log '{path}'"))?,
        };
        // Such as $SYSTEMD_MEASURE_LOG_FIRMWARE=/dev/null
        if buf.is_empty() {
            log_warning!("Empty firmware event log file, not loading.");
            return Ok(());
        }
        self.add_firmware(args, &buf, &path.into(), keep_no_action)
    }

    fn add_firmware(
        &mut self,
        args: &Args,
        buf: &[u8],
        source: &Rc<str>,
        keep_no_action: bool,
    ) -> Result<()> {
        let new_record = |pcr, event_type, payload: &[u8]| {
            let mut record = EventLogRecord::new(MeasuredInto::Pcr(pcr));
            record.source = Some(source.clone());
            record.firmware = Some(FirmwareEventData {
                event_type,
                payload: payload.to_vec(),
            });
            record
        };

        let header = validate_firmware_header(buf)?;
        if keep_no_action {
            // It says which version of the specification the log follows. This one is in the old format, which has a
            // SHA1 digest only.
            let mut record = new_record(header.pcr, header.event_type, header.payload);
            record.add_bank(TPM2_ALG_SHA1, header.digest)?;
            self.records.push(record);
        }

        let mut log = header.events;
        while let Some(event) = validate_firmware_event(log, &header.algorithms)? {
            log = event.next;
            if event.event_type == EV_NO_ACTION
                && event.pcr == 0
                && let Some([locality]) = event.payload.strip_prefix(b"StartupLocality\0")
            {
                if self.startup_locality.is_some() {
                    return Err(log_error_synthetic!(
                        Errno::EBADMSG,
                        "StartupLocality event found twice."
                    ));
                }
                self.startup_locality = Some(*locality);
                log_debug!("Found StartupLocality event: {locality}");
            }
            if event.event_type == EV_NO_ACTION && !keep_no_action {
                log_debug!("Skipping NO_ACTION event.");
                continue;
            }
            if event.pcr >= TPM2_PCRS_MAX {
                log_debug!("Skipping event on PCR {} (out of range).", event.pcr);
                continue;
            }
            let mut record = new_record(event.pcr, event.event_type, event.payload);
            for (algorithm, digest) in event.digests(&header.algorithms)? {
                if tpm2_hash_alg_to_string(algorithm).is_some() {
                    record.add_bank(algorithm, digest)?;
                }
            }
            event_log_record_extract_firmware_description(&mut record, args.raw_description)?;
            self.add_record(record);
        }
        Ok(())
    }

    fn load_userspace(&mut self) -> Result<()> {
        let path = tpm2_userspace_log_path();
        let mut f = match File::open(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            r => r.map_err(|e| {
                log_error_errno!(e, "Failed to open userspace TPM measurement log file")
            })?,
        };
        lock_generic(f.as_fd(), LockType::Bsd, libc::LOCK_SH).map_err(|e| {
            log_error_errno!(e, "Failed to lock userspace TPM measurement log file")
        })?;

        // A writer died between measuring and writing the record. The PCR in question fails validation then.
        match f.metadata() {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to stat userspace TPM measurement log file, cannot determine whether it is complete, ignoring"
                );
            }
            Ok(st) if st.mode() & libc::S_ISVTX != 0 => {
                log_warning!(
                    "Userspace TPM measurement log file is marked as incomplete, PCR validation may fail."
                );
            }
            Ok(_) => {}
        }

        let mut text = Vec::new();
        #[expect(
            clippy::verbose_file_reads,
            reason = "the lock belongs to this open file"
        )]
        f.read_to_end(&mut text)
            .map_err(|e| log_error_errno!(e, "Failed to read local TPM measurement log file"))?;
        let source: Rc<str> = path.into();
        // RFC 7464 has the separator in front of each text. What is before the first makes that one invalid.
        let mut parts = text.split(|b| *b == 0x1e);
        let mut garbage = parts.next().unwrap_or_default().to_vec();
        for b in parts {
            let b = [std::mem::take(&mut garbage), b.to_vec()].concat();
            if b.contains(&0) {
                log_warning!("Found record with embedded NUL byte, skipping.");
                continue;
            }
            let j = json::parse(b, ParseFlags::empty()).map_err(|e| {
                log_error_errno!(e.errno, "Failed to parse local TPM measurement log file")
            })?;
            let mut record = event_log_record_parse_json(&j)?;
            record.source = Some(source.clone());
            self.add_record(record);
        }
        Ok(())
    }

    pub fn load(&mut self, args: &Args, keep_fw_no_action: bool) -> Result<()> {
        self.load_firmware(args, keep_fw_no_action)?;
        self.load_userspace()
    }

    pub fn read_pcrs(&mut self) -> Result<()> {
        let tc = tpm2_context_new_or_warn(None)?;
        for register in &mut self.registers {
            register
                .banks
                .resize(self.algorithms.len(), EventLogRegisterBank::default());
        }
        for (a, algorithm) in self.algorithms.iter().enumerate() {
            let selection = tpm2_tpml_pcr_selection_from_mask(TPM2_PCRS_MASK, *algorithm);
            for v in tpm2_pcr_read(&tc, &selection)? {
                self.registers[v.index as usize].banks[a].observed = v.value;
            }
        }
        Ok(())
    }

    /// Replays the log.
    pub fn calculate_pcrs(&mut self) -> Result<()> {
        for pcr in 0..TPM2_PCRS_MAX {
            for (a, algorithm) in self.algorithms.iter().enumerate() {
                let size = tpm2_hash_alg_to_size(*algorithm)?;
                self.registers[pcr as usize].banks[a].calculated =
                    initial_pcr_state(pcr, size, self.startup_locality);
            }
        }
        for record in &self.records {
            let Some(pcr) = record.pcr() else { continue };
            let register = &mut self.registers[pcr as usize];
            for (a, algorithm) in self.algorithms.iter().enumerate() {
                let Some(b) = record.find_bank(*algorithm) else {
                    log_warning!(
                        "Record with missing bank '{}', ignoring.",
                        tpm2_hash_alg_to_string(*algorithm).unwrap_or_default()
                    );
                    continue;
                };
                extend(*algorithm, &mut register.banks[a].calculated, &b.hash)?;
            }
            register.n_measurements += 1;
        }
        Ok(())
    }

    /// Checks the digests of records that also have what was measured.
    pub fn validate_record_hashes(&mut self) -> Result<()> {
        for record in &mut self.records {
            let mut valid = record.event_payload_valid;
            for bank in &record.banks {
                validate_hash_firmware(record, bank, &mut valid)?;
                validate_hash_userspace(record, bank, &mut valid)?;
            }
            record.event_payload_valid = valid;
        }
        Ok(())
    }

    pub fn determine_primary_algorithm(&mut self) {
        // Without SHA256 the best one is the one with the highest number.
        self.primary_algorithm =
            if self.algorithms.is_empty() || self.algorithms.contains(&TPM2_ALG_SHA256) {
                Some(TPM2_ALG_SHA256)
            } else {
                self.algorithms.last().copied()
            };
    }

    /// The index of a component, which is made if there is none.
    fn add_component(&mut self, id: &str) -> usize {
        // They are in the order of the file names, which is nearly but not always the one of the identifiers. Whether
        // one is found then depends on how we look for it, so do that as upstream.
        let (mut l, mut u) = (0, self.components.len());
        while l < u {
            let i = (l + u) / 2;
            match id.cmp(&self.components[i].id) {
                std::cmp::Ordering::Less => u = i,
                std::cmp::Ordering::Greater => l = i + 1,
                std::cmp::Ordering::Equal => return i,
            }
        }
        self.components.push(EventLogComponent {
            id: id.to_owned(),
            variants: Vec::new(),
        });
        self.components.len() - 1
    }

    /// Adds a variant to a component, by default the one the file is named after.
    fn add_component_file(&mut self, component: Option<usize>, path: &str) -> Result<()> {
        let id = component_id(path, ".pcrlock")?;
        let component = component.unwrap_or_else(|| self.add_component(&id));

        let j = match File::open(path)
            .map_err(|e| sd_basic::errno::errno_of(&e))
            .and_then(|mut f| {
                json::parse_file(&mut f, Some(path), ParseFlags::empty()).map_err(Errno::from)
            }) {
            Ok(j) => j,
            Err(e) => {
                log_warning_errno!(e, "Failed to parse component file {path}, ignoring");
                return Ok(());
            }
        };
        if !j.is_object() {
            log_warning!("Component file {path} does not contain JSON object, ignoring.");
            return Ok(());
        }
        let mut records = Vec::new();
        if let Some(r) = j.get("records") {
            let Some(array) = r.as_array() else {
                log_warning!("Component records field of file {path} is not an array, ignoring.");
                return Ok(());
            };
            for rj in array {
                records.push(event_log_record_parse_json(rj)?);
            }
        }
        self.components[component]
            .variants
            .push(EventLogComponentVariant {
                id,
                path: path.to_owned(),
                records,
            });
        Ok(())
    }

    fn add_component_dir(&mut self, path: &str, base_search: &[String]) -> Result<()> {
        let id = component_id(path, ".pcrlock.d")?;
        let component = self.add_component(&id);
        let fname = format!("{id}.pcrlock.d");
        let search: Vec<String> = base_search
            .iter()
            .map(|b| path_join(&[b.as_str(), &fname]))
            .collect();
        let files = conf_files_list_strv(
            Some(".pcrlock"),
            None,
            ConfFilesFlags::REGULAR | ConfFilesFlags::WARN,
            &search,
        )
        .map_err(|e| {
            log_error_errno!(e, "Failed to enumerate .pcrlock files for component '{id}'")
        })?;
        for f in &files {
            self.add_component_file(Some(component), f)?;
        }
        Ok(())
    }

    pub fn load_components(&mut self, args: &Args) -> Result<()> {
        let default;
        let dirs: &[String] = if args.components.is_empty() {
            default = [
                "/etc/pcrlock.d",
                "/run/pcrlock.d",
                "/var/lib/pcrlock.d",
                "/usr/local/lib/pcrlock.d",
                "/usr/lib/pcrlock.d",
            ]
            .map(String::from);
            &default
        } else {
            &args.components
        };
        let flags = ConfFilesFlags::REGULAR
            | ConfFilesFlags::DIRECTORY
            | ConfFilesFlags::FILTER_MASKED
            | ConfFilesFlags::WARN;
        let files = conf_files_list_strv(None, None, flags, dirs)
            .map_err(|e| log_error_errno!(e, "Failed to enumerate .pcrlock files"))?;
        for f in &files {
            if f.ends_with(".pcrlock.d") {
                self.add_component_dir(f, dirs)?;
            } else if f.ends_with(".pcrlock") {
                self.add_component_file(None, f)?;
            }
        }
        Ok(())
    }

    /// With a component that has no variants there would be no combination at all.
    fn unload_empty_components(&mut self) {
        self.components.retain(|c| {
            if c.variants.is_empty() {
                log_notice!("Component '{}' has no defined variants, removing.", c.id);
            }
            !c.variants.is_empty()
        });
    }

    fn validate_fully_recognized(&mut self) {
        for (pcr, register) in self.registers.iter_mut().enumerate() {
            let unknown = self
                .records
                .iter()
                .enumerate()
                .find(|(_, r)| r.pcr() == Some(pcr as u32) && r.mapped.is_empty());
            if let Some((i, record)) = unknown {
                log_info!(
                    "Event log record {i} (PCR {pcr}, \"{}\") not matching any component.",
                    record.description.as_deref().unwrap_or("n/a")
                );
            }
            register.fully_recognized = unknown.is_none();
        }
    }

    /// The records of the log that a variant consists of, which have to come in the same order, but not one after the
    /// other.
    fn match_component_variant(&self, variant: &EventLogComponentVariant) -> Option<Vec<usize>> {
        let algorithm = self.primary_algorithm?;
        let equal = |a: &EventLogRecord, b: &EventLogRecord| {
            a.register == b.register
                && matches!((a.find_bank(algorithm), b.find_bank(algorithm)), (Some(x), Some(y)) if x.hash == y.hash)
        };
        let mut records = self.records.iter().enumerate();
        variant
            .records
            .iter()
            .map(|wanted| records.find(|(_, r)| equal(r, wanted)).map(|(i, _)| i))
            .collect()
    }

    fn map_components(&mut self, args: &Args) {
        let mut skipped_ids = Vec::new();
        let mut n_missing_components = 0;
        for c in 0..self.components.len() {
            let component = &self.components[c];
            let mut matching_ids = Vec::new();
            let mut n_empty = 0;
            for variant in &component.variants {
                // The empty variant matches always.
                if variant.records.is_empty() {
                    n_empty += 1;
                    continue;
                }
                self.has_component_pcrs |= variant.pcrs();
                let Some(matching) = self.match_component_variant(variant) else {
                    continue;
                };
                if matching_ids.is_empty() && n_empty == 0 {
                    // Several components may have the same record.
                    for i in matching {
                        self.records[i].mapped.push(c);
                    }
                }
                matching_ids.push(variant.id.as_str());
            }

            let id = &component.id;
            if matching_ids.is_empty() && n_empty == 0 {
                if args
                    .location_start
                    .as_ref()
                    .is_some_and(|start| id >= start)
                {
                    log_info!(
                        "Didn't find component '{id}' in event log, assuming system hasn't reached it yet."
                    );
                    skipped_ids.push(id.as_str());
                } else if args.location_end.as_ref().is_some_and(|end| id > end) {
                    log_info!(
                        "Didn't find component '{id}' in event log, but irrelevant for location window, ignoring."
                    );
                    skipped_ids.push(id.as_str());
                } else {
                    log_info!("Couldn't find component '{id}' in event log.");
                    n_missing_components += 1;
                    self.missing_component_pcrs |= component.pcrs();
                }
            } else if matching_ids.len() > 1 {
                log_debug!(
                    "Found {} possible variants of component '{id}' in event log ({}). Proceeding.",
                    matching_ids.len(),
                    matching_ids.join(", ")
                );
            }
        }
        if !skipped_ids.is_empty() {
            log_info!(
                "Skipped {} components ({}).",
                skipped_ids.len(),
                skipped_ids.join(", ")
            );
        }
        if n_missing_components > 0 {
            log_debug!("Unable to recognize {n_missing_components} components in event log.");
        }
        self.validate_fully_recognized();
    }

    /// Fails if the log does not explain the values of these PCRs.
    pub fn pcr_mask_checks_out(&self, mask: u32) -> Result<()> {
        match pcrs_in_mask(mask).find(|pcr| !self.registers[*pcr as usize].checks_out()) {
            None => Ok(()),
            Some(pcr) => Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Event log for PCR {pcr} does not match PCR state, refusing."
            )),
        }
    }
}

/// The name of a file or directory without its suffix
fn component_id(path: &str, suffix: &str) -> Result<String> {
    let fname = path_extract_filename(path)
        .map_err(|e| log_error_errno!(e, "Failed to extract basename from path {path}"))?;
    fname
        .strip_suffix(suffix)
        .map(str::to_owned)
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Bad suffix: {fname}"))
}

/// What a TPM makes of a PCR.
pub fn extend(algorithm: TPM2_ALG_ID, value: &mut Tpm2bDigest, digest: &[u8]) -> Result<()> {
    *value = hash(algorithm, &[value, digest])
        .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "Failed to run digest."))?;
    Ok(())
}

fn hash_payload(algorithm: TPM2_ALG_ID, data: &[u8]) -> Result<Tpm2bDigest> {
    hash(algorithm, &[data]).ok_or_else(|| {
        log_error_synthetic!(Errno::EINVAL, "Failed to calculate event payload hash.")
    })
}

fn validate_hash_firmware(
    record: &EventLogRecord,
    bank: &EventLogRecordBank,
    valid: &mut Option<EventPayloadValid>,
) -> Result<()> {
    let Some(FirmwareEventData {
        event_type,
        payload,
    }) = &record.firmware
    else {
        return Ok(());
    };
    // With "strict" the hash has to be the one of the payload. EV_PLATFORM_CONFIG_FLAGS should be like this as well, but
    // OVMF does not do so.
    let (data, strict) = match *event_type {
        EV_EFI_ACTION
        | EV_EFI_GPT_EVENT
        | EV_EFI_VARIABLE_BOOT2
        | EV_EFI_VARIABLE_DRIVER_CONFIG
        | EV_EFI_VARIABLE_AUTHORITY
        | EV_SEPARATOR
        | EV_S_CRTM_VERSION => (payload.as_slice(), true),
        // Without the name of the variable
        EV_EFI_VARIABLE_BOOT => (
            variable_data_offset(payload).map_or(&payload[..], |o| &payload[o..]),
            true,
        ),
        _ => (payload.as_slice(), false),
    };
    let mut matches = bank.hash == hash_payload(bank.algorithm, data)?;
    if !matches && record.is_stub() {
        // The hash is the one of the text in UTF-8, with its NUL.
        let mut text = utf16_text(payload);
        text.push('\0');
        matches = bank.hash == hash_payload(bank.algorithm, text.as_bytes())?;
    }
    *valid = match *valid {
        v if matches => v.or(Some(EventPayloadValid::Yes)),
        _ if strict => Some(EventPayloadValid::No),
        Some(EventPayloadValid::No) => Some(EventPayloadValid::No),
        _ => Some(EventPayloadValid::DontKnow),
    };
    Ok(())
}

fn validate_hash_userspace(
    record: &EventLogRecord,
    bank: &EventLogRecordBank,
    valid: &mut Option<EventPayloadValid>,
) -> Result<()> {
    if record.userspace_event_type.is_none() {
        return Ok(());
    }
    let content = record.userspace_content.as_ref();
    let Some(s) = content
        .and_then(|c| c.get("string"))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    if bank.hash != hash_payload(bank.algorithm, s.as_bytes())? {
        *valid = Some(EventPayloadValid::No);
    } else if valid.is_none() {
        *valid = Some(EventPayloadValid::Yes);
    }
    Ok(())
}

pub fn event_log_load_and_process(args: &Args) -> Result<EventLog> {
    let mut el = EventLog::new();
    el.add_algorithms_from_environment()?;
    el.load(args, false)?;
    el.read_pcrs()?;
    el.calculate_pcrs()?;
    el.validate_record_hashes()?;
    el.determine_primary_algorithm();
    el.load_components(args)?;
    el.unload_empty_components();
    el.map_components(args);
    Ok(el)
}

/// Only the components, for which no TPM is needed.
pub fn event_log_load_and_process_components(args: &Args) -> Result<EventLog> {
    let mut el = EventLog::new();
    el.add_algorithms_from_environment()?;
    el.determine_primary_algorithm();
    el.load_components(args)?;
    Ok(el)
}

#[cfg(test)]
#[path = "tests/event_log.rs"]
mod tests;
