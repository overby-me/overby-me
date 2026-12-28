//! systemd-keyutil: `src/keyutil/keyutil.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
}

use std::ffi::OsString;
use std::io::Write;
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::fcntl::OFlag;
use sd_basic::fileio::read_full_file;
use sd_basic::io_util::loop_write;
use sd_basic::log::LOG_ERR;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile, open_tmpfile_linkable,
};
use sd_basic::{Errno, Result, log_error, log_error_errno};
use sd_shared::crypto_util::{
    dlopen_libcrypto, openssl_extract_public_key, openssl_pubkey_to_pem,
    parse_openssl_certificate_source_argument, parse_openssl_key_source_argument, x509_get_pubkey,
};
use sd_shared::key_loader::KeyArguments;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    CERTIFICATE_SOURCE, HELP, INTROSPECT_CLI, Opt, PRIVATE_KEY_SOURCE, VERSION, option_certificate,
    option_long, option_private_key,
};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::pkcs7::{Pkcs7, data_content_info, x509_to_pem};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb, verb_noarg};
use sd_varlink::json::FormatFlags;

#[derive(Default)]
struct Args {
    keys: KeyArguments,
    signature: Option<String>,
    content: Option<String>,
    hash_algorithm: Option<String>,
    output: Option<String>,
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_private_key("Private key in PEM format"),
    PRIVATE_KEY_SOURCE,
    option_certificate(
        "PEM certificate to use for signing, or a provider-specific designation if --certificate-source= is used",
    ),
    CERTIFICATE_SOURCE,
    option_long(
        "signature",
        "PATH",
        "PKCS#1 signature to embed in PKCS#7 signature",
    ),
    option_long(
        "content",
        "PATH",
        "Raw data content to embed in PKCS#7 signature",
    ),
    option_long(
        "hash-algorithm",
        "ALGORITHM",
        "Hash algorithm used to create the PKCS#1 signature",
    ),
    option_long("output", "PATH", "Where to write the PKCS#7 signature"),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-keyutil"],
            abstract_: "Perform various operations on private keys and certificates.",
            man_pages: &["systemd-keyutil(1)"],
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
        verb_noarg(
            verb_validate,
            "validate",
            "Load and validate the given certificate and private key",
        ),
        verb_noarg(
            verb_extract_public,
            "extract-public",
            "Extract a public key",
        ),
        verb_noarg(verb_extract_public, "public", ""),
        verb_noarg(
            verb_extract_certificate,
            "extract-certificate",
            "Extract a certificate",
        ),
        verb(
            verb_pkcs7,
            "pkcs7",
            &[],
            VERB_ANY,
            VERB_ANY,
            VerbFlags::empty(),
            "Generate a PKCS#7 signature",
        ),
    ],
    options: OPTIONS,
};

fn missing(message: &str) -> Errno {
    log_error_synthetic!(Errno::EINVAL, "{message}")
}

fn print(text: &str) {
    let _ = sd_basic::stdio::stdout().write_all(text.as_bytes());
}

fn verb_validate(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let keys = &args.keys;
    let certificate = keys
        .certificate
        .as_deref()
        .ok_or_else(|| missing("No certificate specified, use --certificate="))?;
    let private_key = keys
        .private_key
        .as_deref()
        .ok_or_else(|| missing("No private key specified, use --private-key=."))?;
    keys.load_certificate(certificate)?;
    keys.load_private_key(private_key, "keyutil")?;
    print("OK\n");
    Ok(0)
}

fn verb_extract_public(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let keys = &args.keys;
    let public_key = if let Some(certificate) = &keys.certificate {
        dlopen_libcrypto(LOG_ERR)?;
        x509_get_pubkey(&keys.load_certificate(certificate)?).inspect_err(|_| {
            log_error!("Failed to extract public key from certificate {certificate}.");
        })?
    } else if let Some(private_key) = &keys.private_key {
        openssl_extract_public_key(&keys.load_private_key(private_key, "keyutil")?).map_err(
            |e| {
                log_error_errno!(
                    e,
                    "Failed to extract public key from private key file '{private_key}'"
                )
            },
        )?
    } else {
        return Err(missing(
            "One of --certificate=, or --private-key= must be specified",
        ));
    };
    let pem = openssl_pubkey_to_pem(&public_key)
        .map_err(|e| log_error_errno!(e, "Failed to write public key to stdout"))?;
    print(&pem);
    Ok(0)
}

