//! `src/test/test-curl-util.c`

use std::os::fd::AsFd;

use sd_basic::time::now;
use sd_event::EventLoop;

use super::*;

const N_TRANSFERS: u64 = 4;

/// One transfer: the body, and the result once it is finished.
#[derive(Default)]
struct Context {
    body: Vec<u8>,
    result: Option<CURLcode>,
}

struct App {
    event: EventLoop<Self>,
    exit: Option<i32>,
    contexts: Vec<Context>,
    /// The loop ends when that many transfers are finished.
    remaining: u32,
}

impl HasEventLoop for App {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasCurl for App {
    fn exiting(&mut self) -> bool {
        self.exit.is_some()
    }
}

impl App {
    fn new(remaining: u32) -> Self {
        Self {
            event: EventLoop::new().unwrap(),
            exit: None,
            contexts: Vec::new(),
            remaining,
        }
    }

    fn run(&mut self) {
        while self.exit.is_none() {
            sd_event::run(self, USEC_INFINITY).unwrap();
        }
    }
}

/// None if there is no libcurl here, in which case nothing can be tested.
fn available() -> Option<()> {
    if dlopen_curl(LOG_DEBUG).is_err() {
        eprintln!("libcurl not available, skipping");
        return None;
    }
    Some(())
}

struct TmpUrl(String);

impl TmpUrl {
    fn new(body: &str) -> Self {
        let (fd, path) =
            sd_basic::tmpfile_util::mkostemp_safe("/tmp/test-curl-util.XXXXXX").unwrap();
        sd_basic::io_util::loop_write(fd.as_fd(), body).unwrap();
        Self(path)
    }

