//! What follows from the settings, which of them do not go together, and whether the files exist.

use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::sys::utsname::uname;
use sd_basic::config::LIBEXECDIR;

use crate::error::{Error, Result};
use crate::options::{Namespace, Source, Text, Verb};
use crate::python;
use crate::section::Section;
use crate::splash::check_splash;

/// Of the processor in uname, as in the names of EFI files. The second one is for firmware with 32 bits.
fn guess_efi_arch() -> Result<&'static str> {
    let uname = uname().map_err(|e| Error::os(e, None))?;
    let machine = uname.machine().to_string_lossy();
    let arch = efi_arch_of(&machine)
        .ok_or_else(|| Error::value(format!("Unsupported architecture {machine}")))?;
    if arch != "x64" {
        return Ok(arch);
    }
    match fs::read_to_string("/sys/firmware/efi/fw_platform_size") {
        Ok(size) => Ok(if python::int(&size, 10) == Some(32) {
            "ia32"
        } else {
            arch
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(arch),
        Err(e) => Err(Error::io(
            &e,
            Path::new("/sys/firmware/efi/fw_platform_size"),
        )),
    }
}

pub(crate) fn efi_arch_of(machine: &str) -> Option<&'static str> {
    Some(match machine {
        "x86_64" => "x64",
        "i386" | "i486" | "i586" | "i686" => "ia32",
        "aarch64" => "aa64",
        "loongarch32" => "loongarch32",
        "loongarch64" => "loongarch64",
        "riscv32" => "riscv32",
        "riscv64" => "riscv64",
        // armv7l, armv8hl and the like
        _ => {
            let version = machine.strip_prefix("armv")?;
            (version.starts_with(['4', '5', '6', '7', '8']) && version[1..].ends_with('l'))
                .then_some("arm")?
        }
    })
}

/// `@PATH` stands for a file.
fn resolve_at_path(value: Option<Source>) -> Option<Source> {
    match value {
        Some(Source::Text(s)) => match s.as_bytes().strip_prefix(b"@") {
            Some(path) => Some(Source::path(std::ffi::OsStr::from_bytes(path))),
            None => Some(Source::Text(s)),
        },
        other => other,
    }
}

fn read_source(value: Option<Source>) -> Result<Option<Source>> {
    match resolve_at_path(value) {
        Some(Source::Path(path)) => Ok(Some(Source::Text(python::read_text(&path)?.into()))),
        other => Ok(other),
    }
}

fn is_set<T: AsRef<std::ffi::OsStr>>(value: Option<&T>) -> bool {
    value.is_some_and(|v| !v.as_ref().is_empty())
}

fn source_is_set(value: Option<&Source>) -> bool {
    value.is_some_and(Source::is_set)
}

/// Opens it, to find out early if that is possible.
fn check_input(path: &Path) -> Result {
    let opened = if path.is_dir() {
        fs::read_dir(path).map(drop)
    } else {
        File::open(path).map(drop)
    };
    opened.map_err(|e| Error::io(&e, path))
}

impl Namespace {
    /// Either `VERB --option...`, or what older versions had: `LINUX INITRD... --option...`
    fn finalize_verb(&mut self) -> Result {
        let first = self.positional.first().and_then(|v| v.to_str());
        match first {
            Some("inspect") => {
                self.verb = Verb::Inspect;
                self.files = self.positional.split_off(1);
                self.positional.extend(self.files.iter().cloned());
                if self.files.is_empty() {
                    return Err(Error::value("file(s) to inspect must be specified"));
                }
                if self.files.len() > 1 && self.json != "off" {
                    return Err(Error::value(
                        "JSON output is not allowed with multiple files",
                    ));
                }
            }
            Some("build") if self.positional.len() == 1 => self.verb = Verb::Build,
            Some("genkey") if self.positional.len() == 1 => self.verb = Verb::Genkey,
            _ => {
                if self.linux.is_some() || self.initrd.as_ref().is_some_and(|i| !i.is_empty()) {
                    return Err(Error::value(
                        "--linux=/--initrd= options cannot be used with positional arguments",
                    ));
                }
                eprintln!(
                    "Assuming obsolete command line syntax with no verb. Please use 'build'."
                );
                let mut files = self.positional.iter().map(python::path);
                self.linux = files.next();
                let initrds: Vec<PathBuf> = files.collect();
                self.initrd.get_or_insert_default().extend(initrds);
                self.verb = Verb::Build;
            }
        }
        Ok(())
    }

