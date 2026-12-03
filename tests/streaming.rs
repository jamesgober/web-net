//! Reply bodies read from a reader: whole, ranged, HEAD, readers that fail
//! or end early, slow readers and slow clients, and clients that leave.

use std::io::{self, Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serve_net::testing::TestConnection;
use serve_net::{ListenerSpec, Server, Workers};
use web_net::{App, Body, Event, EventKind, Events, get};

/// Bytes whose value says where they are, so a misplaced part shows.
fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// One request on a test connection: status, head (lower case), body with
/// its framing removed, and whether the body ended cleanly.
fn send(app: App, raw: &str) -> (u16, String, Vec<u8>, bool) {
    let mut conn = TestConnection::new(app);
    let mut out = Vec::new();
    conn.send_into(format!("{raw}\r\n\r\n").as_bytes(), &mut out);
    let end = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a head");
    let head = String::from_utf8_lossy(&out[..end]).to_ascii_lowercase();
    let status: u16 = head[9..12].parse().unwrap();
    let (body, clean) = unframe(&head, &out[end + 4..]);
    (status, head, body, clean)
}

/// The body after a head: by its declared length (whole when every byte
/// came), chunked, or what is there.
fn unframe(head: &str, rest: &[u8]) -> (Vec<u8>, bool) {
    if head.contains("transfer-encoding: chunked") {
        return dechunk(rest);
    }
    match head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
    {
        Some(len) => (
            rest.to_vec(),
            rest.len() == len.trim().parse::<usize>().unwrap(),
        ),
        None => (rest.to_vec(), true),
    }
}

fn dechunk(mut rest: &[u8]) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    loop {
        let Some(line_end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return (body, false);
        };
        let Ok(size) =
            usize::from_str_radix(std::str::from_utf8(&rest[..line_end]).unwrap_or("x"), 16)
        else {
            return (body, false);
        };
        rest = &rest[line_end + 2..];
        if size == 0 {
            return (body, rest.starts_with(b"\r\n"));
        }
        if rest.len() < size + 2 {
            body.extend_from_slice(&rest[..rest.len().min(size)]);
            return (body, false);
        }
        body.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

#[derive(Default)]
struct Log(Mutex<Vec<(EventKind, &'static str)>>);
impl Events for Log {
    fn event(&self, e: &Event<'_>) {
        self.0.lock().unwrap().push((e.kind, e.code));
    }
}

fn app_with(log: &Arc<Log>, buffer: usize, make: fn() -> Body) -> App {
    App::builder()
        .events(Arc::clone(log))
        .stream_buffer(buffer)
        .route(get("/f", move |cx| {
            cx.stream(200, "application/octet-stream", make())
        }))
        .build()
        .unwrap()
}

const LEN: usize = 300_000;

fn seekable() -> Body {
    Body::from_seekable(Cursor::new(data(LEN)), LEN as u64)
}

fn plain_known() -> Body {
    Body::from_reader(Cursor::new(data(LEN)), Some(LEN as u64))
}

fn plain_unknown() -> Body {
    Body::from_reader(Cursor::new(data(LEN)), None)
}

#[test]
fn test_whole_body_in_parts_through_a_small_buffer() {
    for make in [seekable as fn() -> Body, plain_known, plain_unknown] {
        let log = Arc::new(Log::default());
        let (status, head, body, clean) = send(
            app_with(&log, 4 << 10, make),
            "GET /f HTTP/1.1\r\nHost: localhost",
        );
        assert_eq!(status, 200);
        assert!(head.contains("content-type: application/octet-stream"));
        assert!(clean, "the body ended cleanly");
        assert!(body == data(LEN));
    }
}

#[test]
fn test_known_length_is_declared_unknown_is_chunked() {
    for make in [seekable as fn() -> Body, plain_known] {
        let log = Arc::new(Log::default());
        let (_, head, _, _) = send(
            app_with(&log, 4 << 10, make),
            "GET /f HTTP/1.1\r\nHost: localhost",
        );
        assert!(head.contains("content-length: 300000"), "{head}");
        assert!(!head.contains("transfer-encoding"), "{head}");
    }
    let log = Arc::new(Log::default());
    let (_, head, _, _) = send(
        app_with(&log, 4 << 10, plain_unknown),
        "GET /f HTTP/1.1\r\nHost: localhost",
    );
    assert!(head.contains("transfer-encoding: chunked"), "{head}");
    assert!(!head.contains("content-length"), "{head}");
}

#[test]
fn test_head_sends_fields_only() {
    let log = Arc::new(Log::default());
    let (status, head, body, _) = send(
        app_with(&log, 4 << 10, seekable),
        "HEAD /f HTTP/1.1\r\nHost: localhost",
    );
    assert_eq!(status, 200);
    assert!(head.contains("accept-ranges: bytes"));
    assert!(head.contains("content-length: 300000"), "{head}");
    assert!(body.is_empty());
}

#[test]
fn test_one_range_and_its_edges() {
    let log = Arc::new(Log::default());
    let all = data(LEN);
    let (status, head, body, clean) = send(
        app_with(&log, 4 << 10, seekable),
        "GET /f HTTP/1.1\r\nHost: localhost\r\nRange: bytes=100000-199999",
    );
    assert_eq!(status, 206);
    assert!(
        head.contains("content-range: bytes 100000-199999/300000"),
        "{head}"
    );
    assert!(head.contains("content-length: 100000"), "{head}");
    assert!(clean && body == all[100_000..200_000]);

    let (status, _, body, _) = send(
        app_with(&log, 4 << 10, seekable),
        "GET /f HTTP/1.1\r\nHost: localhost\r\nRange: bytes=-10",
    );
    assert_eq!(status, 206);
    assert!(body == all[LEN - 10..]);

    let (status, head, body, _) = send(
        app_with(&log, 4 << 10, seekable),
        "GET /f HTTP/1.1\r\nHost: localhost\r\nRange: bytes=400000-",
    );
    assert_eq!(status, 416);
    assert!(head.contains("content-range: bytes */300000"));
    assert!(body.is_empty());

    // A plain reader cannot seek: the whole body.
    let (status, head, _, _) = send(
        app_with(&log, 4 << 10, plain_known),
        "GET /f HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-9",
    );
    assert_eq!(status, 200);
    assert!(!head.contains("accept-ranges"));
}

#[test]
fn test_if_range_holds_only_for_the_handlers_tag() {
    let app = || {
        App::builder()
            .route(get("/f", |cx| {
                cx.set_header("etag", "\"v7\"");
                cx.stream(200, "text/plain", seekable())
            }))
            .build()
            .unwrap()
    };
    let (status, _, body, _) = send(
        app(),
        "GET /f HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-9\r\nIf-Range: \"v7\"",
    );
    assert_eq!((status, body.len()), (206, 10));
    let (status, _, body, _) = send(
        app(),
        "GET /f HTTP/1.1\r\nHost: localhost\r\nRange: bytes=0-9\r\nIf-Range: \"v6\"",
    );
    assert_eq!((status, body.len()), (200, LEN));
}

/// Gives `good` bytes, then fails.
struct Failing {
    good: usize,
}
impl Read for Failing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.good == 0 {
            return Err(io::Error::other("the disk went away"));
        }
        let n = buf.len().min(self.good);
        buf[..n].fill(b'a');
        self.good -= n;
        Ok(n)
    }
}

#[test]
fn test_read_error_at_once_is_a_500_page() {
    let log = Arc::new(Log::default());
    let app = App::builder()
        .events(Arc::clone(&log))
        .route(get("/f", |cx| {
            cx.stream(
                200,
                "text/plain",
                Body::from_reader(Failing { good: 0 }, None),
            )
        }))
        .build()
        .unwrap();
    let (status, head, body, _) = send(app, "GET /f HTTP/1.1\r\nHost: localhost");
    assert_eq!(status, 500);
    assert!(head.contains("text/html"));
    assert!(String::from_utf8_lossy(&body).contains("Reference:"));
    assert!(
        log.0
            .lock()
            .unwrap()
            .contains(&(EventKind::Failed, "body.read"))
    );
}

#[test]
fn test_read_error_mid_body_ends_the_connection_and_is_reported() {
    let log = Arc::new(Log::default());
    let app = App::builder()
        .events(Arc::clone(&log))
        .stream_buffer(4 << 10)
        .route(get("/f", |cx| {
            cx.stream(
                200,
                "text/plain",
                Body::from_reader(Failing { good: 20_000 }, None),
            )
        }))
        .build()
        .unwrap();
    let (status, _, body, clean) = send(app, "GET /f HTTP/1.1\r\nHost: localhost");
    assert_eq!(status, 200, "the head had left");
    assert!(!clean, "a failed body never ends cleanly");
    assert_eq!(body.len(), 20_000);
    assert!(
        log.0
            .lock()
            .unwrap()
            .contains(&(EventKind::Failed, "body.read"))
    );
}

#[test]
fn test_reader_shorter_than_promised_ends_the_connection() {
    let log = Arc::new(Log::default());
    let app = App::builder()
        .events(Arc::clone(&log))
        .stream_buffer(4 << 10)
        .route(get("/f", |cx| {
            cx.stream(
                200,
                "text/plain",
                Body::from_reader(Cursor::new(vec![b'z'; 9_000]), Some(50_000)),
            )
        }))
        .build()
        .unwrap();
    let (_, _, body, clean) = send(app, "GET /f HTTP/1.1\r\nHost: localhost");
    assert!(!clean);
    assert_eq!(body.len(), 9_000);
    assert!(
        log.0
            .lock()
            .unwrap()
            .contains(&(EventKind::Failed, "body.short"))
    );
}

/// Panics after `good` bytes.
struct Panicking {
    good: usize,
}
impl Read for Panicking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        assert!(self.good > 0, "the reader broke");
        let n = buf.len().min(self.good);
        buf[..n].fill(b'p');
        self.good -= n;
        Ok(n)
    }
}

