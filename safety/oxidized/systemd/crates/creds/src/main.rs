//! systemd-creds: `src/creds/creds.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libmount.so.1";
    suggested: "libcrypto.so.4";
}

mod varlink;

use sd_basic::stdio::stdout;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Write, stdin};
use std::os::fd::AsFd;
use std::process::ExitCode;

use nix::dir::Dir;
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::{Mode, fstat};
use nix::sys::statfs::fstatfs;
use nix::unistd::{geteuid, getuid};
use sd_basic::ansi_color::{ansi_highlight_green, ansi_highlight_red, ansi_highlight_yellow4};
use sd_basic::creds_util::*;
use sd_basic::dirent_util::read_entries_no_type;
use sd_basic::errno::errno_of;
use sd_basic::escape::cescape;
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{
    ReadFullFileFlags, WriteStringFileFlags, read_full_fd, read_full_file_full, write_string_file,
};
use sd_basic::filesystems::{RAMFS_MAGIC, TMPFS_MAGIC};
use sd_basic::hexdecoct::{base64mem_full, hexmem, unbase64mem, unhexmem};
use sd_basic::id128::Id128;
use sd_basic::libmount_util::libmount_parse_with_utab;
use sd_basic::memory_util::Erased;
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{path_extract_filename_full, path_join};
use sd_basic::polkit_agent::polkit_agent_open_if_enabled;
use sd_basic::string_util::{MakeCStringMode, empty_or_dash, make_cstring};
use sd_basic::terminal_util::isatty_safe;
use sd_basic::time::{USEC_INFINITY, Usec, now, parse_timestamp};
use sd_basic::user_util::{
    UID_INVALID, UserCredsFlags, get_user_creds_uid, strerror_user, uid_is_valid,
};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_info, log_notice, log_warning,
    string_table,
};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{
    HELP, INTROSPECT_CLI, JSON, NO_ASK_PASSWORD, NO_LEGEND, NO_PAGER, Opt, VERSION, option,
    option_long, option_short,
};
use sd_shared::pager::PagerFlags;
use sd_shared::parse_argument::{
    parse_json_argument, parse_path_argument, parse_tristate_argument_with_auto,
};
use sd_shared::verbs::{
    Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb, verb_default_noarg,
    verb_noarg,
};
use sd_tpm2::tpm2_util::{
    tpm2_list_devices, tpm2_parse_pcr_argument_to_mask, verb_has_tpm2_generic,
};
use sd_varlink::json::{self, FormatFlags, ParseFlags};
use sd_varlink::{InvocationFlags, invocation};

string_table! {
    enum TranscodeMode {
        Off = "off",
        Base64 = "base64",
        Unbase64 = "unbase64",
        Hex = "hex",
        Unhex = "unhex",
    }
}

string_table! {
    enum CredKeyType {
        Auto = "auto",
        AutoInitrd = "auto-initrd",
        Host = "host",
        Tpm2 = "tpm2",
        Tpm2Public = "tpm2-with-public-key",
        HostTpm2 = "host+tpm2",
        Tpm2Host = "tpm2+host",
        HostTpm2Public = "host+tpm2-with-public-key",
        Tpm2PublicHost = "tpm2-with-public-key+host",
        Null = "null",
        /// An old name of `Null`.
        Tpm2Absent = "tpm2-absent",
    }
}

impl CredKeyType {
    fn id(self) -> Id128 {
        match self {
            Self::Auto => CRED_AUTO,
            Self::AutoInitrd => CRED_AUTO_INITRD,
            Self::Host => CRED_AES256_GCM_BY_HOST,
            Self::Tpm2 => CRED_AES256_GCM_BY_TPM2_HMAC_PINNED_SRK,
            Self::Tpm2Public => CRED_AES256_GCM_BY_TPM2_HMAC_WITH_PK_PINNED_SRK,
            Self::HostTpm2 | Self::Tpm2Host => CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_PINNED_SRK,
            Self::HostTpm2Public | Self::Tpm2PublicHost => {
                CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_PINNED_SRK
            }
            Self::Null | Self::Tpm2Absent => CRED_AES256_GCM_BY_NULL,
        }
    }
}

