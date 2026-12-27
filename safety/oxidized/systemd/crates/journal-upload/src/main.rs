//! systemd-journal-upload: `src/journal-remote/journal-upload.c`

sd_basic::link_shared_library!();

mod journal_upload_journal;

use std::ffi::{CString, OsStr, OsString};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;
use std::rc::Rc;

use journal_remote::event_util::{sd_watchdog_enabled, set_signal_exit, set_watchdog};
use journal_remote::http_client::{Client, ClientOptions, Response, TlsFiles, Upload};
use journal_remote::journal_compression_util::{
    CompressionConfigs, compression_configs_mangle, config_parse_compression,
};
use journal_remote::journal_header_util::{Headers, config_parse_header, header_value_is_valid};
use sd_basic::conf_parser::{
    ConfigParseFlags, ConfigParseStringFlags, config_item_perf_lookup, config_parse_bool,
    config_parse_sec, config_parse_standard_file_with_dropins, config_parse_string,
};
use sd_basic::daemon_util::{NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::env_file::parse_env_file;
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::glob_util::glob_extend;
use sd_basic::log::program_name;
use sd_basic::mkdir::mkdir_parents;
use sd_basic::parse_helpers::config_parse_path_or_ignore;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::tmpfile_util::fopen_temporary;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_warning,
    log_warning_errno,
};
use sd_event::{EventLoop, Fired, HasEventLoop, SourceId};
use sd_journal::compress::{
    Compression, compress_blob, compression_from_string_harder, compression_supported,
    compression_to_string, compressor_finish, compressor_new, compressor_start,
};
use sd_journal::journal_util::journal_open_machine;
use sd_journal::logs_show::journal_browse_prepare;
use sd_journal::sd_journal::*;
use sd_shared::build::PROJECT_VERSION_FULL;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, MACHINE, Opt, VERSION, option, option_long};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

use journal_upload_journal::{EntryState, Field};

const PRIV_KEY_FILE: &str = "/etc/ssl/private/journal-upload.pem";
const CERT_FILE: &str = "/etc/ssl/certs/journal-upload.pem";
const TRUST_FILE: &str = "/etc/ssl/ca/trusted.pem";
const DEFAULT_PORT: u16 = 19532;
const STATE_FILE: &str = "/var/lib/systemd/journal-upload/state";

struct Args {
    url: Option<String>,
    key: Option<String>,
    cert: Option<String>,
    trust: Option<String>,
    directory: Option<String>,
    file: Vec<String>,
    cursor: Option<String>,
    after_cursor: bool,
    journal_type: JournalFlags,
    namespace_flags: JournalFlags,
    machine: Option<String>,
    namespace: Option<String>,
    merge: bool,
    /// `None` for whatever makes sense
    follow: Option<bool>,
    save_state: Option<String>,
    network_timeout_usec: Usec,
    compression: CompressionConfigs,
    headers: Headers,
    force_compression: bool,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-journal-upload"],
    abstract_: "Upload journal events to a remote server.",
    argspec: &["[-u URL] [{FILE|-}…]"],
    man_pages: &["systemd-journal-upload.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option(
        "u",
        "url",
        "URL",
        "Upload to this address (default port 19532)",
    ),
    option_long(
        "key",
        "FILENAME",
        "Specify key in PEM format (default: \"/etc/ssl/private/journal-upload.pem\")",
    ),
    option_long(
        "cert",
        "FILENAME",
        "Specify certificate in PEM format (default: \"/etc/ssl/certs/journal-upload.pem\")",
    ),
    option_long(
        "trust",
        "FILENAME|all",
        "Specify CA certificate or disable checking (default: \"/etc/ssl/ca/trusted.pem\")",
    ),
    option_long("system", "", "Use the system journal"),
    option_long("user", "", "Use the user journal for the current user"),
    option("m", "merge", "", "Use all available journals"),
    MACHINE,
    option_long("namespace", "NAMESPACE", "Use journal files from namespace"),
    option(
        "D",
        "directory",
        "PATH",
        "Use journal files from this directory",
    ),
    option_long("file", "PATH", "Use this journal file"),
    option_long("after-cursor", "CURSOR", "Start after the specified cursor").data(1),
    option_long("cursor", "CURSOR", "Start at the specified cursor"),
    option_long("follow", "BOOL", "Whether to wait for input").optional_arg(),
    option_long(
        "save-state",
        "FILE",
        "Save uploaded cursors (default /var/lib/systemd/journal-upload/state)",
    )
    .optional_arg(),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

/// Where the body of a request comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Fd,
    Journal,
}