#[test]
fn test_reader_panic_mid_body_ends_the_connection() {
    let log = Arc::new(Log::default());
    let app = App::builder()
        .events(Arc::clone(&log))
        .stream_buffer(4 << 10)
        .route(get("/f", |cx| {
            cx.stream(
                200,
                "text/plain",
                Body::from_reader(Panicking { good: 10_000 }, None),
            )
        }))
        .build()
        .unwrap();
    let (status, _, _, clean) = send(app, "GET /f HTTP/1.1\r\nHost: localhost");
    assert_eq!(status, 200);
    assert!(!clean);
    assert!(
        log.0
            .lock()
            .unwrap()
            .contains(&(EventKind::Panicked, "body.panic"))
    );
}

#[test]
fn test_later_writer_replaces_a_stream() {
    let app = App::builder()
        .route(get("/f", |cx| {
            cx.stream(200, "text/plain", seekable())?;
            cx.text(404, "gone")
        }))
        .build()
        .unwrap();
    let (status, _, body, _) = send(app, "GET /f HTTP/1.1\r\nHost: localhost");
    assert_eq!((status, body), (404, b"gone".to_vec()));
}

#[test]
fn test_stream_buffer_out_of_range_does_not_build() {
    assert!(App::builder().stream_buffer(512).build().is_err());
    assert!(App::builder().stream_buffer(32 << 20).build().is_err());
}

