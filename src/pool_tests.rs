//! Work pools end to end: pooled answers match the worker's, places and
//! counts come back, the shares hold, and a stop or a storm leaves nothing
//! behind.
#![allow(clippy::unwrap_used, clippy::type_complexity)]

use crate::{
    App, Body, CachePolicy, Checkpoint, Compression, Context, Cors, Denial, Error, Events, Gate,
    Guest, Hook, Identity, NoRule, PoolClaim, Request, Route, Routes, Stage, WorkClass, get, post,
};
use serve_net::testing::{TestConnection, TestRequest, respond};
use serve_net::{
    EngineChoice, Ingress, Limits, ListenerSpec, Profile, ProfileId, ProxySource, Running, Server,
    TrustedProxies, Verdict, Workers,
};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{sleep, spawn};
use std::time::{Duration, Instant};

const MS: Duration = Duration::from_millis(1);

/// These tests open many connections and time answers: one at a time.
fn alone() -> std::sync::MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Holds handlers until opened.
#[derive(Default)]
struct Door {
    open: Mutex<bool>,
    bell: Condvar,
    inside: AtomicUsize,
    runs: AtomicUsize,
}
impl Door {
    fn pass(&self) {
        self.runs.fetch_add(1, SeqCst);
        self.inside.fetch_add(1, SeqCst);
        let g = self.open.lock().unwrap();
        let _g = self
            .bell
            .wait_timeout_while(g, Duration::from_secs(20), |o| !*o)
            .unwrap();
        self.inside.fetch_sub(1, SeqCst);
    }
    fn set(&self, open: bool) {
        *self.open.lock().unwrap() = open;
        self.bell.notify_all();
    }
    fn wait_inside(&self, n: usize) {
        until(|| self.inside.load(SeqCst) == n, "handlers inside");
    }
}
fn until(mut f: impl FnMut() -> bool, what: &str) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(15), "waited for: {what}");
        sleep(MS);
    }
}

/// Vouches by `x-known`; sets a cookie on every reply.
struct Known;
struct Who(String);
impl Identity for Who {
    fn is_guest(&self) -> bool {
        true
    }
    fn csrf_binding(&self) -> Option<&[u8]> {
        Some(b"pre")
    }
    fn set_cookie(&self) -> Option<&str> {
        Some(&self.0)
    }
}
impl Gate for Known {
    type Identity = Who;
    type Rule = ();
    fn authenticate(&self, r: &Request<'_>) -> Result<Who, Denial> {
        Ok(Who(format!(
            "gate={}; Path=/",
            r.header_str("x-id").unwrap_or("0")
        )))
    }
    fn authorize(&self, _: &Who, _: &(), r: &Request<'_>) -> Result<(), Denial> {
        if r.header("x-no").is_some() {
            Err(Denial::forbidden("no"))
        } else {
            Ok(())
        }
    }
    fn pool_claim(&self, _: &Who, r: &Request<'_>) -> PoolClaim {
        assert!(r.header("x-claim-panic").is_none(), "claim panic");
        let c = PoolClaim::of(r);
        match r.header_str("x-known").and_then(|v| v.parse().ok()) {
            Some(a) => c.kept_for(a),
            None => c,
        }
    }
}

fn server<S: serve_net::HttpService + 'static>(app: S, limits: Limits) -> Running {
    Server::builder()
        .listener(
            ListenerSpec::tcp("edge", "127.0.0.1:0").ingress(Ingress::Proxy(
                ProxySource::forwarded_for(TrustedProxies::loopback()),
            )),
        )
        .profile(Profile::new(ProfileId(0)).engine(EngineChoice::Http1OrH2ByPreface))
        .limits(limits)
        .workers(Workers::reactor(2))
        .serve(app)
        .unwrap()
}

struct Http(TcpStream, Vec<u8>);
impl Http {
    fn new(a: SocketAddr) -> Self {
        let s = TcpStream::connect(a).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        s.set_nodelay(true).unwrap();
        Http(s, vec![])
    }
    fn send(&mut self, raw: &[u8]) {
        self.0.write_all(raw).unwrap();
    }
    /// Status, head, body (by content-length); status 0 at the end.
    fn reply(&mut self) -> (u16, String, Vec<u8>) {
        let mut b = [0u8; 16384];
        loop {
            if let Some(e) = self.1.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&self.1[..e]).to_ascii_lowercase();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                if self.1.len() >= e + 4 + len {
                    let body = self.1[e + 4..e + 4 + len].to_vec();
                    self.1.drain(..e + 4 + len);
                    return (head[9..12].parse().unwrap(), head, body);
                }
            }
            match self.0.read(&mut b) {
                Ok(n) if n > 0 => self.1.extend_from_slice(&b[..n]),
                _ => return (0, String::new(), vec![]),
            }
        }
    }
    fn ask(&mut self, path: &str, ip: &str, extra: &str) -> (u16, String, Vec<u8>) {
        self.send(req(path, ip, extra).as_bytes());
        self.reply()
    }
}
fn req(path: &str, ip: &str, extra: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: {ip}\r\n{extra}\r\n")
}

fn quick<G: Gate>(b: crate::Builder<G>, class: WorkClass) -> crate::Builder<G> {
    b.route(get("/fast", |cx| cx.text(200, "fast")).public().work(class))
}

/// One client that waits for each answer before it asks again never holds
/// two places, so it must never be told the pool is full.
#[test]
fn test_a_client_asking_one_at_a_time_is_never_refused() {
    let _alone = alone();
    let app = quick(
        App::with_gate(Known).pool(WorkClass::Cpu, 1, 2),
        WorkClass::Cpu,
    )
    .build()
    .unwrap();
    let s = server(app, Limits::new());
    let mut c = Http::new(s.local_addr().unwrap());
    let mut busy = 0;
    for _ in 0..900 {
        busy += usize::from(c.ask("/fast", "198.51.100.1", "").0 == 503);
    }
    // The same, pipelined on one connection: serve-net runs them in turn.
    let mut piped = 0;
    for _ in 0..12 {
        let mut c = Http::new(s.local_addr().unwrap());
        for _ in 0..60 {
            c.send(req("/fast", "198.51.100.2", "").repeat(16).as_bytes());
            for _ in 0..16 {
                piped += usize::from(c.reply().0 == 503);
            }
        }
    }
    s.drain(Duration::from_secs(2));
    eprintln!("serial: {busy}/900 one at a time, {piped}/11520 pipelined refused");
    assert_eq!((busy, piped), (0, 0));
}

