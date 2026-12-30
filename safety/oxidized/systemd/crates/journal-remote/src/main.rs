//! systemd-journal-remote: `src/journal-remote/journal-remote-main.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypto.so.4";
}

mod journal_remote;
mod journal_remote_parse;
mod journal_remote_write;

use std::ffi::{CString, OsString};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

use ::journal_remote::event_util::{set_signal_exit, set_watchdog};
use ::journal_remote::http_request::Request;
use ::journal_remote::http_server::{
    Action, DaemonOptions, HttpHandler, HttpServer, Peer, start_daemon,
};
use ::journal_remote::journal_compression_util::{
    CompressionConfigs, compression_configs_mangle, config_parse_compression,
};
use ::journal_remote::microhttpd_util::{
    check_permissions, mhd_respond, mhd_respond_with_encoding, setup_gnutls_logger,
};
use ::journal_remote::tls::ServerTls;
use ::journal_remote::x509;
use sd_basic::conf_parser::{
    ConfigParseFlags, config_item_perf_lookup, config_parse, config_parse_bool, config_parse_enum,
    config_parse_iec_uint64, config_parse_path, config_parse_standard_file_with_dropins,
    config_parse_uint64,
};
use sd_basic::daemon_util::{NOTIFY_STOPPING_MESSAGE, NotifyOnDrop};
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::strerror;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fd_util::{AT_FDCWD, fd_nonblock};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::log::{LOG_DEBUG, LOG_INFO, program_name};
use sd_basic::parse_helpers::config_parse_path_or_ignore;
use sd_basic::parse_util::{parse_size, safe_atoi, safe_atou64, safe_atozu};
use sd_basic::path_util::path_equal;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds, sd_notify};
use sd_basic::socket_address::getpeername_pretty;
use sd_basic::socket_netlink::make_socket_fd;
use sd_basic::stat_util::is_dir;
use sd_basic::string_util::WHITESPACE;
use sd_basic::strv::strv_split_full;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info, log_warning,
    log_warning_errno, log_warning_errno_field,
};
use sd_compress::{Compression, compression_from_string_harder, decompress_blob};
use sd_journal::journal_def::{DATA_SIZE_MAX, ENTRY_FIELD_COUNT_MAX, ENTRY_SIZE_MAX};
use sd_journal::journal_file::{JournalFileFlags, JournalMetrics};
use sd_journal::journal_importer::ImporterFd;
use sd_journal::logs_show::journal_browse_prepare;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::parse_argument::{parse_boolean_argument, parse_path_argument};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

use journal_remote::{
    JournalWriteSplitMode, RemoteServer, is_socket, journal_remote_add_raw_socket,
    journal_remote_add_source,
};
use journal_remote_parse::RemoteSource;

/// Used for the connection memory limit and header parsing cap
const JOURNAL_SERVER_MEMORY_MAX: usize = 128 * 1024;

const PRIV_KEY_FILE: &str = "/etc/ssl/private/journal-remote.pem";
const CERT_FILE: &str = "/etc/ssl/certs/journal-remote.pem";
const TRUST_FILE: &str = "/etc/ssl/ca/trusted.pem";

struct Args {
    url: Option<String>,
    getter: Option<String>,
    listen_raw: Option<String>,
    listen_http: Option<String>,
    listen_https: Option<String>,
    files: Vec<OsString>,
    compress: bool,
    seal: bool,
    /// Descriptors that we got from the service manager
    http_socket: Option<RawFd>,
    https_socket: Option<RawFd>,
    gnutls_log: Vec<String>,

    split_mode: Option<JournalWriteSplitMode>,
    output: Option<String>,

    key: Option<String>,
    cert: Option<String>,
    trust: Option<String>,
    trust_all: bool,