struct Uploader {
    event: EventLoop<Self>,
    exit: bool,

    url: String,
    args: Rc<Args>,
    /// Exists from the first upload on.
    client: Option<Client>,
    header: Vec<String>,
    uploading: bool,
    source: Input,

    input_event: Option<SourceId>,
    timeout: Usec,

    /// fd stuff
    input: Option<OwnedFd>,

    /// journal stuff
    journal: Option<Journal>,
    entry_state: EntryState,
    field: Field,

    /// general metrics
    state_file: Option<String>,
    entries_sent: usize,
    last_cursor: Option<String>,
    current_cursor: Option<String>,
    watchdog_timestamp: Usec,
    watchdog_usec: Option<Usec>,
    compression: Option<(Compression, i32)>,
}

impl HasEventLoop for Uploader {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

fn compression_name(c: Compression) -> &'static str {
    compression_to_string(c).unwrap_or("n/a")
}

fn first(configs: &CompressionConfigs) -> Option<(Compression, i32)> {
    configs.first().map(|(c, level)| (*c, *level))
}

/// Upstream's journal-remote decompresses what it gets in one TLS record, thus a chunk has to fit into one.
fn compress_chunks(c: Compression, level: i32, data: &[u8], chunks: &mut Vec<Vec<u8>>) -> Result {
    const CHUNK_SIZE_MAX: usize = 16 * 1024 - 16;
    const SPLIT_MIN: usize = 1024;
    let compressed = match compress_blob(c, data, 2 * data.len() + 1024, level) {
        // These two refuse what is too short to become shorter, up to 8 and 79 bytes. We need it nevertheless,
        // it is the end of a file: for LZ4 as a block without any matches.
        Err(Errno::ENOBUFS) if c == Compression::Lz4 && data.len() < 15 => [
            &(data.len() as u64).to_le_bytes()[..],
            &[(data.len() as u8) << 4],
            data,
        ]
        .concat(),
        Err(Errno::ENOBUFS) if c == Compression::Xz => {
            let mut x = compressor_new(c)?;
            let mut v = compressor_start(&mut x, data)?;
            v.extend(compressor_finish(&mut x)?);
            v
        }
        r => r?,
    };
    if compressed.len() > CHUNK_SIZE_MAX && data.len() > SPLIT_MIN {
        let (a, b) = data.split_at(data.len() / 2);
        compress_chunks(c, level, a, chunks)?;
        return compress_chunks(c, level, b, chunks);
    }
    chunks.push(compressed);
    Ok(())
}

/// The URL to post to: `url` with the protocol, port and path that it may lack.
fn upload_url(url: &str) -> String {
    let (host, proto) = match url.strip_prefix("http://").or(url.strip_prefix("https://")) {
        Some(host) => (host, ""),
        None => (url, "https://"),
    };
    if host.contains(':') {
        format!("{proto}{url}/upload")
    } else {
        format!("{proto}{}:{DEFAULT_PORT}/upload", url.trim_end_matches('/'))
    }
}

impl Uploader {
    /// `setup_uploader()`
    fn new(args: Rc<Args>, url: &str, state_file: Option<&str>) -> Result<Self> {
        let event = EventLoop::new().map_err(|e| log_error_errno!(e, "sd_event_default failed"))?;
        let mut u = Self {
            event,
            exit: false,
            url: upload_url(url),
            client: None,
            header: Vec::new(),
            uploading: false,
            source: Input::Fd,
            input_event: None,
            timeout: 0,
            input: None,
            journal: None,
            entry_state: EntryState::default(),
            field: Field::default(),
            state_file: state_file.map(str::to_owned),
            entries_sent: 0,
            last_cursor: None,
            current_cursor: None,
            watchdog_timestamp: 0,
            watchdog_usec: sd_watchdog_enabled().unwrap_or(None),
            compression: if args.force_compression {
                first(&args.compression)
            } else {
                None
            },
            args,
        };
        set_signal_exit(&mut u, &[libc::SIGINT, libc::SIGTERM], |u| u.exit = true)
            .map_err(|e| log_error_errno!(e, "Failed to install SIGINT/SIGTERM handlers"))?;
        u.load_cursor_state()?;
        Ok(u)
    }