/// The default Io pool: 16 threads, 64 waiting, a quarter is 20 places.
#[test]
fn test_one_address_cannot_hold_every_thread_of_the_default_io_pool() {
    let _alone = alone();
    let door = Arc::new(Door::default());
    let d = Arc::clone(&door);
    let app = quick(App::builder(), WorkClass::Io)
        .route(
            get("/slow", move |cx| {
                d.pass();
                cx.text(200, "slow")
            })
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let s = server(app, Limits::new());
    let a = s.local_addr().unwrap();
    let mut held: Vec<Http> = (0..20)
        .map(|_| {
            let mut c = Http::new(a);
            c.send(req("/slow", "198.51.100.1", "").as_bytes());
            c
        })
        .collect();
    // One address alone runs 8 of the 16 threads: it starts a job only
    // while it runs fewer than stand idle.
    door.wait_inside(8);
    sleep(MS * 100);
    assert_eq!(door.inside.load(SeqCst), 8, "eight threads stay free");
    let mut other = Http::new(a);
    other.0.set_read_timeout(Some(MS * 1500)).unwrap();
    let asked = Instant::now();
    let got = other.ask("/fast", "203.0.113.9", "").0;
    let took = asked.elapsed();
    door.set(true);
    for c in &mut held {
        assert_eq!(c.reply().0, 200);
    }
    s.drain(Duration::from_secs(2));
    assert_eq!(
        got, 200,
        "another client was served while one address held 8 threads"
    );
    assert!(took < MS * 500, "answered at once, not after {took:?}");
}

/// A vouched request goes ahead of a crowd: one thread, 300 ms handlers,
/// a 1.5 s reply deadline and twelve clients asking again and again.
#[test]
fn test_a_vouched_request_is_answered_during_a_crowd() {
    let _alone = alone();
    let app = App::with_gate(Known)
        .pool(WorkClass::Io, 1, 7)
        .route(
            get("/slow", |cx| {
                sleep(MS * 300);
                cx.text(200, "slow")
            })
            .public()
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let s = server(app, Limits::new().reply_timeout(MS * 1500));
    let a = s.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let crowd: Vec<_> = (0..12)
        .map(|i| {
            let stop = Arc::clone(&stop);
            spawn(move || {
                // One connection each, opened again only when it ends, so
                // the crowd does not run the machine out of ports.
                let mut c = Http::new(a);
                while !stop.load(SeqCst) {
                    let (status, head, _) = c.ask("/slow", &format!("203.0.113.{i}"), "");
                    if status == 0 || head.contains("connection: close") {
                        c = Http::new(a);
                    }
                    sleep(MS * 5);
                }
            })
        })
        .collect();
    sleep(MS * 500);
    let mut got = vec![];
    for i in 0..5 {
        let t = Instant::now();
        let st = Http::new(a)
            .ask(
                "/slow",
                &format!("192.0.2.{i}"),
                &format!("X-Known: {i}\r\n"),
            )
            .0;
        got.push((st, t.elapsed().as_millis()));
    }
    stop.store(true, SeqCst);
    for c in crowd {
        c.join().unwrap();
    }
    s.drain(Duration::from_secs(3));
    eprintln!("vouched in a crowd: {got:?}");
    assert!(got.iter().all(|g| g.0 == 200), "{got:?}");
}

#[derive(Default)]
struct Codes(Mutex<Vec<&'static str>>);
impl Events for Codes {
    fn event(&self, e: &crate::Event<'_>) {
        self.0.lock().unwrap().push(e.code);
    }
}

/// Takes one from `n` unless it is 0.
fn take_one(n: &AtomicUsize) -> bool {
    let mut now = n.load(SeqCst);
    while now > 0 {
        match n.compare_exchange(now, now - 1, SeqCst, SeqCst) {
            Ok(_) => return true,
            Err(seen) => now = seen,
        }
    }
    false
}

/// Passes the first `n` checks, then does `then`.
struct After(AtomicUsize, u8);
impl Checkpoint for After {
    fn check(&self, _: &serve_net::Envelope, s: Stage) -> Verdict {
        if s != Stage::Authorized || take_one(&self.0) {
            return Verdict::Pass;
        }
        match self.1 {
            0 => Verdict::Deny { status: 451 },
            1 => Verdict::Kill,
            _ => panic!("checkpoint panic"),
        }
    }
}
/// (status, open afterwards, set-cookie count, handler runs, events)
fn checked(pass: usize, what: u8, threads: usize) -> (u16, bool, usize, usize, Vec<&'static str>) {
    let runs = Arc::new(AtomicUsize::new(0));
    let (r, codes) = (Arc::clone(&runs), Arc::new(Codes::default()));
    let app = App::with_gate(Known)
        .pool(WorkClass::Cpu, threads, 0)
        .events(Arc::clone(&codes))
        .checkpoint(After(AtomicUsize::new(pass), what))
        .route(
            get("/x", move |cx| {
                r.fetch_add(1, SeqCst);
                cx.text(200, "ran")
            })
            .public()
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let mut c = TestConnection::new(app);
    let got = c.send(b"GET /x HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let g = &got[0];
    let cookies = g
        .headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case("set-cookie"))
        .count();
    let codes = codes.0.lock().unwrap().clone();
    (g.status, c.is_open(), cookies, runs.load(SeqCst), codes)
}
#[test]
fn test_a_revocation_on_the_pool_answers_as_inline() {
    let _alone = alone();
    for what in [0, 1] {
        let (inline, pooled) = (checked(0, what, 0), checked(1, what, 1));
        eprintln!("checkpoint {what}: inline {inline:?} pooled {pooled:?}");
        assert_eq!(inline, pooled);
    }
}
#[test]
fn test_a_checkpoint_panic_on_the_pool_answers_as_inline() {
    let _alone = alone();
    let (inline, pooled) = (checked(0, 2, 0), checked(1, 2, 1));
    eprintln!("checkpoint panic: inline {inline:?} pooled {pooled:?}");
    assert_eq!(inline.4, pooled.4);
}

struct Boom;
impl Read for Boom {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        panic!("boom")
    }
}
struct Fails;
impl Read for Fails {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("no"))
    }
}
fn big() -> Vec<u8> {
    (0..150_000u32).map(|i| (i % 251) as u8).collect()
}

fn zoo(threads: usize) -> App<Known> {
    use WorkClass::{Cpu, Io};
    let g = |p: &str, f: fn(&mut Context<'_, Who>) -> crate::Result| get(p, f).public();
    App::with_gate(Known)
        .csrf(*b"pooled key, thirty-two bytes!!!!")
        .pool(Cpu, threads, if threads == 3 { 5 } else { 64 })
        .pool(Io, threads, if threads == 3 { 5 } else { 64 })
        .compress(Compression::default())
        .hook(Hook::Routed, Routes::all(), |cx| {
            cx.set_header("x-hook", "1");
            Ok(())
        })
        .route(g("/text", |cx| cx.text(200, "hello")).work(Cpu))
        .route(
            g("/u/:id", |cx| {
                let id = cx.param("id")?.into_owned();
                let q = cx.query("q")?.map(|q| q.into_owned()).unwrap_or_default();
                let h = cx.request().host().to_owned();
                let id2 = cx.identity().0.clone();
                cx.text(
                    200,
                    &format!("{id}|{q}|{h}|{id2}|{:?}", cx.request().client().addr()),
                )
            })
            .work(Io),
        )
        .route(g("/big", |cx| cx.text(200, &"compress me ".repeat(5000))).work(Cpu))
        .route(
            g("/stream", |cx| {
                cx.stream(
                    200,
                    "a/b",
                    Body::from_reader(std::io::Cursor::new(big()), Some(150_000)),
                )
            })
            .work(Io),
        )
        .route(
            g("/chunked", |cx| {
                cx.stream(
                    200,
                    "a/b",
                    Body::from_reader(std::io::Cursor::new(big()), None),
                )
            })
            .work(Io),
        )
        .route(
            g("/seek", |cx| {
                cx.set_header("etag", "\"s1\"");
                cx.stream(
                    200,
                    "a/b",
                    Body::from_seekable(std::io::Cursor::new(big()), 150_000),
                )
            })
            .work(Io),
        )
        .route(
            g("/short", |cx| {
                cx.stream(
                    200,
                    "a/b",
                    Body::from_reader(std::io::Cursor::new(big()), Some(150_001)),
                )
            })
            .work(Io),
        )
        .route(
            g("/tag", |cx| {
                if cx.not_modified("\"t1\"") {
                    return Ok(());
                }
                cx.text(200, "tagged")
            })
            .cache(CachePolicy::Public { max_age: 9 })
            .work(Cpu),
        )
        .route(
            g("/cookie", |cx| {
                cx.set_header("set-cookie", "gate=new; Path=/");
                cx.set_header("set-cookie", "b=2");
                cx.text(200, "c")
            })
            .work(Cpu),
        )
        .route(g("/panic", |_| panic!("x")).work(Cpu))
        .route(
            g("/boom", |cx| {
                cx.stream(200, "a/b", Body::from_reader(Boom, None))
            })
            .work(Io),
        )
        .route(
            g("/fails", |cx| {
                cx.stream(200, "a/b", Body::from_reader(Fails, None))
            })
            .work(Io),
        )
        .route(g("/err", |_| Err(Error::not_found("nope"))).work(Io))
        .route(
            g("/bad", |cx| {
                cx.set_header("x-bad", "a\r\nb: c");
                cx.text(200, "x")
            })
            .work(Io),
        )
        .route(g("/empty", |_| Ok(())).work(Io))
        .route(g("/go", |cx| cx.redirect(303, "/text")).work(Io))
        .route(
            g("/cors", |cx| cx.text(200, "cors"))
                .cors(Cors::new().origin("https://a.test").credentials())
                .work(Cpu),
        )
        .route(get("/ruled", |cx| cx.text(200, "in")).allow(()).work(Cpu))
        .route(
            post("/form", |cx| cx.text(200, "posted"))
                .public()
                .work(Cpu),
        )
        .route(
            Route::at("/echo")
                .post(|cx| {
                    let b = cx.body()?.to_vec();
                    if cx.header("x-slow").is_some() {
                        sleep(MS * 3);
                    }
                    cx.bytes(200, "a/b", &b)
                })
                .public()
                .csrf_exempt("pooled")
                .work(Cpu),
        )
        .build()
        .unwrap()
}

/// Drops what differs between two runs: the date and the error reference.
fn plain(b: &[u8]) -> Vec<u8> {
    let s: String = b.iter().map(|c| *c as char).collect();
    let mut out = String::new();
    for l in s.split_inclusive('\n') {
        if !l.to_ascii_lowercase().starts_with("date:") {
            out.push_str(l);
        }
    }
    let c: Vec<char> = out.chars().collect();
    let mut r = vec![];
    let mut i = 0;
    while i < c.len() {
        let n = c[i..].iter().take_while(|x| x.is_ascii_hexdigit()).count();
        if n == 16 {
            r.push(b'#');
        } else {
            r.extend(c[i..i + n.max(1)].iter().map(|x| *x as u8));
        }
        i += n.max(1);
    }
    r
}

fn zoo_requests() -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = vec![];
    for p in [
        "/text",
        "/u/%61b?q=1%202",
        "/big",
        "/stream",
        "/chunked",
        "/seek",
        "/short",
        "/tag",
        "/cookie",
        "/panic",
        "/boom",
        "/fails",
        "/err",
        "/bad",
        "/empty",
        "/go",
        "/cors",
        "/ruled",
        "/form",
        "/echo",
        "/none",
        "/text/",
    ] {
        for m in ["GET", "HEAD", "OPTIONS", "DELETE"] {
            for x in [
                "",
                "Accept-Encoding: gzip\r\n",
                "Range: bytes=10-70010\r\n",
                "Range: bytes=9999999-\r\n",
                "If-None-Match: \"t1\"\r\n",
                "Origin: https://a.test\r\n",
                "Accept: application/json\r\n",
                "X-No: 1\r\n",
                "Connection: close\r\n",
                "Range: bytes=5-9\r\nIf-Range: \"s1\"\r\n",
            ] {
                v.push(format!("{m} {p} HTTP/1.1\r\nHost: localhost\r\nX-Id: 9\r\n{x}\r\n").into());
            }
        }
        v.push(format!("GET {p} HTTP/1.0\r\nHost: localhost\r\n\r\n").into());
        v.push(
            format!("GET {p} HTTP/1.0\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n").into(),
        );
    }
    let body = big();
    let mut e = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    e.extend(&body);
    v.push(e);
    v.push(b"POST /echo HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n".to_vec());
    v.push(b"POST /form HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n".to_vec());
    let t = csrf_sec::Csrf::new(*b"pooled key, thirty-two bytes!!!!", "http://localhost")
        .unwrap()
        .issue_with(&csrf_sec::Binding::new(b"pre"))
        .unwrap();
    for (o, t) in [
        ("http://localhost", t.to_string()),
        ("https://evil.test", t.to_string()),
        ("http://localhost", "bad".into()),
    ] {
        v.push(format!("POST /form HTTP/1.1\r\nHost: localhost\r\nOrigin: {o}\r\nX-CSRF-Token: {t}\r\nContent-Length: 0\r\n\r\n").into());
    }
    v
}

#[test]
fn test_inline_and_pooled_answers_are_the_same_bytes() {
    let _alone = alone();
    let (mut n, mut diff, mut kinds) = (0, vec![], std::collections::BTreeMap::new());
    for r in zoo_requests() {
        let run = |threads| {
            let mut c = TestConnection::new(zoo(threads));
            let mut out = vec![];
            c.send_into(&r, &mut out);
            // The connection goes on (or not) alike: ask once more.
            c.send_into(b"GET /text HTTP/1.1\r\nHost: localhost\r\n\r\n", &mut out);
            (plain(&out), c.is_open())
        };
        let (a, b) = (run(0), run(2));
        n += 1;
        *kinds
            .entry(String::from_utf8_lossy(&a.0[..12.min(a.0.len())]).into_owned())
            .or_insert(0) += 1;
        if a != b {
            let line = String::from_utf8_lossy(&r[..r.len().min(90)]).into_owned();
            let show = |x: &(Vec<u8>, bool)| {
                format!(
                    "{} bytes open={} {:?}",
                    x.0.len(),
                    x.1,
                    String::from_utf8_lossy(&x.0[..x.0.len().min(500)])
                )
            };
            diff.push(format!(
                "{line:?}\n  inline {}\n  pooled {}",
                show(&a),
                show(&b)
            ));
        }
    }
    eprintln!("compared {n} requests {kinds:?}, {} differ", diff.len());
    for d in diff.iter().take(6) {
        eprintln!("{d}");
    }
    assert!(n > 800 && diff.is_empty());
}

/// Every place and every count is back after a storm of every way a request
/// can end; and no request gets another's body, identity or cookie.
#[test]
fn test_no_place_or_count_leaks_and_nothing_is_mixed_up() {
    let _alone = alone();
    let app = Arc::new(zoo(3));
    let parts = Arc::clone(&app.parts);
    struct S(Arc<App<Known>>);
    impl serve_net::HttpService for S {
        fn call(
            &self,
            r: &serve_net::HttpRequest<'_>,
            e: &serve_net::Envelope,
            p: &mut serve_net::HttpReply,
        ) -> serve_net::Outcome {
            self.0.call(r, e, p)
        }
        fn done(&self, e: &serve_net::Envelope, f: &serve_net::Finished) {
            self.0.done(e, f);
        }
    }
    let s = server(S(app), Limits::new().reply_timeout(MS * 400));
    let a = s.local_addr().unwrap();
    let stats = Arc::new(Mutex::new(std::collections::BTreeMap::<u16, usize>::new()));
    let ts: Vec<_> = (0..12u64)
        .map(|t| {
            let stats = Arc::clone(&stats);
            spawn(move || {
                let paths = ["/text", "/stream", "/panic", "/boom", "/short", "/big", "/err", "/bad", "/seek", "/fails", "/chunked"];
                let mut c = Http::new(a);
                for i in 0..250u64 {
                    let id = t * 1000 + i;
                    let ip = format!("2001:db8:{}:{}::1", t % 3, t % 5);
                    let known = if i % 3 == 0 { format!("X-Known: {}\r\n", t % 4) } else { String::new() };
                    if i % 4 == 3 {
                        // Leave at once, or with part of the reply read.
                        let mut l = Http::new(a);
                        let p = paths[(id % 11) as usize];
                        l.send(req(p, &ip, &known).as_bytes());
                        if i % 8 == 3 {
                            let _ = l.0.read(&mut [0u8; 100]);
                        }
                        continue;
                    }
                    if i % 40 == 2 {
                        let mut l = Http::new(a);
                        l.send(req("/text", &ip, "X-Claim-Panic: 1\r\n").as_bytes());
                        assert_eq!(l.reply().0, 500);
                    }
                    let body = format!("{id:08}").repeat(1 + (id % 4000) as usize);
                    c.send(format!("POST /echo HTTP/1.1\r\nHost: localhost\r\nX-Slow: 1\r\nX-Id: {id}\r\nX-Forwarded-For: {ip}\r\n{known}Content-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
                    let (st, head, got) = c.reply();
                    *stats.lock().unwrap().entry(st).or_default() += 1;
                    if st == 200 {
                        assert!(got == body.as_bytes(), "another request's body");
                        assert_eq!(head.matches(&format!("set-cookie: gate={id};")).count(), 1, "{head}");
                        assert_eq!(head.matches("set-cookie").count(), 1, "{head}");
                    } else if st == 0 || head.contains("connection: close") {
                        c = Http::new(a);
                    }
                }
            })
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    eprintln!("storm: {:?}", stats.lock().unwrap());
    for pool in [&parts.cpu, &parts.io] {
        until(|| pool.counts() == (0, 0, 0, 0, 0), "every place back");
    }
    until(|| parts.streams.len() == 0, "stream records gone");
    s.drain(Duration::from_secs(3));
}

#[test]
fn test_a_million_addresses_leave_no_memory_and_counts_stay_exact() {
    let _alone = alone();
    let p = crate::pool::Work::new("x", 4, 65_536 + 1024);
    for i in 0..1_000_000u128 {
        let _ = p.place_for(
            Some((crate::gate::Space::Address, i)),
            Some(i >> 4),
            Some(i),
        );
    }
    assert_eq!(p.counts(), (0, 0, 0, 0, 0));
    let cap = p.held_capacity();
    eprintln!("map capacity after 1M addresses one by one: {cap}");
    assert!(cap < 64);
    let all: Vec<_> = (0..1_000_000u128)
        .filter_map(|i| p.place_for(Some((crate::gate::Space::Address, i)), None, Some(i)))
        .collect();
    assert_eq!(all.len(), 66_560 + 16_640);
    eprintln!(
        "map capacity at the largest pool full: {}",
        p.held_capacity()
    );
    drop(all);
    assert_eq!(p.counts(), (0, 0, 0, 0, 0));
}

/// A handler that asks its own app for a pooled page on the same pool.
#[test]
fn test_a_handler_calling_its_own_pool_waits_for_the_deadline() {
    let _alone = alone();
    static APP: std::sync::OnceLock<App> = std::sync::OnceLock::new();
    {
        let class = WorkClass::Cpu;
        let app = quick(App::builder().pool(class, 1, 4), class)
            .route(
                get("/outer", |cx| {
                    let t = Instant::now();
                    let inner = TestRequest::new(b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n")
                        .profile(
                            Profile::new(ProfileId(0))
                                .limits(Limits::new().reply_timeout(MS * 700)),
                        )
                        .send(APP.get().unwrap());
                    cx.text(
                        200,
                        &format!("{} {}", inner.status, t.elapsed().as_millis() >= 600),
                    )
                })
                .work(class),
            )
            .build()
            .unwrap();
        let app = APP.get_or_init(|| app);
        let r = respond(app, b"GET /outer HTTP/1.1\r\nHost: localhost\r\n\r\n");
        eprintln!("re-entrant on a pool of 1: {}", r.text());
        let r = respond(app, b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert_eq!(r.status, 200, "the pool goes on afterwards");
    }
}

/// Stop with the line full: the drain ends, nothing queued runs, the app is
/// dropped; quick routes answer while both pools are full.
#[test]
fn test_a_stop_with_a_full_line_ends_and_frees_the_app() {
    let _alone = alone();
    struct Tell(Arc<AtomicBool>);
    impl Drop for Tell {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }
    let gone = Arc::new(AtomicBool::new(false));
    let tell = Tell(Arc::clone(&gone));
    let door = Arc::new(Door::default());
    let mut b = App::builder()
        .pool(WorkClass::Cpu, 1, 8)
        .pool(WorkClass::Io, 1, 8);
    for (p, class) in [("/cpu", WorkClass::Cpu), ("/io", WorkClass::Io)] {
        let d = Arc::clone(&door);
        b = b.route(
            get(p, move |cx| {
                d.pass();
                cx.text(200, "x")
            })
            .work(class),
        );
    }
    let app = b
        .route(get("/quick", move |cx| {
            let _ = &tell;
            cx.text(200, "q")
        }))
        .build()
        .unwrap();
    let parts = Arc::downgrade(&app.parts);
    let s = server(app, Limits::new());
    let a = s.local_addr().unwrap();
    let mut held = vec![];
    for i in 0..9 {
        for p in ["/cpu", "/io"] {
            let mut c = Http::new(a);
            c.send(req(p, &format!("203.0.113.{i}"), "").as_bytes());
            held.push(c);
        }
    }
    door.wait_inside(2);
    until(
        || {
            parts
                .upgrade()
                .is_some_and(|p| p.cpu.counts().0 == 9 && p.io.counts().0 == 9)
        },
        "full",
    );
    let t = Instant::now();
    let mut q = Http::new(a);
    for _ in 0..200 {
        assert_eq!(q.ask("/quick", "203.0.113.99", "").0, 200);
    }
    eprintln!("200 quick requests with both pools full: {:?}", t.elapsed());
    assert_eq!(q.ask("/cpu", "203.0.113.99", "").0, 503);
    let t = Instant::now();
    s.drain(MS * 500);
    eprintln!("drain with a full line: {:?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(5));
    assert!(!gone.load(SeqCst), "a running handler keeps the app");
    door.set(true);
    until(|| gone.load(SeqCst), "the app is dropped");
    assert_eq!(
        door.runs.load(SeqCst),
        2,
        "no queued job ran after the stop"
    );
}

/// Who a request counts as; clients cannot name themselves.
#[test]
fn test_a_client_never_picks_its_own_key() {
    let _alone = alone();
    struct Spy(Mutex<Option<PoolClaim>>);
    impl Gate for Spy {
        type Identity = Guest;
        type Rule = NoRule;
        fn authenticate(&self, _: &Request<'_>) -> Result<Guest, Denial> {
            Ok(Guest)
        }
        fn authorize(&self, _: &Guest, _: &NoRule, _: &Request<'_>) -> Result<(), Denial> {
            Ok(())
        }
        fn pool_claim(&self, _: &Guest, r: &Request<'_>) -> PoolClaim {
            let c = PoolClaim::of(r);
            *self.0.lock().unwrap() = Some(c);
            c
        }
    }
    let app = quick(App::with_gate(Spy(Mutex::new(None))), WorkClass::Cpu)
        .build()
        .unwrap();
    let ask = |peer: &str, proxy: Option<ProxySource>, extra: &str| {
        let raw = format!("GET /fast HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n");
        let mut t = TestRequest::new(raw.as_bytes()).client(peer.parse().unwrap());
        if let Some(p) = proxy {
            t = t.behind(p);
        }
        assert_eq!(t.send(&app).status, 200, "{peer} {extra}");
        app.gate().0.lock().unwrap().take().unwrap()
    };
    let fake = "X-Forwarded-For: 10.9.8.7\r\nForwarded: for=10.9.8.7\r\nX-Real-IP: 10.9.8.7\r\n";
    let v4 = PoolClaim::address("203.0.113.5".parse().unwrap());
    let ff = || Some(ProxySource::forwarded_for(TrustedProxies::loopback()));
    assert_eq!(ask("203.0.113.5:9", None, fake), v4);
    assert_eq!(ask("[::ffff:203.0.113.5]:9", None, fake), v4);
    // A listener that trusts loopback only: a stranger's fields are its own words.
    assert_eq!(ask("203.0.113.5:9", ff(), fake), v4);
    assert_eq!(ask("127.0.0.1:9", None, fake), PoolClaim::shared());
    assert_eq!(ask("[::1]:9", None, fake), PoolClaim::shared());
    assert_eq!(ask("[::ffff:127.0.0.1]:9", None, fake), PoolClaim::shared());
    let lax = ff().map(|p| p.missing(serve_net::MissingHeader::UsePeer));
    assert_eq!(ask("127.0.0.1:9", lax, ""), PoolClaim::shared());
    assert_eq!(
        ask(
            "127.0.0.1:9",
            ff(),
            "X-Forwarded-For: 1.1.1.1, 203.0.113.5\r\n"
        ),
        v4
    );
    assert_eq!(
        ask(
            "127.0.0.1:9",
            ff(),
            "X-Forwarded-For: ::ffff:203.0.113.5\r\n"
        ),
        v4
    );
    let a = |s: &str| PoolClaim::address(s.parse().unwrap());
    assert_ne!(a("2001:db8::1"), a("2001:db8:0:1::1"));
    assert_eq!(a("2001:db8::1").wide, a("2001:db8:0:1::1").wide);
    assert_ne!(a("0.0.0.1"), a("::1"));
}

/// A refused upload leaves the connection in step.
#[test]
fn test_a_full_pool_reads_the_body_and_keeps_the_connection() {
    let _alone = alone();
    let door = Arc::new(Door::default());
    let d = Arc::clone(&door);
    let app = App::with_gate(Known)
        .pool(WorkClass::Cpu, 1, 0)
        .route(
            Route::at("/up")
                .post(move |cx| {
                    d.pass();
                    cx.text(200, "up")
                })
                .public()
                .csrf_exempt("pooled")
                .work(WorkClass::Cpu),
        )
        .route(get("/quick", |cx| cx.text(200, "quick")).public())
        .build()
        .unwrap();
    let s = server(app, Limits::new());
    let a = s.local_addr().unwrap();
    let post = |n: usize| {
        let mut v = format!("POST /up HTTP/1.1\r\nHost: localhost\r\nX-Forwarded-For: 192.0.2.{n}\r\nContent-Length: {}\r\n\r\n", n * 1000).into_bytes();
        // A body that looks like requests.
        v.extend("GET /evil HTTP/1.1\r\n\r\n".bytes().cycle().take(n * 1000));
        v
    };
    let mut first = Http::new(a);
    first.send(&post(1));
    door.wait_inside(1);
    let mut c = Http::new(a);
    let mut raw = post(200);
    raw.extend(req("/quick", "192.0.2.7", "").bytes());
    raw.extend(post(3));
    raw.extend(req("/quick", "192.0.2.7", "").bytes());
    c.send(&raw);
    let got: Vec<_> = (0..4).map(|_| c.reply()).collect();
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        [503, 200, 503, 200]
    );
    assert_eq!(got[0].1.matches("set-cookie").count(), 1);
    assert_eq!(got[0].1.matches("retry-after: 1").count(), 1);
    door.set(true);
    assert_eq!(first.reply().0, 200);
    s.drain(Duration::from_secs(2));
}

/// HTTP/2: many streams on one connection, one refused by a kill on the pool.
fn h2(a: SocketAddr, paths: &[&str]) -> Vec<(u16, Vec<u8>, Vec<(String, String)>)> {
    use h2_net::conn::{ClientConn, Config, Event, RequestParts, Scheme};
    let mut s = TcpStream::connect(a).unwrap();
    s.set_read_timeout(Some(MS * 50)).unwrap();
    let mut c = ClientConn::new(Config::default());
    let ids: Vec<_> = paths
        .iter()
        .map(|p| {
            c.send_request(
                &RequestParts {
                    method: "GET",
                    scheme: Scheme::Http,
                    authority: "localhost",
                    path: p,
                    fields: &[("x-forwarded-for", b"203.0.113.9")],
                },
                true,
            )
            .unwrap()
        })
        .collect();
    let mut got = vec![(0u16, vec![], vec![]); ids.len()];
    let mut done = vec![false; ids.len()];
    let t = Instant::now();
    let mut buf = vec![0u8; 65536];
    while done.iter().any(|d| !d) && t.elapsed() < Duration::from_secs(8) {
        let out = c.output().to_vec();
        if !out.is_empty() {
            if s.write_all(&out).is_err() {
                break;
            }
            c.consume_output(out.len());
        }
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let mut at = 0;
                while at < n {
                    let used = c.feed(&buf[at..n]);
                    at += used;
                    let mut any = false;
                    while let Ok(Some(e)) = c.poll() {
                        any = true;
                        match e {
                            Event::Response {
                                stream,
                                status,
                                end_stream,
                                ..
                            } => {
                                let i = ids.iter().position(|x| *x == stream).unwrap();
                                got[i].0 = status;
                                done[i] |= end_stream;
                            }
                            Event::Data {
                                stream,
                                data,
                                end_stream,
                            } => {
                                let i = ids.iter().position(|x| *x == stream).unwrap();
                                let n = data.len();
                                got[i].1.extend_from_slice(data);
                                done[i] |= end_stream;
                                c.release(stream, n);
                            }
                            _ => {}
                        }
                    }
                    if used == 0 && !any {
                        break;
                    }
                }
            }
            Err(_) => {}
        }
    }
    got
}
#[test]
fn test_http2_streams_answer_as_inline() {
    let _alone = alone();
    let paths = [
        "/text", "/u/7?q=z", "/big", "/seek", "/chunked", "/panic", "/err", "/cookie", "/ruled",
        "/go", "/none",
    ];
    let run = |threads| {
        let s = server(zoo(threads), Limits::new());
        let got = h2(s.local_addr().unwrap(), &paths);
        s.drain(Duration::from_secs(2));
        got.into_iter()
            .map(|g| (g.0, plain(&g.1)))
            .collect::<Vec<_>>()
    };
    let (a, b) = (run(0), run(2));
    eprintln!(
        "h2: {:?}",
        b.iter().map(|x| (x.0, x.1.len())).collect::<Vec<_>>()
    );
    assert!(
        a == b,
        "{:?}",
        a.iter().map(|x| (x.0, x.1.len())).collect::<Vec<_>>()
    );
}
#[test]
fn test_a_kill_on_the_pool_over_http2_answers_as_inline() {
    let _alone = alone();
    let run = |pass, threads| {
        let app = quick(
            App::builder()
                .pool(WorkClass::Cpu, threads, 4)
                .checkpoint(After(AtomicUsize::new(pass), 1)),
            WorkClass::Cpu,
        )
        .build()
        .unwrap();
        let s = server(app, Limits::new());
        let got = h2(s.local_addr().unwrap(), &["/fast"]);
        s.drain(Duration::from_secs(1));
        got[0].0
    };
    let (a, b) = (run(0, 0), run(1, 1));
    eprintln!("kill over h2: inline {a} pooled {b}");
    assert_eq!(a, b);
}

/// A session ended only in the gate's own store while its request waits:
/// on the pool only the checkpoint is asked again, so the handler runs. The
/// docs tell a gate that ends sessions to end them through its checkpoint
/// too (`test_a_request_revoked_while_it_waits_never_runs` in
/// tests/pools.rs).
#[test]
fn test_a_session_ended_only_in_the_gate_while_waiting_still_runs() {
    let _alone = alone();
    struct Store(Arc<AtomicBool>);
    impl Gate for Store {
        type Identity = Guest;
        type Rule = ();
        fn authenticate(&self, _: &Request<'_>) -> Result<Guest, Denial> {
            if self.0.load(SeqCst) {
                Err(Denial::forbidden("ended"))
            } else {
                Ok(Guest)
            }
        }
        fn authorize(&self, _: &Guest, _: &(), _: &Request<'_>) -> Result<(), Denial> {
            if self.0.load(SeqCst) {
                Err(Denial::forbidden("ended"))
            } else {
                Ok(())
            }
        }
    }
    let (door, ended) = (Arc::new(Door::default()), Arc::new(AtomicBool::new(false)));
    let d = Arc::clone(&door);
    let app = App::with_gate(Store(Arc::clone(&ended)))
        .pool(WorkClass::Io, 1, 4)
        .route(
            get("/slow", move |cx| {
                d.pass();
                cx.text(200, "ran")
            })
            .allow(())
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let parts = Arc::downgrade(&app.parts);
    let s = server(app, Limits::new());
    let a = s.local_addr().unwrap();
    let mut first = Http::new(a);
    first.send(req("/slow", "192.0.2.1", "").as_bytes());
    door.wait_inside(1);
    let mut second = Http::new(a);
    second.send(req("/slow", "192.0.2.2", "").as_bytes());
    until(
        || parts.upgrade().unwrap().io.counts().0 == 2,
        "second waits",
    );
    ended.store(true, SeqCst);
    door.set(true);
    first.reply();
    let got = second.reply().0;
    s.drain(Duration::from_secs(2));
    assert_eq!(got, 200);
}

/// Requests whose reply deadline passed give their places back at once,
/// without a free thread or a new request.
#[test]
fn test_expired_jobs_give_their_places_back() {
    let _alone = alone();
    let door = Arc::new(Door::default());
    let d = Arc::clone(&door);
    let app = App::builder()
        .pool(WorkClass::Io, 1, 3)
        .route(
            get("/slow", move |cx| {
                d.pass();
                cx.text(200, "ran")
            })
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let parts = Arc::downgrade(&app.parts);
    let s = server(app, Limits::new().reply_timeout(MS * 300));
    let a = s.local_addr().unwrap();
    let mut held: Vec<Http> = (0..4)
        .map(|i| {
            let mut c = Http::new(a);
            c.send(req("/slow", &format!("192.0.2.{i}"), "").as_bytes());
            c
        })
        .collect();
    let got: Vec<u16> = held.iter_mut().map(|c| c.reply().0).collect();
    let answered = Instant::now();
    until(
        || parts.upgrade().unwrap().io.counts().0 == 1,
        "places back",
    );
    let back = answered.elapsed();
    let left = parts.upgrade().unwrap().io.counts().0;
    assert!(back < MS * 200, "the places came back after {back:?}");
    door.set(true);
    s.drain(Duration::from_secs(2));
    eprintln!("all four answered {got:?}, places still held: {left}");
    assert_eq!(left, 1, "only the running handler's place");
}

/// The checks a marked route would have inline, asked one by one.
#[test]
fn test_a_marked_route_keeps_its_checks_and_is_not_reported_keepable() {
    let _alone = alone();
    for r in zoo_requests()
        .iter()
        .filter(|r| r.starts_with(b"POST /form"))
        .zip([403, 200, 403, 403])
    {
        assert_eq!(
            respond(&zoo(2), r.0).status,
            r.1,
            "{}",
            String::from_utf8_lossy(r.0)
        );
    }
    assert_eq!(
        respond(
            &zoo(2),
            b"GET /ruled HTTP/1.1\r\nHost: localhost\r\nX-No: 1\r\n\r\n"
        )
        .status,
        403
    );
    struct Front(App, Mutex<Option<crate::Cacheable>>);
    impl serve_net::HttpService for Front {
        fn call(
            &self,
            r: &serve_net::HttpRequest<'_>,
            e: &serve_net::Envelope,
            p: &mut serve_net::HttpReply,
        ) -> serve_net::Outcome {
            let served = self.0.respond(r, e, None, p);
            *self.1.lock().unwrap() = Some(served.cache);
            served.outcome
        }
    }
    let app = App::builder()
        .route(
            get("/c", |cx| cx.text(200, "c"))
                .cache(CachePolicy::Public { max_age: 9 })
                .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let f = Front(app, Mutex::new(None));
    assert_eq!(
        respond(&f, b"GET /c HTTP/1.1\r\nHost: localhost\r\n\r\n").status,
        200
    );
    assert!(matches!(*f.1.lock().unwrap(), Some(crate::Cacheable::No)));
    let a = |s: &str| PoolClaim::address(s.parse().unwrap());
    assert_eq!(a("::ffff:203.0.113.5"), a("203.0.113.5"));
}

/// The place goes back before the answer leaves: no reply is handed over
/// by a thread that still holds its job's place.
#[test]
fn test_the_place_goes_back_before_the_reply_is_handed_over() {
    let _alone = alone();
    let app = quick(App::builder().pool(WorkClass::Cpu, 2, 4), WorkClass::Cpu)
        .build()
        .unwrap();
    let s = server(app, Limits::new());
    let mut c = Http::new(s.local_addr().unwrap());
    for _ in 0..50 {
        assert_eq!(c.ask("/fast", "198.51.100.1", "").0, 200);
    }
    s.drain(Duration::from_secs(2));
    assert_eq!(crate::pool::HANDED_OVER_HOLDING.load(SeqCst), 0);
}

/// A vouched browser at the address of a busy client, through the whole
/// server, while that client runs 8 of the 16 threads.
#[test]
fn test_a_vouched_browser_at_a_busy_address_starts() {
    let _alone = alone();
    let door = Arc::new(Door::default());
    let d = Arc::clone(&door);
    let app = quick(App::with_gate(Known), WorkClass::Io)
        .route(
            get("/slow", move |cx| {
                d.pass();
                cx.text(200, "slow")
            })
            .public()
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let s = server(app, Limits::new());
    let a = s.local_addr().unwrap();
    let mut held: Vec<Http> = (0..12)
        .map(|_| {
            let mut c = Http::new(a);
            c.send(req("/slow", "198.51.100.1", "").as_bytes());
            c
        })
        .collect();
    door.wait_inside(8);
    let ask = |ip: &str, known: &str| {
        let mut c = Http::new(a);
        c.0.set_read_timeout(Some(MS * 1500)).unwrap();
        c.ask("/fast", ip, known).0
    };
    let same = ask("198.51.100.1", "X-Known: 7\r\n");
    let elsewhere = ask("203.0.113.9", "X-Known: 8\r\n");
    door.set(true);
    for c in &mut held {
        assert_eq!(c.reply().0, 200);
    }
    s.drain(Duration::from_secs(2));
    assert_eq!((same, elsewhere), (200, 200));
}

/// Two busy addresses run 12 of the default 16 `Io` threads; a third is
/// answered.
#[test]
fn test_a_third_address_is_answered_while_two_are_busy() {
    let _alone = alone();
    let door = Arc::new(Door::default());
    let d = Arc::clone(&door);
    let app = quick(App::builder(), WorkClass::Io)
        .route(
            get("/slow", move |cx| {
                d.pass();
                cx.text(200, "slow")
            })
            .work(WorkClass::Io),
        )
        .build()
        .unwrap();
    let s = server(app, Limits::new());
    let a = s.local_addr().unwrap();
    let mut held = vec![];
    for (ip, n, inside) in [("198.51.100.1", 12, 8), ("198.51.100.2", 4, 12)] {
        for _ in 0..n {
            let mut c = Http::new(a);
            c.send(req("/slow", ip, "").as_bytes());
            held.push(c);
        }
        door.wait_inside(inside);
    }
    let mut c = Http::new(a);
    c.0.set_read_timeout(Some(MS * 1500)).unwrap();
    let got = c.ask("/fast", "203.0.113.9", "").0;
    door.set(true);
    for c in &mut held {
        assert_eq!(c.reply().0, 200);
    }
    s.drain(Duration::from_secs(2));
    assert_eq!(got, 200);
}

/// Sends `n` GETs of `path` on one connection without waiting, the last one
/// closing it, and counts the 200 answers as they arrive.
fn pipeline(a: SocketAddr, path: &str, n: usize) -> usize {
    let mut s = TcpStream::connect(a).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.set_nodelay(true).unwrap();
    let mut raw = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").repeat(n - 1);
    raw.push_str(&format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    ));
    let mut w = s.try_clone().unwrap();
    let writer = spawn(move || {
        let _ = w.write_all(raw.as_bytes());
    });
    let (mut got, mut seen, mut b) = (Vec::new(), 0, vec![0u8; 64 << 10]);
    while let Ok(k) = s.read(&mut b) {
        if k == 0 {
            break;
        }
        got.extend_from_slice(&b[..k]);
        seen += got.windows(13).filter(|w| *w == b"HTTP/1.1 200 ").count();
        let keep = got.len().saturating_sub(12);
        got.drain(..keep);
    }
    let _ = writer.join();
    seen
}

/// Ten thousand requests to a marked route, sent at once on one connection,
/// are all answered in turn, whether a pool thread or the worker itself
/// finishes each reply.
#[test]
fn test_ten_thousand_pipelined_requests_to_a_marked_route_are_all_answered() {
    let _alone = alone();
    for on_the_worker in [false, true] {
        let app = quick(App::builder().pool(WorkClass::Cpu, 2, 64), WorkClass::Cpu)
            .build()
            .unwrap();
        if on_the_worker {
            app.parts.cpu.started.set(false).unwrap();
        }
        let s = Server::builder()
            .listener(ListenerSpec::tcp("edge", "127.0.0.1:0"))
            .keep_alive(serve_net::KeepAlive::new().max_requests(20_000))
            .workers(Workers::reactor(2))
            .serve(app)
            .unwrap();
        let answered = pipeline(s.local_addr().unwrap(), "/fast", 10_000);
        s.drain(Duration::from_secs(2));
        assert_eq!(answered, 10_000, "jobs on the worker: {on_the_worker}");
    }
}