    metrics: JournalMetrics,
    compression: CompressionConfigs,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-journal-remote"],
    abstract_: "Write external journal events to journal files.",
    argspec: &["[{FILE|-}…]"],
    footer: "Note: file descriptors from sd_listen_fds() will be consumed, too.",
    man_pages: &["systemd-journal-remote.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long(
        "url",
        "URL",
        "Read events from systemd-journal-gatewayd at URL",
    ),
    option_long(
        "getter",
        "COMMAND",
        "Read events from the output of COMMAND",
    ),
    option_long("listen-raw", "ADDR", "Listen for connections at ADDR"),
    option_long("listen-http", "ADDR", "Listen for HTTP connections at ADDR"),
    option_long(
        "listen-https",
        "ADDR",
        "Listen for HTTPS connections at ADDR",
    ),
    option_long(
        "key",
        "FILENAME",
        "SSL key in PEM format (default: \"/etc/ssl/private/journal-remote.pem\")",
    ),
    option_long(
        "cert",
        "FILENAME",
        "SSL certificate in PEM format (default: \"/etc/ssl/certs/journal-remote.pem\")",
    ),
    option_long(
        "trust",
        "FILENAME|all",
        "SSL CA certificate or disable checking (default: \"/etc/ssl/ca/trusted.pem\")",
    ),
    option(
        "o",
        "output",
        "FILE|DIR",
        "Write output to FILE or DIR/external-*.journal",
    ),
    option_long("split-mode", "none|host", "How many output files to create"),
    option_long(
        "compress",
        "BOOL",
        "Use compression in the output journal (default: yes)",
    )
    .optional_arg(),
    option_long("seal", "BOOL", "Use event sealing (default: no)").optional_arg(),
    option_long(
        "gnutls-log",
        "CATEGORY,...",
        "Specify a list of gnutls logging categories",
    ),
    option_long("max-use", "BYTES", "Maximum disk space to use"),
    option_long("keep-free", "BYTES", "Minimum disk space to keep free"),
    option_long(
        "max-file-size",
        "BYTES",
        "Maximum size of individual journal files",
    ),
    option_long("max-files", "N", "Maximum number of journal files to keep"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// Returns the end that we read from.
fn spawn_child(argv: &[String]) -> Result<OwnedFd> {
    let (read, write) =
        nix::unistd::pipe().map_err(|e| log_error_errno!(e, "Failed to create pager pipe"))?;

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE;
    let stdio = [libc::STDIN_FILENO, write.as_raw_fd(), libc::STDERR_FILENO];
    if let ForkResult::Child(_) = pidref_safe_fork_full("(remote)", Some(stdio), &mut [], flags)? {
        let args: Vec<CString> = argv
            .iter()
            .filter_map(|a| CString::new(a.as_bytes()).ok())
            .collect();
        let e = match args.first() {
            Some(program) => nix::unistd::execvp(program, &args).unwrap_err(),
            None => Errno::EFAULT,
        };
        log_error_errno!(
            e,
            "Failed to exec child {}",
            argv.first().map_or("", String::as_str)
        );
        // SAFETY: the child must not run what the parent has registered for its exit.
        unsafe { libc::_exit(libc::EXIT_FAILURE) };
    }
    drop(write);

    if let Err(e) = fd_nonblock(read.as_fd(), true) {
        log_warning_errno!(e, "Failed to set child pipe to non-blocking");
    }
    Ok(read)
}

fn spawn_curl(url: &str) -> Result<OwnedFd> {
    let argv = [
        "curl",
        "-HAccept: application/vnd.fdo.journal",
        "--silent",
        "--show-error",
        url,
    ];
    spawn_child(&argv.map(str::to_owned)).map_err(|e| log_error_errno!(e, "Failed to spawn curl"))
}

fn spawn_getter(getter: &str) -> Result<OwnedFd> {
    let words = strv_split_full(getter, Some(WHITESPACE), ExtractFlags::UNQUOTE)
        .map_err(|e| log_error_errno!(e, "Failed to split getter option"))?;
    spawn_child(&words).map_err(|e| log_error_errno!(e, "Failed to spawn getter {getter}"))
}

/// The algorithms that an uploading client may use, the best one first.
#[expect(
    clippy::cast_precision_loss,
    reason = "there are five algorithms at most"
)]
fn build_accept_encoding(compression: &CompressionConfigs) -> Option<String> {
    let step = 1.0 / compression.len() as f32;
    let mut q = 1.0;
    let encodings: Vec<String> = compression
        .keys()
        .map(|c| {
            let s = format!("{c};q={q:.1}");
            q -= step;
            s
        })
        .collect();
    (!encodings.is_empty()).then(|| encodings.join(","))
}

