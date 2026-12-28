//! `src/report/report-generate.c`

use std::io::Write;

use sd_basic::errno::errno_of;
use sd_basic::time::{TimestampStyle, format_timestamp_style, now};
use sd_basic::{Result, log_error_errno};
use sd_varlink::json::{self, Builder, Value};

use crate::report_sign::{ReportSignMode, context_sign_report_as_string};
use crate::{Args, Context};

pub fn context_build_report(context: &Context) -> Value {
    let ts = now(libc::CLOCK_REALTIME);
    Builder::new()
        .string("mediaType", "application/vnd.io.systemd.report")
        .string(
            "timestamp",
            format_timestamp_style(ts, TimestampStyle::Utc)
                .unwrap_or_default()
                .as_str(),
        )
        .pair("metrics", Value::Array(context.metrics.clone()))
        .build()
}

pub fn context_generate_report(args: &Args, context: &Context) -> Result {
    let report = context_build_report(context);
    if args.sign_mode != ReportSignMode::No {
        let text = context_sign_report_as_string(&report, args.sign_mode, args.json_format_flags)?;
        // C only hears of a full disk if the report is larger than the buffer of stdout, which it usually is.
        return sd_basic::stdio::stdout()
            .write_all(&text)
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write report"));
    }
    json::dump_stdout(Some(&report), args.json_format_flags)
        .map_err(|e| log_error_errno!(e, "Failed to dump json object"))
}