struct Args {
    json_format_flags: FormatFlags,
    pager_flags: PagerFlags,
    legend: bool,
    system: bool,
    transcode: TranscodeMode,
    newline: Option<bool>,
    with_key: Id128,
    name: Option<String>,
    name_any: bool,
    timestamp: Usec,
    not_after: Usec,
    pretty: bool,
    quiet: bool,
    varlink: bool,
    uid: libc::uid_t,
    credential_flags: CredentialFlags,
    tpm2: Tpm2Args,
    ask_password: bool,
    verb: Vec<String>,
}

#[derive(Clone, Default)]
struct Tpm2Args {
    device: Option<String>,
    pcr_mask: Option<u32>,
    public_key: Option<String>,
    public_key_pcr_mask: Option<u32>,
    signature: Option<String>,
}

impl Tpm2Args {
    fn parameters(&self) -> Tpm2Parameters<'_> {
        Tpm2Parameters {
            device: self.device.as_deref(),
            hash_pcr_mask: self.pcr_mask.unwrap_or(0),
            pubkey_path: self.public_key.as_deref(),
            pubkey_pcr_mask: self.public_key_pcr_mask,
            signature_path: self.signature.as_deref(),
        }
    }
}

const ITEMS: &[Item<Args>] = &[
    command(CommandDescription {
        names: &["systemd-creds"],
        abstract_: "Display and process credentials.",
        man_pages: &["systemd-creds(1)"],
        ..CommandDescription::EMPTY
    }),
    verb_default_noarg(verb_list, "list", "Show list of passed credentials"),
    verb(
        verb_cat,
        "cat",
        &["CREDENTIAL..."],
        2,
        VERB_ANY,
        VerbFlags::empty(),
        "Show contents of specified credentials",
    ),
    verb(
        verb_encrypt,
        "encrypt",
        &["INPUT OUTPUT"],
        3,
        3,
        VerbFlags::empty(),
        "Encrypt plaintext credential file and write to ciphertext credential file",
    ),
    verb(
        verb_decrypt,
        "decrypt",
        &["INPUT [OUTPUT]"],
        2,
        3,
        VerbFlags::empty(),
        "Decrypt ciphertext credential file and write to plaintext credential file",
    ),
    verb_noarg(
        verb_setup,
        "setup",
        "Generate credentials host key, if not existing yet",
    ),
    // Now a verb of systemd-analyze.
    verb(
        verb_has_tpm2,
        "has-tpm2",
        &[],
        VERB_ANY,
        1,
        VerbFlags::empty(),
        "",
    ),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "Show this help",
    ),
];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    NO_LEGEND,
    JSON,
    option_long("system", "", "Show credentials passed to system"),
    option_long(
        "transcode",
        "METHOD",
        "Transcode credential data (base64, unbase64, hex, unhex)",
    ),
    option_long("newline", "auto|yes|no", "Suffix output with newline"),
    option("p", "pretty", "", "Output as SetCredentialEncrypted= line"),
    option_long(
        "name",
        "NAME",
        "Override filename included in encrypted credential",
    ),
    option_long(
        "timestamp",
        "TIME",
        "Include specified timestamp in encrypted credential",
    ),
    option_long(
        "not-after",
        "TIME",
        "Include specified invalidation time in encrypted credential",
    ),
    option_long(
        "with-key",
        "KEY",
        "Which keys to encrypt with (host, tpm2, host+tpm2, null, auto, auto-initrd)",
    ),
    option_short("H", "", "Shortcut for --with-key=host"),
    option_short("T", "", "Shortcut for --with-key=tpm2"),
    option_long("tpm2-device", "PATH", "Pick TPM2 device"),
    option_long(
        "tpm2-pcrs",
        "PCR1+PCR2+PCR3+…",
        "Specify TPM2 PCRs to seal against (fixed hash)",
    ),
    option_long(
        "tpm2-public-key",
        "PATH",
        "Specify PEM certificate to seal against",
    ),
    option_long(
        "tpm2-public-key-pcrs",
        "PCR1+PCR2+…",
        "Specify TPM2 PCRs to seal against (public key)",
    ),
    option_long(
        "tpm2-signature",
        "PATH",
        "Specify signature for public key PCR policy",
    ),
    option_long("user", "", "Select user-scoped credential encryption"),
    option_long("uid", "UID", "Select user for scoped credentials"),
    option_long(
        "allow-null",
        "",
        "Allow decrypting credentials with null key",
    ),
    option_long(
        "refuse-null",
        "",
        "Refuse decrypting credentials with null key",
    ),
    NO_ASK_PASSWORD,
    option("q", "quiet", "", "Suppress informational messages"),
    INTROSPECT_CLI,
];

