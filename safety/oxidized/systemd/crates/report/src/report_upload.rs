//! `src/report/report-upload.c`: sends a report to a web server or to the services in a directory.

use std::io::Write;

use journal_remote::http_client::{Client, ClientOptions, TlsFiles};
use sd_basic::build::GIT_VERSION;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_warning};
use sd_shared::log_error_synthetic;
use sd_varlink::Reply;
use sd_varlink::json::{self, Builder, FormatFlags, Value};
use sd_varlink::varlink_util::varlink_execute_directory;

use crate::report_generate::context_build_report;
use crate::report_sign::{ReportSignMode, context_sign_report_as_string};
use crate::{Args, Context};

const REPORT_UPLOAD_DIR: &str = "/run/systemd/report.upload";
const REPORT_PRIV_KEY_FILE: &str = "/etc/ssl/private/systemd-report.pem";
const REPORT_CERT_FILE: &str = "/etc/ssl/certs/systemd-report.pem";
const REPORT_TRUST_FILE: &str = "/etc/ssl/ca/trusted.pem";
const SERVER_ANSWER_MAX: usize = 1024 * 1024;

fn output_callback(answer: &mut Vec<u8>, data: &[u8]) -> bool {
    log_debug!("Got an answer from the server ({} bytes)", data.len());
    let new_size = answer.len() + data.len();
    if new_size > SERVER_ANSWER_MAX {
        log_warning!("Server answer too long ({new_size} > {SERVER_ANSWER_MAX}), refusing.");
        return false;
    }
    if data.contains(&0) {
        log_warning!("Server answer contains an embedded NUL, refusing.");
        return false;
    }
    answer.extend_from_slice(data);
    true
}

fn tls_files(args: &Args, tls: bool) -> TlsFiles {
    let default =
        |file: &Option<String>, default: &str| file.clone().unwrap_or_else(|| default.to_owned());
    let client = match args.key.as_deref() {
        Some("-") => None,
        None if !tls => None,
        _ => Some((
            default(&args.key, REPORT_PRIV_KEY_FILE),
            default(&args.cert, REPORT_CERT_FILE),
        )),
    };
    let trust = if matches!(args.trust.as_deref(), Some("-" | "all")) {
        log_info!("Server certificate verification disabled.");
        None
    } else {
        Some(default(&args.trust, REPORT_TRUST_FILE))
    };
    TlsFiles { client, trust }
}

/// In whole seconds, and 0 is as good as none.
fn round_timeout(timeout: Usec) -> Usec {
    if timeout == USEC_INFINITY || timeout == 0 {
        return USEC_INFINITY;
    }
    timeout.div_ceil(USEC_PER_SEC).saturating_mul(USEC_PER_SEC)
}

fn http_upload_report(args: &Args, url: &str, report: &Value) -> Result {
    let text = if args.sign_mode == ReportSignMode::No {
        json::format(report, FormatFlags::empty())
            .map_err(|e| log_error_errno!(e, "Failed to format JSON data"))?
            .into_bytes()
    } else {
        context_sign_report_as_string(report, args.sign_mode, FormatFlags::empty())?
    };

    let mut headers = vec![
        "Content-Type: application/json".to_owned(),
        "Accept: application/json".to_owned(),
    ];
    headers.extend_from_slice(&args.extra_headers);
    let mut client = Client::new(ClientOptions {
        user_agent: format!("systemd-report {GIT_VERSION}"),
        tls: tls_files(args, url.starts_with("https://")),
        timeout: round_timeout(args.network_timeout_usec),
    });
    // curl takes an address without a scheme for that of a web server.
    let full_url = if url.contains("://") {
        url.to_owned()
    } else {
        format!("http://{url}")
    };
    let mut answer = Vec::new();
    let response = client
        .post_data(&full_url, &headers, &text, &mut |data| {
            output_callback(&mut answer, data)
        })
        .map_err(|e| log_error_synthetic!(Errno::EIO, "Upload to {url} failed: {e}"))?;

    let status = response.status;
    let Ok(ans) = String::from_utf8(answer) else {
        return Err(log_error_synthetic!(
            Errno::EUCLEAN,
            "Upload to {url} failed with code {status} and an invalid UTF-8 answer."
        ));
    };
    if status >= 300 {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Upload to {url} failed with code {status}: {ans}"
        ));
    }
    if status < 200 {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Upload to {url} finished with unexpected code {status}: {ans}"
        ));
    }
    log_info!("Upload to {url} finished successfully with code {status}: {ans}");
    Ok(())
}

fn execute_dir_reply(args: &Args, upload_result: &mut Result, reply: &Reply) -> Result {
    if let Some(error_id) = &reply.error_id {
        let e = sd_varlink::error_to_errno(error_id, &reply.parameters);
        if upload_result.is_ok() {
            *upload_result = Err(e);
        }
        sd_basic::log_error_errno_field!(e, "Upload via Varlink failed: {error_id}");
        if !reply.parameters.is_null() {
            let _ = json::dump(
                Some(&reply.parameters),
                args.json_format_flags,
                &mut sd_basic::stdio::stdout(),
            );
        }
        return Err(e);
    }
    let mut out = sd_basic::stdio::stdout();
    let _ = write!(out, "Upload via Varlink was successful; reply: ");
    let mut text = Vec::new();
    json::dump(Some(&reply.parameters), args.json_format_flags, &mut text)
        .map_err(|e| log_error_errno!(e, "Failed to dump json object"))?;
    let text = String::from_utf8_lossy(&text);
    let _ = writeln!(
        std::io::stderr(),
        "{}",
        text.trim_end_matches('\n').replace('\n', "\n>>> ")
    );
    Ok(())
}

fn varlink_upload_report(args: &Args, report: Value) -> Result {
    let params = if args.sign_mode == ReportSignMode::No {
        Builder::new().pair("report", report)
    } else {
        let buf = context_sign_report_as_string(&report, args.sign_mode, FormatFlags::empty())?;
        Builder::new().base64("reportData", &buf)
    };

    let mut upload_result = Ok(());
    let jobs = varlink_execute_directory(
        REPORT_UPLOAD_DIR,
        "io.systemd.Report.Uploader.Upload",
        &params.build(),
        false,
        args.network_timeout_usec,
        |_, reply| execute_dir_reply(args, &mut upload_result, &reply),
    )
    .map_err(|e| log_error_errno!(e, "Failed to execute upload via {REPORT_UPLOAD_DIR}"))?;
    if jobs == 0 {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "No upload mechanism found via {REPORT_UPLOAD_DIR}."
        ));
    }
    upload_result.map_err(|e| log_debug_errno!(e, "Upload via {REPORT_UPLOAD_DIR} failed"))?;
    log_debug!("Upload via {REPORT_UPLOAD_DIR} finished successfully.");
    Ok(())
}

pub fn context_upload_report(args: &Args, context: &Context) -> Result {
    let report = context_build_report(context);
    match &args.url {
        Some(url) => http_upload_report(args, url, &report),
        None => varlink_upload_report(args, report),
    }
}
