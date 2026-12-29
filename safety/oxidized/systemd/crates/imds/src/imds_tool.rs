//! systemd-imds: `src/imds/imds-tool.c`, a client of systemd-imdsd.

sd_basic::link_shared_library!();

mod imds_tool_metrics;

#[macro_use(println)]
extern crate sd_basic;

use std::ffi::OsString;
use std::net::IpAddr;
use std::os::fd::{AsFd, BorrowedFd};
use std::process::ExitCode;

use nix::fcntl::{AT_FDCWD, AtFlags, OFlag};
use nix::sys::stat::{Mode, fchmod};
use nix::unistd::{AccessFlags, UnlinkatFlags, faccessat, unlink, unlinkat};
use sd_basic::build_path::pin_callout_binary;
use sd_basic::config::LIBEXECDIR;
use sd_basic::const_concat;
use sd_basic::creds_util::credential_name_valid;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::fileio::{
    WriteDataFileFlags, WriteStringFileFlags, write_data_file_atomic_at, write_string_file,
};
use sd_basic::format_util::format_bytes;
use sd_basic::fs_util::open_mkdir;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::in_addr_util::in_addr_from_string;
use sd_basic::io_util::loop_write;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING, SyntaxLocation};
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::time::{Usec, parse_sec};
use sd_basic::tmpfile_util::{LinkTmpfileFlags, link_tmpfile_at, open_tmpfile_linkable_at};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_full,
    log_full_errno_field, log_info, log_notice, log_syntax_errno_field, log_warning_errno,
};
use sd_dns::dns_rr::{
    dns_resource_record_new_address, dns_resource_record_to_json, dns_resource_record_to_string,
};
use sd_shared::format_table::{Cell, Table};
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::parse_argument::parse_tristate_argument_with_auto;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_shared::{log_error_synthetic, log_full_synthetic};
use sd_tpm2::pcrextend_util::pcrextend_imds_userdata_now;
use sd_varlink::json::{
    self, Builder, DispatchField, DispatchFlags, FormatFlags, Kind, MANDATORY, ParseFlags, Value,
    VariantType, dispatch, dispatch_string, dispatch_unbase64, dispatch_variant,
};
use sd_varlink::{InvocationFlags, Varlink, dispatch_table, error_to_errno, invocation};

use imds_tool_metrics::imds_metrics_run;
use systemd_imds::imds_util::{IMDS_WELL_KNOWN_ALL, ImdsWellKnown, imds_key_is_valid};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Summary,
    Get,
    Userdata,
    Import,
}

/// What to ask systemd-imdsd for besides the key.
#[derive(Default)]
struct Freshness {
    cache: Option<bool>,
    refresh_usec: Option<Usec>,
}

struct Args {
    action: Action,
    key: Option<String>,
    well_known: ImdsWellKnown,
    freshness: Freshness,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-imds"],
    abstract_: "IMDS data acquisition.",
    argspec: &["[KEY]"],
    man_pages: &["systemd-imds(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "K",
        "well-known",
        "KEY",
        "Select well-known key/base, one of: hostname, region, zone, ipv4-public, ipv6-public, ssh-key, userdata, userdata-base, userdata-base64",
    ),
    option_long(
        "refresh",
        "SEC",
        "Set minimum freshness time for returned data",
    ),
    option_long("cache", "BOOL", "Control cache use"),
    option("u", "userdata", "", "Dump user data"),
    option_long(
        "import",
        "",
        "Import system credentials from IMDS userdata and place them in /run/credstore/",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut action = None;
    let mut well_known = None;
    let mut freshness = Freshness::default();

    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        let arg = opts.optional_arg().unwrap_or_default();
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "well-known" => match arg {
                "" => well_known = None,
                "help" => {
                    for wk in IMDS_WELL_KNOWN_ALL {
                        println!("{}", wk.as_str());
                    }
                    return Ok(None);
                }
                _ => {
                    let wk = ImdsWellKnown::from_string(arg).ok_or_else(|| {
                        log_error_errno_field!(
                            Errno::EINVAL,
                            "Failed to parse --well-known= argument: {arg}"
                        )
                    })?;
                    well_known = Some(wk);
                }
            },
            "refresh" if arg.is_empty() => freshness.refresh_usec = None,
            "refresh" => {
                let t = parse_sec(arg).map_err(|e| {
                    log_full_errno_field!(LOG_ERR, e, "Failed to parse refresh timeout: {arg}")
                })?;
                freshness.refresh_usec = Some(t);
            }
            "cache" => freshness.cache = parse_tristate_argument_with_auto("--cache=", arg)?,
            "userdata" => action = Some(Action::Userdata),
            "import" => action = Some(Action::Import),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }

    let mut positional = opts.args();
    if let Some(action) = action {
        if !positional.is_empty() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "No parameters expected."
            ));
        }
        return Ok(Some(Args {
            action,
            key: None,
            well_known: ImdsWellKnown::Base,
            freshness,
        }));
    }

    if positional.len() > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "None or one argument expected."
        ));
    }
    let key = positional.pop();
    let action = if key.is_none() && well_known.is_none() {
        Action::Summary
    } else {
        Action::Get
    };
    let well_known = well_known.unwrap_or(ImdsWellKnown::Base);
    if let Some(key) = &key {
        if !imds_key_is_valid(key) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Specified IMDS key is not valid, refusing: {key}"
            ));
        }
        if !well_known.can_suffix() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Well known key '{}' does not take a key suffix, refusing.",
                well_known.as_str()
            ));
        }
    }
    Ok(Some(Args {
        action,
        key,
        well_known,
        freshness,
    }))
}

/// None if there is no such key.
fn acquire_imds_key(
    link: &mut Varlink,
    freshness: &Freshness,
    wk: ImdsWellKnown,
    key: Option<&str>,
) -> Result<Option<Vec<u8>>> {
    static TABLE: &[DispatchField<Vec<u8>>] = &[DispatchField {
        name: "data",
        field_type: Some(VariantType::String),
        callback: Some(dispatch_unbase64),
        flags: DispatchFlags::MANDATORY,
    }];

    let mut parameters = Builder::new();
    if wk != ImdsWellKnown::Base {
        parameters = parameters.enumeration("wellKnown", wk.as_str());
    }
    parameters = parameters.string_non_empty("key", key);
    if let Some(usec) = freshness.refresh_usec {
        parameters = parameters.unsigned("refreshUSec", usec);
    }
    if let Some(cache) = freshness.cache {
        parameters = parameters.boolean("cache", cache);
    }

    let reply = link
        .call_full("io.systemd.InstanceMetadata.Get", parameters)
        .map_err(|e| log_error_errno!(e, "Failed to issue io.systemd.InstanceMetadata.Get()"))?;
    if let Some(error_id) = &reply.error_id {
        if matches!(
            error_id.as_str(),
            "io.systemd.InstanceMetadata.KeyNotFound"
                | "io.systemd.InstanceMetadata.WellKnownKeyUnset"
        ) {
            return Ok(None);
        }
        return Err(log_full_errno_field!(
            LOG_ERR,
            error_to_errno(error_id, &reply.parameters),
            "Failed to issue io.systemd.InstanceMetadata.Get(): {error_id}"
        ));
    }

    let mut data = Vec::new();
    dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS | DispatchFlags::LOG,
        &mut data,
    )?;
    Ok(Some(data))
}

fn acquire_imds_key_as_string(
    link: &mut Varlink,
    freshness: &Freshness,
    wk: ImdsWellKnown,
) -> Result<Option<String>> {
    let Some(data) = acquire_imds_key(link, freshness, wk, None)? else {
        return Ok(None);
    };
    let s = make_cstring(&data, MakeCStringMode::RefuseTrailingNul)
        .map_err(|e| log_error_errno!(e, "Failed to turn IMDS data into a C string"))?;
    Ok(Some(String::from_utf8_lossy(s).into_owned()))
}

fn acquire_imds_key_as_ip_address(
    link: &mut Varlink,
    freshness: &Freshness,
    wk: ImdsWellKnown,
    family: i32,
) -> Result<Option<IpAddr>> {
    match acquire_imds_key_as_string(link, freshness, wk)? {
        Some(s) if !s.is_empty() => in_addr_from_string(family, &s)
            .map(Some)
            .map_err(|e| log_error_errno!(e, "Failed to parse IP address '{s}'")),
        _ => Ok(None),
    }
}

