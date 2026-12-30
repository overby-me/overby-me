//! systemd-journal-gatewayd: `src/journal-remote/journal-gatewayd.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    suggested: "libcrypto.so.4";
}

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::ExitCode;

use journal_remote::event_util::set_signal_exit;
use journal_remote::http_request::Request;
use journal_remote::http_server::{
    Action, Body, BodyReader, DEFAULT_MEMORY_LIMIT, DaemonOptions, HttpHandler, HttpServer, Peer,
    Read, Response, start_daemon,
};
use journal_remote::microhttpd_util::{check_permissions, mhd_respond, setup_gnutls_logger};
use journal_remote::tls::ServerTls;
use journal_remote::x509;
use sd_basic::config::DOCUMENT_ROOT;
use sd_basic::errno::{errno_of, strerror};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::glob_util::glob_extend;
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::hostname_util::hostname_cleanup;
use sd_basic::id128::{Id128, sd_id128_get_boot, sd_id128_get_machine};
use sd_basic::os_util::{os_release_pretty_name, parse_os_release};
use sd_basic::parse_util::{parse_boolean, safe_atoi64, safe_atou64};
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::socket_address::{Sockaddr, bind};
use sd_basic::socket_util::{setsockopt_int, socket};
use sd_basic::string_util::{WHITESPACE, skip_leading_chars};
use sd_basic::time::{DualTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec, now, parse_sec, usec_add};
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_bus::{Bus, Variant};
use sd_event::{EventLoop, HasEventLoop};
use sd_journal::logs_show::{
    LogId, LogIdType, add_match_boot_id, discover_next_id, journal_browse_prepare, json_escape,
    show_journal_entry,
};
use sd_journal::sd_journal::*;
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION, option, option_long};
use sd_shared::output_mode::{OutputFlags, OutputMode};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::{self, FormatFlags, Map, Value};

const JOURNAL_WAIT_TIMEOUT: Usec = 10 * USEC_PER_SEC;
/// For the length of a range
const JOURNAL_SERVER_MEMORY_MAX: usize = 128 * 1024;
const DEFAULT_PORT: u16 = 19531;

