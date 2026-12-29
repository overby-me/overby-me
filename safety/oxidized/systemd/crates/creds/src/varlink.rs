//! The service `io.systemd.Credentials`, for those that may not read the key of the host themselves.

use sd_basic::creds_util::*;
use sd_basic::id128::Id128;
use sd_basic::log_error_errno;
use sd_basic::memory_util::explicit_bzero_safe;
use sd_basic::string_table;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::user_util::{UID_INVALID, uid_is_valid};
use sd_basic::{Errno, Result};
use sd_daemon_shared::bus_polkit::varlink_verify_polkit_async;
use sd_daemon_shared::varlink_event::varlink_server_loop_auto;
use sd_daemon_shared::{Daemon, VarlinkLink, VarlinkServer, application};
use sd_varlink::interfaces::varlink_io_systemd_credentials::VL_INTERFACE_IO_SYSTEMD_CREDENTIALS;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, Value, VariantType, json_log_errno_field,
};
use sd_varlink::varlink_util::varlink_server_new;
use sd_varlink::{MethodFlags, ServerFlags, dispatch_table};

use sd_tpm2::tpm2_util::errno_is_tpm2_unseal_bad_pcr;

use crate::{CredKeyType, Tpm2Args};

const TIMESTAMP_FRESH_MAX: Usec = 30 * USEC_PER_SEC;

struct Service {
    daemon: Daemon<Self>,
    tpm2: Tpm2Args,
}

application!(Service, daemon);

string_table! {
    enum CredentialScope {
        System = "system",
        User = "user",
    }
}

/// The time to use, and whether it is close enough to now for clients without privileges.
fn settle_timestamp(timestamp: Usec) -> (Usec, bool) {
    let n = now(libc::CLOCK_REALTIME);
    if timestamp == USEC_INFINITY {
        (n, true)
    } else {
        (timestamp, timestamp.abs_diff(n) <= TIMESTAMP_FRESH_MAX)
    }
}

/// Whom a credential is for.
#[derive(Clone, Copy)]
struct Scope {
    scope: CredentialScope,
    uid: libc::uid_t,
    /// The client did not say, so that a system credential is fine too if it may have that.
    any: bool,
}

/// None if there was an error, which the client knows by now.
fn settle_scope(
    link: &VarlinkLink<Service>,
    scope: Option<CredentialScope>,
    uid: libc::uid_t,
) -> Result<Option<Scope>> {
    let peer_uid = link.peer_uid()?;
    let or_peer = if uid_is_valid(uid) { uid } else { peer_uid };
    Ok(Some(match scope {
        None if uid_is_valid(uid) => Scope {
            scope: CredentialScope::User,
            uid,
            any: true,
        },
        // Encrypts for the system, and decrypts what is for the peer.
        None => Scope {
            scope: CredentialScope::System,
            uid: peer_uid,
            any: true,
        },
        Some(CredentialScope::User) => Scope {
            scope: CredentialScope::User,
            uid: or_peer,
            any: false,
        },
        Some(CredentialScope::System) if uid_is_valid(uid) => {
            link.error_invalid_parameter_name("uid")?;
            return Ok(None);
        }
        Some(CredentialScope::System) => Scope {
            scope: CredentialScope::System,
            uid,
            any: false,
        },
    }))
}

impl Scope {
    fn flags(self, peer_uid: libc::uid_t) -> CredentialFlags {
        if self.any && peer_uid == 0 {
            CredentialFlags::ANY_SCOPE
        } else {
            CredentialFlags::empty()
        }
    }

    /// Everybody may do this for themselves.
    fn is_own(self, peer_uid: libc::uid_t) -> bool {
        self.scope == CredentialScope::User && self.uid == peer_uid
    }
}

/// Varlink has no dashes and plus signs in the names of enumerations.
fn cred_key_type_from_string_harder(s: &str) -> Option<CredKeyType> {
    let normalize = |s: &str| s.replace(['-', '+'], "_");
    CredKeyType::from_string(s).or_else(|| {
        CredKeyType::ALL
            .iter()
            .copied()
            .find(|t| normalize(t.as_str()) == normalize(s))
    })
}

fn dispatch_credential_key_type(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    key: &mut Option<Id128>,
) -> Result {
    *key = match v.as_str() {
        None | Some("") => None,
        Some(s) => {
            let t = cred_key_type_from_string_harder(s).ok_or(Errno::EINVAL);
            let t = t.map_err(|e| {
                json_log_errno_field!(v, flags, e, "JSON field '{name}' is not a valid key type.")
            })?;
            Some(t.id())
        }
    };
    Ok(())
}

