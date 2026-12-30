//! The settings, as options and in configuration files: `CONFIG_ITEMS` of upstream, in this order, which is that of the help.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use crate::error::{Error, Kind, Result};
use crate::options::{Namespace, Source, Text};
use crate::python::{self, repr};

/// What an option does with its argument, or without one
#[derive(Clone, Copy)]
pub enum Action {
    /// Takes an argument
    Value(fn(&mut Namespace, &OsStr) -> Result),
    /// `--foo` and `--no-foo`
    Boolean(fn(&mut Namespace, bool)),
    Flag(fn(&mut Namespace)),
    Version,
    Help,
}

/// What a line of a configuration file does. The second argument is the name behind the colon of the section.
type Config = fn(&mut Namespace, &str, &str) -> Result;

#[derive(Clone, Copy)]
pub struct Item {
    pub names: &'static [&'static str],
    /// What stands for the argument
    pub metavar: &'static str,
    pub choices: &'static [&'static str],
    pub action: Action,
    pub help: &'static str,
    /// Section and key
    pub config: Option<(&'static str, &'static str, Config)>,
}

const NONE: Item = Item {
    names: &[],
    metavar: "",
    choices: &[],
    action: Action::Help,
    help: "",
    config: None,
};

/// What names a section stands for a part of it, whose name follows.
pub const PCR_SIGNATURE: &str = "PCRSignature:";

const KNOWN_PHASES: [&str; 6] = [
    "enter-initrd",
    "leave-initrd",
    "sysinit",
    "ready",
    "shutdown",
    "final",
];

fn argument_error(message: String) -> Error {
    Error::new(Kind::Other, "argparse.ArgumentTypeError", message)
}

/// Splits at commas or whitespace. One comma at the end is fine.
fn split_list(s: &str) -> Vec<String> {
    let s = python::strip(s);
    let s = python::rstrip(s.strip_suffix(',').unwrap_or(s));
    s.split(',')
        .flat_map(|part| {
            let words: Vec<_> = python::split(part).map(ToOwned::to_owned).collect();
            // Two commas in a row are a mistake that the caller reports.
            if words.is_empty() {
                vec![String::new()]
            } else {
                words
            }
        })
        .collect()
}

fn parse_banks(s: &str) -> Result<Vec<String>> {
    if python::strip(s).is_empty() {
        return Ok(Vec::new());
    }
    let banks = split_list(s);
    if banks.iter().any(String::is_empty) {
        return Err(argument_error(format!(
            "Empty entry in PCR bank list {}",
            repr(python::strip(s))
        )));
    }
    Ok(banks)
}

fn parse_phase_paths(s: &str) -> Result<Vec<String>> {
    let paths = split_list(s);
    for path in &paths {
        if let Some(phase) = path.split(':').find(|p| !KNOWN_PHASES.contains(p)) {
            return Err(argument_error(format!(
                "Unknown boot phase {} (path={})",
                repr(phase),
                repr(path)
            )));
        }
    }
    Ok(paths)
}

fn parse_boolean(s: &str) -> Result<bool> {
    match s.to_lowercase().as_str() {
        "1" | "true" | "yes" | "y" | "t" | "on" => Ok(true),
        "0" | "false" | "no" | "n" | "f" | "off" => Ok(false),
        _ => Err(Error::value(format!(
            "Invalid boolean literal: {}",
            repr(s)
        ))),
    }
}

fn parse_days(s: &str) -> Result<i64> {
    python::int(s, 10).ok_or_else(|| {
        Error::value(format!(
            "invalid literal for int() with base 10: {}",
            repr(s)
        ))
    })
}

fn paths(s: &str) -> Vec<PathBuf> {
    python::split(s).map(python::path).collect()
}

/// `config_list_prepend()`
fn prepend<T>(list: &mut Vec<T>, values: impl IntoIterator<Item = T>) {
    list.splice(0..0, values);
}

/// `config_set_group()`: the lists for signatures belong together, so what a group does not have is a gap.
fn set_group<T>(ns: &mut Namespace, group: &str, value: T, list: Groups<T>) {
    let index = ns.group(group);
    let list = list(ns).get_or_insert_default();
    while list.len() < index {
        list.push(None);
    }
    list.push(Some(value));
}