    fn check_cursor_updating(&self) -> Result {
        let Some(state_file) = &self.state_file else {
            return Ok(());
        };
        mkdir_parents(state_file, 0o755).map_err(|e| {
            log_error_errno!(
                e,
                "Cannot create parent directory of state file {state_file}"
            )
        })?;
        let (_, temp_path) = fopen_temporary(state_file)
            .map_err(|e| log_error_errno!(e, "Cannot save state to {state_file}"))?;
        let _ = std::fs::remove_file(temp_path);
        Ok(())
    }

    fn update_cursor_state(&self) -> Result {
        let (Some(state_file), Some(cursor)) = (&self.state_file, &self.last_cursor) else {
            return Ok(());
        };

        let save = || {
            let (mut f, temp_path) = fopen_temporary(state_file)?;
            write!(
                f,
                "# This is private data. Do not parse.\nLAST_CURSOR={cursor}\n"
            )
            .and_then(|()| std::fs::rename(&temp_path, state_file))
            .map_err(|e| {
                let _ = std::fs::remove_file(&temp_path);
                errno_of(&e)
            })
        };
        save().map_err(|e| {
            // Rather upload something twice than start in the wrong place.
            let _ = std::fs::remove_file(state_file);
            log_error_errno!(e, "Failed to save state {state_file}")
        })
    }