static CLI: Cli<Args> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// The directory of the regular or the encrypted credentials, None if there are none.
fn open_credential_directory(args: &Args, encrypted: bool) -> Result<Option<(Dir, String)>> {
    let p = match (args.system, encrypted) {
        (true, true) => get_encrypted_system_credentials_dir(),
        (true, false) => get_system_credentials_dir(),
        (false, true) => get_encrypted_credentials_dir(),
        (false, false) => get_credentials_dir(),
    };
    let p = match p {
        Ok(p) => p,
        Err(Errno::ENXIO) => return Ok(None),
        Err(e) => return Err(log_error_errno!(e, "Failed to get credentials directory")),
    };
    match Dir::open(
        p.as_str(),
        OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(d) => Ok(Some((d, p))),
        // For a service instead the variable would be wrong.
        Err(Errno::ENOENT) if args.system => Ok(None),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to open credentials directory '{p}'"
        )),
    }
}

fn is_tmpfs_with_noswap(devno: libc::dev_t) -> Result<bool> {
    let table = libmount_parse_with_utab()?;
    let fs = table
        .iter()
        .find(|fs| fs.devno == devno)
        .ok_or(Errno::ENODEV)?;
    Ok(fs.options().split(',').any(|o| o == "noswap"))
}

/// Whether the contents cannot get to a disk by swapping.
fn is_secure_file(fd: impl AsFd, name: &str, dev: libc::dev_t) -> Result<bool> {
    let sfs = fstatfs(&fd).map_err(|e| log_error_errno!(e, "fstatfs() failed on '{name}'"))?;
    let magic = sfs.filesystem_type().0 as u32;
    if magic == RAMFS_MAGIC as u32 {
        return Ok(true);
    }
    if magic != TMPFS_MAGIC as u32 {
        return Ok(false);
    }
    Ok(is_tmpfs_with_noswap(dev).unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to determine if file system of '{name}' has 'noswap' enabled, assuming not"
        );
        false
    }))
}

/// Returns whether there is a directory.
fn add_credentials_to_table(args: &Args, t: &mut Table, encrypted: bool) -> Result<bool> {
    let Some((mut d, prefix)) = open_credential_directory(args, encrypted)? else {
        return Ok(false);
    };
    let entries = read_entries_no_type(&mut d)
        .map_err(|e| log_error_errno!(e, "Failed to read credentials directory"))?;
    for de in entries {
        let Some(name) = de.name() else { continue };
        if !matches!(de.kind, libc::DT_REG | libc::DT_UNKNOWN) || !credential_name_valid(name) {
            continue;
        }
        let flags = OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
        let fd = match openat(&d, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => continue,
            Err(e) => return Err(log_error_errno!(e, "Failed to open credential '{name}'")),
        };
        let st =
            fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to stat credential '{name}'"))?;
        if st.st_mode & libc::S_IFMT != libc::S_IFREG {
            continue;
        }

        let (secure, color) = if encrypted {
            ("encrypted", ansi_highlight_green())
        } else if st.st_mode & 0o377 != 0 {
            // The owner may read it, anything more is too much.
            ("insecure", ansi_highlight_red())
        } else if is_secure_file(&fd, name, st.st_dev)? {
            ("secure", ansi_highlight_green())
        } else {
            ("weak", ansi_highlight_yellow4())
        };
        t.add_many([
            Cell::string(name),
            Cell::string(secure).color(color),
            Cell::new(CellData::Size(st.st_size as u64)),
            Cell::string(path_join(&[&prefix, name])),
        ]);
    }
    Ok(true)
}

fn verb_list(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let mut t = Table::new(&["name", "secure", "size", "path"]);
    t.set_align_percent(2, 100);

    let r = add_credentials_to_table(args, &mut t, true)?;
    let q = add_credentials_to_table(args, &mut t, false)?;
    if !r && !q {
        return Err(log_error_synthetic!(
            Errno::ENXIO,
            "{}",
            if args.system {
                "No credentials passed to system."
            } else {
                "No credentials passed. (i.e. $CREDENTIALS_DIRECTORY not set.)"
            }
        ));
    }
    if t.is_empty() && !args.json_format_flags.enabled() {
        log_info!("No credentials");
        return Ok(0);
    }
    t.print_with_pager(args.json_format_flags, args.pager_flags, args.legend)
        .map(|()| 0)
}

