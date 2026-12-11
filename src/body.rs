//! Reply bodies read from a reader and sent in parts as the client takes
//! them: a download never sits whole in memory.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

use parse_net::{ByteRange, RangeOutcome};

/// The size of the buffer one reply reads into, unless the application
/// sets another (`Builder::stream_buffer`).
pub const DEFAULT_STREAM_BUFFER: usize = 64 << 10;

/// A reply body that comes from a reader, for [`Context::stream`]: a file, a
/// blob store's object, anything that reads. The body goes out in parts as
/// the client takes them, through one buffer per reply
/// ([`DEFAULT_STREAM_BUFFER`], 64 KiB, unless
/// [`Builder::stream_buffer`] says otherwise), so a slow client holds back
/// the reader, never memory.
///
/// [`from_seekable`](Self::from_seekable) adds `Range` support (one range:
/// resume and seek); [`from_reader`](Self::from_reader) sends the body from
/// the start every time.
///
/// ```
/// use web_net::{App, Body, get};
///
/// let app = App::builder()
///     .route(get("/report.csv", |cx| {
///         let data = std::io::Cursor::new(b"id,total\n1,10\n".to_vec());
///         cx.stream(200, "text/csv", Body::from_seekable(data, 14))
///     }))
///     .build()?;
/// let mut conn = serve_net::testing::TestConnection::new(app);
/// let mut raw = Vec::new();
/// conn.send_into(b"GET /report.csv HTTP/1.1\r\nHost: localhost\r\n\r\n", &mut raw);
/// assert!(String::from_utf8_lossy(&raw).contains("id,total"));
/// # Ok::<(), web_net::BuildError>(())
/// ```
///
/// [`Context::stream`]: crate::Context::stream
/// [`Builder::stream_buffer`]: crate::Builder::stream_buffer
pub struct Body {
    pub(crate) source: Source,
    pub(crate) len: Option<u64>,
}

pub(crate) enum Source {
    Read(Box<dyn Read + Send>),
    Seek(Box<dyn ReadSeek + Send>),
}

pub(crate) trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

impl Body {
    /// A body read from `reader` from start to end. `len`, when known, is
    /// how many bytes the reader gives: a reader that ends sooner ends the
    /// connection (the client sees a cut-short body), and bytes past `len`
    /// are not sent.
    ///
    /// ```
    /// use web_net::Body;
    ///
    /// let body = Body::from_reader(std::io::repeat(b'x').take(10), Some(10));
    /// assert_eq!(body.len(), Some(10));
    /// # use std::io::Read;
    /// ```
    #[must_use]
    pub fn from_reader(reader: impl Read + Send + 'static, len: Option<u64>) -> Self {
        Self {
            source: Source::Read(Box::new(reader)),
            len,
        }
    }

    /// A body read from `reader`, which can seek, of `len` bytes. A `GET`
    /// with one `Range` gets that range (206 with `Content-Range`), so a
    /// browser can resume a download or seek in a video; the reply says
    /// `Accept-Ranges: bytes`. Several ranges get the whole body; a range
    /// past the end gets 416. An `If-Range` is honoured when it equals the
    /// `ETag` the handler set.
    ///
    /// ```
    /// use web_net::Body;
    ///
    /// let body = Body::from_seekable(std::io::Cursor::new(vec![0u8; 100]), 100);
    /// assert_eq!(body.len(), Some(100));
    /// ```
    #[must_use]
    pub fn from_seekable(reader: impl Read + Seek + Send + 'static, len: u64) -> Self {
        Self {
            source: Source::Seek(Box::new(reader)),
            len: Some(len),
        }
    }

    /// The body's length, when known.
    ///
    /// ```
    /// assert_eq!(web_net::Body::from_reader(std::io::empty(), None).len(), None);
    /// ```
    #[must_use]
    pub fn len(&self) -> Option<u64> {
        self.len
    }

    /// Whether the body is known to be empty.
    ///
    /// ```
    /// assert!(web_net::Body::from_reader(std::io::empty(), Some(0)).is_empty());
    /// ```
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == Some(0)
    }

    pub(crate) fn seekable(&self) -> bool {
        matches!(self.source, Source::Seek(_))
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body")
            .field("len", &self.len)
            .field("seekable", &self.seekable())
            .finish_non_exhaustive()
    }
}

/// What a request gets of a body.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// The whole body (200 or the handler's status).
    Whole,
    /// One range: 206.
    Range(u64, u64),
    /// A range past the end: 416.
    Unsatisfiable(u64),
}

/// Which part of `body` a `GET` with these fields gets. Only a seekable body
/// of known length answers a range.
pub(crate) fn plan(
    body: &Body,
    get: bool,
    range: Option<&[u8]>,
    if_range: Option<&[u8]>,
    etag: Option<&[u8]>,
) -> Plan {
    let (Some(len), Some(range), true) = (body.len, range, get && body.seekable()) else {
        return Plan::Whole;
    };
    // If-Range holds only for the entity tag the handler gave the reply.
    if let Some(ir) = if_range {
        let strong = etag.is_some_and(|t| t.first() == Some(&b'"'));
        if !(strong && etag == Some(ir.trim_ascii())) {
            return Plan::Whole;
        }
    }
    let mut out = [ByteRange { start: 0, end: 0 }];
    match parse_net::byte_ranges(range, len, &mut out) {
        Ok(RangeOutcome::Ranges(1)) => Plan::Range(out[0].start, out[0].end),
        Ok(RangeOutcome::Unsatisfiable) => Plan::Unsatisfiable(len),
        _ => Plan::Whole,
    }
}