#[derive(Default)]
struct Args {
    key_pem: Option<Vec<u8>>,
    cert_pem: Option<Vec<u8>>,
    trust_pem: Option<Vec<u8>>,
    merge: bool,
    journal_type: JournalFlags,
    directory: Option<String>,
    file: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-journal-gatewayd"],
    abstract_: "Serve journal events over HTTP.",
    man_pages: &["systemd-journal-gatewayd.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    option_long("cert", "CERT.PEM", "Server certificate in PEM format"),
    option_long("key", "KEY.PEM", "Server key in PEM format"),
    option_long(
        "trust",
        "CERT.PEM",
        "Certificate authority certificate in PEM format",
    ),
    option_long("system", "", "Serve system journal"),
    option_long("user", "", "Serve the user journal for the current user"),
    option("m", "merge", "", "Serve all available journals"),
    option("D", "directory", "PATH", "Serve journal files in directory"),
    option_long("file", "PATH", "Serve this journal file"),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

struct Gateway {
    event: EventLoop<Self>,
    http: HttpServer<Self>,
    args: Args,
    exit: bool,
}

impl HasEventLoop for Gateway {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

fn mime_type(mode: OutputMode) -> &'static str {
    match mode {
        OutputMode::Json => "application/json",
        OutputMode::JsonSse => "text/event-stream",
        OutputMode::JsonSeq => "application/json-seq",
        OutputMode::Export => "application/vnd.fdo.journal",
        _ => "text/plain",
    }
}

/// What a request asks for.
struct RequestMeta {
    journal: Journal,
    mode: OutputMode,

    cursor: Option<String>,
    since: Option<Usec>,
    until: Option<Usec>,
    n_skip: i64,
    n_entries: Option<u64>,

    follow: bool,
    discrete: bool,
}

fn open_journal(args: &Args) -> Result<Journal> {
    if let Some(directory) = &args.directory {
        sd_journal_open_directory(directory, args.journal_type)
    } else if !args.file.is_empty() {
        sd_journal_open_files(&args.file, JournalFlags::empty())
    } else {
        let local = if args.merge {
            JournalFlags::empty()
        } else {
            JournalFlags::LOCAL_ONLY
        };
        sd_journal_open(local | args.journal_type)
    }
}

/// Goes through something step by step, each of which writes a piece of text.
trait Steps {
    /// Writes the next piece, or nothing. `None` means that `out` is all there is to do.
    fn next(&mut self, out: &mut Vec<u8>) -> Option<Read>;
}

/// Hands out what the steps have written.
struct Reader<T> {
    steps: T,
    buffer: VecDeque<u8>,
}

impl<T: Steps + 'static> Reader<T> {
    fn body(steps: T) -> Body {
        Body::Reader(Box::new(Self {
            steps,
            buffer: VecDeque::new(),
        }))
    }
}

impl<T: Steps> BodyReader for Reader<T> {
    fn read(&mut self, max: usize) -> Read {
        while self.buffer.is_empty() {
            let mut out = Vec::new();
            if let Some(r) = self.steps.next(&mut out) {
                return r;
            }
            self.buffer = out.into();
        }
        let n = self.buffer.len().min(max);
        Read::Data(self.buffer.drain(..n).collect())
    }
}

/// `request_reader_entries()`
struct Entries {
    m: RequestMeta,
    /// Whether we already are told about new entries.
    watching: bool,
}

impl Entries {
    /// `sd_journal_wait()`, but it is the event loop that waits.
    fn wait(&mut self) -> Result<Read> {
        let j = &mut self.m.journal;
        let fd = sd_journal_get_fd(j)?.as_raw_fd();
        let events = sd_journal_get_events(j)?;
        let timeout = usec_add(now(libc::CLOCK_MONOTONIC), JOURNAL_WAIT_TIMEOUT);
        let until = sd_journal_get_timeout(j)?
            .unwrap_or(USEC_INFINITY)
            .min(timeout);
        Ok(Read::Wait {
            fd,
            events: events as u32,
            until,
        })
    }

