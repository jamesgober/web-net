//! Load on the work pools: quick routes stay quick while a route that
//! computes is kept busy, and a crowd, from one address or from many,
//! leaves room for others and for a browser the gate knows. One test at a
//! time, apart from the other tests, since each loads the machine.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use common::Client;
use serve_net::{Ingress, ListenerSpec, ProxySource, Server, TrustedProxies, WorkClass, Workers};
use web_net::{App, Denial, Gate, Request, get};

/// One load test at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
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
    write!(s, "{raw}\r\nConnection: close\r\n\r\n").unwrap();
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

/// Spins for `d` on the calling thread.
fn spin(d: Duration) -> u64 {
    let start = Instant::now();
    let mut x = 0u64;
    while start.elapsed() < d {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        std::hint::black_box(x);
    }
    x
}

/// Keeps a route whose handler computes for 20 ms busy from 16 clients, while one client times
/// requests to a quick route on its own connection: the quick route stays
/// quick, on one worker, two, and four.
#[test]
fn test_a_busy_cpu_route_leaves_quick_routes_fast() {
    let _alone = alone();
    for workers in [1, 2, 4] {
        let app = App::builder()
            .route(
                get("/compute", |cx| {
                    let x = spin(Duration::from_millis(20));
                    cx.text(200, &x.to_string())
                })
                .work(WorkClass::Cpu),
            )
            .route(get("/quick", |cx| cx.text(200, "ok")))
            .build()
            .unwrap();
        let server = serve(app, workers);
        let addr = server.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicUsize::new(0));
        let busy: Vec<_> = (0..16)
            .map(|_| {
                let (stop, answered) = (Arc::clone(&stop), Arc::clone(&answered));
                std::thread::spawn(move || {
                    let mut client = Client::new(addr);
                    while !stop.load(Ordering::Relaxed) {
                        let status = client.get("/compute", "");
                        assert!(matches!(status, 0 | 200 | 503), "{status}");
                        answered.fetch_add(1, Ordering::Relaxed);
                        if status == 503 {
                            // As a browser would: wait, then try again.
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(200));

        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.set_nodelay(true).unwrap();
        let mut times = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..50 {
            let t = Instant::now();
            s.write_all(b"GET /quick HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut got = Vec::new();
            while !got.ends_with(b"ok") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0);
                got.extend_from_slice(&buf[..n]);
            }
            times.push(t.elapsed());
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Relaxed);
        for t in busy {
            t.join().unwrap();
        }
        server.drain(Duration::from_secs(5));
        times.sort();
        let (median, worst) = (times[25], times[49]);
        assert!(answered.load(Ordering::Relaxed) > 0);
        // With the handler on the worker, every quick request would wait
        // behind the busy route's 20 ms computations (up to 16 of them).
        // The Cpu pool's default, a thread for every two cores, leaves the
        // other cores to the workers.
        assert!(
            median < Duration::from_millis(50) && worst < Duration::from_millis(500),
            "{workers} worker(s): median {median:?}, worst {worst:?}"
        );
    }
}

/// A route that computes for 20 ms, kept busy by 16 clients from `crowd`
/// addresses, while one person asks from a new browser and from a known
/// one. Statuses of their tries: (new, known).
fn one_person_during_a_crowd(crowd: u32, vouched: bool) -> (Vec<u16>, Vec<u16>) {
    let app = App::with_gate(Known)
        .pool(WorkClass::Cpu, 2, 6)
        .route(
            get("/work", |cx| {
                let x = spin(Duration::from_millis(20));
                cx.text(200, &x.to_string())
            })
            .work(WorkClass::Cpu),
        )
        .build()
        .unwrap();
    let server = serve_proxied(app, 2);
    let addr = server.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let next = Arc::new(AtomicUsize::new(0));
    let busy: Vec<_> = (0..16)
        .map(|_| {
            let (stop, next) = (Arc::clone(&stop), Arc::clone(&next));
            std::thread::spawn(move || {
                let mut client = Client::new(addr);
                while !stop.load(Ordering::Relaxed) {
                    let count = next.fetch_add(1, Ordering::Relaxed) as u32;
                    let n = count % crowd;
                    let ip = format!("10.{}.{}.{}", (n >> 16) & 255, (n >> 8) & 255, n & 255);
                    // Vouched: a new account each time, as from a thousand
                    // accounts signed up from the same place.
                    let known = if vouched {
                        format!("X-Known: {}\r\n", 1 + count % 1000)
                    } else {
                        String::new()
                    };
                    let status = client.get("/work", &format!("X-Forwarded-For: {ip}\r\n{known}"));
                    assert!(matches!(status, 0 | 200 | 503), "{status}");
                    if status == 503 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let mut new = Vec::new();
    let mut known = Vec::new();
    for _ in 0..5 {
        new.push(get_from(addr, "/work", "192.0.2.10", ""));
        known.push(get_from(addr, "/work", "192.0.2.10", "\r\nX-Known: 1"));
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    for t in busy {
        t.join().unwrap();
    }
    server.drain(Duration::from_secs(5));
    (new, known)
}

#[test]
fn test_a_crowd_from_one_address_leaves_room_for_everyone_else() {
    let _alone = alone();
    // One client holds at most a quarter: the person gets in from any browser.
    let (new, known) = one_person_during_a_crowd(1, false);
    assert!(new.iter().all(|s| *s == 200), "new browser: {new:?}");
    assert!(known.iter().all(|s| *s == 200), "known browser: {known:?}");
}

#[test]
fn test_a_crowd_from_a_thousand_addresses_leaves_room_for_a_known_browser() {
    let _alone = alone();
    // The open places are the crowd's; the kept ones are the known browser's.
    let (_new, known) = one_person_during_a_crowd(1000, false);
    assert!(known.iter().all(|s| *s == 200), "known browser: {known:?}");
}

#[test]
fn test_vouched_accounts_from_one_address_leave_room_for_a_known_browser() {
    let _alone = alone();
    // A thousand vouched accounts from one address hold one address's
    // share of the kept places; the known browser elsewhere gets the rest.
    let (_new, known) = one_person_during_a_crowd(1, true);
    assert!(known.iter().all(|s| *s == 200), "known browser: {known:?}");
}
