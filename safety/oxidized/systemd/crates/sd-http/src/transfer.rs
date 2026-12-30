//! One download, with the redirects on the way to it: what `curl_multi_perform()` does for a handle.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::rc::Rc;

use sd_basic::log_debug;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec, now};

use crate::codes::{
    CURLE_FILE_COULDNT_READ_FILE, CURLE_OK, CURLE_READ_ERROR, CURLE_URL_MALFORMAT,
    CURLE_WRITE_ERROR, CURLcode, code_of,
};
use crate::http_client::{
    Body, ClientOptions, Pool, Receiver, Request, Response, Url, percent_decode_bytes,
};
use crate::wait::hand_over;

const REDIRECTS_MAX: usize = 30;
const FILE_READ_SIZE: usize = 64 * 1024;

/// What the caller has chosen.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub url: String,
    pub user_agent: String,
    pub custom_request: Option<String>,
    /// Whole lines
    pub headers: Vec<String>,
    pub follow_location: bool,
    /// In upper case, all if it is empty
    pub protocols: Vec<String>,
    pub local_port: u16,
    pub local_port_range: u16,
    /// Gives up if there are fewer bytes in a second, for that many seconds.
    pub low_speed_limit: u64,
    pub low_speed_time: u64,
}

/// What has come, for whoever runs the transfer.
#[derive(Debug)]
pub enum Event {
    /// A line of a header, with the status that it belongs to
    Header(u16, Vec<u8>),
    Data(Vec<u8>),
    Socket(RawFd),
}

/// Where a transfer is.
#[derive(Default)]
pub struct State {
    pub events: RefCell<VecDeque<Event>>,
    /// Somebody did not want an event.
    pub refused: Cell<bool>,
    pub sockets: Cell<bool>,
    pub scheme: Cell<Option<&'static str>>,
    /// Of the last header that somebody has looked at, or of the answer once it is complete
    pub status: Cell<u16>,
    pub received: Cell<u64>,
    pub length: Cell<Option<u64>>,
    pub connecting: Cell<bool>,
    pub follow: Cell<bool>,
    /// Some server has answered with HTTP/1.0.
    pub old: Cell<bool>,
}

impl Receiver for State {
    fn head(&self, status: u16, lines: &[u8]) -> bool {
        if status >= 200 {
            self.received.set(0);
            self.length.set(None);
        }
        if lines.is_empty() {
            // Only the status is good.
            self.events
                .borrow_mut()
                .push_back(Event::Header(status, Vec::new()));
        }
        for line in lines.split_inclusive(|c| *c == b'\n') {
            let (name, value) = line.split_at(line.len().min(15));
            if name.eq_ignore_ascii_case(b"Content-Length:") {
                let value = String::from_utf8_lossy(value);
                self.length.set(value.trim().parse().ok());
            }
            let event = Event::Header(status, line.to_vec());
            self.events.borrow_mut().push_back(event);
        }
        !self.refused.get()
    }

    fn trailer(&self, status: u16, line: &[u8]) -> bool {
        let event = Event::Header(status, line.to_vec());
        self.events.borrow_mut().push_back(event);
        !self.refused.get()
    }

    fn data(&self, data: &[u8]) -> bool {
        if !data.is_empty() {
            self.received.update(|n| n + data.len() as u64);
            let event = Event::Data(data.to_vec());
            self.events.borrow_mut().push_back(event);
        }
        !self.refused.get()
    }

    fn connecting(&self, yes: bool) {
        self.connecting.set(yes);
    }

    fn socket(&self, fd: RawFd) -> bool {
        if self.sockets.get() {
            self.events.borrow_mut().push_back(Event::Socket(fd));
        }
        self.sockets.get()
    }

    fn is_full(&self) -> bool {
        !self.events.borrow().is_empty()
    }

    fn follows(&self) -> bool {
        self.follow.get()
    }

    fn is_old(&self) -> bool {
        self.old.get()
    }
}

impl State {
    /// Waits until somebody has looked at all that there is. False if he did not want it.
    async fn taken(&self) -> bool {
        if self.is_full() {
            hand_over().await;
        }
        !self.refused.get()
    }
}

/// Whether both lead to the same server.
pub(crate) fn same_origin(a: &Url, b: &Url) -> bool {
    a.tls == b.tls && a.port == b.port && a.host.eq_ignore_ascii_case(&b.host)
}

