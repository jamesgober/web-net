//! Handlers of routes marked `WorkClass::Cpu` or `WorkClass::Io` run on the
//! application's pools: their threads, a full queue answered at once, the
//! gate deciding before the queue, panics, clients that leave, a stop, request
//! bodies, cookies, streamed replies, several sites, HTTP/2, fair shares
//! and kept places. Load tests are in `pool_load.rs`.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serve_net::testing::respond;
use serve_net::{
    EngineChoice, Ingress, ListenerSpec, Profile, ProfileId, ProxySource, Server, TrustedProxies,
    WorkClass, Workers,
};
use web_net::{App, Body, Denial, Gate, Identity, Request, Route, Sites, get};

fn thread_name() -> String {
    std::thread::current().name().unwrap_or("").to_owned()
}

fn serve<G: Gate, E: web_net::Render>(app: App<G, E>, workers: u16) -> serve_net::Running {
    Server::builder()
        .listener(ListenerSpec::tcp("web", "127.0.0.1:0"))
        .workers(Workers::reactor(workers))
        .serve(app)
        .unwrap()
}

/// One request on a fresh connection that closes after it: the status, the
/// head (lower case) and the body.
fn fetch(addr: SocketAddr, raw: &str) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s.set_nodelay(true).unwrap();
    s.write_all(format!("{raw}\r\nConnection: close\r\n\r\n").as_bytes())
        .unwrap();
    let mut got = Vec::new();
    let _ = s.read_to_end(&mut got);
    let end = got
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a head");
    let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
    let status = head[9..12].parse().unwrap();
    (status, head, got[end + 4..].to_vec())
}

fn get_on(addr: SocketAddr, path: &str) -> (u16, String, Vec<u8>) {
    fetch(addr, &format!("GET {path} HTTP/1.1\r\nHost: localhost"))
}

/// A handler that waits: it says it started, then waits to be let go.
#[derive(Clone)]
struct Hold {
    started: Arc<Mutex<Sender<()>>>,
    go: Arc<Mutex<Receiver<()>>>,
    runs: Arc<AtomicUsize>,
}

fn hold() -> (Hold, Receiver<()>, Sender<()>) {
    let (started_tx, started_rx) = channel();
    let (go_tx, go_rx) = channel();
    let h = Hold {
        started: Arc::new(Mutex::new(started_tx)),
        go: Arc::new(Mutex::new(go_rx)),
        runs: Arc::default(),
    };
    (h, started_rx, go_tx)
}

impl Hold {
    fn wait(&self) {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let _ = self.started.lock().unwrap().send(());
        let _ = self
            .go
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10));
    }
}

#[test]
fn test_marked_routes_run_on_their_pools() {
    let app = App::builder()
        .route(get("/cpu", |cx| cx.text(200, &thread_name())).work(WorkClass::Cpu))
        .route(get("/io", |cx| cx.text(200, &thread_name())).work(WorkClass::Io))
        .route(get("/quick", |cx| cx.text(200, &thread_name())))
        .build()
        .unwrap();
    let ask = |path: &str| {
        let raw = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        respond(&app, raw.as_bytes()).text().to_owned()
    };
    assert_eq!(ask("/cpu"), "web-net-cpu");
    assert_eq!(ask("/io"), "web-net-io");
    assert!(!ask("/quick").starts_with("web-net-"));
}

