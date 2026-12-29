//! `src/shared/machine-credential.c`: the credentials to pass to a container or virtual machine.

use crate::creds_util::{credential_name_valid, get_credentials_dir};
use crate::errno::{Errno, Result};
use crate::escape::{UnescapeFlags, cunescape_bytes};
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fd_util::AT_FDCWD;
use crate::fileio::{ReadFullFileFlags, read_full_file_full};
use crate::memory_util::Erased;
use crate::path_util::{is_path, path_is_valid, path_join};

#[derive(Debug)]
pub struct MachineCredential {
    pub id: String,
    pub data: Erased,
}

#[derive(Debug, Default)]
pub struct MachineCredentialContext {
    pub credentials: Vec<MachineCredential>,
}

pub fn machine_credential_find<'a>(
    ctx: &'a MachineCredentialContext,
    id: &str,
) -> Option<&'a MachineCredential> {
    ctx.credentials.iter().find(|c| c.id == id)
}

/// `EINVAL` if the name is not valid, `EEXIST` if there is one of that name.
pub fn machine_credential_add(
    ctx: &mut MachineCredentialContext,
    id: &str,
    value: Vec<u8>,
) -> Result {
    let data = Erased::from(value);
    if !credential_name_valid(id) {
        return Err(Errno::EINVAL);
    }
    if machine_credential_find(ctx, id).is_some() {
        return Err(Errno::EEXIST);
    }
    ctx.credentials.push(MachineCredential {
        id: id.into(),
        data,
    });
    Ok(())
}

fn machine_credential_add_and_log(
    ctx: &mut MachineCredentialContext,
    id: &str,
    value: Vec<u8>,
) -> Result {
    machine_credential_add(ctx, id, value).inspect_err(|e| match e {
        Errno::EEXIST => {
            log_error_errno_field!(e, "Duplicated credential '{id}', refusing.");
        }
        Errno::EINVAL => log_error!("Credential name is not valid: {id}"),
        e => {
            log_error_errno!(*e, "Failed to add credential '{id}'");
        }
    })
}

/// The name before the colon and what comes after it.
fn split<'a>(s: &'a str, option: &str) -> Result<(String, &'a str)> {
    let mut p = Some(s);
    let id = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)
        .map_err(|e| log_error_errno!(e, "Failed to parse {option} parameter"))?;
    id.zip(p).ok_or_else(|| {
        log_error!("Missing value for {option}: {s}");
        Errno::EINVAL
    })
}

/// The argument of `--set-credential=`: a name and, after a colon, the value, with C escapes.
pub fn machine_credential_set(ctx: &mut MachineCredentialContext, cred_str: &str) -> Result {
    let (id, p) = split(cred_str, "--set-credential=")?;
    let data = cunescape_bytes(p, UnescapeFlags::ACCEPT_NUL).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to unescape credential data: {p}");
    })?;
    machine_credential_add_and_log(ctx, &id, data)
}

/// The argument of `--load-credential=`: a name and, after a colon, the path of a file or socket, or
/// the name of one of our own credentials.
pub fn machine_credential_load(ctx: &mut MachineCredentialContext, cred_path: &str) -> Result {
    let (id, p) = split(cred_path, "--load-credential=")?;

    let mut flags = ReadFullFileFlags::SECURE;
    let path = if is_path(p) && path_is_valid(p) {
        flags |= ReadFullFileFlags::CONNECT_SOCKET;
        p.to_owned()
    } else if credential_name_valid(p) {
        let e = get_credentials_dir().inspect_err(|r| {
            log_error_errno_field!(
                r,
                "Credential not available (no credentials passed at all): {p}"
            );
        })?;
        path_join(&[&e, p])
    } else {
        log_error!(
            "Credential source appears to be neither a valid path nor a credential name: {p}"
        );
        return Err(Errno::EINVAL);
    };

    let data = read_full_file_full(AT_FDCWD, &path, None, None, flags, None)
        .map_err(|e| log_error_errno!(e, "Failed to read credential '{path}'"))?;
    machine_credential_add_and_log(ctx, &id, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_machine_credential_set() {
        let mut ctx = MachineCredentialContext::default();
        for (text, expected) in [
            ("foo:bar", Ok(())),
            ("foo:baz", Err(Errno::EEXIST)),
            ("a:b:c\\n\\x00", Ok(())),
            ("empty:", Ok(())),
            ("novalue", Err(Errno::EINVAL)),
            ("a/b:c", Err(Errno::EINVAL)),
            ("x:\\q", Err(Errno::EINVAL)),
            ("", Err(Errno::EINVAL)),
        ] {
            assert_eq!(machine_credential_set(&mut ctx, text), expected, "{text}");
        }
        let get = |id| machine_credential_find(&ctx, id).map(|c| c.data.to_vec());
        assert_eq!(get("foo").as_deref(), Some(&b"bar"[..]));
        assert_eq!(get("a").as_deref(), Some(&b"b:c\n\0"[..]));
        assert_eq!(get("empty").as_deref(), Some(&b""[..]));
        assert_eq!(get("x"), None);
    }

    #[test]
    fn test_machine_credential_load() {
        let mut ctx = MachineCredentialContext::default();
        let path =
            std::env::temp_dir().join(format!("test-machine-credential.{}", std::process::id()));
        std::fs::write(&path, "se\0cret").unwrap();
        assert_eq!(
            machine_credential_load(&mut ctx, &format!("foo:{}", path.display())),
            Ok(())
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            &machine_credential_find(&ctx, "foo").unwrap().data[..],
            b"se\0cret"
        );
        assert_eq!(
            machine_credential_load(&mut ctx, "bar:/no/such/file"),
            Err(Errno::ENOENT)
        );
        assert_eq!(
            machine_credential_load(&mut ctx, "bar:.."),
            Err(Errno::EINVAL)
        );
        assert_eq!(machine_credential_load(&mut ctx, "bar"), Err(Errno::EINVAL));
    }
}
