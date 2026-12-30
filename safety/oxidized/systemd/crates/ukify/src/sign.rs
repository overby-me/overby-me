//! Signing for Secure Boot, which is the work of other programs.

use std::ffi::{OsStr, OsString};
use std::path::Path;

use crate::error::{Error, Result};
use crate::options::{Namespace, Source, Text};
use crate::pe::Pe;
use crate::python::{self, repr};
use crate::tools::{check_call, check_output};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignTool {
    Pesign,
    Sbsign,
    SystemdSbsign,
}

/// What an assertion of upstream's makes sure of
pub(crate) fn asserted<T>(value: Option<T>) -> Result<T> {
    value.ok_or_else(|| Error::other("AssertionError", ""))
}

fn source(value: Option<&Source>) -> Result<OsString> {
    asserted(value).map(|v| v.as_os_str().into())
}

/// `KIND:NAME`, which says where a key or a certificate comes from.
pub(crate) fn from(kind: &str, name: &OsStr) -> OsString {
    let mut s = OsString::from(kind);
    s.push(":");
    s.push(name);
    s
}

impl SignTool {
    pub fn from_name(name: Option<&Text>) -> Result<Self> {
        let name = asserted(name)?.to_string_lossy();
        match &*name {
            "pesign" => Ok(Self::Pesign),
            "sbsign" => Ok(Self::Sbsign),
            "systemd-sbsign" => Ok(Self::SystemdSbsign),
            name => Err(Error::value(format!("Invalid sign tool: {}", repr(name)))),
        }
    }

    pub fn sign(self, input: &Path, output: &OsStr, ns: &Namespace) -> Result {
        let tools = ns.tools.clone().unwrap_or_default();
        let input = || input.as_os_str().to_owned();
        let cmd: Vec<OsString> = match self {
            Self::Pesign => {
                let name = asserted(ns.sb_cert_name.clone())?;
                let message = "pesign, required for signing, is not installed";
                vec![
                    tools.find("pesign", None, Some(message))?,
                    "-s".into(),
                    "--force".into(),
                    "-n".into(),
                    ns.sb_certdir.clone(),
                    "-c".into(),
                    name,
                    "-i".into(),
                    input(),
                    "-o".into(),
                    output.into(),
                ]
            }
            Self::Sbsign => {
                let (key, certificate) =
                    (source(ns.sb_key.as_ref())?, source(ns.sb_cert.as_ref())?);
                let message = "sbsign, required for signing, is not installed";
                let mut cmd = vec![
                    tools.find("sbsign", None, Some(message))?,
                    "--key".into(),
                    key,
                    "--cert".into(),
                    certificate,
                ];
                if let Some(engine) = &ns.signing_engine {
                    cmd.extend(["--engine".into(), engine.clone()]);
                }
                cmd.extend([input(), "--output".into(), output.into()]);
                cmd
            }
            Self::SystemdSbsign => {
                let (key, certificate) =
                    (source(ns.sb_key.as_ref())?, source(ns.sb_cert.as_ref())?);
                let mut cmd = vec![
                    tools.find("systemd-sbsign", Some("systemd-sbsign"), None)?,
                    "sign".into(),
                    "--private-key".into(),
                    key,
                    "--certificate".into(),
                    certificate,
                ];
                for (option, kind, value) in [
                    ("--private-key-source", "engine", &ns.signing_engine),
                    ("--private-key-source", "provider", &ns.signing_provider),
                    ("--certificate-source", "provider", &ns.certificate_provider),
                ] {
                    if let Some(value) = value {
                        cmd.extend([option.into(), from(kind, value)]);
                    }
                }
                cmd.extend([input(), "--output".into(), output.into()]);
                cmd
            }
        };
        check_call(&cmd)
    }

    /// Whether the file has no signature yet
    pub fn verify(self, input: &Path, ns: &Namespace) -> Result<bool> {
        let tools = ns.tools.clone().unwrap_or_default();
        let (cmd, answer) = match self {
            Self::Pesign => (
                [
                    tools.find("pesign", None, None)?,
                    "-i".into(),
                    input.into(),
                    "-S".into(),
                ]
                .to_vec(),
                "No signatures found.",
            ),
            Self::Sbsign => (
                [
                    tools.find("sbverify", None, None)?,
                    "--list".into(),
                    input.into(),
                ]
                .to_vec(),
                "No signature table present",
            ),
            Self::SystemdSbsign => {
                // It has no verb for that. What is no PE file it refuses to sign, and says why.
                return Ok(!Pe::open(input).is_ok_and(|pe| pe.is_signed()));
            }
        };
        Ok(python::decode(&check_output(&cmd)?)?.contains(answer))
    }
}