#[test]
fn test_no_threads_runs_on_the_worker() {
    let app = App::builder()
        .pool(WorkClass::Cpu, 0, 0)
        .route(get("/cpu", |cx| cx.text(200, &thread_name())).work(WorkClass::Cpu))
        .build()
        .unwrap();
    let r = respond(&app, b"GET /cpu HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(!r.text().starts_with("web-net-"));
}

#[test]
fn test_a_full_pool_answers_503_at_once() {
    let (h, started, go) = hold();
    let held = h.clone();
    let app = App::builder()
        .pool(WorkClass::Cpu, 1, 0)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();

    let t = Instant::now();
    let (status, head, _) = get_on(addr, "/slow");
    assert_eq!(status, 503);
    assert!(head.contains("retry-after: 1"), "{head}");
    assert!(t.elapsed() < Duration::from_secs(2), "answered at once");

    go.send(()).unwrap();
    let (status, _, body) = first.join().unwrap();
    assert_eq!((status, body.as_slice()), (200, &b"done"[..]));
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    server.drain(Duration::from_secs(5));
}

/// Event codes, in order.
#[derive(Default)]
struct Codes(Mutex<Vec<&'static str>>);

impl web_net::Events for Codes {
    fn event(&self, e: &web_net::Event<'_>) {
        self.0.lock().unwrap().push(e.code);
    }
}

#[test]
fn test_a_burst_of_large_bodies_at_a_full_pool_is_refused_at_once() {
    let (h, started, go) = hold();
    let held = h.clone();
    let codes = Arc::new(Codes::default());
    let app = App::builder()
        .pool(WorkClass::Cpu, 1, 0)
        .events(Arc::clone(&codes))
        .route(
            Route::at("/upload")
                .post(move |cx| {
                    held.wait();
                    let n = cx.body()?.len();
                    cx.text(200, &n.to_string())
                })
                .work(WorkClass::Cpu)
                .csrf_exempt("test: no browser form"),
        )
        .build()
        .unwrap();
    let server = serve(app, 2);
    let addr = server.local_addr().unwrap();
    let body = vec![b'x'; 256 << 10];
    let post = move |body: &[u8]| {
        let mut raw = format!(
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(body);
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(&raw).unwrap();
        let mut got = Vec::new();
        let _ = s.read_to_end(&mut got);
        String::from_utf8_lossy(&got[..12.min(got.len())]).into_owned()
    };
    let first = {
        let body = body.clone();
        std::thread::spawn(move || post(&body))
    };
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let t = Instant::now();
    let burst: Vec<_> = (0..16)
        .map(|_| {
            let body = body.clone();
            std::thread::spawn(move || post(&body))
        })
        .collect();
    for b in burst {
        assert_eq!(b.join().unwrap(), "HTTP/1.1 503");
    }
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "refused without waiting"
    );
    go.send(()).unwrap();
    assert_eq!(first.join().unwrap(), "HTTP/1.1 200");
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    let busy = codes
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|c| **c == "pool.busy")
        .count();
    assert_eq!(busy, 16, "every refusal is reported");
    server.drain(Duration::from_secs(5));
}

struct Member {
    ok: bool,
}

impl Identity for Member {
    fn is_guest(&self) -> bool {
        !self.ok
    }
    fn set_cookie(&self) -> Option<&str> {
        Some("visit=1; Path=/; HttpOnly")
    }
}

enum Rule {
    Member,
}

/// Lets in requests with `x-member`; everyone else is refused by the rule.
struct Door;

impl Gate for Door {
    type Identity = Member;
    type Rule = Rule;
    fn authenticate(&self, req: &Request<'_>) -> Result<Member, Denial> {
        if req.header("x-banned").is_some() {
            return Err(Denial::forbidden("door.banned"));
        }
        Ok(Member {
            ok: req.header("x-member").is_some(),
        })
    }
    fn authorize(&self, who: &Member, rule: &Rule, _: &Request<'_>) -> Result<(), Denial> {
        match rule {
            Rule::Member if who.ok => Ok(()),
            Rule::Member => Err(Denial::forbidden("door.not_member")),
        }
    }
}

#[test]
fn test_refused_requests_take_no_place() {
    let (h, started, go) = hold();
    let held = h.clone();
    let app = App::with_gate(Door)
        .pool(WorkClass::Cpu, 1, 0)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .work(WorkClass::Cpu)
            .allow(Rule::Member),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || {
        fetch(addr, "GET /slow HTTP/1.1\r\nHost: localhost\r\nX-Member: 1")
    });
    started.recv_timeout(Duration::from_secs(10)).unwrap();

    // The only place is taken, yet the gate and the rule answer these on
    // the worker: a refusal, never a 503, and the handler never runs.
    for raw in [
        "GET /slow HTTP/1.1\r\nHost: localhost",
        "GET /slow HTTP/1.1\r\nHost: localhost\r\nX-Banned: 1",
    ] {
        let (status, _, _) = fetch(addr, raw);
        assert_eq!(status, 403, "{raw}");
    }
    go.send(()).unwrap();
    let (status, head, _) = first.join().unwrap();
    assert_eq!(status, 200);
    assert!(
        head.matches("set-cookie: visit=1").count() == 1,
        "the gate's cookie: {head}"
    );
    assert_eq!(h.runs.load(Ordering::SeqCst), 1);
    server.drain(Duration::from_secs(5));
}

/// A reader that panics on its first read.
struct Boom;

impl std::io::Read for Boom {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        panic!("a reader panicked on its first read")
    }
}

