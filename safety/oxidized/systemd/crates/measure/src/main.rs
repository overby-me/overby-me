//! systemd-measure: `src/measure/measure-tool.c`

#[macro_use(eprintln, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
}

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::process::ExitCode;

use sd_basic::ansi_color::{ansi_grey, ansi_normal};
use sd_basic::ask_password_api::AskPasswordRequest;
use sd_basic::efi_loader::{EfiStubFeatures, efi_stub_get_features};
use sd_basic::efivars::{efi_get_variable_string, efi_loader_variable};
use sd_basic::fileio::read_virtual_file;
use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::log::LOG_ERR;
use sd_basic::memory_util::memeqzero;
use sd_basic::parse_util::safe_atou;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_error_errno_field,
    log_full_errno_field, log_warning,
};
use sd_boot_shared::uki::{UNIFIED_SECTIONS, unified_section_from_string};
use sd_shared::crypto_util::*;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    CERTIFICATE_SOURCE, HELP, INTROSPECT_CLI, JSON, LOWERCASE_J, NO_PAGER, Opt, PRIVATE_KEY_SOURCE,
    VERSION, option, option_certificate, option_group, option_long, option_private_key,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::{parse_json_argument, parse_path_argument};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
    verb_noarg,
};
use sd_tpm2::tpm2_util::*;
use sd_tpm2::tss::{TPM2_ALG_ID, TPM2_SHA256_DIGEST_SIZE, hash};
use sd_varlink::json::{self, Builder, FormatFlags, Kind, Map, ParseFlags, Value};