// ---------------------------------------------------------------- sockets

/// A reader that counts what it gave, can sleep per read, and says when it
/// is dropped.
struct Probe {
    left: u64,
    given: Arc<AtomicU64>,
    dropped: Arc<AtomicBool>,
    pause: Duration,
}
impl Read for Probe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        if !self.pause.is_zero() {
            std::thread::sleep(self.pause);
        }
        let n = (buf.len() as u64).min(self.left) as usize;
        buf[..n].fill(b'd');
        self.left -= n as u64;
        self.given.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Relaxed);
    }
}

struct Served {
    given: Arc<AtomicU64>,
    dropped: Arc<AtomicBool>,
    running: serve_net::Running,
    addr: std::net::SocketAddr,
}

fn serve(len: u64, pause: Duration) -> Served {
    let given = Arc::new(AtomicU64::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let (g, d) = (Arc::clone(&given), Arc::clone(&dropped));
    let app = App::builder()
        .route(get("/f", move |cx| {
            let probe = Probe {
                left: len,
                given: Arc::clone(&g),
                dropped: Arc::clone(&d),
                pause,
            };
            cx.stream(
                200,
                "application/octet-stream",
                Body::from_reader(probe, Some(len)),
            )
        }))
        .build()
        .unwrap();
    let running = Server::builder()
        .listener(ListenerSpec::tcp("web", "127.0.0.1:0"))
        .workers(Workers::reactor(1))
        .serve(app)
        .unwrap();
    let addr = running.local_addr().unwrap();
    Served {
        given,
        dropped,
        running,
        addr,
    }
}

fn connect(addr: std::net::SocketAddr) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(b"GET /f HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    s
}

#[test]
fn test_slow_reader_still_delivers_everything() {
    let len = 512 << 10;
    let served = serve(len, Duration::from_millis(2));
    let mut s = connect(served.addr);
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    let (body, clean) = unframe(&head, &raw[end + 4..]);
    served.running.drain(Duration::from_secs(2));
    assert!(head.contains(&format!("content-length: {len}")), "{head}");
    assert!(clean);
    assert_eq!(body.len() as u64, len);
}

#[test]
fn test_slow_client_holds_back_the_reader() {
    let len: u64 = 256 << 20;
    let served = serve(len, Duration::ZERO);
    let mut s = connect(served.addr);
    // Read a little, then stop reading for a while.
    let mut got = 0u64;
    let mut buf = vec![0u8; 64 << 10];
    while got < 2 << 20 {
        got += s.read(&mut buf).unwrap() as u64;
    }
    std::thread::sleep(Duration::from_millis(1500));
    let given = served.given.load(Ordering::Relaxed);
    // The reader ran ahead of the client by socket buffers and one part at
    // most, never by the file.
    assert!(
        given < got + (64 << 20),
        "the reader gave {given} bytes while the client took {got}"
    );
    drop(s);
    served.running.drain(Duration::from_secs(2));
}

#[test]
fn test_client_that_leaves_stops_and_drops_the_reader() {
    let served = serve(1 << 30, Duration::ZERO);
    let mut s = connect(served.addr);
    let mut buf = vec![0u8; 64 << 10];
    let mut got = 0;
    while got < 1 << 20 {
        got += s.read(&mut buf).unwrap();
    }
    drop(s);
    let start = Instant::now();
    while !served.dropped.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let given = served.given.load(Ordering::Relaxed);
    served.running.drain(Duration::from_secs(2));
    assert!(
        served.dropped.load(Ordering::Relaxed),
        "the reader was never dropped"
    );
    assert!(given < 1 << 30, "the whole body was read for nobody");
}