struct MethodEncryptParameters {
    name: Option<String>,
    text: Option<String>,
    data: Option<Vec<u8>>,
    timestamp: Usec,
    not_after: Usec,
    scope: Option<CredentialScope>,
    with_key: Option<Id128>,
    uid: libc::uid_t,
}

impl Drop for MethodEncryptParameters {
    fn drop(&mut self) {
        explicit_bzero_safe(&mut self.text.take().unwrap_or_default().into_bytes());
        explicit_bzero_safe(&mut self.data.take().unwrap_or_default());
    }
}

fn dispatch_unbase64(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    data: &mut Option<Vec<u8>>,
) -> Result {
    let mut bytes = Vec::new();
    json::dispatch_unbase64(name, v, flags, &mut bytes)?;
    *data = (!v.is_null()).then_some(bytes);
    Ok(())
}

fn dispatch_scope(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    scope: &mut Option<CredentialScope>,
) -> Result {
    json::dispatch_enum(name, v, flags, scope, CredentialScope::from_string)
}

fn vl_method_encrypt(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MethodEncryptParameters>] = dispatch_table! { MethodEncryptParameters;
        "name", VariantType::String, json::dispatch_string, name, 0;
        "text", VariantType::String, json::dispatch_string, text, 0;
        "data", VariantType::String, dispatch_unbase64, data, 0;
        "timestamp", _, json::dispatch_uint64, timestamp, 0;
        "notAfter", _, json::dispatch_uint64, not_after, 0;
        "scope", VariantType::String, dispatch_scope, scope, 0;
        "withKey", VariantType::String, dispatch_credential_key_type, with_key, json::NULLABLE;
        "uid", _, json::dispatch_uid_gid, uid, 0;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = MethodEncryptParameters {
        name: None,
        text: None,
        data: None,
        timestamp: USEC_INFINITY,
        not_after: USEC_INFINITY,
        scope: None,
        with_key: None,
        uid: UID_INVALID,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    if p.name.as_deref().is_some_and(|n| !credential_name_valid(n)) {
        return link.error_invalid_parameter_name("name");
    }
    let input = match (&p.text, &p.data) {
        (Some(text), None) => text.as_bytes(),
        (None, Some(data)) => data,
        _ => return link.error_invalid_parameter_name("data"),
    };
    let (timestamp, timestamp_fresh) = settle_timestamp(p.timestamp);
    if p.not_after != USEC_INFINITY && p.not_after <= timestamp {
        return link.error_invalid_parameter_name("notAfter");
    }
    let Some(scope) = settle_scope(link, p.scope, p.uid)? else {
        return Ok(());
    };
    let peer_uid = link.peer_uid()?;

    if (!scope.is_own(peer_uid) || !timestamp_fresh)
        && !varlink_verify_polkit_async(s, link, None, "io.systemd.credentials.encrypt", &[])?
    {
        return Ok(());
    }

    let auto = if scope.scope == CredentialScope::User {
        CRED_AUTO_SCOPED
    } else {
        CRED_AUTO
    };
    let r = encrypt_credential_full(
        p.with_key.unwrap_or(auto),
        p.name.as_deref(),
        timestamp,
        p.not_after,
        &s.tpm2.parameters(),
        scope.uid,
        input,
        scope.flags(peer_uid),
    );
    match r {
        Ok(output) => {
            // With the null key this can be read by everybody.
            link.set_output_sensitive();
            link.reply(Builder::new().base64("blob", &output))
        }
        Err(Errno::ESRCH) => link.error("io.systemd.Credentials.NoSuchUser", Value::NULL),
        Err(e) => Err(e),
    }
}

struct MethodDecryptParameters {
    name: Option<String>,
    blob: Vec<u8>,
    timestamp: Usec,
    scope: Option<CredentialScope>,
    uid: libc::uid_t,
    allow_null: Option<bool>,
}

fn vl_method_decrypt(
    s: &mut Service,
    link: &VarlinkLink<Service>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    const TABLE: &[DispatchField<MethodDecryptParameters>] = dispatch_table! { MethodDecryptParameters;
        "name", VariantType::String, json::dispatch_string, name, 0;
        "blob", VariantType::String, json::dispatch_unbase64, blob, json::MANDATORY;
        "timestamp", _, json::dispatch_uint64, timestamp, 0;
        "scope", VariantType::String, dispatch_scope, scope, 0;
        "uid", _, json::dispatch_uid_gid, uid, 0;
        "allowNull", VariantType::Boolean, json::dispatch_tristate, allow_null, json::NULLABLE;
        "allowInteractiveAuthentication", VariantType::Boolean;
    };
    let mut p = MethodDecryptParameters {
        name: None,
        blob: Vec::new(),
        timestamp: USEC_INFINITY,
        scope: None,
        uid: UID_INVALID,
        allow_null: None,
    };
    link.dispatch(parameters, TABLE, &mut p)?;

    if p.name.as_deref().is_some_and(|n| !credential_name_valid(n)) {
        return link.error_invalid_parameter_name("name");
    }
    let (timestamp, timestamp_fresh) = settle_timestamp(p.timestamp);
    let Some(scope) = settle_scope(link, p.scope, p.uid)? else {
        return Ok(());
    };
    let peer_uid = link.peer_uid()?;
    let mut flags = scope.flags(peer_uid);
    match p.allow_null {
        Some(true) => flags |= CredentialFlags::ALLOW_NULL,
        Some(false) => flags |= CredentialFlags::REFUSE_NULL,
        None => {}
    }

    let mut ask_polkit = !scope.is_own(peer_uid) || !timestamp_fresh;
    let r = loop {
        if ask_polkit {
            if !varlink_verify_polkit_async(s, link, None, "io.systemd.credentials.decrypt", &[])? {
                return Ok(());
            }
            // Who got that far may read the secrets of the system.
            flags.set(
                CredentialFlags::ANY_SCOPE,
                scope.any || flags.contains(CredentialFlags::ANY_SCOPE),
            );
        }
        let r = decrypt_credential_full(
            p.name.as_deref(),
            timestamp,
            &s.tpm2.parameters(),
            scope.uid,
            &p.blob,
            flags,
        );
        if r != Err(Errno::EMEDIUMTYPE) || ask_polkit || !scope.any {
            break r;
        }
        // It is for the system, which takes the permission of polkit.
        ask_polkit = true;
    };

    match r {
        Ok(mut output) => {
            link.set_output_sensitive();
            let reply = Builder::new().base64("data", &output);
            explicit_bzero_safe(&mut output);
            link.reply(reply)
        }
        Err(e) if errno_is_tpm2_unseal_bad_pcr(e) => {
            link.error("io.systemd.Credentials.UnexpectedPCRState", Value::NULL)
        }
        Err(e) => match credentials_varlink_error_by_errno(e) {
            Some(error) => link.error(error.id, Value::NULL),
            None => Err(e),
        },
    }
}

pub fn vl_server(tpm2: Tpm2Args) -> Result {
    let flags =
        ServerFlags::ACCOUNT_UID | ServerFlags::INHERIT_USERDATA | ServerFlags::INPUT_SENSITIVE;
    let server: VarlinkServer<Service> = varlink_server_new(flags);
    server
        .add_interface(&VL_INTERFACE_IO_SYSTEMD_CREDENTIALS)
        .map_err(|e| log_error_errno!(e, "Failed to add Varlink interface"))?;
    server
        .bind_method_many(&[
            ("io.systemd.Credentials.Encrypt", vl_method_encrypt),
            ("io.systemd.Credentials.Decrypt", vl_method_decrypt),
        ])
        .map_err(|e| log_error_errno!(e, "Failed to bind Varlink methods"))?;
    Daemon::new()
        .and_then(|daemon| varlink_server_loop_auto(&mut Service { daemon, tpm2 }, server))
        .map_err(|e| log_error_errno!(e, "Failed to run Varlink event loop"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_types_with_underscores() {
        let parse = cred_key_type_from_string_harder;
        assert_eq!(parse("host+tpm2"), Some(CredKeyType::HostTpm2));
        assert_eq!(parse("host_tpm2"), Some(CredKeyType::HostTpm2));
        assert_eq!(
            parse("tpm2_with_public_key_host"),
            Some(CredKeyType::Tpm2PublicHost)
        );
        assert_eq!(parse("auto_initrd"), Some(CredKeyType::AutoInitrd));
        assert_eq!(parse("hosttpm2"), None);
    }

    #[test]
    fn timestamps_are_fresh_for_30_seconds() {
        let n = now(libc::CLOCK_REALTIME);
        assert!(settle_timestamp(USEC_INFINITY).1);
        assert!(settle_timestamp(n + 20 * USEC_PER_SEC).1);
        assert!(settle_timestamp(n - 20 * USEC_PER_SEC).1);
        assert!(!settle_timestamp(n + 40 * USEC_PER_SEC).1);
        assert!(!settle_timestamp(n - 40 * USEC_PER_SEC).1);
    }
}