#[test]
fn test_a_panic_after_the_handler_gets_the_500_page_and_the_thread_goes_on() {
    let app = App::builder()
        .pool(WorkClass::Cpu, 1, 4)
        .route(
            get("/boom", |cx| {
                cx.stream(200, "text/plain", Body::from_reader(Boom, None))
            })
            .work(WorkClass::Cpu),
        )
        .route(get("/name", |cx| cx.text(200, &thread_name())).work(WorkClass::Cpu))
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let (status, head, body) = get_on(addr, "/boom");
    assert_eq!(status, 500);
    assert!(
        head.to_ascii_lowercase()
            .contains("x-content-type-options: nosniff"),
        "web-net's page: {head}"
    );
    assert!(!body.is_empty());
    let (status, _, body) = get_on(addr, "/name");
    assert_eq!((status, body.as_slice()), (200, &b"web-net-cpu"[..]));
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_a_handler_panic_is_a_500_and_the_thread_goes_on() {
    let app = App::builder()
        .pool(WorkClass::Cpu, 1, 4)
        .route(get("/boom", |_| panic!("a pool handler panicked")).work(WorkClass::Cpu))
        .route(get("/name", |cx| cx.text(200, &thread_name())).work(WorkClass::Cpu))
        .build()
        .unwrap();
    let r = respond(&app, b"GET /boom HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(r.status, 500);
    let r = respond(&app, b"GET /name HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!((r.status, r.text()), (200, "web-net-cpu"));
}

#[test]
fn test_a_request_whose_client_left_gives_its_place_back() {
    let (h, started, go) = hold();
    let held = h.clone();
    let app = App::builder()
        .pool(WorkClass::Cpu, 1, 1)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();

    // A second request takes the one waiting place; its client leaves.
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    drop(s);

    go.send(()).unwrap();
    assert_eq!(first.join().unwrap().0, 200);
    // Its handler may run (a client's close is not always noticed while it
    // waits) or not; either way nobody gets its answer. Let it finish.
    go.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    while h.go.lock().unwrap().try_recv().is_ok() {}
    while started.try_recv().is_ok() {}

    // Both places came back: one request runs, one waits, a third is
    // refused because both are taken, and the two are answered.
    let running = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let waiting = std::thread::spawn(move || get_on(addr, "/slow"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(get_on(addr, "/slow").0, 503);
    go.send(()).unwrap();
    go.send(()).unwrap();
    assert_eq!(running.join().unwrap().0, 200);
    assert_eq!(waiting.join().unwrap().0, 200);
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_a_job_nobody_waits_for_any_more_never_runs() {
    let (h, started, go) = hold();
    let held = h.clone();
    let app = App::builder()
        .pool(WorkClass::Cpu, 1, 1)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = Server::builder()
        .listener(ListenerSpec::tcp("web", "127.0.0.1:0"))
        .workers(Workers::reactor(1))
        .limits(serve_net::Limits::new().reply_timeout(Duration::from_millis(300)))
        .serve(app)
        .unwrap();
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();

    // The second request waits for the busy thread past its reply deadline:
    // serve-net answers it, and its job finds nobody waiting.
    let (status, _, _) = get_on(addr, "/slow");
    assert!(status >= 500, "{status}");
    go.send(()).unwrap();
    let _ = first.join().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        h.runs.load(Ordering::SeqCst),
        1,
        "the expired job never ran"
    );
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_a_stop_waits_for_a_running_handler() {
    let (started_tx, started) = channel();
    let started_tx = Mutex::new(started_tx);
    let app = App::builder()
        .route(
            get("/sleep", move |cx| {
                let _ = started_tx.lock().unwrap().send(());
                std::thread::sleep(Duration::from_millis(300));
                cx.text(200, "slept")
            })
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let request = std::thread::spawn(move || get_on(addr, "/sleep"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    server.drain(Duration::from_secs(5));
    let (status, _, body) = request.join().unwrap();
    assert_eq!((status, body.as_slice()), (200, &b"slept"[..]));
}

fn data(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn test_bodies_cookies_and_streams_on_a_pool() {
    let big: Arc<[u8]> = data(300 << 10).into();
    let stream_data = Arc::clone(&big);
    let app = App::builder()
        .route(
            Route::at("/echo")
                .post(|cx| {
                    let body = cx.body()?.to_vec();
                    cx.set_header("set-cookie", "seen=1; Path=/");
                    cx.bytes(200, "application/octet-stream", &body)
                })
                .work(WorkClass::Cpu)
                .csrf_exempt("test: no browser form"),
        )
        .route(
            get("/stream", move |cx| {
                let reader = std::io::Cursor::new(stream_data.to_vec());
                let len = stream_data.len() as u64;
                cx.stream(
                    200,
                    "application/octet-stream",
                    Body::from_reader(reader, Some(len)),
                )
            })
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let server = serve(app, 2);
    let addr = server.local_addr().unwrap();

    let body = data(100 << 10);
    let mut raw = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend_from_slice(&body);
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s.write_all(&raw).unwrap();
    let mut got = Vec::new();
    let _ = s.read_to_end(&mut got);
    let end = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert_eq!(head.matches("set-cookie: seen=1").count(), 1, "{head}");
    assert!(got[end + 4..] == body[..], "the body went there and back");

    let (status, _, streamed) = get_on(addr, "/stream");
    assert_eq!(status, 200);
    assert!(streamed == big[..], "the streamed reply arrived whole");
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_sites_send_marked_routes_to_their_pools() {
    let site = |host: &str| {
        App::builder()
            .host(host)
            .route(get("/who", |cx| cx.text(200, &thread_name())).work(WorkClass::Cpu))
            .build()
            .unwrap()
    };
    let sites = Sites::new().site(site("a.test")).site(site("b.test"));
    for host in ["a.test", "b.test"] {
        let raw = format!("GET /who HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let r = respond(&sites, raw.as_bytes());
        assert_eq!((r.status, r.text()), (200, "web-net-cpu"), "{host}");
    }
}

/// One GET over cleartext HTTP/2 with prior knowledge: status and body.
fn h2c_get(addr: SocketAddr, path: &str) -> (u16, Vec<u8>) {
    use h2_net::conn::{ClientConn, Config, Event, RequestParts, Scheme};
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let mut c = ClientConn::new(Config::default());
    let request = RequestParts {
        method: "GET",
        scheme: Scheme::Http,
        authority: "localhost",
        path,
        // The listener is behind a trusted proxy, which names the client.
        fields: &[("x-forwarded-for", b"203.0.113.9")],
    };
    let stream = c.send_request(&request, true).unwrap();
    let (mut status, mut body, mut done) = (0, Vec::new(), false);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut buf = vec![0u8; 64 << 10];
    while !done && Instant::now() < deadline {
        let out = c.output().to_vec();
        if !out.is_empty() {
            s.write_all(&out).unwrap();
            c.consume_output(out.len());
        }
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut at = 0;
                while at < n {
                    at += c.feed(&buf[at..n]);
                    while let Ok(Some(event)) = c.poll() {
                        match event {
                            Event::Response {
                                stream: id,
                                status: st,
                                end_stream,
                                ..
                            } if id == stream => {
                                status = st;
                                done |= end_stream;
                            }
                            Event::Data {
                                stream: id,
                                data,
                                end_stream,
                            } if id == stream => {
                                let n = data.len();
                                body.extend_from_slice(data);
                                c.release(id, n);
                                done |= end_stream;
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(_) => {}
        }
    }
    (status, body)
}

#[test]
fn test_http2_requests_run_on_the_pool() {
    let big: Arc<[u8]> = data(200 << 10).into();
    let streamed = Arc::clone(&big);
    let app = App::builder()
        .route(get("/who", |cx| cx.text(200, &thread_name())).work(WorkClass::Cpu))
        .route(
            get("/stream", move |cx| {
                let len = streamed.len() as u64;
                let reader = std::io::Cursor::new(streamed.to_vec());
                cx.stream(
                    200,
                    "application/octet-stream",
                    Body::from_reader(reader, Some(len)),
                )
            })
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let server = Server::builder()
        .listener(
            ListenerSpec::tcp("edge", "127.0.0.1:0").ingress(Ingress::Proxy(
                ProxySource::forwarded_for(TrustedProxies::loopback()),
            )),
        )
        .profile(Profile::new(ProfileId(0)).engine(EngineChoice::Http1OrH2ByPreface))
        .workers(Workers::reactor(1))
        .serve(app)
        .unwrap();
    let addr = server.local_addr().unwrap();
    assert_eq!(h2c_get(addr, "/who"), (200, b"web-net-cpu".to_vec()));
    let (status, body) = h2c_get(addr, "/stream");
    assert_eq!(status, 200);
    assert!(
        body == big[..],
        "the streamed reply arrived whole over HTTP/2"
    );
    server.drain(Duration::from_secs(5));
}

/// A server behind a trusted proxy on this machine: each request names its
/// client in `X-Forwarded-For`.
fn serve_proxied<G: Gate, E: web_net::Render>(app: App<G, E>, workers: u16) -> serve_net::Running {
    Server::builder()
        .listener(
            ListenerSpec::tcp("edge", "127.0.0.1:0").ingress(Ingress::Proxy(
                ProxySource::forwarded_for(TrustedProxies::loopback()),
            )),
        )
        .workers(Workers::reactor(workers))
        .serve(app)
        .unwrap()
}

/// A GET from client `ip`, with `extra` fields.
fn get_from(addr: SocketAddr, path: &str, ip: &str, extra: &str) -> u16 {
    fetch(
        addr,
        &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {ip}{extra}"),
    )
    .0
}

/// Vouches for the account in `x-known` (a real gate checks a signed
/// cookie).
struct Known;

impl Gate for Known {
    type Identity = web_net::Guest;
    type Rule = web_net::NoRule;
    fn authenticate(&self, _: &Request<'_>) -> Result<web_net::Guest, Denial> {
        Ok(web_net::Guest)
    }
    fn authorize(
        &self,
        _: &web_net::Guest,
        _: &web_net::NoRule,
        _: &Request<'_>,
    ) -> Result<(), Denial> {
        Ok(())
    }
    fn pool_claim(&self, _: &web_net::Guest, req: &Request<'_>) -> web_net::PoolClaim {
        let claim = web_net::PoolClaim::of(req);
        match req.header_str("x-known").and_then(|a| a.parse().ok()) {
            Some(account) => claim.kept_for(account),
            None => claim,
        }
    }
}

/// An app whose `/slow` waits on `h`, with 2 threads and 6 waiting places:
/// 8 places, 2 at most per client, and 2 more kept for vouched requests.
fn held_app(h: &Hold) -> App<Known> {
    let held = h.clone();
    App::with_gate(Known)
        .pool(WorkClass::Cpu, 2, 6)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap()
}

#[test]
fn test_one_client_holds_at_most_its_share() {
    let (h, started, go) = hold();
    let server = serve_proxied(held_app(&h), 1);
    let addr = server.local_addr().unwrap();
    let mut waiting = Vec::new();
    for _ in 0..2 {
        waiting.push(std::thread::spawn(move || {
            get_from(addr, "/slow", "198.51.100.7", "")
        }));
    }
    // Of 2 threads a client runs 1 while the other stays free: the second
    // request waits.
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(started.try_recv().is_err(), "one client runs one at a time");
    // Its share of places is 2 of 8: the third request from the same client
    // is refused at once, while another client gets a place and the free
    // thread.
    assert_eq!(get_from(addr, "/slow", "198.51.100.7", ""), 503);
    waiting.push(std::thread::spawn(move || {
        get_from(addr, "/slow", "198.51.100.8", "")
    }));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    // The same /64 counts as one client.
    let v6: Vec<_> = (1..=2)
        .map(|i| {
            std::thread::spawn(move || get_from(addr, "/slow", &format!("2001:db8:1:2::{i}"), ""))
        })
        .collect();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(get_from(addr, "/slow", "2001:db8:1:2::99", ""), 503);
    for _ in 0..8 {
        let _ = go.send(());
    }
    for w in waiting.into_iter().chain(v6) {
        assert_eq!(w.join().unwrap(), 200);
    }
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_a_crowd_never_locks_out_a_known_browser() {
    let (h, started, go) = hold();
    let server = serve_proxied(held_app(&h), 1);
    let addr = server.local_addr().unwrap();
    // Eight clients take the eight open places (two running, six waiting).
    let crowd: Vec<_> = (1..=8)
        .map(|i| std::thread::spawn(move || get_from(addr, "/slow", &format!("203.0.113.{i}"), "")))
        .collect();
    for _ in 0..2 {
        started.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(200));
    // A new browser finds the pool full; a known one gets a kept place, from
    // a client already in the crowd as well.
    assert_eq!(get_from(addr, "/slow", "203.0.113.50", ""), 503);
    let known: Vec<_> = [("203.0.113.60", 1), ("203.0.113.1", 2)]
        .into_iter()
        .map(|(ip, account)| {
            std::thread::spawn(move || {
                get_from(addr, "/slow", ip, &format!("\r\nX-Known: {account}"))
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..10 {
        let _ = go.send(());
    }
    for k in known {
        assert_eq!(k.join().unwrap(), 200, "the known browser got in");
    }
    for c in crowd {
        assert_eq!(c.join().unwrap(), 200);
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 10);
    server.drain(Duration::from_secs(5));
}

/// Denies everything once locked.
#[derive(Default)]
struct Lockdown(std::sync::atomic::AtomicBool);

impl web_net::Checkpoint for Lockdown {
    fn check(&self, _: &serve_net::Envelope, _: web_net::Stage) -> serve_net::Verdict {
        if self.0.load(Ordering::SeqCst) {
            serve_net::Verdict::Deny { status: 403 }
        } else {
            serve_net::Verdict::Pass
        }
    }
}

#[test]
fn test_a_request_revoked_while_it_waits_never_runs() {
    let (h, started, go) = hold();
    let held = h.clone();
    let lockdown = Arc::new(Lockdown::default());
    let app = App::builder()
        .checkpoint(Arc::clone(&lockdown))
        .pool(WorkClass::Cpu, 1, 4)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    // Passed every check, now waits for the busy thread.
    let waiting = std::thread::spawn(move || get_on(addr, "/slow"));
    std::thread::sleep(Duration::from_millis(200));
    lockdown.0.store(true, Ordering::SeqCst);
    go.send(()).unwrap();
    assert_eq!(first.join().unwrap().0, 200);
    assert_eq!(waiting.join().unwrap().0, 403, "refused on the pool thread");
    assert_eq!(h.runs.load(Ordering::SeqCst), 1, "its handler never ran");
    server.drain(Duration::from_secs(5));
}

/// A front that authenticated every request itself; `x-lend` lends the
/// identity instead of handing it over.
struct Front(App<Door>);

impl serve_net::HttpService for Front {
    fn call(
        &self,
        req: &serve_net::HttpRequest<'_>,
        env: &serve_net::Envelope,
        reply: &mut serve_net::HttpReply,
    ) -> serve_net::Outcome {
        let who = Member { ok: true };
        if req.header("x-lend").is_some() {
            self.0.respond(req, env, Some(&who), reply).outcome
        } else {
            self.0.respond_owned(req, env, who, reply).outcome
        }
    }

    fn done(&self, env: &serve_net::Envelope, finished: &serve_net::Finished) {
        serve_net::HttpService::done(&self.0, env, finished);
    }
}

#[test]
fn test_a_front_hands_its_identity_over_to_a_pool() {
    let app = App::with_gate(Door)
        .pool(WorkClass::Cpu, 1, 4)
        .route(
            get("/name", |cx| cx.text(200, &thread_name()))
                .allow(Rule::Member)
                .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = Server::builder()
        .listener(ListenerSpec::tcp("web", "127.0.0.1:0"))
        .workers(Workers::reactor(1))
        .serve(Front(app))
        .unwrap();
    let addr = server.local_addr().unwrap();
    let (status, head, body) = get_on(addr, "/name");
    assert_eq!((status, body.as_slice()), (200, &b"web-net-cpu"[..]));
    assert!(
        !head.to_ascii_lowercase().contains("visit=1"),
        "the front writes its own cookies: {head}"
    );
    let (status, _, body) = fetch(addr, "GET /name HTTP/1.1\r\nHost: localhost\r\nX-Lend: 1");
    assert_eq!(status, 200);
    assert_ne!(
        body.as_slice(),
        b"web-net-cpu",
        "a lent identity runs on the worker"
    );
    server.drain(Duration::from_secs(5));
}

#[test]
fn test_a_thousand_vouched_accounts_from_one_address_leave_a_kept_place() {
    let (h, started, go) = hold();
    let server = serve_proxied(held_app(&h), 1);
    let addr = server.local_addr().unwrap();
    // One address with a thousand vouched accounts: one kept place (its
    // share of two) and its two open places, then nothing.
    let mut taken = Vec::new();
    let mut refused = 0;
    let mut client = common::Client::new(addr);
    for account in 1..=1000 {
        let extra = format!("\r\nX-Known: {account}");
        if taken.len() < 3 {
            taken.push(std::thread::spawn(move || {
                get_from(addr, "/slow", "198.51.100.66", &extra)
            }));
            if taken.len() == 1 {
                started.recv_timeout(Duration::from_secs(10)).unwrap();
            } else {
                // Long enough for the request to take its place on a busy
                // machine.
                std::thread::sleep(Duration::from_millis(500));
            }
        } else {
            let status = client.get(
                "/slow",
                &format!("X-Forwarded-For: 198.51.100.66{extra}\r\n"),
            );
            assert_eq!(status, 503, "account {account}");
            refused += 1;
        }
    }
    assert_eq!(refused, 997);
    // The address runs one job of two threads; the others wait. An honest
    // known browser from elsewhere gets the other kept place and starts at
    // once.
    let honest =
        std::thread::spawn(move || get_from(addr, "/slow", "192.0.2.44", "\r\nX-Known: 5000"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    for _ in 0..4 {
        let _ = go.send(());
    }
    assert_eq!(honest.join().unwrap(), 200, "the honest browser got in");
    for t in taken {
        assert_eq!(t.join().unwrap(), 200);
    }
    assert_eq!(h.runs.load(Ordering::SeqCst), 4);
    server.drain(Duration::from_secs(5));
}

/// Needs 20 Io threads for its own work.
struct Capped;

impl Gate for Capped {
    type Identity = web_net::Guest;
    type Rule = web_net::NoRule;
    fn authenticate(&self, _: &Request<'_>) -> Result<web_net::Guest, Denial> {
        Ok(web_net::Guest)
    }
    fn authorize(
        &self,
        _: &web_net::Guest,
        _: &web_net::NoRule,
        _: &Request<'_>,
    ) -> Result<(), Denial> {
        Ok(())
    }
    fn pool_needs(&self, class: WorkClass) -> usize {
        if class == WorkClass::Io { 20 } else { 0 }
    }
}

#[test]
fn test_a_pool_smaller_than_the_gate_needs_is_refused_at_the_start() {
    let io = || get("/in", |cx| cx.text(200, "in")).work(WorkClass::Io);
    for threads in [0, 10, 19] {
        let Err(err) = App::with_gate(Capped)
            .pool(WorkClass::Io, threads, 64)
            .route(io())
            .build()
        else {
            panic!("{threads} threads: refused");
        };
        let text = err.to_string();
        assert!(
            text.contains("the gate needs 20 threads for Io work"),
            "{text}"
        );
    }
    // The default Io pool (16) is too small too; 20 is enough.
    assert!(App::with_gate(Capped).route(io()).build().is_err());
    assert!(
        App::with_gate(Capped)
            .pool(WorkClass::Io, 20, 0)
            .route(io())
            .build()
            .is_ok()
    );
    // No route uses the Io pool: nothing to refuse.
    let quick = get("/q", |cx| cx.text(200, "q"));
    assert!(App::with_gate(Capped).route(quick).build().is_ok());
}

/// Signed in, bound to a session for CSRF, with a cookie of its own.
struct Signed;

impl Identity for Signed {
    fn is_guest(&self) -> bool {
        false
    }
    fn csrf_binding(&self) -> Option<&[u8]> {
        Some(b"session-1")
    }
    fn set_cookie(&self) -> Option<&str> {
        Some("visit=1; Path=/; HttpOnly")
    }
}

struct SignedGate;

impl Gate for SignedGate {
    type Identity = Signed;
    type Rule = ();
    fn authenticate(&self, _: &Request<'_>) -> Result<Signed, Denial> {
        Ok(Signed)
    }
    fn authorize(&self, _: &Signed, _: &(), _: &Request<'_>) -> Result<(), Denial> {
        Ok(())
    }
}

#[test]
fn test_a_marked_route_keeps_its_csrf_check() {
    let runs = Arc::new(AtomicUsize::new(0));
    let ran = Arc::clone(&runs);
    let app = App::with_gate(SignedGate)
        .csrf(*b"pool test csrf key, 32 bytes!!!!")
        .pool(WorkClass::Cpu, 1, 4)
        .route(
            web_net::post("/transfer", move |cx| {
                ran.fetch_add(1, Ordering::SeqCst);
                cx.text(200, "MOVED")
            })
            .public()
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    for extra in [
        "Origin: https://evil.example\r\nSec-Fetch-Site: cross-site\r\n",
        "X-CSRF-Token: forged\r\n",
        "",
    ] {
        let r = respond(
            &app,
            format!(
                "POST /transfer HTTP/1.1\r\nHost: localhost\r\n{extra}Content-Type: application/x-www-form-urlencoded\r\nContent-Length: 8\r\n\r\namount=1"
            )
            .as_bytes(),
        );
        assert_eq!(r.status, 403, "{extra}");
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "the handler never ran");
}

#[test]
fn test_a_full_pool_still_writes_the_gate_cookie_once() {
    let (h, started, go) = hold();
    let held = h.clone();
    let app = App::with_gate(SignedGate)
        .pool(WorkClass::Cpu, 1, 0)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .public()
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    let (status, head, _) = get_on(addr, "/slow");
    assert_eq!(status, 503);
    assert_eq!(head.matches("set-cookie: visit=1").count(), 1, "{head}");
    assert!(head.contains("retry-after: 1"), "{head}");
    go.send(()).unwrap();
    assert_eq!(first.join().unwrap().0, 200);
    server.drain(Duration::from_secs(5));
}

/// Kills every request once set.
#[derive(Default)]
struct Killer(std::sync::atomic::AtomicBool);

impl web_net::Checkpoint for Killer {
    fn check(&self, _: &serve_net::Envelope, _: web_net::Stage) -> serve_net::Verdict {
        if self.0.load(Ordering::SeqCst) {
            serve_net::Verdict::Kill
        } else {
            serve_net::Verdict::Pass
        }
    }
}

#[test]
fn test_a_kill_while_waiting_answers_as_on_the_worker() {
    let (h, started, go) = hold();
    let held = h.clone();
    let killer = Arc::new(Killer::default());
    let app = App::with_gate(SignedGate)
        .checkpoint(Arc::clone(&killer))
        .pool(WorkClass::Cpu, 1, 4)
        .route(
            get("/slow", move |cx| {
                held.wait();
                cx.text(200, "done")
            })
            .public()
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = serve(app, 1);
    let addr = server.local_addr().unwrap();
    let first = std::thread::spawn(move || get_on(addr, "/slow"));
    started.recv_timeout(Duration::from_secs(10)).unwrap();
    // A keep-alive request waits for the busy thread, then is killed.
    let waiting = std::thread::spawn(move || {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut got = Vec::new();
        let _ = s.read_to_end(&mut got);
        (
            String::from_utf8_lossy(&got).to_ascii_lowercase(),
            Instant::now(),
        )
    });
    std::thread::sleep(Duration::from_millis(200));
    killer.0.store(true, Ordering::SeqCst);
    let released = Instant::now();
    go.send(()).unwrap();
    let _ = first.join().unwrap();
    let (answer, ended) = waiting.join().unwrap();
    assert!(
        ended.duration_since(released) < Duration::from_secs(5),
        "the server closed the connection"
    );
    // The same as on the worker: 403, the gate's cookie once, and the
    // connection ends (read_to_end returned without a close request).
    assert!(answer.starts_with("http/1.1 403"), "{answer}");
    assert_eq!(answer.matches("set-cookie: visit=1").count(), 1, "{answer}");
    assert_eq!(h.runs.load(Ordering::SeqCst), 1, "its handler never ran");
    server.drain(Duration::from_secs(5));
}

/// Keeps what `respond` reported.
struct Reporting(App, Arc<Mutex<Option<web_net::Cacheable>>>);

impl serve_net::HttpService for Reporting {
    fn call(
        &self,
        req: &serve_net::HttpRequest<'_>,
        env: &serve_net::Envelope,
        reply: &mut serve_net::HttpReply,
    ) -> serve_net::Outcome {
        let served = self.0.respond(req, env, None, reply);
        *self.1.lock().unwrap() = Some(served.cache);
        served.outcome
    }

    fn done(&self, env: &serve_net::Envelope, finished: &serve_net::Finished) {
        serve_net::HttpService::done(&self.0, env, finished);
    }
}

#[test]
fn test_a_reply_made_on_a_pool_is_never_reported_keepable() {
    let report = Arc::new(Mutex::new(None));
    let route = |path: &'static str| {
        get(path, |cx| cx.text(200, "page")).cache(web_net::CachePolicy::Guests { max_age: 60 })
    };
    let app = App::builder()
        .pool(WorkClass::Io, 1, 4)
        .route(route("/here"))
        .route(route("/pooled").work(WorkClass::Io))
        .build()
        .unwrap();
    let front = Reporting(app, Arc::clone(&report));
    let r = respond(&front, b"GET /here HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(r.status, 200);
    assert_eq!(
        *report.lock().unwrap(),
        Some(web_net::Cacheable::Guests { max_age: 60 }),
        "the same route on the worker is keepable"
    );
    let r = respond(&front, b"GET /pooled HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!((r.status, r.text()), (200, "page"));
    assert_eq!(*report.lock().unwrap(), Some(web_net::Cacheable::No));
}
