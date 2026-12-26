//! `src/basic/runtime-scope.c`

crate::string_table! {
    pub enum RuntimeScope {
        /// For the system.
        System = "system",
        /// For a user.
        User = "user",
        /// For all users.
        Global = "global",
    }
}

pub fn runtime_scope_cmdline_option_to_string(scope: RuntimeScope) -> &'static str {
    match scope {
        RuntimeScope::System => "--system",
        RuntimeScope::User => "--user",
        RuntimeScope::Global => "--global",
    }
}

/// The mode of a socket that only the whole system or the user shall connect to.
pub fn runtime_scope_to_socket_mode(scope: RuntimeScope) -> Option<libc::mode_t> {
    match scope {
        RuntimeScope::System => Some(0o666),
        RuntimeScope::User => Some(0o600),
        RuntimeScope::Global => None,
    }
}