    /// `Ok(None)` if there is no such entry yet.
    fn advance(&mut self) -> Result<Option<bool>> {
        let m = &mut self.m;
        let found = if m.n_skip < 0 {
            sd_journal_previous_skip(&mut m.journal, m.n_skip.unsigned_abs() + 1)? > 0
        } else if m.n_skip > 0 {
            let wanted = m.n_skip as u64 + 1;
            let r = sd_journal_next_skip(&mut m.journal, wanted)
                .map_err(|e| log_error_errno!(e, "Failed to skip journal entries"))?;
            // We skipped beyond the end, make sure entries between the cursor and n_skip offset from it are not
            // returned.
            if r < wanted {
                m.n_skip -= r as i64;
            }
            r == wanted
        } else {
            sd_journal_next(&mut m.journal)?
        };
        Ok(if found {
            Some(true)
        } else if m.follow {
            None
        } else {
            Some(false)
        })
    }
}

impl Steps for Entries {
    fn next(&mut self, out: &mut Vec<u8>) -> Option<Read> {
        if self.m.n_entries == Some(0) {
            return Some(Read::End);
        }

        if self.watching
            && let Err(e) = sd_journal_process(&mut self.m.journal)
        {
            log_error_errno!(e, "Couldn't wait for journal event");
            return Some(Read::Error);
        }
        match self.advance() {
            Err(e) => {
                log_error_errno!(e, "Failed to advance journal pointer");
                return Some(Read::Error);
            }
            Ok(Some(false)) => return Some(Read::End),
            Ok(Some(true)) => {}
            Ok(None) => {
                // What came before we asked to be told we have to look for ourselves.
                let first = !std::mem::replace(&mut self.watching, true);
                return match self.wait() {
                    Ok(_) if first => None,
                    Ok(wait) => Some(wait),
                    Err(e) => {
                        log_error_errno!(e, "Couldn't wait for journal event");
                        Some(Read::Error)
                    }
                };
            }
        }

        let m = &mut self.m;
        if m.discrete {
            match sd_journal_test_cursor(&mut m.journal, m.cursor.as_deref().unwrap_or_default()) {
                Ok(true) => {}
                Ok(false) => return Some(Read::End),
                Err(e) => {
                    log_error_errno!(e, "Failed to test cursor");
                    return Some(Read::Error);
                }
            }
        }
        if let Some(until) = m.until {
            match sd_journal_get_realtime_usec(&mut m.journal) {
                Ok(usec) if usec > until => return Some(Read::End),
                Ok(_) => {}
                Err(e) => {
                    log_error_errno!(e, "Failed to determine timestamp");
                    return Some(Read::Error);
                }
            }
        }

        if let Some(n) = &mut m.n_entries {
            *n -= 1;
        }
        m.n_skip = 0;

        let (mut previous_ts, mut previous_boot_id) = (DualTimestamp::NULL, Id128::NULL);
        let r = show_journal_entry(
            out,
            &mut m.journal,
            m.mode,
            0,
            OutputFlags::FULL_WIDTH,
            None,
            None,
            &mut false,
            &mut previous_ts,
            &mut previous_boot_id,
        );
        if let Err(e) = r {
            log_error_errno!(e, "Failed to serialize item");
            return Some(Read::Error);
        }
        None
    }
}

/// `request_reader_fields()`
struct Fields {
    journal: Journal,
    mode: OutputMode,
}

fn output_field(f: &mut Vec<u8>, m: OutputMode, d: &[u8]) -> Result {
    let eq = d.iter().position(|c| *c == b'=').ok_or(Errno::EINVAL)?;
    let (name, value) = (&d[..eq], &d[eq + 1..]);
    if m == OutputMode::Json {
        f.extend_from_slice(b"{ \"");
        f.extend_from_slice(name);
        f.extend_from_slice(b"\" : ");
        json_escape(f, value, OutputFlags::FULL_WIDTH)?;
        f.extend_from_slice(b" }\n");
    } else {
        f.extend_from_slice(value);
        f.push(b'\n');
    }
    Ok(())
}

impl Steps for Fields {
    fn next(&mut self, out: &mut Vec<u8>) -> Option<Read> {
        let d = match sd_journal_enumerate_unique(&mut self.journal) {
            Ok(Some(d)) => d,
            Ok(None) => return Some(Read::End),
            Err(e) => {
                log_error_errno!(e, "Failed to advance field index");
                return Some(Read::Error);
            }
        };
        if let Err(e) = output_field(out, self.mode, &d) {
            log_error_errno!(e, "Failed to serialize item");
            return Some(Read::Error);
        }
        None
    }
}

/// `request_reader_boots()`
struct Boots {
    journal: Journal,
    previous_boot_id: Id128,
    boot_index: i32,
}

fn output_boot(f: &mut Vec<u8>, boot: &LogId, boot_display_index: i32) -> Result {
    let mut o = Map::new();
    o.insert("index".into(), boot_display_index.into());
    o.insert("boot_id".into(), boot.id.to_string().into());
    o.insert("first_entry".into(), boot.first_usec.into());
    o.insert("last_entry".into(), boot.last_usec.into());
    f.extend_from_slice(json::format(&Value::from(o), FormatFlags::SEQ)?.as_bytes());
    Ok(())
}

impl Steps for Boots {
    fn next(&mut self, out: &mut Vec<u8>) -> Option<Read> {
        // We're seeking from tail (newest boot) so advance to older.
        let r = discover_next_id(
            &mut self.journal,
            LogIdType::BootId,
            Id128::NULL,
            None,
            self.previous_boot_id,
            true,
        );
        let boot = match r {
            Ok(Some(boot)) => boot,
            Ok(None) => return Some(Read::End),
            Err(e) => {
                log_error_errno!(e, "Failed to advance boot index");
                return Some(Read::Error);
            }
        };
        if let Err(e) = output_boot(out, &boot, self.boot_index) {
            log_error_errno!(e, "Failed to serialize boot");
            return Some(Read::Error);
        }
        self.previous_boot_id = boot.id;
        self.boot_index -= 1;
        None
    }
}

fn request_parse_accept(request: &Request) -> OutputMode {
    match request.header("Accept").as_deref() {
        Some("application/json") => OutputMode::Json,
        Some("text/event-stream") => OutputMode::JsonSse,
        Some("application/json-seq") => OutputMode::JsonSeq,
        Some("application/vnd.fdo.journal") => OutputMode::Export,
        _ => OutputMode::Short,
    }
}

/// What `Range:` says.
#[derive(Debug, Default, PartialEq, Eq)]
struct Range {
    cursor: Option<String>,
    since: Option<Usec>,
    until: Option<Usec>,
    n_skip: i64,
    n_entries: Option<u64>,
}

impl Range {
    /// `[[SKIP]:]N_ENTRIES`
    fn parse_skip_and_n_entries(&mut self, s: &str) -> Result {
        let n_entries = match s.split_once(':') {
            Some((skip, rest)) => {
                self.n_skip = safe_atoi64(skip)?;
                // The consumer negates it.
                if self.n_skip == i64::MIN {
                    return Err(Errno::ERANGE);
                }
                rest
            }
            None => s,
        };
        if !n_entries.is_empty() {
            let n = safe_atou64(n_entries)?;
            if n == 0 {
                return Err(Errno::EINVAL);
            }
            self.n_entries = Some(n);
        }
        Ok(())
    }