struct Args {
    /// By the index in `UNIFIED_SECTIONS`
    sections: [Option<String>; UNIFIED_SECTIONS.len()],
    /// Upper case, as OpenSSL has them
    banks: Vec<String>,
    policyref: Option<String>,
    private_key: Option<String>,
    private_key_source: KeySource,
    public_key: Option<String>,
    certificate: Option<String>,
    certificate_source: CertificateSource,
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    current: bool,
    phase: Vec<String>,
    append: Option<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            sections: Default::default(),
            banks: Vec::new(),
            policyref: None,
            private_key: None,
            private_key_source: KeySource::default(),
            public_key: None,
            certificate: None,
            certificate_source: CertificateSource::default(),
            json_format_flags: FormatFlags::PRETTY_AUTO
                | FormatFlags::COLOR_AUTO
                | FormatFlags::OFF,
            pager_flags: PagerFlags::empty(),
            current: false,
            phase: Vec::new(),
            append: None,
        }
    }
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-measure"],
        abstract_: "Pre-calculate and sign PCR hash for a unified kernel image (UKI).",
        man_pages: &["systemd-measure(1)"],
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "",
    ),
    verb_default_noarg(verb_status, "status", "Show current PCR values"),
    verb_noarg(verb_calculate, "calculate", "Calculate expected PCR values"),
    verb_noarg(verb_sign, "sign", "Calculate and sign expected PCR values"),
    verb_noarg(
        verb_policy_digest,
        "policy-digest",
        "Calculate expected TPM2 policy digests",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    option("c", "current", "", "Use current PCR values"),
    option_long("phase", "PHASE", "Specify a boot phase to sign for"),
    option_long(
        "bank",
        "DIGEST",
        "Select TPM bank (SHA1, SHA256, SHA384, SHA512)",
    ),
    option_long("tpm2-device", "PATH", "Use specified TPM2 device"),
    option_long(
        "policyref",
        "STRING",
        "Set a policyref and include this in the signatures",
    ),
    option_private_key("Private key (PEM) to sign with"),
    PRIVATE_KEY_SOURCE,
    option_long("public-key", "KEY", "Public key (PEM) to validate against"),
    option_certificate(
        "PEM certificate to use for signing, or a provider-specific designation if --certificate-source= is used",
    ),
    CERTIFICATE_SOURCE,
    JSON,
    LOWERCASE_J,
    option_long(
        "append",
        "PATH",
        "Load specified JSON signature, and append new signature to it",
    ),
    option_group("UKI PE Section Options"),
    option_long(
        "linux",
        "PATH",
        "Path to Linux kernel image file (→ .linux)",
    ),
    option_long("osrel", "PATH", "Path to os-release file (→ .osrel)"),
    option_long(
        "cmdline",
        "PATH",
        "Path to file with kernel command line (→ .cmdline)",
    ),
    option_long("initrd", "PATH", "Path to initrd image file (→ .initrd)"),
    option_long("ucode", "PATH", "Path to microcode image file (→ .ucode)"),
    option_long("splash", "PATH", "Path to splash bitmap file (→ .splash)"),
    option_long("dtb", "PATH", "Path to DeviceTree file (→ .dtb)"),
    option_long(
        "dtbauto",
        "PATH",
        "Path to DeviceTree file for auto selection (→ .dtbauto)",
    ),
    option_long("uname", "PATH", "Path to 'uname -r' file (→ .uname)"),
    option_long("sbat", "PATH", "Path to SBAT file (→ .sbat)"),
    option_long(
        "pcrpkey",
        "PATH",
        "Path to public key for PCR signatures (→ .pcrpkey)",
    ),
    option_long("profile", "PATH", "Path to profile file (→ .profile)"),
    option_long("hwids", "PATH", "Path to HWIDs file (→ .hwids)"),
    option_long("efifw", "PATH", "Path to EFI firmware file (→ .efifw)"),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

/// A phase is a series of words with colons in between. Those that are too much go away.
fn normalize_phase(s: &str) -> String {
    s.split(':')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(":")
}

fn sort_uniq(l: &mut Vec<String>) {
    l.sort();
    l.dedup();
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<(Args, Vec<String>)>> {
    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "current" => args.current = true,
            "phase" => args.phase.push(normalize_phase(opts.arg())),
            "bank" => {
                let arg = opts.arg();
                let alg = tpm2_hash_alg_from_string(arg).map_err(|_e| {
                    log_error_synthetic!(Errno::EINVAL, "Unknown bank '{arg}', refusing.")
                })?;
                args.banks
                    .extend(tpm2_hash_alg_to_string(alg).map(str::to_uppercase));
            }
            // Nothing here talks to the TPM.
            "tpm2-device" => {
                if opts.arg() == "list" {
                    return tpm2_list_devices(true, false).map(|_| None);
                }
            }
            "policyref" => args.policyref = Some(opts.arg().to_owned()),
            "private-key" => args.private_key = Some(opts.arg().to_owned()),
            "private-key-source" => {
                args.private_key_source = parse_openssl_key_source_argument(opts.arg())?
            }
            "public-key" => args.public_key = parse_path_argument(opts.arg(), false)?,
            "certificate" => args.certificate = Some(opts.arg().to_owned()),
            "certificate-source" => {
                args.certificate_source = parse_openssl_certificate_source_argument(opts.arg())?;
            }
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "j" => args.json_format_flags = FormatFlags::PRETTY_AUTO | FormatFlags::COLOR_AUTO,
            "append" => args.append = parse_path_argument(opts.arg(), false)?,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            section => match unified_section_from_string(&format!(".{section}")) {
                Some(us) => args.sections[us] = parse_path_argument(opts.arg(), false)?,
                #[expect(
                    clippy::unreachable,
                    reason = "the other options of the table are the sections"
                )]
                None => unreachable!(),
            },
        }
    }

    if args.public_key.is_some() && args.certificate.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Both --public-key= and --certificate= specified, refusing."
        ));
    }
    if args.private_key_source.source.is_some() && args.certificate.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "When using --private-key-source=, --certificate= must be specified."
        ));
    }
    if args.banks.is_empty() {
        args.banks = ["SHA1", "SHA256", "SHA384", "SHA512"]
            .map(str::to_owned)
            .to_vec();
    }
    sort_uniq(&mut args.banks);
    if args.current && args.sections.iter().any(Option::is_some) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --current switch cannot be used in combination with --linux= and related switches."
        ));
    }
    if args.phase.is_empty() {
        // From the beginning of the initrd to the beginning of the shutdown
        args.phase = [
            "enter-initrd",
            "enter-initrd:leave-initrd",
            "enter-initrd:leave-initrd:sysinit",
            "enter-initrd:leave-initrd:sysinit:ready",
        ]
        .map(str::to_owned)
        .to_vec();
    } else {
        sort_uniq(&mut args.phase);
    }
    log_debug!("Measuring boot phases: {}", args.phase.join(", "));
    Ok(Some((args, opts.args())))
}

