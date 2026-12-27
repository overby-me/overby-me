//! `src/report/report-generate.c`

use sd_basic::time::{TimestampStyle, format_timestamp_style, now};
use sd_basic::{Result, log_error_errno};
use sd_varlink::json::{self, Builder, Value};

use crate::report_sign::{ReportSignMode, context_sign_report};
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
    let mut out = std::io::stdout();
    if args.sign_mode != ReportSignMode::No {
        return context_sign_report(&report, args.sign_mode, args.json_format_flags, &mut out);
    }
    json::dump(Some(&report), args.json_format_flags, &mut out)
        .map_err(|e| log_error_errno!(e, "Failed to dump json object"))
}