/// None if there is no such service here.
fn acquire_imds_vendor(link: &mut Varlink) -> Result<Option<String>> {
    static TABLE: &[DispatchField<Option<String>>] = &[DispatchField {
        name: "vendor",
        field_type: Some(VariantType::String),
        callback: Some(dispatch_string),
        flags: DispatchFlags::empty(),
    }];

    let reply = link
        .call_full("io.systemd.InstanceMetadata.GetVendorInfo", Value::NULL)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to issue io.systemd.InstanceMetadata.GetVendorInfo()"
            )
        })?;
    if let Some(error_id) = &reply.error_id {
        if error_id == "io.systemd.InstanceMetadata.NotSupported" {
            return Ok(None);
        }
        return Err(log_full_errno_field!(
            LOG_ERR,
            error_to_errno(error_id, &reply.parameters),
            "Failed to issue io.systemd.InstanceMetadata.GetVendorInfo(): {error_id}"
        ));
    }

    let mut vendor = None;
    dispatch(
        &reply.parameters,
        TABLE,
        DispatchFlags::ALLOW_EXTENSIONS | DispatchFlags::LOG,
        &mut vendor,
    )?;
    Ok(vendor.filter(|v| !v.is_empty()))
}

fn action_summary(link: &mut Varlink, freshness: &Freshness) -> Result {
    let mut table = Table::new_vertical();
    if let Some(vendor) = acquire_imds_vendor(link)? {
        table.add_many([Cell::field("Vendor"), Cell::string(vendor)]);
    }

    for (wk, field) in [
        (ImdsWellKnown::Hostname, "Hostname"),
        (ImdsWellKnown::Region, "Region"),
        (ImdsWellKnown::Zone, "Zone"),
        (ImdsWellKnown::Ipv4Public, "Public IPv4 Address"),
        (ImdsWellKnown::Ipv6Public, "Public IPv6 Address"),
    ] {
        match acquire_imds_key_as_string(link, freshness, wk)? {
            Some(text) if !text.is_empty() => {
                table.add_many([Cell::field(field), Cell::string(text)]);
            }
            _ => (),
        }
    }

    if table.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "No well-known IMDS data available."
        ));
    }
    table.print_or_warn()
}

fn skip_whitespace(text: &[u8]) -> &[u8] {
    let n = text.iter().take_while(|c| b" \t\n\r".contains(c)).count();
    &text[n..]
}

/// What begins with `{"` or `{}`, apart from whitespace, is taken for a JSON object.
fn detect_json_object(text: &[u8]) -> Option<&[u8]> {
    let text = skip_whitespace(text);
    let inner = skip_whitespace(text.strip_prefix(b"{")?);
    matches!(inner.first(), Some(b'"' | b'}')).then_some(text)
}

/// Returns false if there is one already.
fn write_credential(dir: &str, name: &str, data: &[u8]) -> Result<bool> {
    let dfd = open_mkdir(dir, OFlag::O_CLOEXEC | OFlag::O_PATH, 0o700)
        .map_err(|e| log_error_errno!(e, "Failed to open credential directory '{dir}'"))?;

    match faccessat(&dfd, name, AccessFlags::F_OK, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Err(Errno::ENOENT) => (),
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if '{name}' exists in credential directory '{dir}'"
            ));
        }
        Ok(()) => {
            log_notice!(
                "Skipping importing of credential '{name}', it already exists locally in '{dir}'."
            );
            return Ok(false);
        }
    }

    let (fd, t) =
        open_tmpfile_linkable_at(dfd.as_fd(), name, OFlag::O_WRONLY | OFlag::O_CLOEXEC)
            .map_err(|e| log_error_errno!(e, "Failed to create credential file '{dir}/{name}'"))?;

    let r = loop_write(fd.as_fd(), data)
        .map_err(|e| log_error_errno!(e, "Failed to write credential file '{dir}/{name}'"))
        .and_then(|()| {
            fchmod(&fd, Mode::from_bits_truncate(0o400)).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to set access mode on credential file '{dir}/{name}'"
                )
            })
        })
        .and_then(|()| {
            let flags = LinkTmpfileFlags::empty();
            link_tmpfile_at(fd.as_fd(), dfd.as_fd(), t.as_deref(), name, flags).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to move credential file '{dir}/{name}' into place"
                )
            })
        });
    if r.is_err()
        && let Some(t) = &t
    {
        let _ = unlinkat(&dfd, t.as_str(), UnlinkatFlags::NoRemoveDir);
    }
    r.map(|()| true)
}

