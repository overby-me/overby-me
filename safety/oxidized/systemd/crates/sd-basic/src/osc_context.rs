//! `src/shared/osc-context.c`: tells terminals which program, user and host the output comes from, as
//! described in <https://uapi-group.org/specifications/specs/osc_context/>.

use std::io::Write;

use crate::errno::Result;
use crate::escape::xescape;
use crate::hostname_setup::gethostname_malloc;
use crate::id128::{
    Id128, id128_digest, sd_id128_get_app_specific, sd_id128_get_boot, sd_id128_get_machine,
    sd_id128_randomize,
};
use crate::log::program_name;
use crate::pidfd_util::pidfd_get_inode_id_self_cached;
use crate::process_util::getpid_cached;
use crate::terminal_util::{ANSI_OSC, ANSI_ST};
use crate::user_util::{getusername_malloc, is_this_me};

/// Builds a sequence that opens a context.
struct Open(String);

impl Open {
    fn new(id: Id128) -> Self {
        let mut s = Self(format!("{ANSI_OSC}3008;start={id}"))
            .field("user", getusername_malloc())
            .field("hostname", gethostname_malloc());
        if let Ok(id) = sd_id128_get_machine() {
            s = s.field("machineid", id.to_string());
        }
        if let Ok(id) = sd_id128_get_boot() {
            s = s.field("bootid", id.to_string());
        }
        s = s.field("pid", getpid_cached().to_string());
        if let Ok(id) = pidfd_get_inode_id_self_cached() {
            s = s.field("pidfdid", id.to_string());
        }
        s.field("comm", program_name())
    }

    fn field(mut self, key: &str, value: impl AsRef<str>) -> Self {
        self.0 += &format!(";{key}={}", xescape(value.as_ref(), ";\\"));
        self
    }

    fn finish(self, kind: &str) -> String {
        let mut s = self.field("type", kind).0;
        s += ANSI_ST;
        s
    }
}

/// An ID for programs that open only one context, and do not want to remember it. It stays the same
/// as long as the process exists, even if it executes something else.
fn osc_context_default_id() -> Id128 {
    // SAFETY: only looks something up in a list that never changes.
    let auxval = match unsafe { libc::getauxval(libc::AT_RANDOM) } {
        0 => [0; 16],
        // SAFETY: AT_RANDOM is the address of 16 bytes that stay valid.
        p => unsafe { (p as *const [u8; 16]).read_unaligned() },
    };
    let mut data = [0u8; 64];
    let label = b"systemd context hash bytes v1";
    data[..label.len()].copy_from_slice(label);
    data[32..40].copy_from_slice(&pidfd_get_inode_id_self_cached().unwrap_or(0).to_ne_bytes());
    data[40..56].copy_from_slice(&auxval);
    data[56..60].copy_from_slice(&getpid_cached().to_ne_bytes());
    id128_digest(data)
}

/// Writes a sequence to standard output.
pub fn osc_context_print(seq: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(seq.as_bytes()).and_then(|()| out.flush());
}

/// Like those below returns the sequence that opens the context. This one is closed with the ID
/// `Id128::ALLF`.
pub fn osc_context_open_boot() -> String {
    Open::new(osc_context_default_id()).finish("boot")
}

/// Also returns the ID to close the context with.
pub fn osc_context_open_container(name: Option<&str>) -> (String, Id128) {
    let id = sd_id128_randomize();
    let mut s = Open::new(id);
    if let Some(name) = name {
        s = s.field("container", name);
    }
    (s.finish("container"), id)
}

pub fn osc_context_open_vm(name: &str) -> (String, Id128) {
    let id = sd_id128_randomize();
    (Open::new(id).field("vm", name).finish("vm"), id)
}

pub fn osc_context_open_chpriv(target_user: &str) -> (String, Id128) {
    let id = sd_id128_randomize();
    let s = Open::new(id);
    let s = if is_this_me(target_user) == Ok(true) {
        s.finish("subcontext")
    } else if matches!(target_user, "root" | "0") {
        s.finish("elevate")
    } else {
        s.field("targetuser", target_user).finish("chpriv")
    };
    (s, id)
}

pub fn osc_context_open_session(user: Option<&str>, session_id: Option<&str>) -> (String, Id128) {
    let id = sd_id128_randomize();
    let mut s = Open::new(id);
    if let Some(user) = user {
        s = s.field("targetuser", user);
    }
    if let Some(session_id) = session_id {
        s = s.field("sessionid", session_id);
    }
    (s.finish("session"), id)
}

/// Closed with the ID that `osc_context_id_from_invocation_id()` returns.
pub fn osc_context_open_service(unit: Option<&str>, invocation_id: Id128) -> Result<String> {
    let mut s = Open::new(osc_context_id_from_invocation_id(invocation_id)?);
    if let Some(unit) = unit {
        s = s.field("servicename", unit);
    }
    Ok(s.field("invocationid", invocation_id.to_string())
        .finish("service"))
}

/// The sequence that closes the context. `None` for a null ID, which stands for no context.
pub fn osc_context_close(id: Id128) -> Option<String> {
    if id.is_null() {
        return None;
    }
    let id = if id.is_allf() {
        osc_context_default_id()
    } else {
        id
    };
    Some(format!("{ANSI_OSC}3008;end={id}{ANSI_ST}"))
}

/// So that the ID of the context need not be stored. The invocation ID itself would make it too easy
/// to close our context, since it is part of the environment of the service.
pub fn osc_context_id_from_invocation_id(id: Id128) -> Result<Id128> {
    sd_id128_get_app_specific(id, Id128::make("5d63a58d96fd45d0a0f06350fcd89acd"))
}

#[cfg(test)]
#[path = "tests/osc_context.rs"]
mod tests;
