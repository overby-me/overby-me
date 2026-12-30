//! Predictions of what the stub measures into PCR 11, and signatures for them: `systemd-measure` makes them.

use std::ffi::{OsStr, OsString};

use sd_basic::json::{Kind as JsonKind, Map, Value};

use crate::error::{Error, Result};
use crate::json::{dumps, loads, object};
use crate::options::Namespace;
use crate::python;
use crate::section::{Contents, Section, Uki};
use crate::sign::{asserted, from};
use crate::tools::{Tools, check_output};

/// Only good for the initrd
const INITRD_PHASE: &str = "enter-initrd";
const INITRD_POLICYREF: &str = "initrd";

/// Room for the signature that is added to each digest later, as long as one of RSA with 4096 bits at most
const SIGNATURE_SPACE: usize = 1024;

/// What belongs together for one signature. The names of keys are paths, or what an engine or provider knows.
pub struct KeyGroup {
    /// Python's None can only come from a gap in the configuration file.
    pub private: Option<OsString>,
    pub public: Option<OsString>,
    pub certificate: Option<OsString>,
    phases: Vec<String>,
    policyref: Option<OsString>,
}

/// `extra`: also the one that reuses the first key for a policy that only the initrd can satisfy.
pub fn key_groups(ns: &Namespace, extra: bool) -> Vec<KeyGroup> {
    fn at<T: Clone>(list: Option<&Vec<Option<T>>>, i: usize) -> Option<T> {
        list?.get(i)?.clone()
    }
    let count = ns.pcr_private_keys.as_ref().map_or(0, Vec::len);
    let group = |i| KeyGroup {
        private: at(ns.pcr_private_keys.as_ref(), i),
        public: at(ns.pcr_public_keys.as_ref(), i),
        certificate: at(ns.pcr_certificates.as_ref(), i),
        phases: at(ns.phase_path_groups.as_ref(), i).unwrap_or_default(),
        policyref: at(ns.policyrefs.as_ref(), i),
    };
    let mut groups: Vec<_> = (0..count).map(group).collect();
    if count > 0 && extra && ns.sign_initrd_pcrs == Some(true) {
        groups.push(KeyGroup {
            phases: vec![INITRD_PHASE.into()],
            policyref: Some(INITRD_POLICYREF.into()),
            ..group(0)
        });
    }
    groups
}

/// All signatures of all of them, by the bank, each once
pub fn combine_signatures(all: Vec<Value>) -> Result<Value> {
    let mut combined = Map::new();
    for signatures in all {
        for (bank, signatures) in object(&signatures)? {
            let list = combined
                .entry(bank)
                .or_insert_with(|| Value::from(Vec::<Value>::new()));
            let JsonKind::Array(signatures) = signatures.into_kind() else {
                return Err(Error::other(
                    "TypeError",
                    "a list of signatures was expected",
                ));
            };
            for signature in signatures {
                if let Some(list) = list.as_array_mut()
                    && !list.contains(&signature)
                {
                    list.push(signature);
                }
            }
        }
    }
    // Banks without signatures only exist here, not for upstream.
    combined.retain(|_, list| list.as_array().is_some_and(|l| !l.is_empty()));
    Ok(Value::from(combined))
}

/// Puts the signatures into those entries of `policies` that they are for.
pub fn apply_signatures(policies: &mut Value, signatures: &Value) -> Result {
    let field = |policy: &Value, name: &str| policy.get(name).cloned();
    let required = |policy: &Value, name: &'static str| {
        field(policy, name).ok_or_else(|| Error::other("KeyError", python::repr(name)))
    };
    let banks = policies
        .as_object_mut()
        .ok_or_else(|| Error::other("AttributeError", "a JSON object was expected"))?;
    for (bank, policies) in banks {
        let policies = policies.as_array_mut().into_iter().flatten();
        let signatures = signatures.get(bank.as_str()).and_then(Value::as_array);
        for policy in policies {
            for signed in signatures.into_iter().flatten() {
                let (tbs, signed_tbs) = (field(policy, "tbs"), field(signed, "tbs"));
                let matches = if tbs.is_some() && signed_tbs.is_some() {
                    tbs == signed_tbs
                } else {
                    required(policy, "pol")? == required(signed, "pol")?
                        && field(policy, "ref") == field(signed, "ref")
                };
                if matches {
                    let signature = required(signed, "sig")?;
                    if let Some(policy) = policy.as_object_mut() {
                        policy.insert("sig".into(), signature);
                    }
                }
            }
        }
    }
    Ok(())
}