#[derive(Default)]
struct CredentialData {
    name: Option<String>,
    text: Option<String>,
    data: Vec<u8>,
    encrypted: Vec<u8>,
}

/// Returns false if there is such a credential already.
fn import_credential(c: &Value) -> Result<bool> {
    static TABLE: &[DispatchField<CredentialData>] = dispatch_table! { CredentialData;
        "name", VariantType::String, dispatch_string, name, MANDATORY;
        "text", VariantType::String, dispatch_string, text, 0;
        "data", VariantType::String, dispatch_unbase64, data, 0;
        "encrypted", VariantType::String, dispatch_unbase64, encrypted, 0;
    };

    let mut d = CredentialData::default();
    dispatch(
        c,
        TABLE,
        DispatchFlags::LOG | DispatchFlags::WARNING,
        &mut d,
    )?;

    let name = d.name.unwrap_or_default();
    if !credential_name_valid(&name) {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EBADMSG,
            "Credential name '{name}' is not valid, refusing."
        ));
    }

    let non_empty = |v: Vec<u8>| Some(v).filter(|v| !v.is_empty());
    let (dir, v) = match (d.text, non_empty(d.data), non_empty(d.encrypted)) {
        (Some(text), None, None) => ("/run/credstore", text.into_bytes()),
        (None, Some(data), None) => ("/run/credstore", data),
        (None, None, Some(encrypted)) => ("/run/credstore.encrypted", encrypted),
        _ => {
            return Err(log_full_synthetic!(
                LOG_WARNING,
                Errno::EBADMSG,
                "Exactly one of 'text', 'data', 'encrypted' must be set for credential '{name}', refusing."
            ));
        }
    };

    log_debug!("Importing credential '{name}' from IMDS.");
    if !write_credential(dir, &name, &v)? {
        return Ok(false);
    }
    log_info!(
        "Imported credential '{name}' from IMDS ({}).",
        format_bytes(v.len() as u64)
    );
    Ok(true)
}

/// Keeps the first error.
fn gather(ret: &mut Result, r: Result) {
    if ret.is_ok() {
        *ret = r;
    }
}

/// The user data might not be meant for us, so it has to be a JSON object, or to have "#systemd-userdata" as its first
/// line, which is like the markers of cloud-init.
fn import_credentials(text: &[u8]) -> Result {
    static TOP_TABLE: &[DispatchField<Value>] = &[DispatchField {
        name: "systemd.credentials",
        field_type: Some(VariantType::Array),
        callback: Some(dispatch_variant),
        flags: DispatchFlags::empty(),
    }];

    let Some(e) = text
        .strip_prefix(b"#systemd-userdata\n")
        .or_else(|| detect_json_object(text))
    else {
        log_info!("IMDS user data does not look like JSON or systemd userdata, not processing.");
        return Ok(());
    };

    log_debug!("Detected JSON userdata");

    let j = match json::parse(e, ParseFlags::empty()) {
        Ok(j) => j,
        Err(e) if e.line > 0 => {
            let at = SyntaxLocation {
                unit: None,
                config_file: None,
                config_line: e.line,
            };
            log_syntax_errno_field!(at, LOG_WARNING, e, "JSON parse failure, ignoring user data");
            return Ok(());
        }
        Err(e) => {
            log_warning_errno!(
                e.errno,
                "Failed to parse IMDS userdata JSON, ignoring user data"
            );
            return Ok(());
        }
    };

    let mut creds = Value::NULL;
    dispatch(
        &j,
        TOP_TABLE,
        DispatchFlags::ALLOW_EXTENSIONS | DispatchFlags::LOG,
        &mut creds,
    )?;

    let mut n_imported = 0;
    let mut ret = Ok(());
    if let Kind::Array(creds) = &creds.kind() {
        log_debug!("Found 'systemd.credentials' field");
        for c in creds {
            match import_credential(c) {
                Ok(imported) => n_imported += u32::from(imported),
                Err(e) => gather(&mut ret, Err(e)),
            }
        }
    }

    log_full!(
        if n_imported == 0 { LOG_DEBUG } else { LOG_INFO },
        "Imported {n_imported} credentials from IMDS."
    );
    ret
}