fn process_http_upload(s: &mut RemoteServer, data: &[u8], source: &mut RemoteSource) -> Action {
    if !data.is_empty() {
        let r = if source.compression != Compression::None {
            match decompress_blob(source.compression, data, DATA_SIZE_MAX as usize) {
                Ok(buf) => source.importer.push_data(&buf),
                Err(_) => return mhd_respond(400, "Decompression of received blob failed."),
            }
        } else {
            source.importer.push_data(data)
        };
        if r.is_err() {
            return mhd_respond(503, "Out of memory.");
        }
    }

    let fd = source.fd();
    loop {
        match source.process(s.file_flags, &mut s.event_count) {
            Ok(_) => {}
            Err(Errno::EAGAIN) => break,
            Err(e) => {
                match e {
                    Errno::ENOBUFS => {
                        log_warning_errno_field!(
                            e,
                            "Entry is above the maximum of {DATA_SIZE_MAX}, aborting connection {fd}."
                        );
                    }
                    Errno::E2BIG => {
                        log_warning_errno_field!(
                            e,
                            "Entry with more fields than the maximum of {ENTRY_FIELD_COUNT_MAX}, aborting connection {fd}."
                        );
                    }
                    e => {
                        log_warning_errno!(e, "Failed to process data, aborting connection {fd}");
                    }
                }
                return Action::Close;
            }
        }
    }
    if !data.is_empty() {
        return Action::Continue;
    }

    // The upload is finished
    let remaining = source.importer.bytes_remaining();
    if remaining > 0 {
        log_warning!("Premature EOF byte. {remaining} bytes lost.");
        return mhd_respond(
            417,
            &format!("Premature EOF. {remaining} bytes of trailing data not processed."),
        );
    }
    mhd_respond_with_encoding(202, source.encoding.as_deref(), "OK.")
}

impl HttpHandler for RemoteServer {
    type Context = RemoteSource;

    fn http_server(&mut self) -> &mut HttpServer<Self> {
        &mut self.http
    }

    /// `request_handler()`
    fn http_request(
        &mut self,
        peer: &Peer<'_>,
        request: &Request,
        data: &[u8],
        context: &mut Option<RemoteSource>,
    ) -> Action {
        if let Some(source) = context {
            source.compression = match request.header("Content-Encoding") {
                None => Compression::None,
                Some(header) => match compression_from_string_harder(&header) {
                    Some(c) if c != Compression::None => c,
                    _ => {
                        return mhd_respond(
                            415,
                            &format!("Unsupported Content-Encoding type: {header}"),
                        );
                    }
                },
            };
            return process_http_upload(self, data, source);
        }

        if request.method != "POST" {
            return mhd_respond(406, "Unsupported method.");
        }
        if request.url != "/upload" {
            return mhd_respond(404, "Not found.");
        }
        if request.header("Content-Type").as_deref() != Some("application/vnd.fdo.journal") {
            return mhd_respond(
                415,
                "Content-Type: application/vnd.fdo.journal is required.",
            );
        }

        let mut chunked = false;
        if let Some(header) = request.header("Transfer-Encoding") {
            if !header.eq_ignore_ascii_case("chunked") {
                return mhd_respond(
                    400,
                    &format!("Unsupported Transfer-Encoding type: {header}"),
                );
            }
            chunked = true;
        }

        if let Some(header) = request.header("Content-Length") {
            if chunked {
                return mhd_respond(
                    400,
                    "Content-Length not allowed when Transfer-Encoding type is 'chunked'",
                );
            }
            match safe_atozu(&header) {
                Err(e) => {
                    let e = strerror(e);
                    return mhd_respond(
                        411,
                        &format!("Content-Length: {header} cannot be parsed: {e}"),
                    );
                }
                // When serialized, an entry of maximum size might be slightly larger, so this does not
                // correspond exactly to the limit in journald. Oh well.
                Ok(len) if len as u64 > ENTRY_SIZE_MAX => {
                    return mhd_respond(
                        413,
                        &format!("Payload larger than maximum size of {ENTRY_SIZE_MAX} bytes"),
                    );
                }
                Ok(_) => {}
            }
        }

        let hostname = if self.check_trust {
            match check_permissions(peer) {
                Ok(name) => name,
                Err(response) => return response,
            }
        } else {
            match getpeername_pretty(peer.fd, false) {
                Ok(name) => name,
                Err(_) => return mhd_respond(500, "Cannot check remote hostname."),
            }
        };

        // request_meta()
        let writer = match self.get_writer(&hostname) {
            Ok(w) => w,
            Err(e) => {
                log_warning_errno!(e, "Failed to get writer for source {hostname}");
                return mhd_respond(500, &strerror(e));
            }
        };
        let mut source =
            RemoteSource::new(ImporterFd::Passive(peer.fd.as_raw_fd()), hostname, writer);
        source.encoding = build_accept_encoding(&self.compression);
        log_debug!("Added RemoteSource as connection metadata");
        *context = Some(source);
        Action::Continue
    }
}