fn verb_extract_certificate(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let certificate = args
        .keys
        .certificate
        .as_deref()
        .ok_or_else(|| missing("--certificate= must be specified."))?;
    let pem = x509_to_pem(&args.keys.load_certificate(certificate)?)
        .map_err(|e| log_error_errno!(e, "Failed to write certificate to stdout."))?;
    print(&pem);
    Ok(0)
}

fn read_nonempty(path: &str, failed: &str, title: &str) -> Result<Vec<u8>> {
    let data = read_full_file(path).map_err(|e| log_error_errno!(e, "{failed} {path}"))?;
    if data.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "{title} file {path} is empty"
        ));
    }
    Ok(data)
}

/// Wraps a signature that something else has made.
fn verb_pkcs7(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let certificate = args
        .keys
        .certificate
        .as_deref()
        .ok_or_else(|| missing("--certificate= must be specified"))?;
    let signature = args
        .signature
        .as_deref()
        .ok_or_else(|| missing("--signature= must be specified"))?;
    let target = args
        .output
        .as_deref()
        .ok_or_else(|| missing("--output= must be specified"))?;

    let certificate = args.keys.load_certificate(certificate)?;
    let pkcs1 = read_nonempty(signature, "Failed to read PKCS#1 file", "PKCS#1")?;
    let mut pkcs7 = Pkcs7::new(&certificate, None, args.hash_algorithm.as_deref())
        .map_err(|e| log_error_errno!(e, "Failed to allocate PKCS#7 context"))?;
    if let Some(content) = &args.content {
        let content = read_nonempty(content, "Failed to read content file", "Content")?;
        pkcs7.content = data_content_info(Some(&content));
    }
    pkcs7.signature = pkcs1;

    let (output, tmp) = open_tmpfile_linkable(target, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to open temporary file"))?;
    let mut cleanup = TmpfileCleanup::new(nix::fcntl::AT_FDCWD, tmp.clone());
    loop_write(output.as_fd(), pkcs7.to_der())
        .map_err(|e| log_error_errno!(e, "Failed to write PKCS#7 file"))?;
    let flags = LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC;
    link_tmpfile(output.as_fd(), tmp.as_deref(), target, flags)
        .map_err(|e| log_error_errno!(e, "Failed to link temporary file to {target}"))?;
    cleanup.disarm();
    Ok(0)
}

fn verb_help(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    CLI.command_print_help(None)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    let mut opts = CLI.option_parser(argv);
    while let Some(option) = opts.option_parse()? {
        let arg = || opts.arg();
        let text = || Some(arg().to_owned());
        match option {
            "help" => return CLI.command_print_help(None),
            "version" => {
                sd_shared::build::version();
                return Ok(0);
            }
            "private-key" => args.keys.private_key = text(),
            "private-key-source" => {
                args.keys.private_key_source = parse_openssl_key_source_argument(arg())?;
            }
            "certificate" => args.keys.certificate = text(),
            "certificate-source" => {
                args.keys.certificate_source = parse_openssl_certificate_source_argument(arg())?;
            }
            "signature" => args.signature = parse_path_argument(arg(), false)?,
            "content" => args.content = parse_path_argument(arg(), false)?,
            "hash-algorithm" => args.hash_algorithm = text(),
            "output" => args.output = parse_path_argument(arg(), false)?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    if args.keys.private_key_source.source.is_some() && args.keys.certificate.is_none() {
        return Err(missing(
            "When using --private-key-source=, --certificate= must be specified.",
        ));
    }
    CLI.dispatch_verb(&opts.args(), &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