type Groups<T> = fn(&mut Namespace) -> &mut Option<Vec<Option<T>>>;

/// An option with one value that a configuration file does not override
macro_rules! once {
    ($field:ident, $parse:expr) => {
        (
            |ns, v| {
                ns.$field = Some($parse(v));
                Ok(())
            },
            |ns, _, v| {
                if ns.$field.is_none() {
                    let v: &OsStr = v.as_ref();
                    ns.$field = Some($parse(v));
                }
                Ok(())
            },
        )
    };
}

/// The settings of a group for signatures, of which the option can be repeated
macro_rules! grouped {
    ($field:ident) => {
        (
            |ns, v| {
                ns.$field.get_or_insert_default().push(Some(v.into()));
                Ok(())
            },
            |ns, group, v| {
                set_group(ns, group, v.into(), |ns| &mut ns.$field);
                Ok(())
            },
        )
    };
}

type Both = (fn(&mut Namespace, &OsStr) -> Result, Config);

const LINUX: Both = once!(linux, python::path);
const OS_RELEASE: Both = once!(os_release, Source::text);
const CMDLINE: Both = once!(cmdline, Source::text);
const MICROCODE: Both = once!(microcode, python::path);
const SPLASH: Both = once!(splash, python::path);
const DEVICETREE: Both = once!(devicetree, python::path);
const HWIDS: Both = once!(hwids, Text::from);
const UNAME: Both = once!(uname, Text::from);
const PCRPKEY: Both = once!(pcrpkey, python::path);
const PROFILE: Both = once!(profile, Source::text);
const PCRSIG: Both = once!(pcrsig, Source::text);
const EFI_ARCH: Both = once!(efi_arch, Text::from);
const STUB: Both = once!(stub, Source::path);
const SIGNING_ENGINE: Both = once!(signing_engine, Text::from);
const SIGNING_PROVIDER: Both = once!(signing_provider, Text::from);
const CERTIFICATE_PROVIDER: Both = once!(certificate_provider, Text::from);
const SIGNTOOL: Both = once!(signtool, Text::from);
const SB_KEY: Both = once!(sb_key, Source::text);
const SB_CERT: Both = once!(sb_cert, Source::text);
const SB_CERT_COMMON_NAME: Both = once!(sb_cert_common_name, Text::from);
const SB_CERT_NAME: Both = once!(sb_cert_name, Text::from);
const PCR_PRIVATE_KEYS: Both = grouped!(pcr_private_keys);
const PCR_PUBLIC_KEYS: Both = grouped!(pcr_public_keys);
const PCR_CERTIFICATES: Both = grouped!(pcr_certificates);
const POLICYREFS: Both = grouped!(policyrefs);

const fn setting(
    name: &'static [&'static str],
    metavar: &'static str,
    key: &'static str,
    both: Both,
    help: &'static str,
) -> Item {
    Item {
        names: name,
        metavar,
        action: Action::Value(both.0),
        help,
        config: Some(("UKI", key, both.1)),
        ..NONE
    }
}

const fn signature(
    name: &'static [&'static str],
    metavar: &'static str,
    key: &'static str,
    both: Both,
    help: &'static str,
) -> Item {
    Item {
        config: Some((PCR_SIGNATURE, key, both.1)),
        ..setting(name, metavar, "", both, help)
    }
}

const fn option(
    names: &'static [&'static str],
    metavar: &'static str,
    set: fn(&mut Namespace, &OsStr) -> Result,
    help: &'static str,
) -> Item {
    Item {
        names,
        metavar,
        action: Action::Value(set),
        help,
        ..NONE
    }
}

const fn flag(names: &'static [&'static str], action: Action, help: &'static str) -> Item {
    Item {
        names,
        action,
        help,
        ..NONE
    }
}

fn text(v: &OsStr) -> Result<&str> {
    python::encode(v)
}

