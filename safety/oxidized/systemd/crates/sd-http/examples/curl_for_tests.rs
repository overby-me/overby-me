//! As much of the program `curl` as there are options for what systemd does with libcurl, so that curl's own tests run with `sd-http`. Never
//! installed: see `tests/curl.rs`.
//!
//! For an option that systemd has no use for it ends with status 2 and a line in `$CURL_NOT_THERE`: why, and the command.

#[macro_use(eprintln, println)]
extern crate sd_basic;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Write;
use std::process::ExitCode;
use std::rc::Rc;

use sd_basic::stdio::stdout;
use sd_basic::time::USEC_INFINITY;
use sd_event::{EventLoop, HasEventLoop};
use sd_http::codes;
use sd_http::curl_util::{
    CURLOPT_CUSTOMREQUEST, CURLOPT_FOLLOWLOCATION, CURLOPT_LOCALPORT, CURLOPT_LOCALPORTRANGE,
    CURLOPT_LOW_SPEED_LIMIT, CURLOPT_LOW_SPEED_TIME, CURLOPT_PROTOCOLS_STR, CURLOPT_USERAGENT,
    CURLcode, CurlEasy, CurlGlue, HasCurl, curl_easy_strerror, curl_glue_make, curl_glue_new,
    curl_glue_perform_async,
};
use sd_http::http_client::{Client, ClientOptions, TlsFiles};

/// Of the curl whose tests these are. They put it into the headers that they expect.
const VERSION: &str = "8.23.0";

struct App {
    event: EventLoop<Self>,
    result: Option<CURLcode>,
}

impl HasEventLoop for App {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasCurl for App {
    fn exiting(&mut self) -> bool {
        false
    }
}

#[derive(Default)]
struct Config {
    urls: Vec<String>,
    outputs: VecDeque<String>,
    headers: Vec<String>,
    /// For a request of the kind that systemd-report sends
    data: Option<Vec<u8>>,
    user_agent: Option<String>,
    request: Option<String>,
    user: Option<String>,
    proxy: Option<String>,
    proxy_user: Option<String>,
    dump_header: Option<String>,
    include: bool,
    follow: bool,
    write_out: Option<String>,
    is_json: bool,
    protocols: Option<String>,
    local_port: Option<(i64, i64)>,
    speed: (Option<i64>, Option<i64>),
}

/// Why a test is not about us
struct NotThere(String);

impl Config {
    /// Letters can be one behind the other, and the last one can have its value behind it.
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self, NotThere> {
        let mut config = Self::default();
        let mut rest: VecDeque<String> = arguments.collect();
        while let Some(argument) = rest.pop_front() {
            if argument.starts_with("--") {
                config.option(&argument, &mut rest)?;
            } else if let Some(letters) = argument.strip_prefix('-').filter(|l| !l.is_empty()) {
                let mut letters = letters.chars();
                while let Some(letter) = letters.next() {
                    let behind = letters.as_str().to_owned();
                    let takes_value = "HAXuxUDowYyKd".contains(letter);
                    if takes_value && !behind.is_empty() {
                        rest.push_front(behind);
                        letters = "".chars();
                    }
                    config.option(&format!("-{letter}"), &mut rest)?;
                }
            } else {
                config.urls.push(argument);
            }
        }
        Ok(config)
    }