fn transcode(mode: TranscodeMode, input: &[u8]) -> Result<Vec<u8>> {
    // An odd number of characters is just as invalid as anything else.
    let invalid = |e| if e == Errno::EPIPE { Errno::EINVAL } else { e };
    match mode {
        TranscodeMode::Off => Ok(input.to_vec()),
        TranscodeMode::Base64 => Ok(base64mem_full(input, Some(79)).into_bytes()),
        TranscodeMode::Unbase64 => unbase64mem(input).map_err(invalid),
        TranscodeMode::Hex => Ok(hexmem(input).into_bytes()),
        TranscodeMode::Unhex => unhexmem(input).map_err(invalid),
    }
}

fn wants_newline(args: &Args, f: &impl AsFd, data: &[u8]) -> bool {
    !data.ends_with(b"\n") && args.newline.unwrap_or_else(|| isatty_safe(f.as_fd()))
}

fn write_blob(args: &Args, mut f: impl Write + AsFd, data: &[u8]) -> Result {
    if args.transcode == TranscodeMode::Off && args.json_format_flags.enabled() {
        let text = make_cstring(data, MakeCStringMode::RefuseTrailingNul)
            .map_err(|e| log_error_errno!(e, "Unable to convert binary string to C string"))?;
        let v = json::parse(text, ParseFlags::empty())
            .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON"))?;
        return json::dump(Some(&v), args.json_format_flags, &mut f);
    }

    let data: Erased = transcode(args.transcode, data)
        .map_err(|e| log_error_errno!(e, "Failed to transcode data"))?
        .into();
    f.write_all(&data)
        .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to write credential data."))?;
    if wants_newline(args, &f, &data) {
        f.write_all(b"\n")
            .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write trailing newline"))?;
    }
    f.flush()
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to flush output"))
}

/// The credential, and whether it is encrypted.
fn find_credential(args: &Args, name: &str, ret: &mut Result) -> Result<Option<(Erased, bool)>> {
    for encrypted in [false, true] {
        let d = open_credential_directory(args, encrypted)
            .map_err(|e| log_error_errno!(e, "Failed to open credentials directory"))?;
        let Some((d, _)) = d else { continue };

        let mut flags = ReadFullFileFlags::SECURE | ReadFullFileFlags::WARN_WORLD_READABLE;
        flags.set(ReadFullFileFlags::UNBASE64, encrypted);
        match read_full_file_full(d.as_fd(), name, None, None, flags, None) {
            Ok(content) => return Ok(Some((content.into(), encrypted))),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                let e = log_error_errno!(e, "Failed to read credential '{name}'");
                *ret = ret.and(Err(e));
            }
        }
    }
    Ok(None)
}

fn verb_cat(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let timestamp = args.timestamp_or_now();
    let uid = if uid_is_valid(args.uid) {
        args.uid
    } else {
        getuid().as_raw()
    };
    let flags = args.credential_flags | CredentialFlags::ANY_SCOPE;

    let mut ret = Ok(());
    for cn in &argv[1..] {
        if !credential_name_valid(cn) {
            let e = log_error_synthetic!(Errno::EINVAL, "Credential name '{cn}' is not valid.");
            ret = ret.and(Err(e));
            continue;
        }
        let Some((mut content, encrypted)) = find_credential(args, cn, &mut ret)? else {
            let e = log_error_synthetic!(Errno::ENOENT, "Credential '{cn}' not set.");
            ret = ret.and(Err(e));
            continue;
        };
        if encrypted {
            content = if geteuid().is_root() {
                decrypt_credential_full(
                    Some(cn),
                    timestamp,
                    &args.tpm2.parameters(),
                    uid,
                    &content,
                    flags,
                )?
            } else {
                ipc_decrypt_credential(Some(cn), timestamp, uid, &content, flags)?
            }
            .into();
        }
        write_blob(args, stdout(), &content)?;
    }
    ret.map(|()| 0)
}

/// None for standard input or output.
fn path_or_stdio(path: Option<&String>) -> Option<&str> {
    path.map(String::as_str).filter(|p| !empty_or_dash(p))
}