pub const ITEMS: &[Item] = &[
    flag(
        &["--version"],
        Action::Version,
        "show program's version number and exit",
    ),
    flag(
        &["--summary"],
        Action::Flag(|ns| ns.summary = true),
        "print parsed config and exit",
    ),
    option(
        &["--config", "-c"],
        "PATH",
        |ns, v| {
            ns.config = Some(python::path(v));
            Ok(())
        },
        "configuration file",
    ),
    setting(
        &["--linux"],
        "LINUX",
        "Linux",
        LINUX,
        "vmlinuz file [.linux section]",
    ),
    setting(
        &["--os-release"],
        "TEXT|@PATH",
        "OSRelease",
        OS_RELEASE,
        "path to os-release file [.osrel section]",
    ),
    setting(
        &["--cmdline"],
        "TEXT|@PATH",
        "Cmdline",
        CMDLINE,
        "kernel command line [.cmdline section]",
    ),
    setting(
        &["--initrd"],
        "INITRD",
        "Initrd",
        (
            |ns, v| {
                ns.initrd.get_or_insert_default().push(python::path(v));
                Ok(())
            },
            |ns, _, v| {
                prepend(ns.initrd.get_or_insert_default(), paths(v));
                Ok(())
            },
        ),
        "initrd file [part of .initrd section]",
    ),
    setting(
        &["--efifw"],
        "DIR",
        "Firmware",
        (
            |ns, v| {
                ns.efifw.push(python::path(v));
                Ok(())
            },
            |ns, _, v| {
                prepend(&mut ns.efifw, [python::path(v)]);
                Ok(())
            },
        ),
        "Directory with efi firmware binary file [.efifw section]",
    ),
    setting(
        &["--microcode"],
        "UCODE",
        "Microcode",
        MICROCODE,
        "microcode file [.ucode section]",
    ),
    setting(
        &["--splash"],
        "BMP",
        "Splash",
        SPLASH,
        "splash image bitmap file [.splash section]",
    ),
    setting(
        &["--devicetree"],
        "PATH",
        "DeviceTree",
        DEVICETREE,
        "Device Tree file [.dtb section]",
    ),
    setting(
        &["--devicetree-auto"],
        "PATH",
        "DeviceTreeAuto",
        (
            |ns, v| {
                ns.devicetree_auto.push(python::path(v));
                Ok(())
            },
            |ns, _, v| {
                prepend(&mut ns.devicetree_auto, paths(v));
                Ok(())
            },
        ),
        "DeviceTree file for automatic selection [.dtbauto section]",
    ),
    setting(
        &["--hwids"],
        "DIR",
        "HWIDs",
        HWIDS,
        "Directory with HWID text files [.hwids section]",
    ),
    setting(
        &["--uname"],
        "VERSION",
        "Uname",
        UNAME,
        "\"uname -r\" information [.uname section]",
    ),
    setting(
        &["--sbat"],
        "TEXT|@PATH",
        "SBAT",
        (
            |ns, v| {
                ns.sbat.push(v.into());
                Ok(())
            },
            |ns, _, v| {
                prepend(&mut ns.sbat, [OsString::from(v)]);
                Ok(())
            },
        ),
        "SBAT policy [.sbat section]",
    ),
    setting(
        &["--pcrpkey"],
        "KEY",
        "PCRPKey",
        PCRPKEY,
        "embedded public key to seal secrets to [.pcrpkey section]",
    ),
    option(
        &["--section"],
        "NAME:TEXT|@PATH",
        |ns, v| {
            ns.section_arguments.push(v.into());
            Ok(())
        },
        "section as name and contents [NAME section] or section to print",
    ),
    setting(
        &["--profile"],
        "TEST|@PATH",
        "Profile",
        PROFILE,
        "Profile information [.profile section]",
    ),
    option(
        &["--join-profile"],
        "PATH",
        |ns, v| {
            ns.join_profiles.push(v.into());
            Ok(())
        },
        "A PE binary containing an additional profile to add to the UKI",
    ),
    option(
        &["--sign-profile"],
        "ID",
        |ns, v| {
            ns.sign_profiles.push(v.into());
            Ok(())
        },
        "Which profiles to sign expected PCR measurements for",
    ),
    setting(
        &["--pcrsig"],
        "TEST|@PATH",
        "PCRSig",
        PCRSIG,
        "Signed PCR policy JSON [.pcrsig section] to append to an existing UKI",
    ),
    option(
        &["--join-pcrsig"],
        "PATH",
        |ns, v| {
            ns.join_pcrsig = Some(v.into());
            Ok(())
        },
        "A PE binary containing a UKI without a .pcrsig to join with --pcrsig",
    ),
    Item {
        choices: &[
            "ia32",
            "x64",
            "arm",
            "aa64",
            "riscv32",
            "riscv64",
            "loongarch32",
            "loongarch64",
        ],
        ..setting(
            &["--efi-arch"],
            "ARCH",
            "EFIArch",
            EFI_ARCH,
            "target EFI architecture",
        )
    },
    setting(
        &["--stub"],
        "STUB",
        "Stub",
        STUB,
        "path to the sd-stub file [.text,.data,… sections]",
    ),
    setting(
        &["--pcr-banks"],
        "BANK…",
        "PCRBanks",
        (
            |ns, v| {
                ns.pcr_banks = Some(parse_banks(text(v)?)?);
                Ok(())
            },
            |ns, _, v| {
                let banks = parse_banks(v)?;
                ns.pcr_banks.get_or_insert(banks);
                Ok(())
            },
        ),
        "",
    ),
    setting(
        &["--signing-engine"],
        "ENGINE",
        "SigningEngine",
        SIGNING_ENGINE,
        "OpenSSL engine to use for signing",
    ),
    setting(
        &["--signing-provider"],
        "PROVIDER",
        "SigningProvider",
        SIGNING_PROVIDER,
        "OpenSSL provider to use for signing",
    ),
    setting(
        &["--certificate-provider"],
        "PROVIDER",
        "CertificateProvider",
        CERTIFICATE_PROVIDER,
        "OpenSSL provider to load certificate from",
    ),
    Item {
        choices: &["sbsign", "pesign", "systemd-sbsign"],
        ..setting(
            &["--signtool"],
            "",
            "SecureBootSigningTool",
            SIGNTOOL,
            "whether to use sbsign or pesign. It will also be inferred by the other parameters given: when using --secureboot-{private-key/certificate}, sbsign will be used, otherwise pesign will be used",
        )
    },
    setting(
        &["--secureboot-private-key"],
        "SB_KEY",
        "SecureBootPrivateKey",
        SB_KEY,
        "required by --signtool=sbsign|systemd-sbsign. Path to key file or engine/provider designation for SB signing",
    ),
    setting(
        &["--secureboot-certificate"],
        "SB_CERT",
        "SecureBootCertificate",
        SB_CERT,
        "required by --signtool=sbsign. sbsign needs a path to certificate file or engine-specific designation for SB signing",
    ),
    setting(
        &["--secureboot-certificate-common-name"],
        "CN",
        "SecureBootCertificateCommonName",
        SB_CERT_COMMON_NAME,
        "common name of a certificate created by 'genkey'",
    ),
    setting(
        &["--secureboot-certificate-dir"],
        "SB_CERTDIR",
        "SecureBootCertificateDir",
        // The file wins here, since there is a default.
        (
            |ns, v| {
                ns.sb_certdir = v.into();
                Ok(())
            },
            |ns, _, v| {
                ns.sb_certdir = v.into();
                Ok(())
            },
        ),
        "required by --signtool=pesign. Path to nss certificate database directory for PE signing. Default is /etc/pki/pesign",
    ),
    setting(
        &["--secureboot-certificate-name"],
        "SB_CERT_NAME",
        "SecureBootCertificateName",
        SB_CERT_NAME,
        "required by --signtool=pesign. pesign needs a certificate nickname of nss certificate database entry to use for PE signing",
    ),
    setting(
        &["--secureboot-certificate-validity"],
        "DAYS",
        "SecureBootCertificateValidity",
        (
            |ns, v| {
                let invalid =
                    |_e| Error::value(format!("invalid int value: {}", python::repr_os(v)));
                ns.sb_cert_validity = text(v).and_then(parse_days).map_err(invalid)?;
                Ok(())
            },
            |ns, _, v| {
                ns.sb_cert_validity = parse_days(v)?;
                Ok(())
            },
        ),
        "period of validity (in days) for a certificate created by 'genkey'",
    ),
    Item {
        names: &["--sign-kernel", "--no-sign-kernel"],
        metavar: "SIGN_KERNEL",
        action: Action::Boolean(|ns, b| ns.sign_kernel = Some(b)),
        help: "Sign the embedded kernel",
        config: Some(("UKI", "SignKernel", |ns, _, v| {
            let b = parse_boolean(v)?;
            ns.sign_kernel.get_or_insert(b);
            Ok(())
        })),
        ..NONE
    },
    Item {
        names: &["--sign-initrd-pcrs", "--no-sign-initrd-pcrs"],
        metavar: "SIGN_INITRD_PCRS",
        action: Action::Boolean(|ns, b| ns.sign_initrd_pcrs = Some(b)),
        help: "additionally sign PCR policies that can only be satisfied from the initrd",
        config: Some(("UKI", "SignInitrdPCRs", |ns, _, v| {
            let b = parse_boolean(v)?;
            ns.sign_initrd_pcrs.get_or_insert(b);
            Ok(())
        })),
        ..NONE
    },
    signature(
        &["--pcr-private-key"],
        "PCR_PRIVATE_KEYS",
        "PCRPrivateKey",
        PCR_PRIVATE_KEYS,
        "private part of the keypair or engine/provider designation for signing PCR signatures",
    ),
    signature(
        &["--pcr-public-key"],
        "PATH",
        "PCRPublicKey",
        PCR_PUBLIC_KEYS,
        "public part of the keypair or engine/provider designation for signing PCR signatures",
    ),
    signature(
        &["--pcr-certificate"],
        "PATH",
        "PCRCertificate",
        PCR_CERTIFICATES,
        "certificate part of the keypair or engine/provider designation for signing PCR signatures",
    ),
    signature(
        &["--phases"],
        "PHASE-PATH…",
        "Phases",
        (
            |ns, v| {
                let phases = parse_phase_paths(text(v)?)?;
                ns.phase_path_groups
                    .get_or_insert_default()
                    .push(Some(phases));
                Ok(())
            },
            |ns, group, v| {
                let phases = parse_phase_paths(v)?;
                set_group(ns, group, phases, |ns| &mut ns.phase_path_groups);
                Ok(())
            },
        ),
        "phase-paths to create signatures for",
    ),
    signature(
        &["--policyref"],
        "STRING",
        "PolicyRef",
        POLICYREFS,
        "policy references to bind signatures to",
    ),
    option(
        &["--tools"],
        "TOOLS",
        |ns, v| {
            ns.tools.get_or_insert_default().0.push(python::path(v));
            Ok(())
        },
        "Directories to search for tools (systemd-measure, …)",
    ),
    option(
        &["--output", "-o"],
        "OUTPUT",
        |ns, v| {
            ns.output = Some(Source::path(v));
            Ok(())
        },
        "output file path",
    ),
    flag(
        &["--measure", "--no-measure"],
        Action::Boolean(|ns, b| ns.measure = Some(b)),
        "print systemd-measure output for the UKI",
    ),
    flag(
        &["--policy-digest", "--no-policy-digest"],
        Action::Boolean(|ns, b| ns.policy_digest = Some(b)),
        "print systemd-measure policy digests for the UKI",
    ),
    Item {
        choices: &["pretty", "short", "off"],
        ..option(
            &["--json"],
            "",
            |ns, v| {
                ns.json = text(v)?.into();
                Ok(())
            },
            "generate JSON output",
        )
    },
    flag(
        &["-j"],
        Action::Flag(|ns| ns.json = "pretty".into()),
        "equivalent to --json=pretty",
    ),
    flag(
        &["--all"],
        Action::Flag(|ns| ns.all = true),
        "print all sections",
    ),
    flag(
        &["-h", "--help"],
        Action::Help,
        "show this help message and exit",
    ),
];
