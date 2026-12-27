//! The part of `src/shared/prompt-util.c` that needs Varlink. The rest is in sd-basic.

use sd_basic::log_debug_errno;
use sd_basic::time::USEC_INFINITY;
use sd_varlink::json::Builder;
use sd_varlink::{Step, Varlink};

use crate::{Errno, Result};

/// Keeps the output of the kernel and of PID 1 off the console, for as long as the result exists.
pub fn mute_console() -> Result<Varlink> {
    let mut link = Varlink::connect_address("/run/systemd/io.systemd.MuteConsole")
        .map_err(|e| log_debug_errno!(e, "Failed to connect to console muting service"))?;
    // The call has no other end than ours.
    link.set_relative_timeout(USEC_INFINITY);
    link.observe("io.systemd.MuteConsole.Mute", Builder::new())
        .map_err(|e| {
            log_debug_errno!(e, "Failed to issue Mute() call to io.systemd.MuteConsole")
        })?;
    // The first reply tells that the console is muted now.
    loop {
        match link.process()? {
            Step::Idle => {
                link.wait(USEC_INFINITY)?;
            }
            Step::Progress => {}
            Step::Reply(reply) if reply.error_id.is_none() && reply.continues() => return Ok(link),
            Step::Reply(_) => return Err(Errno::EBADR),
        }
    }
}