fn compare_reported_pcr_nr(pcr: u32, varname: &str, description: &str) -> Result {
    let s = match efi_get_variable_string(varname) {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to read EFI variable '{varname}'"))?,
    };
    let v = safe_atou(&s).inspect_err(|e| {
        log_error_errno_field!(e, "Failed to parse EFI variable '{varname}': {s}");
    })?;
    if pcr != v {
        log_warning!(
            "PCR number reported by stub for {description} ({v}) different from our expectation ({pcr}).\n\
             The measurements are likely inconsistent."
        );
    }
    Ok(())
}

fn validate_stub(args: &Args) -> Result {
    if !tpm2_is_fully_supported() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Sorry, system lacks full TPM2 support."
        ));
    }
    let features =
        efi_stub_get_features().map_err(|e| log_error_errno!(e, "Unable to get stub features"))?;
    if !features.contains(EfiStubFeatures::THREE_PCRS) {
        log_warning!(
            "Warning: current kernel image does not support measuring itself, the command line or initrd system extension images.\n\
             The PCR measurements seen are unlikely to be valid."
        );
    }
    compare_reported_pcr_nr(
        TPM2_PCR_KERNEL_BOOT,
        &efi_loader_variable("StubPcrKernelImage"),
        "kernel image",
    )?;

    if !args
        .banks
        .iter()
        .any(|b| Path::new(&format!("{SYSFS_TPM}/pcr-{}/", b.to_lowercase())).exists())
    {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "None of the select PCR banks appear to exist."
        ));
    }
    Ok(())
}

const SYSFS_TPM: &str = "/sys/class/tpm/tpm0";

/// The value of the PCR now, `ENOENT` is quiet.
fn read_current_pcr(bank: &str) -> Result<Vec<u8>> {
    let p = format!("{SYSFS_TPM}/pcr-{bank}/{TPM2_PCR_KERNEL_BOOT}");
    let s = match read_virtual_file(&p, Some(4096)) {
        Err(e @ Errno::ENOENT) => return Err(e),
        r => {
            r.map_err(|e| log_error_errno!(e, "Failed to read '{p}'"))?
                .0
        }
    };
    let s = String::from_utf8_lossy(&s).trim().to_owned();
    unhexmem(&s).map_err(|e| log_error_errno!(e, "Failed to decode PCR value '{s}'"))
}

/// Replaces the field, which gets the last one.
fn set_field(object: &mut Map<String, Value>, name: &str, v: Value) {
    object.shift_remove(name);
    object.insert(name.to_owned(), v);
}

/// Adds an element to the array in the field, which becomes the last one.
fn append_to_field(object: &mut Map<String, Value>, name: &str, v: Value, nodup: bool) -> Result {
    let mut array = match object.get(name).map(Value::kind) {
        None => Vec::new(),
        Some(Kind::Array(a)) => a.clone(),
        Some(_) => {
            return Err(log_error_errno!(
                Errno::EINVAL,
                "Failed to append JSON object"
            ));
        }
    };
    if !nodup || !array.contains(&v) {
        array.push(v);
    }
    set_field(object, name, Value::from(array));
    Ok(())
}

/// Nothing at all is "null".
fn dump_object(args: &Args, object: Map<String, Value>) {
    if args
        .json_format_flags
        .intersects(FormatFlags::PRETTY | FormatFlags::PRETTY_AUTO)
    {
        pager_open(args.pager_flags);
    }
    let v = (!object.is_empty()).then_some(Value::from(object));
    let _ = json::dump(
        v.as_ref(),
        args.json_format_flags,
        &mut sd_basic::stdio::stdout(),
    );
}

