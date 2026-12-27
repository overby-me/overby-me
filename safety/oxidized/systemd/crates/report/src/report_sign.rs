//! `src/report/report-sign.c`: has all services in a directory sign a report.

use std::io::Write;

use sd_basic::errno::errno_of;
use sd_basic::hexdecoct::hexmem;
use sd_basic::path_util::path_extract_filename;
use sd_basic::sha256::sha256_direct;
use sd_basic::time::{USEC_PER_MINUTE, Usec};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_info, log_warning, log_warning_errno,
    string_table,
};
use sd_shared::log_error_synthetic;
use sd_varlink::Reply;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, Value, VariantType,
};
use sd_varlink::varlink_util::varlink_execute_directory;

const REPORT_SIGN_DIR: &str = "/run/systemd/report.sign";
const REPORT_SIGN_TIMEOUT_USEC: Usec = USEC_PER_MINUTE;

string_table! {
    pub enum ReportSignMode {
        No = "no",
        BestEffort = "best-effort",
        RequireOne = "require-one",
        RequireAll = "require-all",
    }
}

fn report_sign_varlink_mode_from_string(s: &str) -> Option<ReportSignMode> {
    match s {
        "bestEffort" => Some(ReportSignMode::BestEffort),
        "requireOne" => Some(ReportSignMode::RequireOne),
        "requireAll" => Some(ReportSignMode::RequireAll),
        _ => None,
    }
}

pub fn dispatch_report_sign_varlink_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    target: &mut Option<ReportSignMode>,
) -> Result {
    json::dispatch_enum(name, v, flags, target, report_sign_varlink_mode_from_string)
}

struct Signature {
    /// The name of the service in the directory
    mechanism: String,
    data: Value,
}

#[derive(Default)]
struct SignatureList {
    signatures: Vec<Signature>,
    n_replies: usize,
    n_errors: usize,
    n_empty: usize,
}

static REPLY_DISPATCH_TABLE: &[DispatchField<Value>] = &[DispatchField {
    name: "data",
    field_type: Some(VariantType::Array),
    callback: Some(json::dispatch_variant),
    flags: DispatchFlags::empty(),
}];

fn execute_dir_reply(sl: &mut SignatureList, p: &str, reply: Reply) {
    sl.n_replies += 1;
    let mechanism = match path_extract_filename(p) {
        Ok(name) => name,
        Err(e) => {
            log_warning_errno!(e, "Failed to extract service name from '{p}'");
            sl.n_errors += 1;
            return;
        }
    };
    if let Some(error_id) = reply.error_id {
        log_warning!("Signing via Varlink service '{p}' failed: {error_id}");
        sl.n_errors += 1;
        return;
    }
    let mut array = Value::Null;
    if let Err(e) = json::dispatch(
        &reply.parameters,
        REPLY_DISPATCH_TABLE,
        DispatchFlags::empty(),
        &mut array,
    ) {
        log_warning_errno!(e.errno, "Failed to parse reply from Varlink service '{p}'");
        sl.n_errors += 1;
        return;
    }

    let Value::Array(array) = array else {
        return note_empty(sl, p);
    };
    if array.is_empty() {
        return note_empty(sl, p);
    }
    log_info!(
        "Successfully acquired {} signatures from '{p}'",
        array.len()
    );
    sl.signatures
        .extend(array.into_iter().map(|data| Signature {
            mechanism: mechanism.clone(),
            data,
        }));
}

fn note_empty(sl: &mut SignatureList, p: &str) {
    sl.n_empty += 1;
    log_info!("Mechanism '{p}' succeeded, but returned no signatures.");
}

/// Writes the report and its signatures as a JSON text sequence. What is signed is the first element, byte by byte.
pub fn context_sign_report(
    report: &Value,
    mode: ReportSignMode,
    format_flags: FormatFlags,
    output: &mut impl Write,
) -> Result {
    if mode == ReportSignMode::No {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Refusing to sign report with signing disabled."
        ));
    }
    let text = json::format(report, FormatFlags::SEQ)
        .map_err(|e| log_error_errno!(e, "Failed to format JSON data"))?;
    let digest = hexmem(sha256_direct(&text));
    let params = Builder::new()
        .string("digest", digest.as_str())
        .string("algorithm", "SHA256")
        .build();

    let mut sl = SignatureList::default();
    let jobs = varlink_execute_directory(
        REPORT_SIGN_DIR,
        "io.systemd.Report.Signer.Sign",
        &params,
        false,
        REPORT_SIGN_TIMEOUT_USEC,
        |p, reply| {
            execute_dir_reply(&mut sl, p, reply);
            Ok(())
        },
    );
    match jobs {
        Ok(_) | Err(Errno::ENOENT) => {}
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to execute signing via '{REPORT_SIGN_DIR}'"
            ));
        }
    }

    if mode == ReportSignMode::RequireAll && sl.n_errors > 0 {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Signing mode '{mode}' requested, but {} of {} signing mechanisms failed.",
            sl.n_errors,
            sl.n_replies
        ));
    }
    if mode == ReportSignMode::RequireAll && sl.n_empty > 0 {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "Signing mode '{mode}' requested, but {} of {} signing mechanisms produced no signature.",
            sl.n_empty,
            sl.n_replies
        ));
    }
    if mode != ReportSignMode::BestEffort && sl.signatures.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "Signing mode '{mode}' requested, but no signatures could be acquired via '{REPORT_SIGN_DIR}'."
        ));
    }

    output
        .write_all(text.as_bytes())
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write report"))?;
    let format_flags = (format_flags | FormatFlags::SEQ) - FormatFlags::OFF;
    for s in sl.signatures {
        let sig = Builder::new()
            .string("mediaType", "application/vnd.io.systemd.report.signature")
            .string("mechanism", s.mechanism.as_str())
            .string("sha256", digest.as_str())
            .non_empty("data", s.data)
            .build();
        json::dump(Some(&sig), format_flags, output)
            .map_err(|e| log_error_errno!(e, "Failed to dump json object"))?;
    }
    log_debug!("Signing via '{REPORT_SIGN_DIR}' finished successfully.");
    Ok(())
}

pub fn context_sign_report_as_string(
    report: &Value,
    mode: ReportSignMode,
    format_flags: FormatFlags,
) -> Result<Vec<u8>> {
    let mut s = Vec::new();
    context_sign_report(report, mode, format_flags, &mut s)?;
    Ok(s)
}
