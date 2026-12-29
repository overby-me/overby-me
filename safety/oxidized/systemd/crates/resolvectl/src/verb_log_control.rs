//! `src/shared/verb-log-control.c`: the log level of a service that has the interface `io.systemd.service`.

use sd_basic::log::log_level_from_string;
use sd_basic::syslog_util::log_level_to_string_alloc;
use sd_basic::{Errno, Result, log_error_errno};
use sd_varlink::Varlink;
use sd_varlink::dispatch_table;
use sd_varlink::json::{self, Builder, DispatchField, DispatchFlags, MANDATORY, STRICT, Value};
use sd_varlink::varlink_util::varlink_call_and_log;

pub fn varlink_get_log_level_string(vl: &mut Varlink) -> Result<String> {
    #[derive(Default)]
    struct Reply {
        level: i32,
    }
    const TABLE: &[DispatchField<Reply>] = dispatch_table! { Reply;
        "level", _, json::dispatch_log_level, level, MANDATORY | STRICT;
    };
    let v = varlink_call_and_log(vl, "io.systemd.service.GetLogLevel", Value::NULL)?;
    let mut reply = Reply::default();
    let flags = DispatchFlags::LOG | DispatchFlags::ALLOW_EXTENSIONS;
    json::dispatch(&v, TABLE, flags, &mut reply)?;
    log_level_to_string_alloc(reply.level)
        .map_err(|e| log_error_errno!(e, "Failed to convert log level to string"))
}

pub fn varlink_set_log_level_string(vl: &mut Varlink, value: &str) -> Result {
    let level = log_level_from_string(value)
        .ok_or_else(|| log_error_errno!(Errno::EINVAL, "Failed to convert log level '{value}'"))?;
    varlink_call_and_log(
        vl,
        "io.systemd.service.SetLogLevel",
        Builder::new().integer("level", level),
    )
    .map(drop)
}