    fn check_signatures(&self) -> Result {
        let error = |message| Err(Error::value(message));
        let certificates = self.pcr_certificates.as_ref().map(Vec::len);
        let public = self.pcr_public_keys.as_ref().map(Vec::len);
        let private = self.pcr_private_keys.as_ref().map(Vec::len);
        let phases = self.phase_path_groups.as_ref().map(Vec::len);
        let policyrefs = self.policyrefs.as_ref().map(Vec::len);
        let digest = self.policy_digest == Some(true);

        if digest && private.is_some() {
            return error("--pcr-private-key= cannot be specified with --policy-digest");
        }
        if digest && public != Some(1) && certificates != Some(1) {
            return error(
                "--policy-digest requires exactly one --pcr-public-key= or --pcr-certificate=",
            );
        }
        if public.is_some() && private.is_some() && public != private {
            return error("--pcr-public-key= specifications must match --pcr-private-key=");
        }
        if certificates.is_some() && private.is_some() && certificates != private {
            return error("--pcr-certificate= specifications must match --pcr-private-key=");
        }
        if public.is_some() && certificates.is_some() {
            return error(
                "--pcr-public-key= and --pcr-certificate= cannot be used at the same time",
            );
        }
        if phases.is_some() && phases != private {
            return error("--phases= specifications must match --pcr-private-key=");
        }
        if policyrefs.is_some() && policyrefs != private {
            return error("--policyref= specifications must match --pcr-private-key=");
        }
        if self.sign_initrd_pcrs == Some(true) && private.unwrap_or_default() == 0 && !digest {
            return error("--sign-initrd-pcrs requires --pcr-private-key= or --policy-digest");
        }
        Ok(())
    }

    fn finalize_secure_boot(&mut self) -> Result {
        let tool = |s: &Option<Text>| s.as_ref().map(|t| t.to_string_lossy().into_owned());
        if is_set(self.signing_engine.as_ref()) && is_set(self.signing_provider.as_ref()) {
            return Err(Error::value(
                "Only one of --signing-engine= and --signing-provider= may be specified",
            ));
        }
        let to_path = |value: &mut Option<Source>| {
            if let Some(Source::Text(s)) = value
                && !s.is_empty()
            {
                *value = Some(Source::path(s));
            }
        };
        if self.signing_engine.is_none() && self.signing_provider.is_none() {
            to_path(&mut self.sb_key);
        }
        if self.certificate_provider.is_none() {
            to_path(&mut self.sb_cert);
        }

        let key = source_is_set(self.sb_key.as_ref());
        let name = is_set(self.sb_cert_name.as_ref());
        let given = tool(&self.signtool).filter(|t| !t.is_empty());
        if key != source_is_set(self.sb_cert.as_ref()) {
            return Err(Error::value(
                "--secureboot-private-key= and --secureboot-certificate= must be specified together",
            ));
        } else if key {
            match given.as_deref() {
                Some("sbsign" | "systemd-sbsign") => {}
                Some(tool) => {
                    return Err(Error::value(format!(
                        "Cannot provide --signtool={tool} with --secureboot-private-key= and --secureboot-certificate="
                    )));
                }
                None => self.signtool = Some("sbsign".into()),
            }
        } else if name {
            if let Some(tool) = given.filter(|t| t != "pesign") {
                return Err(Error::value(format!(
                    "Cannot provide --signtool={tool} with --secureboot-certificate-name="
                )));
            }
            self.signtool = Some("pesign".into());
        }

        let ours = self
            .signtool
            .as_ref()
            .is_some_and(|t| t == "systemd-sbsign");
        if is_set(self.signing_provider.as_ref()) && !ours {
            return Err(Error::value(
                "--signing-provider= can only be used with --signtool=systemd-sbsign",
            ));
        }
        if is_set(self.certificate_provider.as_ref()) && !ours {
            return Err(Error::value(
                "--certificate-provider= can only be used with --signtool=systemd-sbsign",
            ));
        }
        if self.sign_kernel == Some(true) && !key && !name {
            return Err(Error::value(
                "--sign-kernel requires either --secureboot-private-key= and --secureboot-certificate= (for sbsign) or --secureboot-certificate-name= (for pesign) to be specified",
            ));
        }
        Ok(())
    }

    /// Whether something is given that cannot be used while signatures are added to a finished image
    fn has_other_sections(&self) -> bool {
        let list = |l: Option<&Vec<_>>| l.is_some_and(|l| !l.is_empty());
        self.linux.is_some()
            || self.initrd.as_ref().is_some_and(|i| !i.is_empty())
            || source_is_set(self.profile.as_ref())
            || !self.join_profiles.is_empty()
            || self.microcode.is_some()
            || !self.sbat.is_empty()
            || is_set(self.uname.as_ref())
            || source_is_set(self.os_release.as_ref())
            || source_is_set(self.cmdline.as_ref())
            || is_set(self.hwids.as_ref())
            || self.splash.is_some()
            || self.devicetree.is_some()
            || !self.devicetree_auto.is_empty()
            || list(self.pcr_private_keys.as_ref())
            || list(self.pcr_public_keys.as_ref())
            || list(self.pcr_certificates.as_ref())
    }