    /// `CURSOR[:[SKIP:]N_ENTRIES]`
    fn parse_entries(&mut self, s: &str) -> Result {
        let cursor = match s.split_once(':') {
            Some((cursor, rest)) => {
                self.parse_skip_and_n_entries(rest)?;
                cursor
            }
            None => s,
        };
        let end = cursor
            .find(|c| WHITESPACE.contains(c))
            .unwrap_or(cursor.len());
        self.cursor = Some(cursor[..end].to_owned()).filter(|c| !c.is_empty());
        Ok(())
    }

    /// `[SINCE]:[UNTIL][:[SKIP:]N_ENTRIES]`
    fn parse_time(&mut self, s: &str) -> Result {
        let (since, rest) = s.split_once(':').ok_or(Errno::EINVAL)?;
        if !since.is_empty() {
            self.since = Some(parse_sec(since)?);
        }
        let until = match rest.split_once(':') {
            Some((until, rest)) => {
                self.parse_skip_and_n_entries(rest)?;
                until
            }
            None => rest,
        };
        if !until.is_empty() {
            let until = parse_sec(until)?;
            if until < self.since.unwrap_or(0) {
                return Err(Errno::EINVAL);
            }
            self.until = Some(until);
        }
        Ok(())
    }

    fn parse(range: Option<&str>) -> Result<Self> {
        let mut r = Self::default();
        let Some(range) = range else { return Ok(r) };
        if range.len() > JOURNAL_SERVER_MEMORY_MAX {
            return Err(Errno::EINVAL);
        }
        if let Some(entries) = range.strip_prefix("entries=") {
            r.parse_entries(skip_leading_chars(entries, WHITESPACE))?;
        } else if let Some(realtime) = range.strip_prefix("realtime=") {
            r.parse_time(skip_leading_chars(realtime, WHITESPACE))?;
        }
        Ok(r)
    }
}

/// An empty value means yes.
fn parse_flag(value: Option<&[u8]>) -> Result<bool> {
    match value {
        None | Some(b"") => Ok(true),
        Some(v) => parse_boolean(&String::from_utf8_lossy(v)),
    }
}

fn request_parse_arguments(m: &mut RequestMeta, request: &Request) -> Result {
    for (key, value) in &request.arguments {
        let value = value.as_deref();
        match &key[..] {
            b"" => return Err(Errno::EINVAL),
            b"follow" => m.follow = parse_flag(value)?,
            b"discrete" => m.discrete = parse_flag(value)?,
            b"boot" => {
                if parse_flag(value)? {
                    add_match_boot_id(&mut m.journal, Id128::NULL)?;
                }
            }
            key => {
                // The value does not have to be UTF-8, which journal_add_match_pair() is not made for.
                sd_journal_add_match(
                    &mut m.journal,
                    &[key, b"=", value.unwrap_or_default()].concat(),
                )?;
            }
        }
    }
    Ok(())
}

fn respond(status: u16, mime_type: &str, body: Body) -> Action {
    Action::Respond(Response {
        status,
        headers: vec![("Content-Type", mime_type.to_owned())],
        body,
    })
}

fn mhd_respond_errno(status: u16, e: Errno, message: &str) -> Action {
    mhd_respond(status, &format!("{message}: {}", strerror(e)))
}

/// Opens the journal for a request, or says why that did not work.
fn open_journal_for_request(args: &Args) -> std::result::Result<Journal, Action> {
    open_journal(args).map_err(|e| mhd_respond_errno(500, e, "Failed to open journal"))
}

fn request_handler_entries(args: &Args, request: &Request) -> std::result::Result<Action, Action> {
    let journal = open_journal_for_request(args)?;
    let bad = |message| mhd_respond(400, message);

    let mode = request_parse_accept(request);
    let range = Range::parse(request.header("Range").as_deref())
        .map_err(|_e| bad("Failed to parse Range header."))?;
    let mut m = RequestMeta {
        journal,
        mode,
        cursor: range.cursor,
        since: range.since,
        until: range.until,
        n_skip: range.n_skip,
        n_entries: range.n_entries,
        follow: false,
        discrete: false,
    };
    request_parse_arguments(&mut m, request).map_err(|_e| bad("Failed to parse URL arguments."))?;

    if m.discrete {
        if m.cursor.is_none() {
            return Err(bad("Discrete seeks require a cursor specification."));
        }
        m.n_entries = Some(1);
    }

    let j = &mut m.journal;
    match (&m.cursor, m.since, m.until) {
        (Some(cursor), _, _) => sd_journal_seek_cursor(j, cursor),
        (_, Some(since), _) => sd_journal_seek_realtime_usec(j, since),
        _ if m.n_skip >= 0 => sd_journal_seek_head(j),
        (_, _, Some(until)) => sd_journal_seek_realtime_usec(j, until),
        _ => sd_journal_seek_tail(j),
    }
    .map_err(|_e| bad("Failed to seek in journal."))?;

    Ok(respond(
        200,
        mime_type(mode),
        Reader::body(Entries { m, watching: false }),
    ))
}

fn request_handler_fields(
    args: &Args,
    request: &Request,
    field: &str,
) -> std::result::Result<Action, Action> {
    let mut journal = open_journal_for_request(args)?;
    let mode = request_parse_accept(request);
    sd_journal_query_unique(&mut journal, field)
        .map_err(|_e| mhd_respond(400, "Failed to query unique fields."))?;

    let mime = mime_type(if mode == OutputMode::Json {
        OutputMode::Json
    } else {
        OutputMode::Short
    });
    Ok(respond(200, mime, Reader::body(Fields { journal, mode })))
}

fn request_handler_redirect(target: &str) -> Action {
    let page = format!(
        "<html><body>Please continue to the <a href=\"{target}\">journal browser</a>.</body></html>"
    );
    Action::Respond(Response {
        status: 301,
        headers: vec![
            ("Content-Type", "text/html".into()),
            ("Location", target.into()),
        ],
        body: Body::Bytes(page.into_bytes()),
    })
}

fn request_handler_file(path: &str, mime_type: &str) -> Action {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            return mhd_respond_errno(404, errno_of(&e), &format!("Failed to open file {path}"));
        }
    };
    match file.metadata() {
        Ok(st) => respond(200, mime_type, Body::File(file, st.len())),
        Err(e) => mhd_respond_errno(500, errno_of(&e), "Failed to stat file"),
    }
}

