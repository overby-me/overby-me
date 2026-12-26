use crate::Result;
use crate::bitmap::Bitmap;
use crate::parse_util::safe_atou8;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ExitStatusClass: u32 {
        const LIBC = 1 << 0;
        const SYSTEMD = 1 << 1;
        const LSB = 1 << 2;
        const BSD = 1 << 3;
        const FULL = 0b1111;
    }
}

macro_rules! exit_statuses {
    ($($class:ident { $($const:ident = $code:literal $name:literal,)* })*) => {
        $($(pub const $const: i32 = $code;)*)*
        const EXIT_STATUS_MAPPINGS: &[(u8, &str, ExitStatusClass)] =
            &[$($(($code, $name, ExitStatusClass::$class),)*)*];
    };
}

exit_statuses! {
    LIBC {
        EXIT_SUCCESS = 0 "SUCCESS",
        EXIT_FAILURE = 1 "FAILURE",
    }
    SYSTEMD {
        EXIT_CHDIR = 200 "CHDIR",
        EXIT_NICE = 201 "NICE",
        EXIT_FDS = 202 "FDS",
        EXIT_EXEC = 203 "EXEC",
        EXIT_MEMORY = 204 "MEMORY",
        EXIT_LIMITS = 205 "LIMITS",
        EXIT_OOM_ADJUST = 206 "OOM_ADJUST",
        EXIT_SIGNAL_MASK = 207 "SIGNAL_MASK",
        EXIT_STDIN = 208 "STDIN",
        EXIT_STDOUT = 209 "STDOUT",
        EXIT_CHROOT = 210 "CHROOT",
        EXIT_IOPRIO = 211 "IOPRIO",
        EXIT_TIMERSLACK = 212 "TIMERSLACK",
        EXIT_SECUREBITS = 213 "SECUREBITS",
        EXIT_SETSCHEDULER = 214 "SETSCHEDULER",
        EXIT_CPUAFFINITY = 215 "CPUAFFINITY",
        EXIT_GROUP = 216 "GROUP",
        EXIT_USER = 217 "USER",
        EXIT_CAPABILITIES = 218 "CAPABILITIES",
        EXIT_CGROUP = 219 "CGROUP",
        EXIT_SETSID = 220 "SETSID",
        EXIT_CONFIRM = 221 "CONFIRM",
        EXIT_STDERR = 222 "STDERR",
        EXIT_PAM = 224 "PAM",
        EXIT_NETWORK = 225 "NETWORK",
        EXIT_NAMESPACE = 226 "NAMESPACE",
        EXIT_NO_NEW_PRIVILEGES = 227 "NO_NEW_PRIVILEGES",
        EXIT_SECCOMP = 228 "SECCOMP",
        EXIT_SELINUX_CONTEXT = 229 "SELINUX_CONTEXT",
        EXIT_PERSONALITY = 230 "PERSONALITY",
        EXIT_APPARMOR_PROFILE = 231 "APPARMOR",
        EXIT_ADDRESS_FAMILIES = 232 "ADDRESS_FAMILIES",
        EXIT_RUNTIME_DIRECTORY = 233 "RUNTIME_DIRECTORY",
        EXIT_CHOWN = 235 "CHOWN",
        EXIT_SMACK_PROCESS_LABEL = 236 "SMACK_PROCESS_LABEL",
        EXIT_KEYRING = 237 "KEYRING",
        EXIT_STATE_DIRECTORY = 238 "STATE_DIRECTORY",
        EXIT_CACHE_DIRECTORY = 239 "CACHE_DIRECTORY",
        EXIT_LOGS_DIRECTORY = 240 "LOGS_DIRECTORY",
        EXIT_CONFIGURATION_DIRECTORY = 241 "CONFIGURATION_DIRECTORY",
        EXIT_NUMA_POLICY = 242 "NUMA_POLICY",
        EXIT_CREDENTIALS = 243 "CREDENTIALS",
        EXIT_BPF = 244 "BPF",
        EXIT_KSM = 245 "KSM",
        EXIT_MEMORY_THP = 246 "MEMORY_THP",
        EXIT_EXCEPTION = 255 "EXCEPTION",
    }
    LSB {
        EXIT_INVALIDARGUMENT = 2 "INVALIDARGUMENT",
        EXIT_NOTIMPLEMENTED = 3 "NOTIMPLEMENTED",
        EXIT_NOPERMISSION = 4 "NOPERMISSION",
        EXIT_NOTINSTALLED = 5 "NOTINSTALLED",
        EXIT_NOTCONFIGURED = 6 "NOTCONFIGURED",
        EXIT_NOTRUNNING = 7 "NOTRUNNING",
    }
    BSD {
        EX_USAGE = 64 "USAGE",
        EX_DATAERR = 65 "DATAERR",
        EX_NOINPUT = 66 "NOINPUT",
        EX_NOUSER = 67 "NOUSER",
        EX_NOHOST = 68 "NOHOST",
        EX_UNAVAILABLE = 69 "UNAVAILABLE",
        EX_SOFTWARE = 70 "SOFTWARE",
        EX_OSERR = 71 "OSERR",
        EX_OSFILE = 72 "OSFILE",
        EX_CANTCREAT = 73 "CANTCREAT",
        EX_IOERR = 74 "IOERR",
        EX_TEMPFAIL = 75 "TEMPFAIL",
        EX_PROTOCOL = 76 "PROTOCOL",
        EX_NOPERM = 77 "NOPERM",
        EX_CONFIG = 78 "CONFIG",
    }
}

