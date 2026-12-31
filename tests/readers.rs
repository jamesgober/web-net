//! The later parts of large replies are read on the application's reader
//! threads when reads are slow, over real sockets: slow and fast handler
//! readers, static files, a read error after the head, keep-alive after a
//! download, reading on the worker with no readers, and serve-net's
//! in-memory test connections waiting for parts read on reader threads.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serve_net::testing::TestConnection;
use web_net::{App, Assets, Body, DEFAULT_READERS, Event, Events, get};

const PART: usize = 64 << 10;

/// A reader of `len` bytes that notes the thread each read ran on, takes
/// `delay` for each read, and fails at `fail_at` bytes when set.
struct Noting {
    at: usize,
    data: Arc<[u8]>,
    delay: Duration,
    fail_at: Option<usize>,
    threads: Arc<Mutex<Vec<String>>>,
}

impl Read for Noting {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let name = std::thread::current().name().unwrap_or("").to_owned();
        self.threads.lock().unwrap().push(name);
        std::thread::sleep(self.delay);
        if self.fail_at.is_some_and(|f| self.at >= f) {
            return Err(io::Error::other("the disk went away"));
        }
        let n = buf.len().min(self.data.len() - self.at);
        buf[..n].copy_from_slice(&self.data[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

fn expected(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Failures by code.
#[derive(Default)]
struct Codes(Mutex<Vec<&'static str>>);

impl Events for Codes {
    fn event(&self, e: &Event<'_>) {
        self.0.lock().unwrap().push(e.code);
    }
}

/// A slow source: every read takes a few milliseconds.
const SLOW: Duration = Duration::from_millis(3);

fn download_app(
    readers: usize,
    len: usize,
    delay: Duration,
    fail_at: Option<usize>,
    threads: &Arc<Mutex<Vec<String>>>,
    codes: &Arc<Codes>,
) -> App {
    let threads = Arc::clone(threads);
    let data: Arc<[u8]> = expected(len).into();
    App::builder()
        .readers(readers)
        .stream_buffer(PART)
        .events(Arc::clone(codes))
        .route(get("/dl", move |cx| {
            let reader = Noting {
                at: 0,
                data: Arc::clone(&data),
                delay,
                fail_at,
                threads: Arc::clone(&threads),
            };
            cx.stream(
                200,
                "application/octet-stream",
                Body::from_reader(reader, Some(len as u64)),
            )
        }))
        .route(get("/", |cx| cx.text(200, "home")))
        .build()
        .unwrap()
}

/// Sends a GET on `s` and reads the reply: status, declared length, body.
/// The body is what arrived before the declared length or the end.
fn fetch(s: &mut TcpStream, path: &str) -> (u16, usize, Vec<u8>) {
    write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 64 << 10];
    let head_end = loop {
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = s.read(&mut buf).unwrap();
        assert!(n > 0, "the connection closed before the head");
        got.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&got[..head_end]).to_ascii_lowercase();
    let status: u16 = head[9..12].parse().unwrap();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .expect("a declared length")
        .parse()
        .unwrap();
    let mut body = got[head_end + 4..].to_vec();
    while body.len() < len {
        match s.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    (status, len, body)
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

#[test]
fn test_later_parts_of_a_slow_reader_are_read_on_reader_threads() {
    let threads = Arc::new(Mutex::new(Vec::new()));
    let codes = Arc::default();
    let len = 5 * PART + 123;
    let server = download_app(2, len, SLOW, None, &threads, &codes)
        .listen("127.0.0.1:0")
        .unwrap();
    let mut s = connect(server.local_addr().unwrap());
    let (status, declared, body) = fetch(&mut s, "/dl");
    assert_eq!((status, declared), (200, len));
    assert!(body == expected(len), "the body arrived whole and in order");
    // Keep-alive: the connection goes on after the download.
    let (status, _, body) = fetch(&mut s, "/");
    assert_eq!((status, body.as_slice()), (200, &b"home"[..]));
    server.drain(Duration::from_secs(5));

    let threads = threads.lock().unwrap();
    assert!(threads.len() >= 6, "{threads:?}");
    assert_ne!(
        threads[0], "web-net-reader",
        "the first part is read on the worker"
    );
    assert!(
        threads[1..].iter().all(|t| t == "web-net-reader"),
        "later parts are read on reader threads: {threads:?}"
    );
}

#[test]
fn test_a_fast_reader_stays_on_the_worker() {
    let threads = Arc::new(Mutex::new(Vec::new()));
    let codes = Arc::default();
    let len = 8 * PART;
    let server = download_app(2, len, Duration::ZERO, None, &threads, &codes)
        .listen("127.0.0.1:0")
        .unwrap();
    let mut s = connect(server.local_addr().unwrap());
    let (status, _, body) = fetch(&mut s, "/dl");
    assert_eq!(status, 200);
    assert!(body == expected(len));
    server.drain(Duration::from_secs(5));
    let threads = threads.lock().unwrap();
    // A read from memory costs less than the hand-off: none moved, unless
    // the machine stalled a read past the threshold.
    let moved = threads.iter().filter(|t| *t == "web-net-reader").count();
    assert!(moved * 2 < threads.len(), "{threads:?}");
}

#[test]
fn test_no_readers_reads_on_the_worker() {
    let threads = Arc::new(Mutex::new(Vec::new()));
    let codes = Arc::default();
    let len = 3 * PART;
    let server = download_app(0, len, SLOW, None, &threads, &codes)
        .listen("127.0.0.1:0")
        .unwrap();
    let mut s = connect(server.local_addr().unwrap());
    let (status, _, body) = fetch(&mut s, "/dl");
    assert_eq!(status, 200);
    assert!(body == expected(len));
    server.drain(Duration::from_secs(5));
    let threads = threads.lock().unwrap();
    assert!(!threads.is_empty());
    assert!(threads.iter().all(|t| t != "web-net-reader"), "{threads:?}");
}

#[test]
fn test_a_read_error_after_the_head_cuts_the_body() {
    let threads = Arc::new(Mutex::new(Vec::new()));
    let codes = Arc::new(Codes::default());
    let len = 6 * PART;
    let server = download_app(2, len, SLOW, Some(3 * PART), &threads, &codes)
        .listen("127.0.0.1:0")
        .unwrap();
    let mut s = connect(server.local_addr().unwrap());
    let (status, declared, body) = fetch(&mut s, "/dl");
    assert_eq!((status, declared), (200, len));
    assert!(
        body.len() < len,
        "a body cut short never looks complete ({} of {len})",
        body.len()
    );
    assert!(body == expected(len)[..body.len()]);
    server.drain(Duration::from_secs(5));
    assert!(
        codes.0.lock().unwrap().contains(&"body.read"),
        "the failed read is reported"
    );
}

/// A fresh folder with one large file, removed on drop.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn test_large_static_file_with_readers() {
    let dir = Dir(std::env::temp_dir().join(format!("web-net-readers-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let len = (3 << 20) + 7;
    std::fs::write(dir.0.join("big.bin"), expected(len)).unwrap();
    let server = App::builder()
        .readers(2)
        .assets(Assets::new("/s", &dir.0))
        .build()
        .unwrap()
        .listen("127.0.0.1:0")
        .unwrap();
    let mut s = connect(server.local_addr().unwrap());
    for _ in 0..2 {
        let (status, declared, body) = fetch(&mut s, "/s/big.bin");
        assert_eq!((status, declared), (200, len));
        assert!(body == expected(len), "the file arrived whole");
    }
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_a_test_connection_waits_for_parts_read_on_readers() {
    let threads = Arc::new(Mutex::new(Vec::new()));
    let codes = Arc::default();
    let len = 4 * PART + 9;
    let app = download_app(DEFAULT_READERS, len, SLOW, None, &threads, &codes);
    let mut conn = TestConnection::new(app);
    let mut out = Vec::new();
    conn.send_into(b"GET /dl HTTP/1.1\r\nHost: localhost\r\n\r\n", &mut out);
    let end = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a head");
    assert!(out.starts_with(b"HTTP/1.1 200"));
    assert!(out[end + 4..] == expected(len), "the body arrived whole");
    let moved = threads
        .lock()
        .unwrap()
        .iter()
        .filter(|t| *t == "web-net-reader")
        .count();
    assert!(moved > 0, "later parts were read on reader threads");

    // The connection goes on after the download.
    let mut out = Vec::new();
    conn.send_into(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", &mut out);
    assert!(out.starts_with(b"HTTP/1.1 200"));
    assert!(out.ends_with(b"home"));
}

/// A slow reader that panics after `good` bytes.
struct Breaking {
    good: usize,
}

impl Read for Breaking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        std::thread::sleep(SLOW);
        assert!(self.good > 0, "the reader broke");
        let n = buf.len().min(self.good);
        buf[..n].fill(b'b');
        self.good -= n;
        Ok(n)
    }
}

#[test]
fn test_a_reader_that_panics_on_a_reader_thread_ends_the_connection() {
    let codes = Arc::new(Codes::default());
    let len = 6 * PART;
    let app = App::builder()
        .readers(2)
        .stream_buffer(PART)
        .events(Arc::clone(&codes))
        .route(get("/dl", move |cx| {
            cx.stream(
                200,
                "application/octet-stream",
                Body::from_reader(Breaking { good: 3 * PART }, Some(len as u64)),
            )
        }))
        .build()
        .unwrap();
    let mut conn = TestConnection::new(app);
    let mut out = Vec::new();
    conn.send_into(b"GET /dl HTTP/1.1\r\nHost: localhost\r\n\r\n", &mut out);
    let end = out
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a head");
    assert!(out.starts_with(b"HTTP/1.1 200"));
    assert!(
        out.len() - (end + 4) < len,
        "a body cut short never looks complete"
    );
    assert!(
        codes.0.lock().unwrap().contains(&"body.panic"),
        "the panic is reported"
    );
}

#[test]
fn test_too_many_readers_is_a_build_problem() {
    let err = App::builder().readers(257).build().unwrap_err();
    assert!(err.to_string().contains("readers"), "{err}");
}

/// A reader whose first read takes over a millisecond, so the next part is
/// read on a reader thread, and whose later reads are instant.
struct FirstSlow {
    left: usize,
    first: bool,
}

impl Read for FirstSlow {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if std::mem::take(&mut self.first) {
            let t = std::time::Instant::now();
            while t.elapsed() < Duration::from_micros(1200) {
                std::hint::spin_loop();
            }
        }
        let n = buf.len().min(self.left);
        buf[..n].fill(b'x');
        self.left -= n;
        Ok(n)
    }
}

/// Ten thousand downloads sent at once on one connection, each with its
/// later part read on a reader thread, are all answered in turn.
#[test]
fn test_ten_thousand_pipelined_downloads_with_parts_on_readers() {
    const BUF: usize = 1 << 10;
    const N: usize = 10_000;
    let app = App::builder()
        .readers(4)
        .stream_buffer(BUF)
        .route(get("/dl", |cx| {
            let r = FirstSlow {
                left: BUF + 1,
                first: true,
            };
            cx.stream(
                200,
                "application/octet-stream",
                Body::from_reader(r, Some(BUF as u64 + 1)),
            )
        }))
        .build()
        .unwrap();
    let server = serve_net::Server::builder()
        .listener(serve_net::ListenerSpec::tcp("edge", "127.0.0.1:0"))
        .keep_alive(serve_net::KeepAlive::new().max_requests(20_000))
        .serve(app)
        .unwrap();
    let mut s = connect(server.local_addr().unwrap());
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.set_nodelay(true).unwrap();
    let mut raw = "GET /dl HTTP/1.1\r\nHost: localhost\r\n\r\n".repeat(N - 1);
    raw.push_str("GET /dl HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let mut w = s.try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = w.write_all(raw.as_bytes());
    });
    // Bodies are all b'x', so a head is found by its status line alone.
    let (mut got, mut heads, mut bytes, mut b) = (Vec::new(), 0, 0, vec![0u8; 64 << 10]);
    while let Ok(k) = s.read(&mut b) {
        if k == 0 {
            break;
        }
        bytes += b[..k].iter().filter(|&&c| c == b'x').count();
        got.extend_from_slice(&b[..k]);
        heads += got.windows(13).filter(|w| *w == b"HTTP/1.1 200 ").count();
        let keep = got.len().saturating_sub(12);
        got.drain(..keep);
    }
    let _ = writer.join();
    server.drain(Duration::from_secs(5));
    assert_eq!(heads, N, "every download was answered");
    assert!(bytes >= N * (BUF + 1), "every body arrived whole");
}