fn setup_microhttpd_server(s: &mut RemoteServer, fd: OwnedFd, tls: Option<&ServerTls>) -> Result {
    let raw = fd.as_raw_fd();
    let options = DaemonOptions {
        tls: tls.cloned(),
        strict: true,
        memory_limit: JOURNAL_SERVER_MEMORY_MAX,
    };
    start_daemon(s, fd, options)
        .map_err(|e| log_error_errno!(e, "Failed to add event callback"))?;
    log_debug!(
        "Started HTTP{} daemon on fd:{raw}",
        if tls.is_some() { "S" } else { "" }
    );
    s.active += 1;
    Ok(())
}

fn setup_microhttpd_socket(s: &mut RemoteServer, address: &str, tls: Option<&ServerTls>) -> Result {
    let fd = make_socket_fd(LOG_DEBUG, address, libc::SOCK_STREAM, libc::SOCK_CLOEXEC)?;
    setup_microhttpd_server(s, fd, tls)
}

fn create_remoteserver(args: &Args, tls: Option<&ServerTls>) -> Result<RemoteServer> {
    let mut flags = JournalFileFlags::empty();
    flags.set(JournalFileFlags::COMPRESS, args.compress);
    flags.set(JournalFileFlags::SEAL, args.seal);
    let split_mode = args.split_mode.unwrap_or(JournalWriteSplitMode::Host);
    let mut server = RemoteServer::new(args.output.as_deref(), split_mode, flags, args.metrics)?;
    let s = &mut server;
    s.compression = args.compression.clone();
    s.check_trust = tls.is_some() && !args.trust_all;

    set_signal_exit(s, &[libc::SIGINT, libc::SIGTERM], |s| s.exit = true)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGINT/SIGTERM handlers"))?;

    let n = sd_listen_fds(true).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to read listening file descriptors from environment"
        )
    })?;
    log_debug!("Received {n} descriptors");

    if args
        .http_socket
        .max(args.https_socket)
        .is_some_and(|fd| fd >= SD_LISTEN_FDS_START + n)
    {
        return Err(log_error_synthetic!(
            Errno::EBADFD,
            "Received fewer sockets than expected"
        ));
    }

    for raw in SD_LISTEN_FDS_START..SD_LISTEN_FDS_START + n {
        // SAFETY: passed to us, and each is taken over once.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let r = if is_socket(fd.as_fd(), true) == Ok(true) {
            log_debug!("Received a listening socket (fd:{raw})");
            if Some(raw) == args.http_socket {
                setup_microhttpd_server(s, fd, None)
            } else if Some(raw) == args.https_socket {
                setup_microhttpd_server(s, fd, tls)
            } else {
                journal_remote_add_raw_socket(s, fd)
            }
        } else if is_socket(fd.as_fd(), false) == Ok(true) {
            let hostname = getpeername_pretty(fd.as_fd(), false)
                .map_err(|e| log_error_errno!(e, "Failed to retrieve remote name"))?;
            log_debug!("Received a connection socket (fd:{raw}) from {hostname}");
            journal_remote_add_source(s, fd, &hostname)
        } else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown socket passed on fd:{raw}"
            ));
        };
        r.map_err(|e| log_error_errno!(e, "Failed to register socket (fd:{raw})"))?;
    }

    if let Some(getter) = &args.getter {
        log_info!("Spawning getter {getter}...");
        let fd = spawn_getter(getter)?;
        journal_remote_add_source(s, fd, args.output.as_deref().unwrap_or_default())?;
    }

    if let Some(arg_url) = &args.url {
        let url = if arg_url.contains("/entries") {
            arg_url.clone()
        } else {
            format!("{}/entries", arg_url.strip_suffix('/').unwrap_or(arg_url))
        };
        log_info!("Spawning curl {url}...");
        let fd = spawn_curl(&url)?;

        let hostname = arg_url
            .strip_prefix("https://")
            .or(arg_url.strip_prefix("http://"))
            .unwrap_or(arg_url);
        let hostname = hostname.split(['/', ':']).next().unwrap_or_default();
        journal_remote_add_source(s, fd, hostname)?;
    }

    if let Some(address) = &args.listen_raw {
        log_debug!("Listening on a socket...");
        let fd = make_socket_fd(LOG_INFO, address, libc::SOCK_STREAM, libc::SOCK_CLOEXEC)?;
        journal_remote_add_raw_socket(s, fd)?;
    }
    if let Some(address) = &args.listen_http {
        setup_microhttpd_socket(s, address, None)?;
    }
    if let Some(address) = &args.listen_https {
        setup_microhttpd_socket(s, address, tls)?;
    }

    for file in &args.files {
        let name = file.to_string_lossy();
        let (fd, output_name) = if file == "-" {
            log_debug!("Using standard input as source.");
            // SAFETY: nobody else uses it, or closes it.
            (unsafe { OwnedFd::from_raw_fd(libc::STDIN_FILENO) }, "stdin")
        } else {
            log_debug!("Reading file {name}...");
            let path = CString::new(file.as_bytes()).ok().ok_or(Errno::EINVAL)?;
            let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK;
            // SAFETY: the path ends with a NUL byte.
            let fd = unsafe { libc::open(path.as_ptr(), flags) };
            // SAFETY: the new descriptor is owned by nobody else.
            let fd = Errno::result(fd).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
            (
                fd.map_err(|e| log_error_errno!(e, "Failed to open {name}"))?,
                &name[..],
            )
        };
        journal_remote_add_source(s, fd, output_name)?;
    }

    if s.active == 0 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Zero sources specified"
        ));
    }
    s.open_single_writer()?;
    Ok(server)
}