fn argument(name: &str, value: &OsStr) -> OsString {
    let mut s = OsString::from(format!("--{name}="));
    s.push(value);
    s
}

/// Python writes None for what is not there.
fn or_none(value: Option<&OsString>) -> &OsStr {
    value.map_or(OsStr::new("None"), OsString::as_os_str)
}

struct Measurement<'a> {
    ns: &'a Namespace,
    tool: OsString,
    /// By name, since each counts once: what a profile has comes before what the image shares.
    sections: Map<String, &'a Section>,
    /// One prediction for each of these, or a single one without any
    devicetrees: Vec<Option<&'a Section>>,
}

impl Measurement<'_> {
    fn command(&self, verb: &str) -> Result<Vec<OsString>> {
        let mut cmd = vec![self.tool.clone(), verb.into()];
        if verb != "sign" {
            cmd.extend(["--json".into(), self.ns.json.clone().into()]);
        }
        for section in self.sections.values() {
            let name = section.name.strip_prefix('.').unwrap_or(&section.name);
            cmd.push(argument(name, section.path()?.as_os_str()));
        }
        let banks = self.ns.pcr_banks.iter().flatten();
        cmd.extend(banks.map(|b| format!("--bank={b}").into()));
        Ok(cmd)
    }

    fn calculate(&mut self) -> Result<Vec<Value>> {
        let ns = self.ns;
        let digest = ns.policy_digest == Some(true);
        let mut phases = Vec::new();
        for group in ns.phase_path_groups.iter().flatten() {
            phases.extend(
                group.as_ref().ok_or_else(|| {
                    Error::other("TypeError", "'NoneType' object is not iterable")
                })?,
            );
        }
        let mut signatures = Vec::new();
        for devicetree in self.devicetrees.clone() {
            self.sections
                .extend(devicetree.map(|d| (d.name.clone(), d)));
            // The keys do not matter here, so all phases fit into one call.
            let mut policies = vec![(phases.iter().map(|p| p.as_str()).collect(), "")];
            if digest && ns.sign_initrd_pcrs == Some(true) {
                policies.push((vec![INITRD_PHASE], INITRD_POLICYREF));
            }
            for (phases, policyref) in policies {
                let mut cmd = self.command(if ns.measure == Some(true) {
                    "calculate"
                } else {
                    "policy-digest"
                })?;
                cmd.extend(phases.iter().map(|p| format!("--phase={p}").into()));
                if digest {
                    // For its fingerprint in what is printed
                    let first = |list: &Option<Vec<Option<OsString>>>| {
                        list.as_ref().and_then(|l| l.first().cloned())
                    };
                    if let Some(key) = first(&ns.pcr_public_keys) {
                        cmd.push(argument("public-key", or_none(key.as_ref())));
                    } else if let Some(certificate) = first(&ns.pcr_certificates) {
                        cmd.push(argument("certificate", or_none(certificate.as_ref())));
                        if let Some(provider) = set(ns.certificate_provider.as_ref()) {
                            cmd.push(argument("certificate-source", &from("provider", provider)));
                        }
                    }
                    if !policyref.is_empty() {
                        cmd.push(format!("--policyref={policyref}").into());
                    }
                }
                let output = check_output(&cmd)?;
                let output = python::decode(&output)?;
                if digest {
                    signatures.push(loads(output)?);
                } else {
                    println!("{output}");
                }
            }
        }
        Ok(signatures)
    }

    fn sign(&mut self) -> Result<Vec<Value>> {
        let ns = self.ns;
        let mut signatures = Vec::new();
        for devicetree in self.devicetrees.clone() {
            self.sections
                .extend(devicetree.map(|d| (d.name.clone(), d)));
            for group in key_groups(ns, true) {
                let mut cmd = self.command("sign")?;
                cmd.push(argument("private-key", or_none(group.private.as_ref())));
                let is_set = |s: &Option<OsString>| set(s.as_ref()).is_some();
                let either = || {
                    let public = Some(&group.public).filter(|p| is_set(p));
                    let either = public.unwrap_or(&group.certificate);
                    asserted(set(either.as_ref())).map(|c| argument("certificate", c))
                };
                // The public key used to be passed as the certificate, before there was an option for that.
                if let Some(engine) = &ns.signing_engine {
                    cmd.push(argument("private-key-source", &from("engine", engine)));
                    cmd.push(either()?);
                } else if let Some(provider) = &ns.signing_provider {
                    cmd.push(argument("private-key-source", &from("provider", provider)));
                    cmd.push(either()?);
                } else if let Some(certificate) = set(group.certificate.as_ref()) {
                    cmd.push(argument("certificate", certificate));
                } else if let Some(key) = set(group.public.as_ref()) {
                    cmd.push(argument("public-key", key));
                }
                if let Some(provider) = &ns.certificate_provider {
                    cmd.push(argument("certificate-source", &from("provider", provider)));
                }
                cmd.extend(group.phases.iter().map(|p| format!("--phase={p}").into()));
                if let Some(policyref) = &group.policyref {
                    cmd.push(argument("policyref", policyref));
                }
                let output = check_output(&cmd)?;
                signatures.push(loads(python::decode(&output)?)?);
            }
        }
        Ok(signatures)
    }
}