/// Has systemd-resolved know our public addresses by the name `_public`.
fn import_imds_public_addresses(link: &mut Varlink, freshness: &Freshness) -> Result {
    let mut aj = Vec::new();
    for (wk, family) in [
        (ImdsWellKnown::Ipv4Public, libc::AF_INET),
        (ImdsWellKnown::Ipv6Public, libc::AF_INET6),
    ] {
        let address = acquire_imds_key_as_ip_address(link, freshness, wk, family)?;
        let Some(address) = address.filter(|a| !a.is_unspecified()) else {
            continue;
        };
        let rr = dns_resource_record_new_address(address, "_public");
        aj.push(dns_resource_record_to_json(&rr));
        log_debug!(
            "Writing IMDS RR for: {}",
            dns_resource_record_to_string(&rr)
        );
    }
    if aj.is_empty() {
        log_debug!("No IMDS public addresses known, not writing our RRs.");
        return Ok(());
    }

    let text = json::format(&Value::from(aj), FormatFlags::NEWLINE)
        .map_err(|e| log_error_errno!(e, "Failed to format JSON text"))?;
    write_string_file(
        "/run/systemd/resolve/static.d/imds-public.rr",
        &text,
        WriteStringFileFlags::CREATE
            | WriteStringFileFlags::ATOMIC
            | WriteStringFileFlags::MKDIR_0755,
    )
    .map_err(|e| log_error_errno!(e, "Failed to write IMDS RR data"))?;

    log_debug!("IMDS public addresses written out.");
    Ok(())
}

/// Turns a well-known key into a credential.
fn import_as_credential(
    link: &mut Varlink,
    freshness: &Freshness,
    wk: ImdsWellKnown,
    what: &str,
    credential: &str,
) -> Result {
    let data = acquire_imds_key(link, freshness, wk, None)?.unwrap_or_default();
    if data.is_empty() {
        log_debug!("No {what} supplied via IMDS, not importing.");
        return Ok(());
    }
    if write_credential("/run/credstore", credential, &data)? {
        log_info!("Imported {what} as credential '{credential}'.");
    }
    Ok(())
}

/// None if there is none, or if it is empty.
fn acquire_imds_userdata(link: &mut Varlink, freshness: &Freshness) -> Result<Option<Vec<u8>>> {
    // First what is meant for us, if there can be more than one, and then the only one.
    let mut data = acquire_imds_key(
        link,
        freshness,
        ImdsWellKnown::UserdataBase,
        Some("/systemd-userdata"),
    )?;
    if data.is_none() {
        data = acquire_imds_key(link, freshness, ImdsWellKnown::Userdata, None)?;
    }
    if let Some(data) = data {
        return Ok(Some(data).filter(|d| !d.is_empty()));
    }

    let Some(data) = acquire_imds_key(link, freshness, ImdsWellKnown::UserdataBase64, None)? else {
        return Ok(None);
    };
    Ok(Some(unbase64mem(data)?).filter(|d| !d.is_empty()))
}

fn output(data: &[u8]) -> Result {
    // SAFETY: standard output stays open.
    let fd = unsafe { BorrowedFd::borrow_raw(libc::STDOUT_FILENO) };
    loop_write(fd, data).map_err(|e| log_error_errno!(e, "Failed to write data to standard output"))
}

fn action_get(link: &mut Varlink, args: &Args) -> Result {
    match acquire_imds_key(link, &args.freshness, args.well_known, args.key.as_deref())? {
        None => Err(log_error_synthetic!(Errno::ENOENT, "Key not available.")),
        Some(data) => output(&data),
    }
}

fn action_userdata(link: &mut Varlink, freshness: &Freshness) -> Result {
    match acquire_imds_userdata(link, freshness)? {
        None => Err(log_error_synthetic!(
            Errno::ENOENT,
            "User data not available."
        )),
        Some(data) => output(&data),
    }
}

const USERDATA_PATH: &str = "/run/systemd/imds/userdata";