/// A non-positive number stands for a descriptor, its inverse.
fn negative_fd(spec: &str) -> Option<RawFd> {
    safe_atoi(spec)
        .ok()
        .and_then(i32::checked_neg)
        .filter(|fd| *fd >= 0)
}

sd_basic::config_items! {
    fn config_lookup(a: &mut Args) {
        "Remote.Seal": config_parse_bool => a.seal;
        "Remote.SplitMode": |c, a| {
            config_parse_enum(c, &mut a.split_mode, |s| JournalWriteSplitMode::from_string(s).map(Some))
        };
        "Remote.ServerKeyFile": config_parse_path => a.key;
        "Remote.ServerCertificateFile": config_parse_path => a.cert;
        "Remote.TrustedCertificateFile": config_parse_path_or_ignore => a.trust;
        "Remote.MaxUse": config_parse_iec_uint64 => a.metrics.max_use;
        "Remote.MaxFileSize": config_parse_iec_uint64 => a.metrics.max_size;
        "Remote.MaxFiles": config_parse_uint64 => a.metrics.n_max_files;
        "Remote.KeepFree": config_parse_iec_uint64 => a.metrics.keep_free;
        "Remote.Compression": config_parse_compression => a.compression;
    }
}

fn parse_config(args: &mut Args) -> Result {
    let lookup = config_item_perf_lookup(config_lookup);
    let sections = Some(&["Remote"][..]);

    if let Some(file) = secure_getenv("SYSTEMD_JOURNAL_REMOTE_CONFIG_FILE") {
        if file.is_empty() || path_equal(&file, "/dev/null") {
            return Ok(());
        }
        return config_parse(
            None,
            &file,
            None,
            sections,
            &lookup,
            ConfigParseFlags::WARN,
            args,
        )
        .map(drop);
    }
    config_parse_standard_file_with_dropins(
        "systemd/journal-remote.conf",
        sections,
        &lookup,
        ConfigParseFlags::WARN,
        args,
    )
    .map(drop)
}