/// A body being sent: its reader, what is left to send, and the one buffer
/// it reads into.
pub(crate) struct Reading {
    reader: Box<dyn Read + Send>,
    remaining: Option<u64>,
    /// The length the reply declares, when it is known.
    len: Option<u64>,
    buf: Box<[u8]>,
    /// The route that streams it, for events.
    pub(crate) route: Box<str>,
    /// The last read was slow: the next part goes to a reader.
    pub(crate) slow: bool,
}

/// One read's result.
pub(crate) enum Part {
    /// `n` bytes are in the buffer.
    Data(usize),
    /// The body is complete.
    End,
    /// The reader ended before the length it promised.
    Short,
}

impl Reading {
    /// Starts reading `body` at `start`, `remaining` bytes (or to its end).
    pub(crate) fn new(
        body: Body,
        start: u64,
        remaining: Option<u64>,
        buffer: usize,
        route: &str,
    ) -> io::Result<Self> {
        let reader: Box<dyn Read + Send> = match body.source {
            Source::Read(r) => r,
            Source::Seek(mut r) => {
                if start > 0 {
                    r.seek(SeekFrom::Start(start))?;
                }
                Box::new(SeekRead(r))
            }
        };
        Ok(Self {
            reader,
            remaining,
            len: remaining,
            buf: vec![0u8; buffer.max(1)].into_boxed_slice(),
            route: route.into(),
            slow: false,
        })
    }

    /// Reads the next part into the buffer, and notes whether it was slow.
    pub(crate) fn fill(&mut self) -> io::Result<Part> {
        let (part, slow) = crate::readers::timed(|| self.read_part());
        self.slow = slow;
        part
    }

    fn read_part(&mut self) -> io::Result<Part> {
        let want = match self.remaining {
            Some(0) => return Ok(Part::End),
            Some(r) => usize::try_from(r).unwrap_or(usize::MAX).min(self.buf.len()),
            None => self.buf.len(),
        };
        loop {
            match self.reader.read(&mut self.buf[..want]) {
                Ok(0) if self.remaining.is_some() => return Ok(Part::Short),
                Ok(0) => return Ok(Part::End),
                Ok(n) => {
                    if let Some(r) = &mut self.remaining {
                        *r -= n as u64;
                    }
                    return Ok(Part::Data(n));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The bytes the last `fill` read.
    pub(crate) fn bytes(&self, n: usize) -> &[u8] {
        &self.buf[..n]
    }

    /// Opens the reply's stream: sized (`content-length`) when the length is
    /// known, chunked when it is not.
    pub(crate) fn open<'r>(
        &self,
        reply: &'r mut serve_net::HttpReply,
    ) -> serve_net::ReplyStream<'r> {
        match self.len {
            Some(len) => reply.stream_sized(len),
            None => reply.stream(),
        }
    }

    /// Whether every byte promised has been read.
    pub(crate) fn done(&self) -> bool {
        self.remaining == Some(0)
    }
}

/// A seekable reader used as a plain one once positioned.
struct SeekRead(Box<dyn ReadSeek + Send>);

impl Read for SeekRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn seek(len: u64) -> Body {
        Body::from_seekable(Cursor::new(vec![7u8; len as usize]), len)
    }

    #[test]
    fn test_plan() {
        assert_eq!(
            plan(&seek(100), true, Some(b"bytes=10-19"), None, None),
            Plan::Range(10, 19)
        );
        assert_eq!(
            plan(&seek(100), true, Some(b"bytes=200-"), None, None),
            Plan::Unsatisfiable(100)
        );
        assert_eq!(
            plan(&seek(100), true, Some(b"bytes=0-1,5-6"), None, None),
            Plan::Whole
        );
        assert_eq!(
            plan(&seek(100), false, Some(b"bytes=10-19"), None, None),
            Plan::Whole
        );
        assert_eq!(plan(&seek(100), true, None, None, None), Plan::Whole);
        let plain = Body::from_reader(Cursor::new(vec![0u8; 100]), Some(100));
        assert_eq!(
            plan(&plain, true, Some(b"bytes=10-19"), None, None),
            Plan::Whole
        );
        // If-Range: only the handler's own strong tag.
        let tag = Some(&b"\"v1\""[..]);
        assert_eq!(
            plan(&seek(100), true, Some(b"bytes=0-0"), Some(b"\"v1\""), tag),
            Plan::Range(0, 0)
        );
        assert_eq!(
            plan(&seek(100), true, Some(b"bytes=0-0"), Some(b"\"v2\""), tag),
            Plan::Whole
        );
        assert_eq!(
            plan(&seek(100), true, Some(b"bytes=0-0"), Some(b"\"v1\""), None),
            Plan::Whole
        );
    }

    #[test]
    fn test_reading_parts_and_short_reader() {
        let mut r = Reading::new(seek(10), 4, Some(6), 4, "/").unwrap();
        assert!(matches!(r.fill().unwrap(), Part::Data(4)));
        assert!(matches!(r.fill().unwrap(), Part::Data(2)));
        assert!(r.done());
        assert!(matches!(r.fill().unwrap(), Part::End));

        let short = Body::from_reader(Cursor::new(vec![1u8; 3]), Some(5));
        let mut r = Reading::new(short, 0, Some(5), 64, "/").unwrap();
        assert!(matches!(r.fill().unwrap(), Part::Data(3)));
        assert!(matches!(r.fill().unwrap(), Part::Short));

        let open = Body::from_reader(Cursor::new(vec![1u8; 3]), None);
        let mut r = Reading::new(open, 0, None, 64, "/").unwrap();
        assert!(matches!(r.fill().unwrap(), Part::Data(3)));
        assert!(matches!(r.fill().unwrap(), Part::End));
    }
}
