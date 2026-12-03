//! Downloads of a 100 MB file streamed with `Context::stream`, one at a time
//! and 64 at once, over real sockets. A counting allocator records the
//! peak heap the process holds above where it started: with a body read in
//! parts it stays near one buffer per download, not one file per download.
//!
//! `cargo bench --bench stream` (the file is made in the temp folder).

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::File;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serve_net::{ListenerSpec, Server};
use web_net::{App, Body, get};

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = NOW.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        let p = unsafe { System.realloc(ptr, layout, new) };
        if !p.is_null() {
            if new > layout.size() {
                let now =
                    NOW.fetch_add(new - layout.size(), Ordering::Relaxed) + new - layout.size();
                PEAK.fetch_max(now, Ordering::Relaxed);
            } else {
                NOW.fetch_sub(layout.size() - new, Ordering::Relaxed);
            }
        }
        p
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const SIZE: u64 = 100 << 20;

fn download(addr: std::net::SocketAddr) -> u64 {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(120)))
        .expect("timeout");
    s.write_all(b"GET /file HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .expect("request");
    // On the stack, so the heap count is the server's alone.
    let mut buf = [0u8; 64 << 10];
    let mut total = 0u64;
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => total += n as u64,
            Err(e) => panic!("download failed: {e}"),
        }
    }
    total
}

/// Runs `clients` downloads at once; returns the seconds taken and the peak
/// heap above the starting point.
fn run(addr: std::net::SocketAddr, clients: usize) -> (f64, usize) {
    let base = NOW.load(Ordering::Relaxed);
    PEAK.store(base, Ordering::Relaxed);
    let start = Instant::now();
    let handles: Vec<_> = (0..clients)
        .map(|_| {
            std::thread::Builder::new()
                .stack_size(1 << 20)
                .spawn(move || download(addr))
                .expect("client thread")
        })
        .collect();
    for h in handles {
        let got = h.join().expect("client thread");
        // Head and chunk framing on top of the body.
        assert!(got > SIZE, "a download came back short: {got}");
    }
    (
        start.elapsed().as_secs_f64(),
        PEAK.load(Ordering::Relaxed) - base,
    )
}

fn main() {
    let path =
        std::env::temp_dir().join(format!("web-net-stream-bench-{}.bin", std::process::id()));
    {
        let mut f = File::create(&path).expect("bench file");
        let block = vec![0x5au8; 1 << 20];
        for _ in 0..(SIZE >> 20) {
            f.write_all(&block).expect("write bench file");
        }
    }
    let file = path.clone();
    let app = App::builder()
        .route(get("/file", move |cx| {
            let f = File::open(&file)
                .map_err(|e| web_net::Error::internal("bench.open").with_source(e))?;
            cx.stream(
                200,
                "application/octet-stream",
                Body::from_seekable(f, SIZE),
            )
        }))
        .build()
        .expect("bench app");
    let running = Server::builder()
        .listener(ListenerSpec::tcp("web", "127.0.0.1:0"))
        .serve(app)
        .expect("bench server");
    let addr = running.local_addr().expect("address");

    // Warm up the workers and their buffers.
    run(addr, 4);
    for clients in [1usize, 64] {
        let (secs, peak) = run(addr, clients);
        let mb = (SIZE as f64 * clients as f64) / f64::from(1 << 20);
        println!(
            "stream/100MB x {clients:>2}: {secs:7.2} s, {:8.1} MB/s, peak heap {:6.1} MiB ({:.1} KiB per download)",
            mb / secs,
            peak as f64 / f64::from(1 << 20),
            peak as f64 / 1024.0 / clients as f64,
        );
    }
    running.drain(Duration::from_secs(5));
    let _ = std::fs::remove_file(&path);
}