    fn load_cursor_state(&mut self) -> Result {
        let Some(state_file) = &self.state_file else {
            return Ok(());
        };
        match parse_env_file(state_file, ["LAST_CURSOR"]) {
            Ok([cursor]) => {
                log_debug!("Last cursor was {}", cursor.as_deref().unwrap_or("n/a"));
                self.last_cursor = cursor;
            }
            Err(Errno::ENOENT) => log_debug!("State file {state_file} is not present."),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to read state file {state_file}"
                ));
            }
        }
        Ok(())
    }

    /// The next upload will be about `source`.
    fn start_upload(&mut self, source: Input) {
        if self.header.is_empty() {
            self.header = [
                "Content-Type: application/vnd.fdo.journal",
                "Transfer-Encoding: chunked",
                "Accept: text/plain",
            ]
            .map(str::to_owned)
            .to_vec();
            if let Some((c, _)) = self.compression {
                self.header
                    .push(format!("Content-Encoding: {}", compression_name(c)));
            }
            for (name, values) in &self.args.headers {
                let joined = values.join(", ");
                if !header_value_is_valid(&joined) {
                    log_warning!("Concatenated header value for {name} is invalid, ignoring");
                    continue;
                }
                self.header.push(format!("{name}: {joined}"));
            }
        }

        if self.client.is_none() {
            let args = &self.args;
            let https = self.url.starts_with("https://");
            let or_default =
                |s: &Option<String>, default: &str| s.clone().unwrap_or_else(|| default.to_owned());

            let client =
                (args.key.as_deref() != Some("-") && (args.key.is_some() || https)).then(|| {
                    (
                        or_default(&args.key, PRIV_KEY_FILE),
                        or_default(&args.cert, CERT_FILE),
                    )
                });
            let trust = if matches!(args.trust.as_deref(), Some("-" | "all")) {
                log_info!("Server certificate verification disabled.");
                None
            } else {
                Some(or_default(&args.trust, TRUST_FILE))
            };
            let timeout = match args.network_timeout_usec {
                USEC_INFINITY => USEC_INFINITY,
                // Whole seconds, of which none means no limit.
                t => Some(t.div_ceil(USEC_PER_SEC) * USEC_PER_SEC)
                    .filter(|t| *t > 0)
                    .unwrap_or(USEC_INFINITY),
            };
            self.client = Some(Client::new(ClientOptions {
                user_agent: format!("systemd-journal-upload {PROJECT_VERSION_FULL}"),
                tls: TlsFiles { client, trust },
                timeout,
            }));
        }

        self.source = source;
        self.uploading = true;
    }

    /// What is sent of `data`, each chunk being compressed for itself.
    fn compress(&self, data: Vec<u8>) -> Upload {
        if data.is_empty() {
            return Upload::End;
        }
        let Some((c, level)) = self.compression else {
            return Upload::Data(data);
        };
        let mut chunks = Vec::new();
        match compress_chunks(c, level, &data, &mut chunks) {
            Ok(()) => Upload::Chunks(chunks),
            Err(e) => {
                let name = compression_name(c);
                log_error_errno!(
                    e,
                    "Failed to compress {} bytes by {name} with level {level}",
                    data.len()
                );
                Upload::Abort
            }
        }
    }

    fn fd_input_callback(&mut self, size: usize) -> Upload {
        let Some(input) = &self.input else {
            return Upload::End;
        };
        let mut buf = vec![0; size];
        // SAFETY: the kernel writes at most `size` bytes.
        let n = unsafe { libc::read(input.as_raw_fd(), buf.as_mut_ptr().cast(), size) };
        match Errno::result(n) {
            Ok(0) => {
                self.uploading = false;
                log_debug!("Reached EOF");
                self.close_fd_input();
                Upload::End
            }
            Ok(n) => {
                log_debug!("fd_input_callback: allowed {size}, read {n}");
                buf.truncate(n as usize);
                self.compress(buf)
            }
            Err(e) => {
                log_error_errno!(e, "Aborting transfer after read error on input");
                Upload::Abort
            }
        }
    }

    fn close_fd_input(&mut self) {
        if self.input.is_some() {
            self.event.drop_source(&mut self.input_event);
            self.input = None;
        }
        self.timeout = 0;
    }

    fn dispatch_fd_input(&mut self, revents: u32) -> Result {
        // What was written before the other end was closed can still be read.
        if revents & libc::EPOLLHUP as u32 != 0 && revents & libc::EPOLLIN as u32 == 0 {
            log_debug!("Received HUP");
            self.close_fd_input();
            return Ok(());
        }
        if revents & libc::EPOLLIN as u32 == 0 {
            log_warning!("Unexpected poll event {revents}.");
            return Err(Errno::EINVAL);
        }
        if self.uploading {
            log_warning!("dispatch_fd_input called when uploading, ignoring.");
            return Ok(());
        }
        self.start_upload(Input::Fd);
        Ok(())
    }

    fn open_file_for_upload(&mut self, filename: &OsStr) -> Result {
        let fd = if filename == "-" {
            libc::STDIN_FILENO
        } else {
            let path = CString::new(filename.as_bytes())
                .ok()
                .ok_or(Errno::EINVAL)?;
            // SAFETY: a valid string.
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY,
                )
            };
            Errno::result(fd)
                .map_err(|e| log_error_errno!(e, "Failed to open {}", filename.to_string_lossy()))?
        };
        // SAFETY: nobody else uses the descriptor, or closes it.
        self.input = Some(unsafe { OwnedFd::from_raw_fd(fd) });

        if self.args.follow == Some(false) {
            self.start_upload(Input::Fd);
            return Ok(());
        }
        let handler = Rc::new(|u: &mut Self, _: SourceId, fired| match fired {
            Fired::Io { revents, .. } => u.dispatch_fd_input(revents),
            _ => Ok(()),
        });
        match self.event.add_io(fd, libc::EPOLLIN as u32, handler) {
            Ok(id) => {
                self.event.set_description(id, "file-input");
                self.input_event = Some(id);
                self.timeout = USEC_INFINITY;
            }
            // Normal files should just be consumed without polling.
            Err(Errno::EPERM) if self.args.follow.is_none() => self.start_upload(Input::Fd),
            Err(e) => return Err(log_error_errno!(e, "Failed to register input event")),
        }
        Ok(())
    }

    fn update_content_encoding_header(&mut self, config: Option<(Compression, i32)>) {
        const PREFIX: &str = "Content-Encoding:";
        if config == self.compression {
            // Already picked the algorithm. Let's shortcut.
            return;
        }
        let position = self.header.iter().position(|h| h.starts_with(PREFIX));
        match (config, position) {
            (Some((c, _)), Some(i)) => self.header[i] = format!("{PREFIX} {}", compression_name(c)),
            (Some((c, _)), None) => self
                .header
                .push(format!("{PREFIX} {}", compression_name(c))),
            (None, Some(i)) => drop(self.header.remove(i)),
            (None, None) => {}
        }
        self.compression = config;
        match config {
            Some((c, level)) => log_debug!(
                "Using compression algorithm {} with compression level {level}.",
                compression_name(c)
            ),
            None => log_debug!("Disabled compression algorithm."),
        }
    }

    fn parse_accept_encoding_header(&mut self, response: &Response) -> Result {
        let configs = &self.args.compression;
        let mut choice = if self.args.force_compression {
            first(configs)
        } else {
            None
        };
        if let Some(header) = response.header("Accept-Encoding") {
            let mut p = Some(header);
            loop {
                let word =
                    extract_first_word(&mut p, Some(","), ExtractFlags::empty()).map_err(|e| {
                        log_warning_errno!(
                            e,
                            "Failed to parse Accept-Encoding header value, ignoring"
                        )
                    })?;
                let Some(word) = word else { break };
                // Cut the quality value waiting.
                let word = word.split(';').next().unwrap_or_default();
                if word == "*" {
                    choice = first(configs);
                    break;
                }
                let c = compression_from_string_harder(word)
                    .filter(|c| *c != Compression::None && compression_supported(*c));
                // The specified algorithm may not be enabled.
                if let Some((c, level)) = c.and_then(|c| configs.get_key_value(&c)) {
                    choice = Some((*c, *level));
                    break;
                }
            }
        }
        self.update_content_encoding_header(choice);
        Ok(())
    }

    fn perform_upload(&mut self) -> Result {
        let Some(mut client) = self.client.take() else {
            return Err(Errno::EINVAL);
        };
        self.watchdog_timestamp = now(libc::CLOCK_MONOTONIC);
        let (url, header) = (self.url.clone(), self.header.clone());
        let r = client.post(&url, &header, &mut |size| match self.source {
            Input::Fd => self.fd_input_callback(size),
            Input::Journal => self.journal_input_callback(size),
        });
        self.client = Some(client);

        let response =
            r.map_err(|e| log_error_synthetic!(Errno::EIO, "Upload to {url} failed: {e}"))?;
        let status = response.status;
        let answer = String::from_utf8_lossy(&response.body).into_owned();
        if !answer.is_empty() {
            log_debug!(
                "The server answers ({} bytes): {answer}",
                response.body.len()
            );
        }
        let answer = if answer.is_empty() { "n/a" } else { &answer };
        if status >= 300 {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Upload to {url} failed with code {status}: {answer}"
            ));
        }

        let _ = self.parse_accept_encoding_header(&response);
        log_debug!("Upload finished successfully with code {status}: {answer}");

        self.last_cursor = self.current_cursor.take();
        self.update_cursor_state()
    }
}

