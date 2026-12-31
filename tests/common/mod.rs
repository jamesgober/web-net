//! Helpers shared by the pool tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// A client on one kept-alive connection, for load: a new connection for
/// every request would run this machine out of sockets.
pub struct Client {
    addr: SocketAddr,
    conn: Option<TcpStream>,
}

impl Client {
    pub fn new(addr: SocketAddr) -> Self {
        Self { addr, conn: None }
    }

    /// The status of a GET with `extra` field lines; 0 when the connection
    /// failed (it is made again next time).
    pub fn get(&mut self, path: &str, extra: &str) -> u16 {
        let status = self.try_get(path, extra).unwrap_or(0);
        if status == 0 {
            self.conn = None;
        }
        status
    }

    fn try_get(&mut self, path: &str, extra: &str) -> std::io::Result<u16> {
        if self.conn.is_none() {
            let s = TcpStream::connect(self.addr)?;
            s.set_read_timeout(Some(Duration::from_secs(20)))?;
            s.set_nodelay(true)?;
            self.conn = Some(s);
        }
        let s = self.conn.as_mut().unwrap();
        // One write per request: several small ones wait on delayed ACKs.
        let raw = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n");
        s.write_all(raw.as_bytes())?;
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        let end = loop {
            if let Some(e) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                break e;
            }
            let n = s.read(&mut buf)?;
            if n == 0 {
                return Ok(0);
            }
            got.extend_from_slice(&buf[..n]);
        };
        let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
        let status = head.get(9..12).and_then(|c| c.parse().ok()).unwrap_or(0);
        let len: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let mut have = got.len() - end - 4;
        while have < len {
            let n = s.read(&mut buf)?;
            if n == 0 {
                return Ok(0);
            }
            have += n;
        }
        if head.contains("connection: close") {
            self.conn = None;
        }
        Ok(status)
    }
}