fn get_virtualization() -> Option<String> {
    let bus = Bus::open_system().ok()?;
    let reply = bus
        .get_property(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "Virtualization",
        )
        .ok()?;
    let v = reply.read::<Variant<String>>().ok()?.0;
    (!v.is_empty()).then_some(v)
}

fn request_handler_machine(args: &Args) -> std::result::Result<Action, Action> {
    let mut journal = open_journal_for_request(args)?;
    let failed = |what: &'static str| {
        move |e| mhd_respond_errno(500, e, &format!("Failed to determine {what}"))
    };

    let mid = sd_id128_get_machine().map_err(failed("machine ID"))?;
    let bid = sd_id128_get_boot().map_err(failed("boot ID"))?;
    let hostname = gethostname_malloc();
    let usage = sd_journal_get_usage(&mut journal).map_err(failed("disk usage"))?;
    let (cutoff_from, cutoff_to) = sd_journal_get_cutoff_realtime_usec(&mut journal)
        .map_err(failed("disk usage"))?
        .unwrap_or((0, 0));
    // Upstream also asks for "NAME=", which no file can have.
    let [pretty_name] = parse_os_release(None, ["PRETTY_NAME"]).unwrap_or_default();
    let v = get_virtualization();

    let json = format!(
        "{{ \"machine_id\" : \"{mid}\",\"boot_id\" : \"{bid}\",\"hostname\" : \"{}\",\"os_pretty_name\" : \"{}\",\
         \"virtualization\" : \"{}\",\"usage\" : \"{usage}\",\"cutoff_from_realtime\" : \"{cutoff_from}\",\
         \"cutoff_to_realtime\" : \"{cutoff_to}\" }}\n",
        hostname_cleanup(&hostname),
        os_release_pretty_name(pretty_name.as_deref(), None),
        v.as_deref().unwrap_or("bare"),
    );
    Ok(respond(
        200,
        "application/json",
        Body::Bytes(json.into_bytes()),
    ))
}