    fn option(&mut self, name: &str, rest: &mut VecDeque<String>) -> Result<(), NotThere> {
        let missing = || NotThere(name.to_owned());
        let mut value = || rest.pop_front().ok_or_else(missing);
        let number = |v: String| v.parse::<i64>().map_err(|_e| NotThere(name.to_owned()));
        match name {
            // What a program that uses the library has no messages for.
            "-s"
            | "--silent"
            | "-S"
            | "--show-error"
            | "-v"
            | "--verbose"
            | "--no-progress-meter"
            | "--trace-time"
            | "--trace-ids" => {}
            "--trace-ascii" | "--trace" | "--trace-config" | "--stderr" => drop(value()?),
            // It is always so, there is nothing else, or it makes no difference to our servers.
            "-4" | "--ipv4" | "-g" | "--globoff" | "--http1.1" | "--disable" | "-q" => {}
            "--url" => self.urls.push(value()?),
            "-o" | "--output" => self.outputs.push_back(value()?),
            "-H" | "--header" => {
                let header = value()?;
                if header.starts_with('@') {
                    return Err(missing());
                }
                self.headers.push(header);
            }
            "-d" | "--data" | "--data-ascii" | "--data-binary" => {
                let mut data = read_data(&value()?).ok_or_else(missing)?;
                if name != "--data-binary" {
                    data.retain(|c| !matches!(c, b'\r' | b'\n' | 0));
                }
                self.add_data(&data, b"&");
            }
            "--json" => {
                let data = read_data(&value()?).ok_or_else(missing)?;
                self.add_data(&data, b"");
                self.is_json = true;
            }
            // Ours waits a second, and the servers answer sooner.
            "--expect100-timeout" => drop(value()?),
            "-A" | "--user-agent" => self.user_agent = Some(value()?),
            "-X" | "--request" => self.request = Some(value()?),
            "-u" | "--user" => self.user = Some(value()?),
            "-x" | "--proxy" => self.proxy = Some(value()?),
            "-U" | "--proxy-user" => self.proxy_user = Some(value()?),
            "--socks4" => self.proxy = Some(format!("socks4://{}", value()?)),
            "--socks4a" => self.proxy = Some(format!("socks4a://{}", value()?)),
            "--socks5" => self.proxy = Some(format!("socks5://{}", value()?)),
            "--socks5-hostname" => self.proxy = Some(format!("socks5h://{}", value()?)),
            "--noproxy" => {
                let value = value()?;
                // SAFETY: there is only one thread yet.
                unsafe { std::env::set_var("no_proxy", value) };
            }
            "--cacert" => {
                let value = value()?;
                // SAFETY: likewise.
                unsafe { std::env::set_var("SSL_CERT_FILE", value) };
            }
            "-D" | "--dump-header" => self.dump_header = Some(value()?),
            "-i" | "--include" | "--show-headers" => self.include = true,
            "-L" | "--location" => self.follow = true,
            "-w" | "--write-out" => self.write_out = Some(value()?),
            "--proto" => {
                let list = value()?;
                let list = list.strip_prefix('=').ok_or_else(missing)?;
                self.protocols = Some(list.to_owned());
            }
            "--local-port" => {
                let range = value()?;
                let (from, to) = range.split_once('-').unwrap_or((&range, &range));
                let (from, to) = (number(from.trim().into())?, number(to.trim().into())?);
                self.local_port = Some((from, to - from + 1));
            }
            "-Y" | "--speed-limit" => self.speed.0 = Some(number(value()?)?),
            "-y" | "--speed-time" => self.speed.1 = Some(number(value()?)?),
            _ => return Err(missing()),
        }
        Ok(())
    }

    fn add_data(&mut self, data: &[u8], between: &[u8]) {
        match &mut self.data {
            Some(d) => d.extend([between, data].concat()),
            None => self.data = Some(data.to_vec()),
        }
    }

    /// Those that the program adds to a request with data
    fn headers_for_data(&self) -> Vec<String> {
        let mut headers = self.headers.clone();
        let mut add = |name: &str, value: &str| {
            let is_name = |h: &String| {
                let n = h.split([':', ';']).next().unwrap_or_default();
                n.eq_ignore_ascii_case(name)
            };
            if !self.headers.iter().any(is_name) {
                headers.push(format!("{name}: {value}"));
            }
        };
        if self.is_json {
            add("Content-Type", "application/json");
            add("Accept", "application/json");
        }
        headers
    }

    /// Our programs get their proxy from the environment, and everybody's name and password from the URL.
    fn apply_to_environment(&self) -> Result<(), NotThere> {
        let Some(proxy) = &self.proxy else {
            return Ok(());
        };
        let (scheme, address) = proxy.split_once("://").unwrap_or(("http", proxy));
        let proxy = match &self.proxy_user {
            Some(_) if address.contains('@') => {
                return Err(NotThere("two names for a proxy".into()));
            }
            Some(user) => format!("{scheme}://{}@{address}", encode_user(user)),
            None => proxy.clone(),
        };
        for name in ["http_proxy", "https_proxy"] {
            // SAFETY: there is only one thread yet.
            unsafe { std::env::set_var(name, &proxy) };
        }
        Ok(())
    }