    /// `finalize_options()`
    pub fn finalize(&mut self) -> Result {
        self.finalize_verb()?;
        self.check_signatures()?;

        self.cmdline = resolve_at_path(self.cmdline.take());
        if let Some(Source::Text(s)) = &mut self.cmdline
            && let Some(text) = s.to_str()
        {
            // Whitespace means nothing here. That from a file is left alone.
            let words: Vec<_> = python::split(text).collect();
            *s = words.join(" ").into();
        }

        self.os_release = resolve_at_path(self.os_release.take());
        if self.os_release.is_none() && self.linux.is_some() {
            let etc = Path::new("/etc/os-release");
            let usr = Path::new("/usr/lib/os-release");
            self.os_release = Some(Source::Path(if etc.exists() { etc } else { usr }.into()));
        }

        if self.efi_arch.is_none() {
            self.efi_arch = Some(guess_efi_arch()?.into());
        }
        if self.stub.is_none() && !is_set(self.join_pcrsig.as_ref()) {
            let kind = if self.linux.is_some() {
                "linux"
            } else {
                "addon"
            };
            let arch = self.efi_arch.as_ref().map(|a| a.to_string_lossy());
            let arch = arch.unwrap_or_default();
            let path = format!("{LIBEXECDIR}/boot/efi/{kind}{arch}.efi.stub");
            self.stub = Some(Source::Path(path.into()));
        }

        self.finalize_secure_boot()?;

        self.profile = read_source(self.profile.take())?;
        if !self.join_profiles.is_empty() && !source_is_set(self.profile.as_ref()) {
            // Then there has to be one for the base as well.
            self.profile = Some(Source::Text("ID=main".into()));
        }

        match (
            source_is_set(self.pcrsig.as_ref()),
            is_set(self.join_pcrsig.as_ref()),
        ) {
            (true, false) => return Err(Error::value("--pcrsig requires --join-pcrsig")),
            (false, true) => return Err(Error::value("--join-pcrsig requires --pcrsig")),
            (true, true) if self.has_other_sections() => {
                return Err(Error::value(
                    "--pcrsig and --join-pcrsig cannot be used with other sections",
                ));
            }
            (true, true) => self.pcrsig = read_source(self.pcrsig.take())?,
            (false, false) => {}
        }

        if self.verb == Verb::Build && self.output.is_none() {
            let Some(linux) = &self.linux else {
                return Err(Error::value(
                    "--output= must be specified when building a PE addon",
                ));
            };
            let mut name = linux.file_name().unwrap_or_default().to_owned();
            name.push(if self.is_signed() {
                ".efi"
            } else {
                ".unsigned.efi"
            });
            self.output = Some(Source::Text(name));
        }

        let parse = if self.verb == Verb::Inspect {
            Section::parse_output
        } else {
            Section::parse_input
        };
        self.sections = self
            .section_arguments
            .iter()
            .map(|s| parse(s))
            .collect::<Result<_>>()?;
        Ok(())
    }

    /// Whether the image will be signed for Secure Boot
    pub fn is_signed(&self) -> bool {
        source_is_set(self.sb_key.as_ref()) || is_set(self.sb_cert_name.as_ref())
    }

    pub fn check_inputs(&self) -> Result {
        let path = |s: &Option<Source>| match s {
            Some(Source::Path(path)) => Some(path.clone()),
            _ => None,
        };
        // In this order, which decides about the message if more than one is missing.
        let inputs = std::iter::empty()
            .chain(path(&self.cmdline))
            .chain(self.devicetree.clone())
            .chain(self.devicetree_auto.clone())
            .chain(self.initrd.clone().unwrap_or_default())
            .chain(self.efifw.clone())
            .chain(self.linux.clone())
            .chain(self.microcode.clone())
            .chain(path(&self.os_release))
            .chain(self.pcrpkey.clone())
            .chain(path(&self.sb_cert))
            .chain(path(&self.sb_key))
            .chain(self.splash.clone())
            .chain(path(&self.stub));
        for path in inputs {
            check_input(&path)?;
        }
        self.splash.as_deref().map_or(Ok(()), check_splash)
    }
}