/// `destroy_uploader()`
impl Drop for Uploader {
    fn drop(&mut self) {
        self.close_fd_input();
        self.close_journal_input();
    }
}

sd_basic::config_items! {
    fn config_lookup(a: &mut Args) {
        "Upload.URL": config_parse_string, ConfigParseStringFlags::SAFE.bits() => a.url;
        "Upload.ServerKeyFile": config_parse_path_or_ignore => a.key;
        "Upload.ServerCertificateFile": config_parse_path_or_ignore => a.cert;
        "Upload.TrustedCertificateFile": config_parse_path_or_ignore => a.trust;
        "Upload.NetworkTimeoutSec": config_parse_sec => a.network_timeout_usec;
        "Upload.Header": config_parse_header => a.headers;
        "Upload.Compression": config_parse_compression, /* with levels */ 1 => a.compression;
        "Upload.ForceCompression": config_parse_bool => a.force_compression;
    }
}

fn parse_config(args: &mut Args) -> Result {
    config_parse_standard_file_with_dropins(
        "systemd/journal-upload.conf",
        Some(&["Upload"]),
        &config_item_perf_lookup(config_lookup),
        ConfigParseFlags::WARN,
        args,
    )
    .map(drop)
}

/// The files to upload, `None` if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<Option<Vec<OsString>>> {
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "url" => args.url = Some(opts.arg().into()),
            "key" => args.key = Some(opts.arg().into()),
            "cert" => args.cert = Some(opts.arg().into()),
            "trust" => args.trust = Some(opts.arg().into()),
            "system" => args.journal_type |= JournalFlags::SYSTEM,
            "user" => args.journal_type |= JournalFlags::CURRENT_USER,
            "merge" => args.merge = true,
            "machine" => args.machine = Some(opts.arg().into()),
            "namespace" => {
                (args.namespace_flags, args.namespace) = match opts.arg() {
                    "*" => (JournalFlags::ALL_NAMESPACES, None),
                    "" => (JournalFlags::empty(), None),
                    n => match n.strip_prefix('+') {
                        Some(n) => (JournalFlags::INCLUDE_DEFAULT_NAMESPACE, Some(n.into())),
                        None => (JournalFlags::empty(), Some(n.into())),
                    },
                }
            }
            "directory" => args.directory = Some(opts.arg().into()),
            "file" => glob_extend(&mut args.file, opts.arg(), libc::GLOB_NOCHECK)
                .map_err(|e| log_error_errno!(e, "Failed to add paths"))?,
            "cursor" | "after-cursor" => {
                args.cursor = Some(opts.arg().into());
                args.after_cursor = opts.opt().data != 0;
            }
            "follow" => {
                args.follow = Some(parse_boolean_argument("--follow", opts.optional_arg())?)
            }
            "save-state" => {
                args.save_state = Some(opts.optional_arg().unwrap_or(STATE_FILE).into())
            }
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }

    let error = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if args.url.is_none() {
        return error("Required --url=/-u option missing.");
    }
    if args.key.is_some() != args.cert.is_some() {
        return error("Options --key= and --cert= must be used together.");
    }
    let files = opts.args_os().to_vec();
    let journal = args.directory.is_some()
        || !args.file.is_empty()
        || args.machine.is_some()
        || !args.journal_type.is_empty();
    if !files.is_empty() && journal {
        return error("Input arguments make no sense with journal input.");
    }
    Ok(Some(files))
}