/// None if it is empty, which Python takes for false.
fn set(value: Option<&OsString>) -> Option<&OsStr> {
    value.map(OsString::as_os_str).filter(|v| !v.is_empty())
}

fn measurement<'a>(uki: &'a Uki, ns: &'a Namespace, profile: usize) -> Result<Measurement<'a>> {
    let tool = ns.tools.as_ref().unwrap_or(&Tools::default()).find(
        "systemd-measure",
        Some("systemd-measure"),
        None,
    )?;
    let (devicetrees, own): (Vec<_>, Vec<_>) = uki.sections[profile..]
        .iter()
        .filter(|s| s.measure)
        .partition(|s| s.name == ".dtbauto");
    let mut sections: Map<String, &Section> =
        own.into_iter().map(|s| (s.name.clone(), s)).collect();
    if profile != 0 {
        // What the profile does not have comes from the image that it belongs to.
        for section in uki.sections.iter().take_while(|s| s.name != ".profile") {
            if section.measure {
                sections.entry(section.name.clone()).or_insert(section);
            }
        }
    }
    Ok(Measurement {
        ns,
        tool,
        sections,
        devicetrees: if devicetrees.is_empty() {
            vec![None]
        } else {
            devicetrees.into_iter().map(Some).collect()
        },
    })
}

/// Adds the section `.pcrsig`. `profile` is the number of the first section of a profile, or 0 for the image itself. Returns what
/// is in it, if there is anything to sign or to be signed.
pub fn call_systemd_measure(
    uki: &mut Uki,
    ns: &Namespace,
    profile: usize,
) -> Result<Option<String>> {
    let mut combined = None;
    if ns.measure == Some(true) || ns.policy_digest == Some(true) {
        let signatures = measurement(uki, ns, profile)?.calculate()?;
        if ns.policy_digest == Some(true) {
            let mut text = dumps(&combine_signatures(signatures)?, None);
            let digests = text.matches("\"pol\":").count();
            text.push_str(&" ".repeat(SIGNATURE_SPACE * digests));
            uki.add_section(Section::new(
                ".pcrsig",
                &Contents::Data(text.as_bytes()),
                false,
            )?)?;
            combined = Some(text);
        }
    }
    if ns.pcr_private_keys.as_ref().is_some_and(|k| !k.is_empty()) {
        let signatures = measurement(uki, ns, profile)?.sign()?;
        let text = dumps(&combine_signatures(signatures)?, None);
        uki.add_section(Section::new(
            ".pcrsig",
            &Contents::Data(text.as_bytes()),
            false,
        )?)?;
        combined = Some(text);
    }
    Ok(combined)
}