fn request_handler_boots(args: &Args) -> std::result::Result<Action, Action> {
    let mut journal = open_journal_for_request(args)?;
    // seek to newest
    sd_journal_seek_tail(&mut journal)
        .map_err(|e| mhd_respond_errno(500, e, "Failed to seek in journal"))?;
    let boots = Boots {
        journal,
        previous_boot_id: Id128::NULL,
        boot_index: 0,
    };
    Ok(respond(200, "application/json-seq", Reader::body(boots)))
}

impl HttpHandler for Gateway {
    /// Whether this is not the first call.
    type Context = ();

    fn http_server(&mut self) -> &mut HttpServer<Self> {
        &mut self.http
    }

    /// `request_handler()`
    fn http_request(
        &mut self,
        peer: &Peer<'_>,
        request: &Request,
        _: &[u8],
        context: &mut Option<()>,
    ) -> Action {
        if request.method != "GET" {
            return mhd_respond(406, "Unsupported method.");
        }
        if context.replace(()).is_none() {
            return Action::Continue;
        }
        if self.args.trust_pem.is_some()
            && let Err(response) = check_permissions(peer)
        {
            return response;
        }

        let args = &self.args;
        let r = match request.url.as_str() {
            "/" => Ok(request_handler_redirect("/browse")),
            "/entries" => request_handler_entries(args, request),
            "/browse" => Ok(request_handler_file(
                &format!("{DOCUMENT_ROOT}/browse.html"),
                "text/html",
            )),
            "/machine" => request_handler_machine(args),
            "/boots" => request_handler_boots(args),
            url => match url.strip_prefix("/fields/") {
                Some(field) => request_handler_fields(args, request, field),
                None => Ok(mhd_respond(404, "Not found.")),
            },
        };
        r.unwrap_or_else(|response| response)
    }
}

