//! `src/core/varlink-kill.c`

use sd_basic::signal_util::signal_to_string;
use sd_varlink::json::{Builder, Value};

use crate::kill::KillContext;

pub fn unit_kill_context_build_json(c: Option<&KillContext>) -> Value {
    let Some(c) = c else { return Value::Null };
    Builder::new()
        .enumeration("KillMode", c.kill_mode.as_str())
        .pair("KillSignal", signal_to_string(c.kill_signal))
        .pair(
            "RestartKillSignal",
            signal_to_string(c.restart_kill_signal()),
        )
        .boolean("SendSIGHUP", c.send_sighup)
        .boolean("SendSIGKILL", c.send_sigkill)
        .pair("FinalKillSignal", signal_to_string(c.final_kill_signal))
        .pair("WatchdogSignal", signal_to_string(c.watchdog_signal))
        .build()
}