/// A line that is not part of the output for programs.
fn print_heading(text: &str) {
    let _ = sd_basic::stdio::stdout().flush();
    eprintln!("{}# {text}{}", ansi_grey(), ansi_normal());
}

fn verb_status(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    validate_stub(args)?;
    let mut v = Map::new();
    for (i, bank) in args.banks.iter().enumerate() {
        let b = bank.to_lowercase();
        let h = match read_current_pcr(&b) {
            Err(Errno::ENOENT) => continue,
            r => r?,
        };
        if args.json_format_flags.enabled() {
            let entry = Builder::new()
                .unsigned("pcr", TPM2_PCR_KERNEL_BOOT)
                .hex("hash", &h)
                .build();
            append_to_field(&mut v, &b, entry, false)?;
            continue;
        }
        if i == 0 {
            let name = tpm2_pcr_index_to_string(TPM2_PCR_KERNEL_BOOT).unwrap_or_default();
            let state = if memeqzero(&h) { " (NOT SET!)" } else { "" };
            print_heading(&format!("PCR[{TPM2_PCR_KERNEL_BOOT}] {name}{state}"));
        }
        println!("{TPM2_PCR_KERNEL_BOOT}:{b}={}", hexmem(&h));
    }
    if args.json_format_flags.enabled() {
        dump_object(args, v);
    }
    Ok(0)
}

/// PCR 11 in one bank
#[derive(Clone)]
struct PcrState {
    /// Lower case
    bank: String,
    alg: TPM2_ALG_ID,
    value: Vec<u8>,
}

impl PcrState {
    fn hash(&self, parts: &[&[u8]]) -> Result<Vec<u8>> {
        hash::hash(self.alg, parts).ok_or_else(|| {
            log_error_synthetic!(Errno::EINVAL, "Failed to initialize {} context.", self.bank)
        })
    }

    fn extend(&mut self, digest: &[u8]) -> Result {
        self.value = self.hash(&[&self.value, digest])?;
        Ok(())
    }
}

fn pcr_states_allocate(args: &Args) -> Result<Vec<PcrState>> {
    args.banks
        .iter()
        .map(|b| {
            let failed = |e| log_full_errno_field!(LOG_ERR, e, "Unsupported PCR bank");
            let alg = tpm2_hash_alg_from_string(b).map_err(failed)?;
            let size = tpm2_hash_alg_to_size(alg).map_err(failed)?;
            Ok(PcrState {
                bank: b.to_lowercase(),
                alg,
                value: vec![0; size],
            })
        })
        .collect()
}

/// What the stub measures of a UKI before it starts the kernel.
fn measure_kernel(args: &Args, pcr_states: &mut [PcrState]) -> Result {
    if args.current {
        for s in pcr_states {
            let value = read_current_pcr(&s.bank).map_err(|e| {
                if e != Errno::ENOENT {
                    return e;
                }
                let p = format!("{SYSFS_TPM}/pcr-{}/{TPM2_PCR_KERNEL_BOOT}", s.bank);
                if Path::new(SYSFS_TPM).exists() {
                    return log_error_errno!(
                        e,
                        "TPM device exists, but cannot open '{p}'; either the kernel is too old, or selected PCR bank is not supported"
                    );
                }
                log_error_errno!(e, "Failed to read '{p}'")
            })?;
            if value.len() != s.value.len() {
                return Err(log_error_errno!(
                    Errno::EBADMSG,
                    "Failed to decode PCR value"
                ));
            }
            s.value = value;
        }
        return Ok(());
    }

    for (section, path) in UNIFIED_SECTIONS.iter().zip(&args.sections) {
        let Some(path) = path else { continue };
        let mut file =
            File::open(path).map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
        let mut hashers = pcr_states
            .iter()
            .map(|s| hash::Hasher::new(s.alg).ok_or(Errno::EINVAL))
            .collect::<Result<Vec<_>>>()
            .inspect_err(|_| log_error!("Failed to initialize data context."))?;
        let mut buffer = vec![0; 16 * 1024];
        let mut empty = true;
        loop {
            let n = file
                .read(&mut buffer)
                .map_err(|e| log_error_errno!(e, "Failed to read '{path}'"))?;
            if n == 0 {
                break;
            }
            empty = false;
            hashers.iter_mut().for_each(|h| h.update(&buffer[..n]));
        }
        // The stub skips them, too.
        if empty {
            continue;
        }
        for (s, h) in pcr_states.iter_mut().zip(hashers) {
            let name = s.hash(&[section.as_bytes(), &[0]])?;
            s.extend(&name)?;
            s.extend(&h.finish())?;
        }
    }
    Ok(())
}