fn mapping(code: i32) -> Option<&'static (u8, &'static str, ExitStatusClass)> {
    EXIT_STATUS_MAPPINGS.iter().find(|m| i32::from(m.0) == code)
}

pub fn exit_status_to_string(code: i32, class: ExitStatusClass) -> Option<&'static str> {
    mapping(code).filter(|m| class.contains(m.2)).map(|m| m.1)
}

pub fn exit_status_class(code: i32) -> Option<&'static str> {
    mapping(code).map(|m| match m.2 {
        ExitStatusClass::LIBC => "libc",
        ExitStatusClass::SYSTEMD => "systemd",
        ExitStatusClass::LSB => "LSB",
        _ => "BSD",
    })
}

/// A name or a number.
pub fn exit_status_from_string(s: &str) -> Result<u8> {
    match EXIT_STATUS_MAPPINGS.iter().find(|m| m.1 == s) {
        Some(m) => Ok(m.0),
        None => safe_atou8(s),
    }
}

/// Exit codes and signals that count as success, failure, or whatever the setting is about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExitStatusSet {
    pub status: Bitmap,
    pub signal: Bitmap,
}

impl ExitStatusSet {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn is_empty(&self) -> bool {
        self.status.is_clear() && self.signal.is_clear()
    }

    /// `code` is one of the `CLD_` constants, `status` the exit code or signal.
    pub fn test(&self, code: i32, status: i32) -> bool {
        match code {
            libc::CLD_EXITED => self.status.is_set(status as u32),
            libc::CLD_KILLED | libc::CLD_DUMPED => self.signal.is_set(status as u32),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitClean {
    Daemon,
    Command,
}

/// `code` is one of the `CLD_` constants, `status` the exit code or signal.
pub fn is_clean_exit(
    code: i32,
    status: i32,
    clean: ExitClean,
    success_status: Option<&ExitStatusSet>,
) -> bool {
    match code {
        libc::CLD_EXITED => {
            status == 0 || success_status.is_some_and(|s| s.status.is_set(status as u32))
        }
        // A daemon that does not handle these signals still shuts down cleanly.
        libc::CLD_KILLED => {
            clean == ExitClean::Daemon
                && matches!(
                    status,
                    libc::SIGHUP | libc::SIGINT | libc::SIGTERM | libc::SIGPIPE
                )
                || success_status.is_some_and(|s| s.signal.is_set(status as u32))
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "tests/exit_status.rs"]
mod tests;
