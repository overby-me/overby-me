//! systemd-sbsign: `src/sbsign/sbsign.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
}

mod authenticode;

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::process::ExitCode;

use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::copy::{CopyFlags, copy_bytes};
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::errno_of;
use sd_basic::fileio::read_full_file;
use sd_basic::fs_util::fchmod_umask;
use sd_basic::io_util::loop_write;
use sd_basic::log::LOG_ERR;
use sd_basic::parse_util::safe_atou64;
use sd_basic::sha256::sha256_direct;
use sd_basic::stat_util::stat_verify_regular;
use sd_basic::time::{USEC_PER_SEC, localtime_or_gmtime_usec, now};
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile, open_tmpfile_linkable,
};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno, log_info};
use sd_boot_shared::pe_binary::{pe_checksum, pe_hash, pe_load_headers};
use sd_shared::crypto_util::{
    digest_and_sign, dlopen_libcrypto, parse_openssl_certificate_source_argument,
    parse_openssl_key_source_argument,
};
use sd_shared::key_loader::KeyArguments;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    CERTIFICATE_SOURCE, HELP, INTROSPECT_CLI, Opt, PRIVATE_KEY_SOURCE, VERSION, option_certificate,
    option_long, option_private_key,
};
use sd_shared::parse_argument::parse_path_argument;
use sd_shared::pkcs7::{
    Pkcs7, attribute, content_info,
    der::{self, oid, tlv},
};
use sd_shared::verbs::{Cli, CommandDescription, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

use authenticode::{SPC_INDIRECT_DATA_OBJID, spc_indirect_data_content};

const OID_CONTENT_TYPE: &str = "1.2.840.113549.1.9.3";
const OID_MESSAGE_DIGEST: &str = "1.2.840.113549.1.9.4";
const OID_SIGNING_TIME: &str = "1.2.840.113549.1.9.5";
const OID_SMIME_CAPABILITIES: &str = "1.2.840.113549.1.9.15";

#[derive(Default)]
struct Args {
    keys: KeyArguments,
    output: Option<String>,
    prepare_offline_signing: bool,
    signed_data: Option<String>,
    signed_data_signature: Option<String>,
}

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("output", "PATH", "Where to write the signed PE binary"),
    option_certificate(
        "PEM certificate to use for signing, or a provider-specific designation if --certificate-source= is used",
    ),
    CERTIFICATE_SOURCE,
    option_private_key("Private key (PEM) to sign with"),
    PRIVATE_KEY_SOURCE,
    option_long("prepare-offline-signing", "", ""),
    option_long("signed-data", "PATH", ""),
    option_long("signed-data-signature", "PATH", ""),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: &[
        command(CommandDescription {
            names: &["systemd-sbsign"],
            abstract_: "Sign PE binaries for EFI Secure Boot.",
            man_pages: &["systemd-sbsign(1)"],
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
        verb(
            verb_sign,
            "sign",
            &["EXEFILE"],
            2,
            2,
            VerbFlags::empty(),
            "Sign the given binary for EFI Secure Boot",
        ),
    ],
    options: OPTIONS,
};

fn invalid(message: &str) -> Errno {
    log_error_synthetic!(Errno::EINVAL, "{message}")
}

/// `ASN1_TIME_set()` for now, or `$SOURCE_DATE_EPOCH` for reproducible files.
fn asn1_timestamp() -> Result<Vec<u8>> {
    let epoch = secure_getenv("SOURCE_DATE_EPOCH").and_then(|e| {
        safe_atou64(&e)
            .map_err(|e| log_debug_errno!(e, "Failed to parse $SOURCE_DATE_EPOCH, ignoring"))
            .ok()
            .and_then(|seconds| seconds.checked_mul(USEC_PER_SEC))
    });
    let tm = localtime_or_gmtime_usec(epoch.unwrap_or_else(|| now(libc::CLOCK_REALTIME)), true)
        .map_err(|e| log_error_errno!(e, "Failed to get current time"))?;
    let rest = format!(
        "{:02}{:02}{:02}{:02}{:02}Z",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let year = tm.tm_year + 1900;
    // Two digits are only enough for these.
    Ok(if (1950..2050).contains(&year) {
        tlv(der::UTC_TIME, format!("{:02}{rest}", year % 100))
    } else {
        tlv(der::GENERALIZED_TIME, format!("{year:04}{rest}"))
    })
}

/// What is signed: that it is about a PE file, when, and the digest of `content`, an element in DER.
fn signed_attributes(content: &[u8]) -> Result<Vec<Vec<u8>>> {
    // As in every PKCS#7 signature the digest does not cover the header of the content.
    let (_, content, _) = der::read(&mut &content[..]).ok_or(Errno::EBADMSG)?;
    let digest = tlv(der::OCTET_STRING, sha256_direct(content));
    Ok(vec![
        attribute(OID_SMIME_CAPABILITIES, &tlv(der::SEQUENCE, [])),
        attribute(OID_CONTENT_TYPE, &oid(SPC_INDIRECT_DATA_OBJID)),
        attribute(OID_SIGNING_TIME, &asn1_timestamp()?),
        attribute(OID_MESSAGE_DIGEST, &digest),
    ])
}

fn parse_signed_attributes(mut data: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (tag, mut set, _) = der::read(&mut data)?;
    let mut attributes = Vec::new();
    while !set.is_empty() {
        let (tag, _, attribute) = der::read(&mut set)?;
        if tag != der::SEQUENCE {
            return None;
        }
        attributes.push(attribute.to_vec());
    }
    (tag == der::SET).then_some(attributes)
}

fn write_at(f: &File, data: &[u8], offset: u64, what: &str) -> Result {
    f.write_all_at(data, offset)
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to {what}"))
}

/// Copies the PE file and adds a signature behind those that it has.
fn write_signed(
    srcfd: BorrowedFd<'_>,
    src_size: u64,
    path: &str,
    tmp: &str,
    dst: &File,
    sig: &[u8],
) -> Result {
    let headers = pe_load_headers(srcfd)
        .map_err(|e| log_error_errno!(e, "Failed to load headers from PE file"))?;
    let Some(table) = headers.certificate_table() else {
        return Err(log_error_synthetic!(
            Errno::EBADMSG,
            "File lacks certificate table."
        ));
    };
    copy_bytes(srcfd, dst.as_fd(), u64::MAX, CopyFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to copy {path} to {tmp}"))?;

    let padding = |n: u64| vec![0; (n.next_multiple_of(8) - n) as usize];
    let mut end = src_size;
    if !end.is_multiple_of(8) {
        if table.virtual_address != 0 {
            return Err(log_error_synthetic!(
                Errno::EBADMSG,
                "Certificate table is not aligned to 8 bytes"
            ));
        }
        write_at(dst, &padding(end), end, "write zero padding")?;
        end = end.next_multiple_of(8);
    }

    // WIN_CERTIFICATE: the length with the header, and a PKCS#7 signature of revision 2
    const HEADER_SIZE: usize = 8;
    let certsz = (HEADER_SIZE + sig.len()) as u32;
    let mut header = certsz.to_le_bytes().to_vec();
    header.extend_from_slice(&0x0200u16.to_le_bytes());
    header.extend_from_slice(&0x0002u16.to_le_bytes());
    write_at(dst, &header, end, "write certificate header")?;
    write_at(dst, sig, end + HEADER_SIZE as u64, "write signature")?;
    let certificate_end = end + u64::from(certsz);
    write_at(
        dst,
        &padding(certsz.into()),
        certificate_end,
        "write zero padding",
    )?;

    let address = match table.virtual_address {
        0 => src_size.next_multiple_of(8) as u32,
        address => address,
    };
    let mut entry = address.to_le_bytes().to_vec();
    entry.extend_from_slice(&(table.size + certsz.next_multiple_of(8)).to_le_bytes());
    write_at(
        dst,
        &entry,
        table.entry_offset,
        "update PE certificate table",
    )?;

    let checksum = pe_checksum(dst.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to calculate PE file checksum"))?;
    write_at(
        dst,
        &checksum.to_le_bytes(),
        headers.checksum_offset(),
        "update PE checksum",
    )
}

fn verb_sign(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    dlopen_libcrypto(LOG_ERR)?;

    let path = &argv[1];
    let keys = &args.keys;
    let certificate = keys
        .certificate
        .as_deref()
        .ok_or_else(|| invalid("No certificate specified, use --certificate="))?;
    if keys.private_key.is_none()
        && args.signed_data_signature.is_none()
        && !args.prepare_offline_signing
    {
        return Err(invalid(
            "No private key or signed data signature specified, use --private-key= or --signed-data-signature=.",
        ));
    }
    let output = args
        .output
        .as_deref()
        .ok_or_else(|| invalid("No output specified, use --output="))?;

    let certificate = keys.load_certificate(certificate)?;
    let private_key = keys
        .private_key
        .as_ref()
        .map(|k| keys.load_private_key(k, "sbsign"))
        .transpose()?;

    let attributes = match &args.signed_data {
        None => None,
        Some(path) => {
            let content = read_full_file(path).map_err(|e| {
                log_error_errno!(e, "Failed to read signed attributes file '{path}'")
            })?;
            let attributes = parse_signed_attributes(&content).ok_or_else(|| {
                log_error_synthetic!(Errno::EBADMSG, "Failed to parse signed attributes")
            })?;
            Some(attributes)
        }
    };
    let signature = match &args.signed_data_signature {
        None => None,
        Some(path) => Some(read_full_file(path).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to read signed attributes signature file '{path}'"
            )
        })?),
    };

    let srcfd = open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open {path}"))?;
    let st = fstat(&srcfd).map_err(|e| log_error_errno!(e, "Failed to stat {path}"))?;
    stat_verify_regular(&st).map_err(|e| log_error_errno!(e, "{path} is not a regular file"))?;

    let (dstfd, tmp) = open_tmpfile_linkable(output, OFlag::O_RDWR | OFlag::O_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to open temporary file"))?;
    let mut cleanup = TmpfileCleanup::new(AT_FDCWD, tmp.clone());
    if let Err(e) = fchmod_umask(dstfd.as_fd(), 0o666) {
        log_debug_errno!(e, "Failed to change temporary file mode");
    }
    let mut link = |what: &str| {
        let flags = LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC;
        link_tmpfile(dstfd.as_fd(), tmp.as_deref(), output, flags)
            .map_err(|e| log_error_errno!(e, "Failed to link temporary file to {output}"))?;
        cleanup.disarm();
        log_info!("Wrote {what} to {output}");
        Ok(0)
    };

    let pehash = pe_hash(srcfd.as_fd(), "SHA256")
        .map_err(|e| log_error_errno!(e, "Failed to hash PE binary {path}"))?;
    let idc = spc_indirect_data_content(&pehash);
    let mut p7 = Pkcs7::new(&certificate, private_key.as_ref(), None)
        .map_err(|e| log_error_errno!(e, "Failed to allocate PKCS# context"))?;
    p7.content = content_info(SPC_INDIRECT_DATA_OBJID, Some(&idc));
    p7.attributes = match attributes {
        Some(attributes) => attributes,
        None => signed_attributes(&idc)?,
    };

    if args.prepare_offline_signing {
        loop_write(dstfd.as_fd(), p7.attributes_to_sign()).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to write PKCS#7 DER-encoded signed attributes blob to temporary file"
            )
        })?;
        return link("PKCS#7 DER-encoded signed attributes blob");
    }
    p7.signature = match (signature, private_key) {
        (Some(signature), _) => signature,
        (None, Some(key)) => digest_and_sign(Some("SHA256"), &key, &p7.attributes_to_sign())
            .map_err(|e| log_error_errno!(e, "Failed to sign data"))?,
        // Checked above
        (None, None) => return Err(Errno::EINVAL),
    };

    let dst = File::from(
        dstfd
            .try_clone()
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to open temporary file"))?,
    );
    let tmp_name = tmp.as_deref().unwrap_or("(null)");
    write_signed(
        srcfd.as_fd(),
        st.st_size as u64,
        path,
        tmp_name,
        &dst,
        &p7.to_der(),
    )?;
    link("signed PE binary")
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
            "output" => args.output = parse_path_argument(arg(), false)?,
            "certificate" => args.keys.certificate = text(),
            "certificate-source" => {
                args.keys.certificate_source = parse_openssl_certificate_source_argument(arg())?;
            }
            "private-key" => args.keys.private_key = text(),
            "private-key-source" => {
                args.keys.private_key_source = parse_openssl_key_source_argument(arg())?;
            }
            "prepare-offline-signing" => args.prepare_offline_signing = true,
            "signed-data" => args.signed_data = parse_path_argument(arg(), false)?,
            "signed-data-signature" => {
                args.signed_data_signature = parse_path_argument(arg(), false)?
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    if args.keys.private_key_source.source.is_some() && args.keys.certificate.is_none() {
        return Err(invalid(
            "When using --private-key-source=, --certificate= must be specified.",
        ));
    }
    if args.signed_data.is_some() != args.signed_data_signature.is_some() {
        return Err(invalid(
            "--signed-data= and --signed-data-signature= must always be used together.",
        ));
    }
    if args.prepare_offline_signing
        && (args.keys.private_key.is_some() || args.signed_data.is_some())
    {
        return Err(invalid(
            "--prepare-offline-signing cannot be used with --private-key=, --signed-data= or --signed-data-signature=",
        ));
    }
    CLI.dispatch_verb(&opts.args(), &mut args)
}

fn main() -> ExitCode {
    main_function(run)
}