/// Every word is measured on its own, as systemd-pcrextend does during boot.
fn measure_phase(pcr_states: &[PcrState], phase: &str) -> Result<Vec<PcrState>> {
    let mut states = pcr_states.to_vec();
    for word in phase.split(':').filter(|w| !w.is_empty()) {
        for s in &mut states {
            let h = s.hash(&[word.as_bytes()])?;
            s.extend(&h)?;
        }
    }
    Ok(states)
}

fn check_input(args: &Args) -> Result {
    if args.sections[0].is_none() && !args.current {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Either --linux= or --current must be specified, refusing."
        ));
    }
    Ok(())
}

fn verb_calculate(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    check_input(args)?;
    if args.append.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The --append= switch is only supported for 'sign', not 'calculate'."
        ));
    }
    let mut pcr_states = pcr_states_allocate(args)?;
    measure_kernel(args, &mut pcr_states)?;

    let mut w = Map::new();
    for phase in &args.phase {
        for (i, s) in measure_phase(&pcr_states, phase)?.iter().enumerate() {
            if args.json_format_flags.enabled() {
                let entry = Builder::new()
                    .string_non_empty("phase", phase.as_str())
                    .unsigned("pcr", TPM2_PCR_KERNEL_BOOT)
                    .hex("hash", &s.value)
                    .build();
                append_to_field(&mut w, &s.bank, entry, false)?;
                continue;
            }
            if i == 0 {
                let phase = if phase.is_empty() { ":" } else { phase };
                print_heading(&format!("PCR[{TPM2_PCR_KERNEL_BOOT}] Phase <{phase}>"));
            }
            println!("{TPM2_PCR_KERNEL_BOOT}:{}={}", s.bank, hexmem(&s.value));
        }
    }
    if args.json_format_flags.enabled() {
        dump_object(args, w);
    }
    Ok(0)
}

fn load_private_key(args: &Args, private_key: &str) -> Result<Pkey> {
    let path = if args.private_key_source.kind == KeySourceType::File {
        parse_path_argument(private_key, false)?.unwrap_or_default()
    } else {
        private_key.to_owned()
    };
    let request = AskPasswordRequest {
        id: Some("measure-private-key-pin"),
        keyring: Some(&path),
        credential: Some("measure.private-key-pin"),
        until: USEC_INFINITY,
        ..AskPasswordRequest::default()
    };
    openssl_load_private_key_with_request(&args.private_key_source, &path, &request)
        .map_err(|e| log_error_errno!(e, "Failed to load private key from {path}"))
}

fn load_certificate(args: &Args, certificate: &str) -> Result<(X509, String)> {
    let path = if args.certificate_source.kind == CertificateSourceType::File {
        parse_path_argument(certificate, false)?.unwrap_or_default()
    } else {
        certificate.to_owned()
    };
    openssl_load_x509_certificate(&args.certificate_source, &path)
        .map(|c| (c, path.clone()))
        .map_err(|e| log_error_errno!(e, "Failed to load X.509 certificate from {path}"))
}