/// False if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        let size = |s: &str| {
            parse_size(s, 1024)
                .map_err(|e| log_error_errno_field!(e, "Failed to parse --{c}= value: {s}"))
        };
        match c {
            "help" => return CLI.command_print_help(None).map(|_| false),
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            "url" => args.url = Some(opts.arg().into()),
            "getter" => args.getter = Some(opts.arg().into()),
            "listen-raw" => args.listen_raw = Some(opts.arg().into()),
            "listen-http" | "listen-https" => {
                let (address, socket) = if c == "listen-http" {
                    (&mut args.listen_http, &mut args.http_socket)
                } else {
                    (&mut args.listen_https, &mut args.https_socket)
                };
                if address.is_some() || socket.is_some() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Cannot currently use --{c}= more than once"
                    ));
                }
                match negative_fd(opts.arg()) {
                    Some(fd) => *socket = Some(fd),
                    None => *address = Some(opts.arg().into()),
                }
            }
            "key" => args.key = Some(opts.arg().into()),
            "cert" => args.cert = Some(opts.arg().into()),
            "trust" => args.trust = Some(opts.arg().into()),
            "output" => args.output = parse_path_argument(opts.arg(), false)?,
            "split-mode" => {
                let mode = JournalWriteSplitMode::from_string(opts.arg()).ok_or_else(|| {
                    log_error_errno_field!(Errno::EINVAL, "Invalid split mode: {}", opts.arg())
                })?;
                args.split_mode = Some(mode);
            }
            "compress" => {
                args.compress = parse_boolean_argument("--compress", opts.optional_arg())?
            }
            "seal" => args.seal = parse_boolean_argument("--seal", opts.optional_arg())?,
            "gnutls-log" => {
                let words = strv_split_full(opts.arg(), Some(","), ExtractFlags::empty())
                    .map_err(|e| log_error_errno!(e, "Failed to parse --gnutls-log= argument"))?;
                args.gnutls_log.extend(words);
            }
            "max-use" => args.metrics.max_use = size(opts.arg())?,
            "keep-free" => args.metrics.keep_free = size(opts.arg())?,
            "max-file-size" => args.metrics.max_size = size(opts.arg())?,
            "max-files" => {
                args.metrics.n_max_files = safe_atou64(opts.arg()).inspect_err(|e| {
                    log_error_errno_field!(e, "Failed to parse --max-files= value: {}", opts.arg());
                })?;
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| false),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }
    args.files = opts.args_os().to_vec();

    let error = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    let type_a = args.getter.is_some() || !args.files.is_empty();
    let type_b = args.url.is_some()
        || args.listen_raw.is_some()
        || args.listen_http.is_some()
        || args.listen_https.is_some()
        || sd_listen_fds(false).is_ok_and(|n| n > 0);
    if type_a && type_b {
        return error(
            "Cannot use file input or --getter= with --listen-...= or socket activation.",
        );
    }
    if type_a {
        if args.output.is_none() {
            return error("Option --output= must be specified with file input or --getter=.");
        }
        if args.split_mode == Some(JournalWriteSplitMode::Host) {
            return error("For active sources, only --split-mode=none is allowed.");
        }
        args.split_mode = Some(JournalWriteSplitMode::None);
    }

    let split_mode = *args.split_mode.get_or_insert(JournalWriteSplitMode::Host);
    if let Some(output) = &args.output {
        let directory = is_dir(output, true) == Ok(true);
        match split_mode {
            JournalWriteSplitMode::None if directory => {
                return error("For SplitMode=none, output must be a file.");
            }
            JournalWriteSplitMode::None if !output.ends_with(".journal") => {
                return error("For SplitMode=none, output file name must end with .journal.");
            }
            JournalWriteSplitMode::Host if !directory => {
                return error("For SplitMode=host, output must be a directory.");
            }
            _ => {}
        }
    }

    if matches!(args.trust.as_deref(), Some("-" | "all")) {
        args.trust_all = true;
        args.trust = None;
    }

    let strna = |s: &Option<String>| s.clone().unwrap_or_else(|| "n/a".into());
    log_debug!(
        "Full config: SplitMode={} Key={} Cert={} Trust={}",
        split_mode.as_str(),
        strna(&args.key),
        strna(&args.cert),
        strna(&args.trust)
    );
    Ok(true)
}