/// False if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>, args: &mut Args) -> Result<bool> {
    use ReadFullFileFlags as F;
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(None).map(|_| false),
            "version" => {
                sd_shared::build::version();
                return Ok(false);
            }
            "cert" | "key" | "trust" => {
                let secret = F::SECURE | F::WARN_WORLD_READABLE;
                let (to, what, file, flags) = match c {
                    "cert" => (
                        &mut args.cert_pem,
                        "Certificate file",
                        "certificate file",
                        F::empty(),
                    ),
                    "key" => (&mut args.key_pem, "Key file", "key file", secret),
                    _ => (
                        &mut args.trust_pem,
                        "CA certificate file",
                        "CA certificate file",
                        F::empty(),
                    ),
                };
                if to.is_some() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "{what} specified twice"
                    ));
                }
                let pem = read_full_file_full(
                    AT_FDCWD,
                    opts.arg(),
                    None,
                    None,
                    flags | F::CONNECT_SOCKET,
                    None,
                )
                .map_err(|e| log_error_errno!(e, "Failed to read {file}"))?;
                *to = Some(pem);
            }
            "system" => args.journal_type |= JournalFlags::SYSTEM,
            "user" => args.journal_type |= JournalFlags::CURRENT_USER,
            "merge" => args.merge = true,
            "directory" => args.directory = Some(opts.arg().into()),
            "file" => glob_extend(&mut args.file, opts.arg(), libc::GLOB_NOCHECK)
                .map_err(|e| log_error_errno!(e, "Failed to add paths"))?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| false),
            // The table has no others.
            _ => return Err(Errno::EINVAL),
        }
    }

    let error = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if !opts.args_os().is_empty() {
        return error("This program does not take arguments.");
    }
    if args.key_pem.is_some() != args.cert_pem.is_some() {
        return error("Certificate and key files must be specified together");
    }
    if args.trust_pem.is_some() && args.key_pem.is_none() {
        return error("CA certificate can only be used with certificate file");
    }
    Ok(true)
}

/// Listens on all addresses of both IPv4 and IPv6.
fn listen_on_default_port() -> Result<OwnedFd> {
    let failed = |what: &str, e: Errno| {
        log_info!("microhttpd: Failed to {what}: {}", strerror(e));
        e
    };
    let flags = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    let fd =
        socket(libc::AF_INET6, flags, 0).map_err(|e| failed("create socket for listening", e))?;
    let _ = setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, 1);
    let _ = setsockopt_int(fd.as_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 0);
    let address = Sockaddr::Inet6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, DEFAULT_PORT, 0, 0));
    bind(fd.as_fd(), &address).map_err(|e| failed(&format!("bind to port {DEFAULT_PORT}"), e))?;
    // SAFETY: takes a descriptor and a number.
    Errno::result(unsafe { libc::listen(fd.as_raw_fd(), libc::SOMAXCONN) })
        .map_err(|e| failed("listen for connections", e))?;
    Ok(fd)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();

    let mut args = Args::default();
    if !parse_argv(argv, &mut args)? {
        return Ok(0);
    }

    journal_browse_prepare();
    setup_gnutls_logger(&[])?;

    let n = sd_listen_fds(true)
        .map_err(|e| log_error_errno!(e, "Failed to determine passed sockets"))?;
    if n > 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Can't listen on more than one socket."
        ));
    }

    let failed = || log_error_synthetic!(Errno::EINVAL, "Failed to start daemon!");
    let tls = match (&args.key_pem, &args.cert_pem) {
        (Some(key), Some(cert)) => {
            x509::available().map_err(|e| log_error_synthetic!(Errno::EOPNOTSUPP, "{e}"))?;
            let tls = ServerTls::new(key, cert, args.trust_pem.as_deref()).map_err(|e| {
                log_info!("microhttpd: Failed to initialize TLS support: {e}");
                failed()
            })?;
            Some(tls)
        }
        _ => None,
    };
    if let Some(key) = &mut args.key_pem {
        // SAFETY: clears a buffer that we own.
        unsafe { libc::explicit_bzero(key.as_mut_ptr().cast(), key.len()) };
    }

    let fd = if n == 1 {
        // SAFETY: passed to us, and taken over once.
        unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START as RawFd) }
    } else {
        listen_on_default_port().map_err(|_e| failed())?
    };

    let event =
        EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    let mut g = Gateway {
        event,
        http: HttpServer::default(),
        args,
        exit: false,
    };
    set_signal_exit(&mut g, &[libc::SIGTERM], |g| g.exit = true)
        .map_err(|e| log_error_errno!(e, "Failed to install SIGTERM handler"))?;
    let options = DaemonOptions {
        tls,
        strict: false,
        memory_limit: DEFAULT_MEMORY_LIMIT,
    };
    start_daemon(&mut g, fd, options).map_err(|_e| failed())?;

    while !g.exit {
        sd_event::run(&mut g, USEC_INFINITY)
            .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests;