/// Whether it is meant for the first server only.
fn is_private(header: &str) -> bool {
    let name = header.split([':', ';']).next().unwrap_or_default().trim();
    ["Authorization", "Cookie", "Host"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
}

/// The whole transfer. Whoever runs it has to empty the events each time that it waits.
pub async fn transfer(options: Rc<Options>, state: Rc<State>, pool: Rc<Pool>) -> CURLcode {
    let r = match options.url.split_once(':') {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => {
            state.scheme.set(Some("file"));
            file(rest, &options, &state).await
        }
        _ => http(&options, &state, &pool).await,
    };
    let code = match r {
        Ok(()) => CURLE_OK,
        Err((code, message)) => {
            log_debug!("Transfer of {} failed: {message}", options.url);
            code
        }
    };
    if state.taken().await {
        code
    } else {
        CURLE_WRITE_ERROR
    }
}

type Failed = (CURLcode, String);

fn failed(message: String) -> Failed {
    (code_of(&message), message)
}

fn check_protocol(options: &Options, scheme: &str, how: &str) -> Result<(), Failed> {
    let p = &options.protocols;
    if p.is_empty() || p.iter().any(|p| p.eq_ignore_ascii_case(scheme)) {
        return Ok(());
    }
    Err(failed(format!("Protocol \"{scheme}\" disabled{how}")))
}

async fn http(options: &Options, state: &State, pool: &Pool) -> Result<(), Failed> {
    state.follow.set(options.follow_location);
    let first = Url::parse(&options.url).map_err(failed)?.with_clean_path();
    let mut url = first.clone();
    let mut method = options.custom_request.as_deref().unwrap_or("GET");
    let client = ClientOptions {
        user_agent: options.user_agent.clone(),
        tls: Default::default(),
        timeout: sd_basic::time::USEC_INFINITY,
    };
    for n in 0.. {
        let scheme = if url.tls { "https" } else { "http" };
        let how = if n > 0 { " in redirect" } else { "" };
        check_protocol(options, scheme, how)?;
        state.scheme.set(Some(scheme));

        // A server that we were sent to must not learn what is meant for the first one.
        let trusted = same_origin(&first, &url);
        if trusted && url.credentials.is_none() {
            url.credentials.clone_from(&first.credentials);
        }
        let headers: Vec<String> = options
            .headers
            .iter()
            .filter(|h| trusted || !is_private(h))
            .cloned()
            .collect();
        let request = Request {
            options: &client,
            pool,
            method,
            url: &url,
            headers: &headers,
            local_port: (options.local_port, options.local_port_range),
            system_trust: true,
        };
        let answer = request
            .perform(&mut Body::Get(state))
            .await
            .map_err(failed)?;
        state.old.set(state.old.get() || answer.is_old());
        let Some(next) = next_url(options, &url, &answer)? else {
            return Ok(());
        };
        if n == REDIRECTS_MAX {
            return Err(failed(format!(
                "Maximum ({REDIRECTS_MAX}) redirects followed"
            )));
        }
        log_debug!(
            "Issue another request to this URL: {}",
            next.without_credentials()
        );
        if answer.status == 303 && options.custom_request.is_some() {
            method = options.custom_request.as_deref().unwrap_or("GET");
        }
        url = next;
    }
    Ok(())
}

/// Where the answer sends us, if anywhere.
fn next_url(options: &Options, url: &Url, answer: &Response) -> Result<Option<Url>, Failed> {
    let Some(location) = answer.location().filter(|_| options.follow_location) else {
        return Ok(None);
    };
    url.join(location).map(Some).map_err(|e| {
        let e = e.trim_start_matches("URL rejected: ");
        // Files of this computer are none of the server's business, whatever the first URL may be.
        if e.starts_with("Unsupported") {
            let scheme = location.split(':').next().unwrap_or_default();
            return failed(format!("Protocol \"{scheme}\" disabled in redirect"));
        }
        failed(format!("The redirect target URL could not be parsed: {e}"))
    })
}

/// The path in a URL. `rest` is what is behind the colon.
pub(crate) fn file_path(rest: &str) -> Result<Vec<u8>, Failed> {
    let malformed = || (CURLE_URL_MALFORMAT, format!("Bad file:// URL: file:{rest}"));
    // Only this computer has files for us.
    let path = match rest.strip_prefix("//") {
        Some(p) if p.starts_with('/') => p,
        Some(p) => ["localhost", "127.0.0.1"]
            .iter()
            .find_map(|h| p.strip_prefix(h).filter(|p| p.starts_with('/')))
            .ok_or_else(malformed)?,
        None if rest.starts_with('/') => rest,
        None => return Err(malformed()),
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let path = percent_decode_bytes(path);
    if path.contains(&0) {
        return Err(malformed());
    }
    Ok(path)
}

/// `file.c`
async fn file(rest: &str, options: &Options, state: &State) -> Result<(), Failed> {
    check_protocol(options, "file", "")?;
    let path = OsString::from_vec(file_path(rest)?);
    let could_not = |_e| {
        let message = format!("Could not open file {}", path.display());
        (CURLE_FILE_COULDNT_READ_FILE, message)
    };
    let mut file = File::open(&path).map_err(could_not)?;
    let read_error = |e: std::io::Error| (CURLE_READ_ERROR, format!("Failed to read: {e}"));
    let st = file.metadata().map_err(read_error)?;

    let refused = || (CURLE_WRITE_ERROR, "Nobody wants it".to_owned());
    let size = (!st.is_dir()).then_some(st.len());
    let mut head = String::new();
    if let Some(size) = size {
        head = format!("Content-Length: {size}\r\nAccept-ranges: bytes\r\n");
    }
    head += &format!("Last-Modified: {}\r\n\r\n", http_date(st.mtime()));
    if !state.head(0, head.as_bytes()) || !state.taken().await {
        return Err(refused());
    }
    state.length.set(size);

    if st.is_dir() {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&path).map_err(read_error)? {
            let name = entry.map_err(read_error)?.file_name();
            let name = name.as_encoded_bytes();
            if !name.starts_with(b".") {
                names.extend_from_slice(name);
                names.push(b'\n');
            }
        }
        state.data(&names);
        return Ok(());
    }

    // As much as there was at the beginning, but to the end of files in /proc and the like, which do not know their size.
    let mut left = size.filter(|s| *s > 0).unwrap_or(u64::MAX);
    let mut buf = vec![0; FILE_READ_SIZE];
    while left > 0 {
        let max = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        let n = file.read(&mut buf[..max]).map_err(read_error)?;
        if n == 0 {
            break;
        }
        left -= n as u64;
        state.data(&buf[..n]);
        if !state.taken().await {
            return Err(refused());
        }
    }
    Ok(())
}

/// Like `Sun, 06 Nov 1994 08:49:37 GMT`
fn http_date(time: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // SAFETY: all of its fields are numbers, or a pointer that may be NULL.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::gmtime_r(&raw const time, &raw mut tm) };
    let name = |names: &[&'static str], n: i32| {
        usize::try_from(n).ok().and_then(|n| names.get(n).copied())
    };
    format!(
        "{}, {:02} {} {:4} {:02}:{:02}:{:02} GMT",
        name(&DAYS, tm.tm_wday).unwrap_or_default(),
        tm.tm_mday,
        name(&MONTHS, tm.tm_mon).unwrap_or_default(),
        i64::from(tm.tm_year) + 1900,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// `pgrs_speedcheck()`: how much has come in the last seconds, and for how long that was too little.
#[derive(Debug)]
pub struct SpeedCheck {
    start: Usec,
    /// Time and bytes, one for each second
    records: VecDeque<(Usec, u64)>,
    slow_since: Option<Usec>,
}

impl SpeedCheck {
    /// Five seconds, and the one that they begin with
    const RECORDS: usize = 6;

    /// Nothing before now counts.
    pub fn new() -> Self {
        Self {
            start: now(libc::CLOCK_MONOTONIC),
            records: VecDeque::new(),
            slow_since: None,
        }
    }

    /// Whether to give up. To be called once in a second.
    pub fn is_too_slow(&mut self, t: Usec, received: u64, options: &Options) -> bool {
        if options.low_speed_limit == 0 || options.low_speed_time == 0 {
            return false;
        }
        let last = self.records.back().map_or(self.start, |(t, _)| *t);
        if self.records.is_empty() || t.saturating_sub(last) >= USEC_PER_SEC {
            if self.records.len() == Self::RECORDS {
                self.records.pop_front();
            }
            self.records.push_back((t, received));
        }
        let (Some(first), Some(last)) = (self.records.front(), self.records.back()) else {
            return false;
        };
        let (duration, amount) = if self.records.len() > 1 {
            // A redirect begins to count anew.
            (last.0 - first.0, last.1.saturating_sub(first.1))
        } else {
            (t.saturating_sub(self.start), received)
        };
        let speed = amount.saturating_mul(USEC_PER_SEC) / duration.max(1);
        if speed >= options.low_speed_limit {
            self.slow_since = None;
            return false;
        }
        let since = *self.slow_since.get_or_insert(t);
        t.saturating_sub(since) / USEC_PER_MSEC >= options.low_speed_time * 1000
    }
}

#[cfg(test)]
#[path = "tests/transfer.rs"]
mod tests;