fn open_journal(args: &Args) -> Result<Journal> {
    let (r, what) = if let Some(directory) = &args.directory {
        (
            sd_journal_open_directory(directory, args.journal_type),
            directory.as_str(),
        )
    } else if !args.file.is_empty() {
        (
            sd_journal_open_files(&args.file, JournalFlags::empty()),
            "files",
        )
    } else if let Some(machine) = &args.machine {
        (
            journal_open_machine(machine, JournalFlags::empty()),
            "journal",
        )
    } else {
        let local = if args.merge {
            JournalFlags::empty()
        } else {
            JournalFlags::LOCAL_ONLY
        };
        let flags = local | args.namespace_flags | args.journal_type;
        (
            sd_journal_open_namespace(args.namespace.as_deref(), flags),
            "journal",
        )
    };
    r.map_err(|e| log_error_errno!(e, "Failed to open {what}"))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args {
        url: None,
        key: None,
        cert: None,
        trust: None,
        directory: None,
        file: Vec::new(),
        cursor: None,
        after_cursor: false,
        journal_type: JournalFlags::empty(),
        namespace_flags: JournalFlags::empty(),
        machine: None,
        namespace: None,
        merge: false,
        follow: None,
        save_state: None,
        network_timeout_usec: USEC_INFINITY,
        compression: CompressionConfigs::new(),
        headers: Headers::new(),
        force_compression: false,
    };
    parse_config(&mut args)?;
    let Some(files) = parse_argv(argv, &mut args)? else {
        return Ok(0);
    };
    compression_configs_mangle(&mut args.compression);

    journal_browse_prepare();

    let args = Rc::new(args);
    let mut u = Uploader::new(
        args.clone(),
        args.url.as_deref().unwrap_or_default(),
        args.save_state.as_deref(),
    )?;
    if let Err(e) = set_watchdog(&mut u) {
        log_debug_errno!(e, "Failed to enable watchdog, ignoring");
    }
    u.check_cursor_updating()?;

    log_debug!("{} running as pid {}", program_name(), std::process::id());

    let use_journal = files.is_empty();
    if use_journal {
        let j = open_journal(&args)?;
        let (cursor, after_cursor) = match &args.cursor {
            Some(c) => (Some(c.clone()), args.after_cursor),
            None => (u.last_cursor.clone(), true),
        };
        u.open_journal_for_upload(
            j,
            cursor.as_deref(),
            after_cursor,
            args.follow != Some(false),
        )?;
    }

    let _notify = notify_start(
        "READY=1\nSTATUS=Processing input...",
        NOTIFY_STOPPING_MESSAGE,
    );

    let mut files = files.into_iter();
    while !u.exit {
        if use_journal {
            if u.journal.is_none() {
                return Ok(0);
            }
            u.check_journal_input()?;
        } else if u.input.is_none() {
            let Some(file) = files.next() else {
                return Ok(0);
            };
            log_debug!("Using {} as input.", file.to_string_lossy());
            u.open_file_for_upload(&file)?;
        }

        if u.uploading {
            u.perform_upload()?;
        }

        let timeout = u.timeout;
        sd_event::run(&mut u, timeout)
            .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests;