fn load_certificates(args: &Args) -> Result<ServerTls> {
    use ReadFullFileFlags as F;
    x509::available().map_err(|e| log_error_synthetic!(Errno::EOPNOTSUPP, "{e}"))?;
    let read = |what: &str, path: &str, flags| {
        read_full_file_full(AT_FDCWD, path, None, None, flags, None)
            .map_err(|e| log_error_errno!(e, "Failed to read {what} file '{path}'"))
    };

    let mut key = read(
        "key from",
        args.key.as_deref().unwrap_or(PRIV_KEY_FILE),
        F::SECURE | F::WARN_WORLD_READABLE | F::CONNECT_SOCKET,
    )?;
    let cert = read(
        "certificate from",
        args.cert.as_deref().unwrap_or(CERT_FILE),
        F::CONNECT_SOCKET,
    )?;
    let trust = if args.trust_all {
        log_info!("Certificate checking disabled.");
        None
    } else {
        Some(read(
            "CA certificate",
            args.trust.as_deref().unwrap_or(TRUST_FILE),
            F::CONNECT_SOCKET,
        )?)
    };

    if (args.listen_raw.is_some() || args.listen_http.is_some()) && trust.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Option --trust= makes all non-HTTPS connections untrusted."
        ));
    }

    let tls = ServerTls::new(&key, &cert, trust.as_deref());
    // SAFETY: clears a buffer that we own.
    unsafe { libc::explicit_bzero(key.as_mut_ptr().cast(), key.len()) };
    tls.map_err(|e| {
        log_info!("microhttpd: Failed to initialize TLS support: {e}");
        log_error_synthetic!(Errno::EINVAL, "Failed to start μhttp daemon")
    })
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args {
        url: None,
        getter: None,
        listen_raw: None,
        listen_http: None,
        listen_https: None,
        files: Vec::new(),
        compress: true,
        seal: false,
        http_socket: None,
        https_socket: None,
        gnutls_log: Vec::new(),
        split_mode: None,
        output: None,
        key: None,
        cert: None,
        trust: None,
        trust_all: false,
        metrics: JournalMetrics::default(),
        compression: CompressionConfigs::new(),
    };
    parse_config(&mut args)?;
    if !parse_argv(argv, &mut args)? {
        return Ok(0);
    }
    compression_configs_mangle(&mut args.compression);

    journal_browse_prepare();

    if args.listen_http.is_some() || args.listen_https.is_some() {
        setup_gnutls_logger(&args.gnutls_log)?;
    }
    let tls = if args.listen_https.is_some() || args.https_socket.is_some() {
        Some(load_certificates(&args)?)
    } else {
        None
    };

    let mut s = create_remoteserver(&args, tls.as_ref())?;

    let watchdog =
        set_watchdog(&mut s).map_err(|e| log_error_errno!(e, "Failed to enable watchdog"))?;
    log_debug!(
        "Watchdog is {}d.",
        if watchdog { "enable" } else { "disable" }
    );
    log_debug!("{} running as pid {}", program_name(), std::process::id());

    let _ = sd_notify(false, sd_basic::daemon_util::NOTIFY_READY_MESSAGE);
    let stopping = NotifyOnDrop(NOTIFY_STOPPING_MESSAGE);

    while s.active > 0 && !s.exit {
        sd_event::run(&mut s, USEC_INFINITY)
            .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    }

    #[expect(
        clippy::mem_forget,
        reason = "a message with more details takes its place"
    )]
    std::mem::forget(stopping);
    let _ = sd_notify(
        false,
        &format!(
            "STOPPING=1\nSTATUS=Shutting down after writing {} entries...",
            s.event_count
        ),
    );
    log_info!("Finishing after writing {} entries", s.event_count);
    s.destroy();
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