fn build_policy_digest(args: &mut Args, sign: bool) -> Result<i32> {
    check_input(args)?;
    if sign && args.private_key.is_none() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "No private key specified, use --private-key=."
        ));
    }

    let mut v = Map::new();
    if let Some(append) = &args.append {
        let failed = |e: Errno| log_error_errno!(e, "Failed to parse JSON object '{append}'");
        let mut f = File::open(append).map_err(|e| failed(sd_basic::errno::errno_of(&e)))?;
        let object = json::parse_file(&mut f, Some(append), ParseFlags::MUST_BE_OBJECT);
        if let Kind::Object(o) = object.map_err(|e| failed(e.errno))?.into_kind() {
            v = o;
        }
    }
    // There is no other output.
    args.json_format_flags -= FormatFlags::OFF;

    // A provider that has both gets stuck if the private key comes first.
    let certificate = args
        .certificate
        .as_deref()
        .map(|c| load_certificate(args, c))
        .transpose()?;
    let private_key = args
        .private_key
        .as_deref()
        .map(|k| load_private_key(args, k))
        .transpose()?;
    let public_key = if let Some(path) = &args.public_key {
        let pem = std::fs::read(path)
            .map_err(|e| log_error_errno!(e, "Failed to open public key file '{path}'"))?;
        Some(openssl_pubkey_from_pem(&pem).map_err(|_logged| {
            log_error_synthetic!(Errno::EIO, "Failed to parse public key '{path}'.")
        })?)
    } else if let Some((c, path)) = &certificate {
        Some(x509_get_pubkey(c).map_err(|_logged| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to extract public key from certificate {path}."
            )
        })?)
    } else if let (true, Some(k)) = (sign, &private_key) {
        let path = args.private_key.as_deref().unwrap_or_default();
        Some(openssl_extract_public_key(k).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to extract public key from private key file '{path}'"
            )
        })?)
    } else {
        None
    };

    let mut pcr_states = pcr_states_allocate(args)?;
    measure_kernel(args, &mut pcr_states)?;
    let policyref = args.policyref.as_deref();
    for phase in &args.phase {
        for s in measure_phase(&pcr_states, phase)? {
            let value = Tpm2PCRValue {
                index: TPM2_PCR_KERNEL_BOOT,
                hash: s.alg,
                value: s.value,
            };
            let mut digest = vec![0; TPM2_SHA256_DIGEST_SIZE];
            tpm2_calculate_policy_pcr(&[value], &mut digest)
                .map_err(|e| log_error_errno!(e, "Could not calculate PolicyPCR digest"))?;
            let tbs = tpm2_make_policy_authorize_tbs_data(&digest, policyref)?;

            // The hash that is signed is always SHA256, whatever the bank is.
            let signature = private_key
                .as_ref()
                .map(|k| {
                    let bank = s.bank.to_uppercase();
                    digest_and_sign(Some("SHA256"), k, &tbs).map_err(|e| match e {
                        Errno::EADDRNOTAVAIL => log_error_errno_field!(
                            e,
                            "Hash algorithm '{bank}' not available while signing. (Maybe OS security policy disables this algorithm?)"
                        ),
                        _ => log_error_errno!(e, "Failed to sign PCR policy with hash algorithm '{bank}'"),
                    })
                })
                .transpose()?
                .unwrap_or_default();
            let fingerprint = public_key
                .as_ref()
                .map(|k| pubkey_fingerprint(k, "SHA256"))
                .transpose()?
                .unwrap_or_default();

            let mut entry = Builder::new()
                .pair("pcrs", tpm2_make_pcr_json_array(1 << TPM2_PCR_KERNEL_BOOT))
                .hex_non_empty("pkfp", &fingerprint)
                .string_non_empty("ref", policyref)
                .hex("pol", &digest);
            if !sign {
                entry = entry.hex("tbs", &tbs);
            }
            append_to_field(
                &mut v,
                &s.bank,
                entry.base64_non_empty("sig", &signature).build(),
                true,
            )?;
        }
    }
    dump_object(args, v);
    Ok(0)
}

fn verb_sign(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    build_policy_digest(args, true)
}

fn verb_policy_digest(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    build_policy_digest(args, false)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some((mut args, verb_args)) = parse_argv(argv)? else {
        return Ok(0);
    };
    dlopen_libcrypto(LOG_ERR)?;
    CLI.dispatch_verb(&verb_args, &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