fn remove_userdata() {
    match unlink(USERDATA_PATH) {
        Ok(()) => log_debug!("Removed '{USERDATA_PATH}'."),
        Err(Errno::ENOENT) => (),
        Err(e) => drop(log_debug_errno!(
            e,
            "Failed to remove '{USERDATA_PATH}', ignoring"
        )),
    }
}

/// Keeps a copy of what was actually applied. systemd-imdsd has one in its cache as well, but that may change.
fn save_userdata(data: &[u8]) {
    let r = write_data_file_atomic_at(
        AT_FDCWD,
        USERDATA_PATH,
        data,
        WriteDataFileFlags::MKDIR_0755,
    );
    match r {
        Ok(()) => log_debug!("Saved userdata to '{USERDATA_PATH}'."),
        Err(e) => drop(log_error_errno!(
            e,
            "Failed to save userdata to '{USERDATA_PATH}'"
        )),
    }
}

fn action_import(link: &mut Varlink, freshness: &Freshness) -> Result {
    let mut ret = import_imds_public_addresses(link, freshness);
    let r = import_as_credential(
        link,
        freshness,
        ImdsWellKnown::Hostname,
        "hostname",
        "firstboot.hostname",
    );
    gather(&mut ret, r);
    let r = import_as_credential(
        link,
        freshness,
        ImdsWellKnown::SshKey,
        "SSH key",
        "ssh.authorized_keys.root",
    );
    gather(&mut ret, r);

    let data = match acquire_imds_userdata(link, freshness) {
        Err(e) => {
            gather(&mut ret, Err(e));
            return ret;
        }
        Ok(None) => {
            log_info!("No IMDS data available, not importing credentials.");
            remove_userdata();
            return ret;
        }
        Ok(Some(data)) => data,
    };

    // It has to be measured before it is used.
    let _ = pcrextend_imds_userdata_now(&data);

    save_userdata(&data);

    if data.contains(&0) {
        log_info!("IMDS user data contains NUL byte, not processing.");
        return ret;
    }

    gather(&mut ret, import_credentials(&data));
    ret
}

fn connect_imdsd() -> Result<Varlink> {
    const ADDRESS: &str = "/run/systemd/io.systemd.InstanceMetadata";
    match Varlink::connect_address(ADDRESS) {
        Err(e) if e == Errno::ENOENT || errno_is_disconnect(e) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Couldn't connect to {ADDRESS}, will try to fork off systemd-imdsd as child now."
            );

            // With enough privileges, and if the firewall mark is not needed, this might just work.
            let (p, _pin_fd) = pin_callout_binary(const_concat!(LIBEXECDIR, "/systemd-imdsd"))
                .map_err(|e| log_error_errno!(e, "Failed to pick up imdsd binary"))?;
            Varlink::connect_exec::<&str>(&p, &[])
                .map_err(|e| log_error_errno!(e, "Failed to connect to imdsd service"))
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to connect to systemd-imdsd")),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    // As a service we provide metrics, and only connect to systemd-imdsd when somebody wants to have them.
    if invocation(InvocationFlags::ALLOW_ACCEPT)
        .map_err(|e| log_error_errno!(e, "Failed to check if invoked in Varlink mode"))?
    {
        return imds_metrics_run().map(|()| 0);
    }

    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let mut link = connect_imdsd()?;
    match args.action {
        Action::Summary => action_summary(&mut link, &args.freshness),
        Action::Get => action_get(&mut link, &args),
        Action::Userdata => action_userdata(&mut link, &args.freshness),
        Action::Import => action_import(&mut link, &args.freshness),
    }
    .map(|()| 0)
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_objects() {
        for (text, found) in [
            ("{}", true),
            (" \n{ \"a\": 1 }", true),
            ("{ a", false),
            ("[]", false),
            ("", false),
            ("#cloud-config", false),
        ] {
            assert_eq!(
                detect_json_object(text.as_bytes()).is_some(),
                found,
                "{text}"
            );
        }
        assert_eq!(detect_json_object(b" \n{}x"), Some(&b"{}x"[..]));
    }

    #[test]
    fn first_error() {
        let mut ret = Ok(());
        gather(&mut ret, Ok(()));
        gather(&mut ret, Err(Errno::EIO));
        gather(&mut ret, Err(Errno::EINVAL));
        gather(&mut ret, Ok(()));
        assert_eq!(ret, Err(Errno::EIO));
    }
}