    fn url(&self) -> String {
        format!("file://{}", self.0)
    }
}

impl Drop for TmpUrl {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

/// A handle that writes to a new context of `m`, and what is to be called at the end.
fn build_easy(m: &mut App, url: &str) -> (CurlEasy<App>, FinishedHandler<App>) {
    let k = m.contexts.len();
    m.contexts.push(Context::default());
    let easy = curl_glue_make::<App>(url).unwrap();
    easy.set_write_handler(Rc::new(move |m, data| {
        m.contexts[k].body.extend_from_slice(data);
        true
    }))
    .unwrap();
    let on_finished: FinishedHandler<App> = Rc::new(move |m, _, code| {
        m.contexts[k].result = Some(code);
        m.remaining -= 1;
        if m.remaining == 0 {
            m.exit = Some(0);
        }
        Ok(())
    });
    (easy, on_finished)
}

#[test]
fn glue_make() {
    if available().is_none() {
        return;
    }
    let mut m = App::new(0);
    drop(curl_glue_new(&mut m).unwrap());
    curl_glue_make::<App>("file:///dev/null").unwrap();
}

#[test]
fn perform_floating() {
    if available().is_none() {
        return;
    }
    let mut m = App::new(1);
    let g = curl_glue_new(&mut m).unwrap();
    let tmp = TmpUrl::new("hello world");
    let (easy, f) = build_easy(&mut m, &tmp.url());
    curl_glue_perform_async_floating(&mut m, &g, easy, f).unwrap();
    m.run();
    assert_eq!(m.contexts[0].result, Some(CURLE_OK));
    assert_eq!(m.contexts[0].body, b"hello world");
}

#[test]
fn perform_slot() {
    if available().is_none() {
        return;
    }
    let mut m = App::new(1);
    let g = curl_glue_new(&mut m).unwrap();
    let tmp = TmpUrl::new("slot test");
    let (easy, f) = build_easy(&mut m, &tmp.url());
    let slot = curl_glue_perform_async(&mut m, &g, easy, f).unwrap();
    assert!(slot.with_easy(|_| ()).is_some());
    assert!(Rc::ptr_eq(&slot.glue().unwrap().0, &g.0));

    m.run();
    assert_eq!(m.contexts[0].result, Some(CURLE_OK));
    assert_eq!(m.contexts[0].body, b"slot test");

    // It is still there, but disconnected.
    assert!(slot.with_easy(|_| ()).is_none());
    assert!(slot.glue().is_none());
}

#[test]
fn perform_cancel() {
    if available().is_none() {
        return;
    }
    let mut m = App::new(1);
    let g = curl_glue_new(&mut m).unwrap();
    let tmp = TmpUrl::new("payload");
    let (cancelled, f) = build_easy(&mut m, &tmp.url());
    let (sentinel, s) = build_easy(&mut m, &tmp.url());
    let slot = curl_glue_perform_async(&mut m, &g, cancelled, f).unwrap();
    curl_slot_unref(&mut m, Some(slot));
    curl_glue_perform_async_floating(&mut m, &g, sentinel, s).unwrap();
    m.run();
    assert_eq!(m.contexts[1].result, Some(CURLE_OK));
    assert_eq!(m.contexts[0].result, None);
}

#[test]
fn concurrent() {
    if available().is_none() {
        return;
    }
    let mut m = App::new(3);
    let g = curl_glue_new(&mut m).unwrap();
    let bodies = ["alpha", "bravo", "charlie"];
    let tmp = bodies.map(TmpUrl::new);
    for t in &tmp {
        let (easy, f) = build_easy(&mut m, &t.url());
        curl_glue_perform_async_floating(&mut m, &g, easy, f).unwrap();
    }
    m.run();
    assert_eq!(m.remaining, 0);
    for (c, body) in m.contexts.iter().zip(bodies) {
        assert_eq!(c.result, Some(CURLE_OK));
        assert_eq!(c.body, body.as_bytes());
    }
}

/// The timer that starts a transfer must not be subject to the default accuracy of 250 ms.
#[test]
fn glue_start_latency() {
    if available().is_none() {
        return;
    }
    let tmp = TmpUrl::new("latency");
    let start = now(libc::CLOCK_MONOTONIC);
    for _ in 0..N_TRANSFERS {
        let mut m = App::new(1);
        let g = curl_glue_new(&mut m).unwrap();
        let (easy, f) = build_easy(&mut m, &tmp.url());
        curl_glue_perform_async_floating(&mut m, &g, easy, f).unwrap();
        m.run();
        assert_eq!(m.contexts[0].result, Some(CURLE_OK));
        assert_eq!(m.contexts[0].body, b"latency");
    }
    let elapsed = now(libc::CLOCK_MONOTONIC) - start;
    assert!(elapsed < N_TRANSFERS * 125 * USEC_PER_MSEC, "{elapsed}");
}

/// A callback may restart its own transfer, which drops the slot it is called for.
#[test]
fn restart_in_callback() {
    if available().is_none() {
        return;
    }
    let mut m = App::new(1);
    let g = curl_glue_new(&mut m).unwrap();
    let tmp = TmpUrl::new("again");
    let slot = Rc::new(RefCell::new(None));
    let (first, _) = build_easy(&mut m, "file:///there/is/no/such/file");
    let (second, f) = build_easy(&mut m, &tmp.url());
    let (s, glue, next) = (slot.clone(), g.clone(), RefCell::new(Some((second, f))));
    let on_finished: FinishedHandler<App> = Rc::new(move |m, easy, code| {
        assert_eq!(code, CURLE_FILE_COULDNT_READ_FILE);
        assert_eq!(easy.scheme().unwrap().as_deref(), Some("file"));
        curl_slot_unref(m, s.take());
        let (easy, f) = next.take().unwrap();
        *s.borrow_mut() = Some(curl_glue_perform_async(m, &glue, easy, f)?);
        Ok(())
    });
    *slot.borrow_mut() = Some(curl_glue_perform_async(&mut m, &g, first, on_finished).unwrap());
    m.run();
    assert_eq!(m.contexts[1].result, Some(CURLE_OK));
    assert_eq!(m.contexts[1].body, b"again");
    drop(slot.take());
}

#[test]
fn header() {
    let get = |line: &str, field: &str| {
        curl_header_strdup(line.as_bytes(), field).map(|v| String::from_utf8(v).unwrap())
    };
    assert_eq!(
        get("ETag: \"x y\"\r\n", "etag:").as_deref(),
        Some("\"x y\"")
    );
    assert_eq!(get("ETag:\r\n", "ETag:").as_deref(), Some(""));
    assert_eq!(get("ETag", "ETag:"), None);
    assert_eq!(get("ETagX: 5", "ETag:"), None);
    assert_eq!(get("ETag: a\0b", "ETag:"), None);
}

#[test]
fn http_time() {
    if available().is_none() {
        return;
    }
    assert_eq!(
        curl_parse_http_time("Sun, 06 Nov 1994 08:49:37 GMT"),
        Ok(784_111_777 * USEC_PER_SEC)
    );
    assert_eq!(curl_parse_http_time("waldo"), Err(Errno::EINVAL));
}