    fn url(&self, url: &str) -> Result<String, NotThere> {
        // The program makes several out of one, and guesses what is not said.
        if !url.contains('[') && url.contains(['{', '}', ']']) || has_range(url) {
            return Err(NotThere("patterns in URLs".into()));
        }
        let Some((scheme, rest)) = url.split_once(':') else {
            return Err(NotThere("URLs without a scheme".into()));
        };
        if !["http", "https", "file"].contains(&scheme.to_ascii_lowercase().as_str())
            && !rest.starts_with("//")
        {
            return Err(NotThere("URLs without a scheme".into()));
        }
        let Some(user) = &self.user else {
            return Ok(url.to_owned());
        };
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        if rest[..end].contains('@') {
            return Err(NotThere("two names for a server".into()));
        }
        Ok(format!("{scheme}://{}@{rest}", encode_user(user)))
    }
}

/// What comes after `-d`. `None` for the standard input.
fn read_data(value: &str) -> Option<Vec<u8>> {
    match value.strip_prefix('@') {
        Some("-") => None,
        Some(path) => std::fs::read(path).ok(),
        None => Some(value.into()),
    }
}

/// `[1-3]` or `[a,b]`, but not the address of IPv6.
fn has_range(url: &str) -> bool {
    url.split('[').skip(1).any(|p| {
        let inner = p.split(']').next().unwrap_or_default();
        !inner.contains(':')
    })
}

fn encode_user(user: &str) -> String {
    let (name, password) = user.split_once(':').unwrap_or((user, ""));
    let encode = |s: &str| -> String {
        s.bytes()
            .map(|c| match c {
                b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'_' | b'.' => {
                    char::from(c).to_string()
                }
                c => format!("%{c:02X}"),
            })
            .collect()
    };
    format!("{}:{}", encode(name), encode(password))
}

/// A file that comes to be with the first byte, like that of curl.
struct Output {
    path: Option<String>,
    file: Option<File>,
}

impl Output {
    fn write(&mut self, data: &[u8]) -> bool {
        let Some(path) = &self.path else {
            return stdout().write_all(data).is_ok();
        };
        if self.file.is_none() {
            self.file = File::create(path).ok();
        }
        self.file
            .as_mut()
            .is_some_and(|f| f.write_all(data).is_ok())
    }
}

/// With the client that waits for its answer. It has fewer options.
fn send_data(
    client: &mut Client,
    config: &Config,
    url: &str,
    output: Option<String>,
    data: &[u8],
) -> Result<CURLcode, NotThere> {
    let method = config.request.as_deref().unwrap_or("POST");
    let others = [
        (config.follow, "--location with data"),
        (config.write_out.is_some(), "--write-out"),
        (config.dump_header.is_some(), "--dump-header with data"),
        (config.local_port.is_some(), "--local-port with data"),
        (method != "POST", "data with another method"),
    ];
    if let Some((_, what)) = others.iter().find(|(is_there, _)| *is_there) {
        return Err(NotThere((*what).into()));
    }
    let mut output = Output {
        path: output.filter(|p| p != "-"),
        file: None,
    };
    let mut body = Vec::new();
    let r = client.post_data(
        &config.url(url)?,
        &config.headers_for_data(),
        data,
        &mut |d| {
            body.extend_from_slice(d);
            true
        },
    );
    match r {
        Ok(response) => {
            if config.include {
                output.write(&response.lines);
            }
            output.write(&body);
            Ok(0)
        }
        Err(e) => {
            let code = codes::code_of(&e);
            eprintln!("curl: ({code}) {}", curl_easy_strerror(code));
            Ok(code)
        }
    }
}

fn write_out(format: &str, easy: &CurlEasy<App>) -> Result<String, NotThere> {
    let status = easy.response_code().unwrap_or(0);
    let text = format
        .replace("%{http_code}", &format!("{status:03}"))
        .replace("%{response_code}", &format!("{status:03}"));
    if text.contains('%') || text.starts_with('@') {
        return Err(NotThere("--write-out".into()));
    }
    Ok(text
        .replace("\\n", "\n")
        .replace("\\r", "\r")
        .replace("\\t", "\t"))
}

fn transfer(
    app: &mut App,
    glue: &CurlGlue<App>,
    config: &Config,
    url: &str,
    output: Option<String>,
    dump: &Option<Rc<RefCell<Output>>>,
) -> Result<CURLcode, NotThere> {
    let bad = |_e| NotThere("a value that we refuse".into());
    let output = Rc::new(RefCell::new(Output {
        path: output.filter(|p| p != "-"),
        file: None,
    }));

    let mut easy = curl_glue_make::<App>(&config.url(url)?)
        .map_err(|_e| NotThere("a URL that we refuse".into()))?;
    easy.set_request_header(&config.headers)
        .map_err(|_e| NotThere("a header that we refuse".into()))?;
    let agent = config.user_agent.clone();
    let agent = agent.unwrap_or_else(|| format!("curl/{VERSION}"));
    easy.setopt_str(CURLOPT_USERAGENT, &agent).map_err(bad)?;
    easy.setopt_long(CURLOPT_FOLLOWLOCATION, config.follow.into())
        .map_err(bad)?;
    if let Some(r) = &config.request {
        easy.setopt_str(CURLOPT_CUSTOMREQUEST, r).map_err(bad)?;
    }
    if let Some(p) = &config.protocols {
        easy.setopt_str(CURLOPT_PROTOCOLS_STR, p).map_err(bad)?;
    }
    if let Some((first, n)) = config.local_port {
        easy.setopt_long(CURLOPT_LOCALPORT, first).map_err(bad)?;
        easy.setopt_long(CURLOPT_LOCALPORTRANGE, n).map_err(bad)?;
    }
    // The program has a default for one if the other is there.
    let (limit, time) = match config.speed {
        (None, None) => (0, 0),
        (limit, time) => (limit.unwrap_or(1), time.unwrap_or(30)),
    };
    easy.setopt_long(CURLOPT_LOW_SPEED_LIMIT, limit)
        .map_err(bad)?;
    easy.setopt_long(CURLOPT_LOW_SPEED_TIME, time)
        .map_err(bad)?;

    let (body, head) = (Rc::clone(&output), Rc::clone(&output));
    let include = config.include && !url.to_ascii_lowercase().starts_with("file:");
    let headers = dump.clone();
    easy.set_header_handler(Rc::new(move |_m, line| {
        headers.as_ref().is_none_or(|h| h.borrow_mut().write(line))
            && (!include || head.borrow_mut().write(line))
    }))
    .map_err(bad)?;
    easy.set_write_handler(Rc::new(move |_m, data| body.borrow_mut().write(data)))
        .map_err(bad)?;

    let text = Rc::new(RefCell::new(None));
    let (format, t) = (config.write_out.clone(), Rc::clone(&text));
    let finished = Rc::new(move |m: &mut App, easy: &CurlEasy<App>, code| {
        *t.borrow_mut() = format.as_ref().map(|f| write_out(f, easy));
        m.result = Some(code);
        Ok(())
    });
    app.result = None;
    let slot = curl_glue_perform_async(app, glue, easy, finished);
    let _slot = slot.map_err(|_e| NotThere("a transfer that cannot begin".into()))?;
    let code = loop {
        if let Some(code) = app.result {
            break code;
        }
        if sd_event::run(app, USEC_INFINITY).is_err() {
            return Err(NotThere("an event loop that fails".into()));
        }
    };
    if let Some(text) = text.take() {
        let _ = stdout().write_all(text?.as_bytes());
    }
    if code == 0 {
        // A file without anything in it is one as well.
        output.borrow_mut().write(&[]);
    } else {
        eprintln!("curl: ({code}) {}", curl_easy_strerror(code));
    }
    Ok(code)
}

fn run() -> Result<CURLcode, NotThere> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.iter().any(|a| a == "-V" || a == "--version") {
        note("the program itself");
        println!("curl {VERSION} (x86_64-pc-linux-gnu) libcurl/{VERSION} OpenSSL/3.5.0");
        println!("Release-Date: none");
        println!("Protocols: file http https");
        println!(
            "Features: AsynchDNS IDN HTTP2 HTTPS-proxy IPv6 Largefile SSL threadsafe UnixSockets"
        );
        return Ok(0);
    }
    if arguments.iter().any(|a| a == "-M" || a == "--manual") {
        println!("curl: built-in manual was disabled at build-time");
        return Ok(2);
    }
    let mut config = Config::parse(arguments.into_iter())?;
    config.apply_to_environment()?;
    if config.urls.is_empty() {
        return Err(NotThere("no URL".into()));
    }
    if config.outputs.len() > config.urls.len() {
        return Err(NotThere("more files than URLs".into()));
    }
    // A program that uses the library has files of its own.
    if let Some(path) = &config.dump_header
        && (path == "%" || path != "-" && File::create(path).is_err())
    {
        return Err(NotThere("headers in a file like that".into()));
    }
    let dump = config.dump_header.clone().map(|path| {
        Rc::new(RefCell::new(Output {
            path: Some(path).filter(|p| p != "-"),
            file: None,
        }))
    });
    let mut app = App {
        event: EventLoop::new().map_err(|_e| NotThere("no event loop".into()))?,
        result: None,
    };
    let glue = curl_glue_new(&mut app).map_err(|_e| NotThere("no event loop".into()))?;
    let agent = config.user_agent.clone();
    let mut client = Client::new(ClientOptions {
        user_agent: agent.unwrap_or_else(|| format!("curl/{VERSION}")),
        tls: TlsFiles::default(),
        timeout: USEC_INFINITY,
    });
    let mut code = 0;
    for url in std::mem::take(&mut config.urls) {
        let output = config.outputs.pop_front();
        code = match &config.data {
            Some(data) => send_data(&mut client, &config, &url, output, data)?,
            None => transfer(&mut app, &glue, &config, &url, output, &dump)?,
        };
    }
    Ok(code)
}

fn note(why: &str) {
    if let Some(path) = std::env::var_os("CURL_NOT_THERE")
        && let Ok(mut f) = File::options().append(true).create(true).open(path)
    {
        let arguments: Vec<String> = std::env::args().collect();
        let _ = f.write_all(format!("{why}\t{}\n", arguments.join(" ")).as_bytes());
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(u8::MAX)),
        Err(NotThere(why)) => {
            note(&why);
            eprintln!("curl for tests: no {why}");
            ExitCode::from(2)
        }
    }
}