fn read_input(path: Option<&str>, size: usize, flags: ReadFullFileFlags) -> Result<Vec<u8>> {
    let flags = flags | ReadFullFileFlags::FAIL_WHEN_LARGER;
    match path {
        Some(path) => read_full_file_full(AT_FDCWD, path, None, Some(size), flags, None),
        None => read_full_fd(stdin().as_fd(), None, Some(size), flags),
    }
}

impl Args {
    fn timestamp_or_now(&self) -> Usec {
        if self.timestamp == USEC_INFINITY {
            now(libc::CLOCK_REALTIME)
        } else {
            self.timestamp
        }
    }

    /// The name for the encrypted data, by default that of the file with it.
    fn credential_name(&self, path: Option<&str>, unknown: &str) -> Result<Option<String>> {
        if self.name_any {
            return Ok(None);
        }
        if self.name.is_some() {
            return Ok(self.name.clone());
        }
        let Some(path) = path else {
            log_warning!("{unknown}");
            return Ok(None);
        };
        let (name, is_directory) = path_extract_filename_full(path)
            .map_err(|e| log_error_errno!(e, "Failed to extract filename from '{path}'"))?;
        if is_directory {
            return Err(log_error_synthetic!(
                Errno::EISDIR,
                "Path '{path}' refers to directory, refusing."
            ));
        }
        Ok(Some(name))
    }
}

fn verb_encrypt(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let plaintext: Erased = read_input(
        path_or_stdio(argv.get(1)),
        CREDENTIAL_SIZE_MAX,
        ReadFullFileFlags::SECURE,
    )
    .map_err(|e| match e {
        Errno::E2BIG => log_error_synthetic!(
            e,
            "Plaintext too long for credential (allowed size: {CREDENTIAL_SIZE_MAX})."
        ),
        e => log_error_errno!(e, "Failed to read plaintext"),
    })?
    .into();

    let output_path = path_or_stdio(argv.get(2));
    let name = args.credential_name(
        output_path,
        "No credential name specified, not embedding credential name in encrypted data. (Disable this warning with --name=)",
    )?;
    let timestamp = args.timestamp_or_now();
    if args.not_after != USEC_INFINITY && args.not_after <= timestamp {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Credential is invalidated before or when it becomes valid."
        ));
    }

    // Everything but the null key takes privileges.
    let (name, flags) = (name.as_deref(), args.credential_flags);
    let output = if !geteuid().is_root() && args.with_key != CRED_AES256_GCM_BY_NULL {
        let _ = polkit_agent_open_if_enabled(true, args.ask_password);
        ipc_encrypt_credential(name, timestamp, args.not_after, args.uid, &plaintext, flags)?
    } else {
        encrypt_credential_full(
            args.with_key,
            name,
            timestamp,
            args.not_after,
            &args.tpm2.parameters(),
            args.uid,
            &plaintext,
            flags,
        )?
    };

    let mut text = base64mem_full(output, Some(if args.pretty { 69 } else { 79 }));
    // With an output file the name is not known to the unit.
    if let (true, None, Some(name)) = (args.pretty, output_path, name) {
        let indented = text.replace('\n', " \\\n        ");
        text = format!(
            "SetCredentialEncrypted={}: \\\n        {indented}\n",
            cescape(name)
        );
    }
    match output_path {
        Some(path) => write_string_file(
            path,
            &text,
            WriteStringFileFlags::ATOMIC | WriteStringFileFlags::CREATE,
        ),
        None => {
            let newline = if text.ends_with('\n') { "" } else { "\n" };
            write!(stdout(), "{text}{newline}").map_err(|e| errno_of(&e))
        }
    }
    .map_err(|e| log_error_errno!(e, "Failed to write result"))?;
    Ok(0)
}

fn verb_decrypt(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let input_path = path_or_stdio(argv.get(1));
    let input = read_input(input_path, CREDENTIAL_ENCRYPTED_SIZE_MAX, ReadFullFileFlags::UNBASE64)
        .map_err(|e| match e {
            Errno::E2BIG => log_error_synthetic!(
                e,
                "Data too long for encrypted credential (allowed size: {CREDENTIAL_ENCRYPTED_SIZE_MAX})."
            ),
            e => log_error_errno!(e, "Failed to read encrypted credential data"),
        })?;
    let name = args.credential_name(
        input_path,
        "No credential name specified, not validating credential name embedded in encrypted data. (Disable this warning with --name=.)",
    )?;
    let timestamp = args.timestamp_or_now();

    let (name, flags) = (name.as_deref(), args.credential_flags);
    let plaintext: Erased = if geteuid().is_root() {
        decrypt_credential_full(
            name,
            timestamp,
            &args.tpm2.parameters(),
            args.uid,
            &input,
            flags,
        )?
    } else {
        let _ = polkit_agent_open_if_enabled(true, args.ask_password);
        ipc_decrypt_credential(name, timestamp, args.uid, &input, flags)?
    }
    .into();

    match path_or_stdio(argv.get(2)) {
        Some(path) => {
            let f = File::create(path).map_err(|e| {
                log_error_errno!(errno_of(&e), "Failed to create output file '{path}'")
            })?;
            write_blob(args, f, &plaintext)?;
        }
        None => write_blob(args, stdout(), &plaintext)?,
    }
    Ok(0)
}

fn verb_setup(_: &[String], _: usize, _: &mut Args) -> Result<i32> {
    let flags = CredentialSecretFlags::GENERATE | CredentialSecretFlags::WARN_NOT_ENCRYPTED;
    let host_key = get_credential_host_secret(flags)
        .map_err(|e| log_error_errno!(e, "Failed to setup credentials host key"))?;
    log_info!("{} byte credentials host key set up.", host_key.len());
    Ok(0)
}

fn verb_has_tpm2(argv: &[String], _: usize, args: &mut Args) -> Result<i32> {
    if !args.quiet {
        log_notice!(
            "The 'systemd-creds {0}' command has been replaced by 'systemd-analyze {0}'. Redirecting invocation.",
            argv[0]
        );
    }
    Ok(verb_has_tpm2_generic(args.quiet))
}

fn verb_help(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    CLI.command_print_help(Some(args.pager_flags))
}

/// The key type for a credential that only one user can decrypt.
fn scoped_key(key: Id128) -> Option<Id128> {
    const SCOPED: &[(Id128, Id128)] = &[
        (CRED_AUTO, CRED_AUTO_SCOPED),
        (CRED_AES256_GCM_BY_HOST, CRED_AES256_GCM_BY_HOST_SCOPED),
        (
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC,
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_SCOPED,
        ),
        (
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK,
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_SCOPED,
        ),
        (
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_PINNED_SRK,
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_SCOPED_PINNED_SRK,
        ),
        (
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_PINNED_SRK,
            CRED_AES256_GCM_BY_HOST_AND_TPM2_HMAC_WITH_PK_SCOPED_PINNED_SRK,
        ),
    ];
    SCOPED
        .iter()
        .find(|(unscoped, _)| *unscoped == key)
        .map(|(_, scoped)| *scoped)
}

fn dump_string_table(title: &str, legend: bool, names: impl Iterator<Item = &'static str>) {
    if legend {
        println!("{title}");
    }
    names.for_each(|name| println!("{name}"));
}

/// None if there is nothing left to do.
#[expect(clippy::too_many_lines, reason = "one arm for each option, as in C")]
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        json_format_flags: FormatFlags::OFF,
        pager_flags: PagerFlags::empty(),
        legend: true,
        system: false,
        transcode: TranscodeMode::Off,
        newline: None,
        with_key: CRED_AUTO,
        name: None,
        name_any: false,
        timestamp: USEC_INFINITY,
        not_after: USEC_INFINITY,
        pretty: false,
        quiet: false,
        varlink: false,
        uid: UID_INVALID,
        credential_flags: CredentialFlags::empty(),
        tpm2: Tpm2Args::default(),
        ask_password: true,
        verb: Vec::new(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "no-legend" => args.legend = false,
            "json" => match parse_json_argument(opts.arg())? {
                Some(flags) => args.json_format_flags = flags,
                None => return Ok(None),
            },
            "system" => args.system = true,
            "transcode" => match opts.arg() {
                "help" => {
                    let names = TranscodeMode::ALL.iter().map(|m| m.as_str());
                    dump_string_table("Supported transcode types:", args.legend, names);
                    return Ok(None);
                }
                s if parse_boolean(s) == Ok(false) => args.transcode = TranscodeMode::Off,
                s => {
                    args.transcode = TranscodeMode::from_string(s)
                        .ok_or(Errno::EINVAL)
                        .map_err(|e| log_error_errno!(e, "Failed to parse transcode mode"))?;
                }
            },
            "newline" => {
                args.newline = parse_tristate_argument_with_auto("--newline=", opts.arg())?
            }
            "pretty" => args.pretty = true,
            "name" => match opts.arg() {
                "" => (args.name, args.name_any) = (None, true),
                s if credential_name_valid(s) => {
                    (args.name, args.name_any) = (Some(s.into()), false)
                }
                s => {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Invalid credential name: {s}"
                    ));
                }
            },
            "timestamp" => {
                args.timestamp = parse_timestamp(opts.arg()).map_err(|e| {
                    log_error_synthetic!(e, "Failed to parse timestamp: {}", opts.arg())
                })?;
            }
            "not-after" => {
                args.not_after = parse_timestamp(opts.arg()).map_err(|e| {
                    log_error_synthetic!(
                        e,
                        "Failed to parse --not-after= timestamp: {}",
                        opts.arg()
                    )
                })?;
            }
            "with-key" => match opts.arg() {
                "help" => {
                    let names = CredKeyType::ALL.iter().map(|t| t.as_str());
                    dump_string_table("Supported key types:", args.legend, names);
                    return Ok(None);
                }
                "" => args.with_key = CRED_AUTO,
                s => {
                    args.with_key = CredKeyType::from_string(s)
                        .ok_or(Errno::EINVAL)
                        .map_err(|e| log_error_errno!(e, "Failed to parse key type"))?
                        .id();
                }
            },
            "H" => args.with_key = CRED_AES256_GCM_BY_HOST,
            "T" => args.with_key = CRED_AUTO_TPM2,
            "tpm2-device" => match opts.arg() {
                "list" => return tpm2_list_devices(args.legend, args.quiet).map(|()| None),
                "auto" => args.tpm2.device = None,
                s => args.tpm2.device = Some(s.into()),
            },
            "tpm2-pcrs" => tpm2_parse_pcr_argument_to_mask(opts.arg(), &mut args.tpm2.pcr_mask)?,
            "tpm2-public-key" => {
                args.tpm2.public_key = parse_path_argument(opts.arg(), false)?;
            }
            "tpm2-public-key-pcrs" => {
                tpm2_parse_pcr_argument_to_mask(opts.arg(), &mut args.tpm2.public_key_pcr_mask)?;
            }
            "tpm2-signature" => {
                args.tpm2.signature = parse_path_argument(opts.arg(), false)?;
            }
            "user" => {
                if !uid_is_valid(args.uid) {
                    args.uid = getuid().as_raw();
                }
            }
            "uid" => {
                args.uid = match opts.arg() {
                    "" => UID_INVALID,
                    "self" => getuid().as_raw(),
                    s => {
                        get_user_creds_uid(s, UserCredsFlags::empty())
                            .map_err(|e| {
                                log_error_synthetic!(
                                    e,
                                    "Failed to resolve user '{s}': {}",
                                    strerror_user(e)
                                )
                            })?
                            .1
                    }
                }
            }
            "allow-null" => {
                args.credential_flags.remove(CredentialFlags::REFUSE_NULL);
                args.credential_flags.insert(CredentialFlags::ALLOW_NULL);
            }
            "refuse-null" => {
                args.credential_flags.remove(CredentialFlags::ALLOW_NULL);
                args.credential_flags.insert(CredentialFlags::REFUSE_NULL);
            }
            "no-ask-password" => args.ask_password = false,
            "quiet" => args.quiet = true,
            "introspect-cli" => return CLI.introspect_cli(args.json_format_flags).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    args.credential_flags
        .set(CredentialFlags::IPC_ALLOW_INTERACTIVE, args.ask_password);
    if uid_is_valid(args.uid) {
        args.with_key = scoped_key(args.with_key).ok_or_else(|| {
            log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Selected key not available in --uid= scoped mode, refusing."
            )
        })?;
    }
    args.varlink = invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?;
    args.verb = opts.args();
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    sd_tpm2::creds_hook::install();
    let Some(mut args) = parse_argv(argv)? else {
        return Ok(0);
    };
    if args.varlink {
        return varlink::vl_server(args.tpm2).map(|()| 0);
    }
    let verb = std::mem::take(&mut args.verb);
    CLI.dispatch_verb(&verb, &mut args)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
