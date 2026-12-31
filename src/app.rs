//! The application: its site, its compiled routes, its gate, and the
//! pipeline every request runs.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use serve_net::http_net::MethodSet;
use serve_net::{
    Envelope, HttpHead, HttpReply, HttpRequest, HttpService, Method, Outcome, Scheme, Verdict,
    WorkClass,
};

use crate::assets::{self, Assets};
use crate::cors::Cors;
use crate::csrf;
use crate::cx::{Out, is_local_target};
use crate::error::{self, BuildError, Problem};
use crate::headers::SecurityHeaders;
use crate::policy::{CachePolicy, Cacheable, Compression, Served, compressible};
use crate::route::{Access, BoxHandler, Group, Route};
use crate::router::{self, Captures, Trie};
use crate::url::{self, TrailingSlash};
use crate::{
    Context, Denial, DenialKind, ErrorPage, Event, EventKind, Events, Gate, Identity, NoEvents,
    NoRender, Open, Output, Render, Request, RequestId, Result, Stage, TemplateId,
};

/// The default budget for one rendered page.
///
/// ```
/// assert_eq!(web_net::DEFAULT_PAGE_LIMIT, 8 * 1024 * 1024);
/// ```
pub const DEFAULT_PAGE_LIMIT: usize = 8 << 20;

/// The default number of threads that read slow later parts of large
/// replies, per application (see [`Builder::readers`]).
///
/// ```
/// assert_eq!(web_net::DEFAULT_READERS, 4);
/// ```
pub const DEFAULT_READERS: usize = 4;

/// The default `Io` pool (see [`Builder::pool`]): 16 threads and 64 places
/// in its queue.
///
/// ```
/// assert_eq!(web_net::DEFAULT_IO_POOL, (16, 64));
/// ```
pub const DEFAULT_IO_POOL: (usize, usize) = (16, 64);

/// The most threads in one pool.
const MAX_POOL_THREADS: usize = 1024;

/// The most places in one pool's queue.
const MAX_POOL_QUEUE: usize = 65_536;

/// The default `Cpu` pool: a thread for every two cores (at least one), so
/// a crowd of slow requests never takes every core from the request
/// threads, and twice as many places as threads in its queue.
fn default_cpu_pool() -> (usize, usize) {
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let threads = (cores / 2).max(1);
    (threads, threads * 2)
}

/// A named point in the pipeline where registered code runs, only for the
/// routes it registered for. A route with no hooks pays nothing.
///
/// ```
/// use web_net::{App, Error, Hook, Routes, get};
///
/// // A `Routed` hook runs before the handler; its error ends the request.
/// let app = App::builder()
///     .hook(Hook::Routed, Routes::prefix("/beta"), |_cx| Err(Error::forbidden("beta.closed")))
///     .route(get("/beta/news", |cx| cx.text(200, "news")))
///     .build()?;
/// let r = serve_net::testing::respond(&app, b"GET /beta/news HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!(r.status, 403);
/// # Ok::<(), web_net::BuildError>(())
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// After the access check passed, before the handler: locale, feature
    /// flags, an A/B variant. An error ends the request.
    Routed,
    /// After the handler succeeded, before the reply leaves: add headers.
    /// An error replaces the reply with the error page.
    Finish,
    /// Inside [`Context::render`], before the engine runs: choose a variant, add
    /// headers. A hook that renders does not run these hooks again.
    BeforeRender,
}

/// Which routes a hook runs for.
///
/// ```
/// use web_net::Routes;
///
/// let every = Routes::all();
/// let blog = Routes::prefix("/blog");
/// let pages = Routes::named(&["home", "about"]);
/// # let _ = (every, blog, pages);
/// ```
#[derive(Clone, Debug)]
pub struct Routes(Selector);

#[derive(Clone, Debug)]
enum Selector {
    All,
    Prefix(String),
    Named(Vec<&'static str>),
}

impl Routes {
    /// Every route.
    ///
    /// ```
    /// use web_net::{App, Hook, Routes, get};
    ///
    /// let app = App::builder()
    ///     .hook(Hook::Finish, Routes::all(), |cx| {
    ///         cx.set_header("x-site", "demo");
    ///         Ok(())
    ///     })
    ///     .route(get("/", |cx| cx.text(200, "home")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("x-site"), Some(&b"demo"[..]));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn all() -> Self {
        Self(Selector::All)
    }

    /// Routes whose pattern starts with `prefix` (`/blog`).
    ///
    /// ```
    /// use serve_net::testing::respond;
    /// use web_net::{App, Hook, Routes, get};
    ///
    /// let app = App::builder()
    ///     .hook(Hook::Finish, Routes::prefix("/docs"), |cx| {
    ///         cx.set_header("x-section", "docs");
    ///         Ok(())
    ///     })
    ///     .route(get("/docs/intro", |cx| cx.text(200, "intro")))
    ///     .route(get("/docsearch", |cx| cx.text(200, "search")))
    ///     .build()?;
    /// let r = respond(&app, b"GET /docs/intro HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("x-section"), Some(&b"docs"[..]));
    /// // A prefix matches whole segments.
    /// let r = respond(&app, b"GET /docsearch HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("x-section"), None);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn prefix(prefix: impl Into<String>) -> Self {
        Self(Selector::Prefix(prefix.into()))
    }

    /// Routes with one of these names.
    ///
    /// ```
    /// use web_net::{App, Hook, Routes, get};
    ///
    /// let app = App::builder()
    ///     .hook(Hook::Finish, Routes::named(&["home", "about"]), |cx| {
    ///         cx.set_header("x-page", "static");
    ///         Ok(())
    ///     })
    ///     .route(get("/", |cx| cx.text(200, "home")).name("home"))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("x-page"), Some(&b"static"[..]));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn named(names: &[&'static str]) -> Self {
        Self(Selector::Named(names.to_vec()))
    }

    fn matches(&self, pattern: &str, name: Option<&str>) -> bool {
        match &self.0 {
            Selector::All => true,
            Selector::Prefix(p) => {
                let p = p.trim_end_matches('/');
                pattern == p
                    || pattern
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            Selector::Named(names) => name.is_some_and(|n| names.contains(&n)),
        }
    }
}

pub(crate) type HookFn<I, E> = Arc<dyn Fn(&mut Context<'_, I, E>) -> Result + Send + Sync>;

/// What [`App::classify`] tells a dispatcher before admission.
///
/// ```
/// use web_net::{App, get};
/// use serve_net::{Envelope, HttpReply, HttpRequest, HttpService, Outcome};
///
/// // A dispatcher in front of the app that answers with what `classify` said.
/// struct Probe(App);
/// impl HttpService for Probe {
///     fn call(&self, req: &HttpRequest<'_>, _: &Envelope, reply: &mut HttpReply) -> Outcome {
///         let c = self.0.classify(req.head());
///         reply.text(200, &format!("{:?} {:?}", c.route, c.work));
///         Outcome::Done
///     }
/// }
///
/// let app = App::builder().route(get("/", |cx| cx.text(200, "hi"))).build()?;
/// let r = serve_net::testing::respond(&Probe(app), b"GET /none HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!(r.text(), "None Quick");
/// # Ok::<(), web_net::BuildError>(())
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Classified {
    /// The route that will run, if one matched.
    pub route: Option<RouteId>,
    /// How its handler behaves (`Quick` when nothing matched).
    pub work: WorkClass,
}

/// A declared route (one method of one pattern), numbered in declaration
/// order.
///
/// ```
/// use web_net::{App, get};
/// use serve_net::{Envelope, HttpReply, HttpRequest, HttpService, Outcome};
///
/// // A dispatcher in front of the app that answers with what `classify` said.
/// struct Probe(App);
/// impl HttpService for Probe {
///     fn call(&self, req: &HttpRequest<'_>, _: &Envelope, reply: &mut HttpReply) -> Outcome {
///         let c = self.0.classify(req.head());
///         reply.text(200, &format!("{:?} {:?}", c.route, c.work));
///         Outcome::Done
///     }
/// }
///
/// let app = App::builder()
///     .route(get("/", |cx| cx.text(200, "home")))
///     .route(get("/about", |cx| cx.text(200, "about")))
///     .build()?;
/// let r = serve_net::testing::respond(&Probe(app), b"GET /about HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!(r.text(), "Some(RouteId(1)) Quick");
/// # Ok::<(), web_net::BuildError>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RouteId(pub u32);

/// The parts of the application every handler can reach.
pub(crate) struct Shared<E: Render> {
    pub(crate) render: Option<E>,
    pub(crate) checkpoint: Option<Box<dyn crate::Checkpoint>>,
    pub(crate) events: Arc<dyn Events>,
    pub(crate) page_limit: usize,
    pub(crate) stream_buffer: usize,
    pub(crate) base: Box<str>,
    sign_in: Option<Box<str>>,
    challenge: Box<str>,
    wipe: bool,
    security: SecurityHeaders,
    pub(crate) csrf: Option<csrf_sec::Csrf>,
    pub(crate) redirect_hosts: Vec<Box<str>>,
    compression: Option<Compression>,
}

/// The settled start of a streamed body.
enum First {
    /// `HEAD`, or a reader that had nothing: the fields only.
    Empty(crate::body::Reading),
    /// The first part, in the reading's buffer.
    Part(crate::body::Reading, usize),
}

/// Where a reply is going: the request's envelope, and whether security
/// headers for HTTPS apply (HTTPS, and not a development host).
#[derive(Clone, Copy)]
pub(crate) struct At<'a> {
    pub(crate) env: &'a Envelope,
    pub(crate) tls: bool,
    /// The client prefers JSON to HTML: error replies are JSON.
    pub(crate) json: bool,
}

type ReadyFn = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
enum Health {
    Live,
    Ready(ReadyFn),
}

/// How the application set up CSRF protection.
enum CsrfSetup {
    /// A key: web-net makes the `Csrf` for the site's origin at build.
    Key(SecretKey),
    /// A `Csrf` the application configured itself.
    Engine(csrf_sec::Csrf),
}

/// A CSRF key held until build, cleared when dropped.
struct SecretKey([u8; csrf_sec::KEY_LEN]);

impl Drop for SecretKey {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

#[derive(Clone, Debug, Default)]
struct Site {
    /// Lower case; the first is canonical.
    hosts: Vec<Box<str>>,
    aliases: Vec<Box<str>>,
    development: bool,
    /// Any `Host` is the site (`Builder::any_host`); without it and without
    /// declared hosts, only development hosts are.
    any_host: bool,
    slash: TrailingSlash,
    lowercase: bool,
    https_only: bool,
}

struct Entry<G: Gate, E: Render> {
    handler: BoxHandler<G::Identity, E>,
    access: Access<G::Rule>,
    names: Box<[Box<str>]>,
    pattern: Box<str>,
    work: WorkClass,
    template: Option<TemplateId>,
    csrf: bool,
    limits: form_net::Limits,
    cors: Option<Arc<Cors>>,
    cache: CachePolicy,
    /// `Cache-Control` for guests and for signed-in visitors, made once.
    cache_values: (Option<Box<str>>, Option<Box<str>>),
    routed: Box<[HookFn<G::Identity, E>]>,
    finish: Box<[HookFn<G::Identity, E>]>,
    before_render: Box<[HookFn<G::Identity, E>]>,
}

struct Endpoint {
    /// Entry per method, by `Method::index`.
    methods: [Option<u32>; 10],
    allow: Box<str>,
    set: MethodSet,
}

/// A web application: one site, its routes, and its gate. Built once at
/// start-up with [`App::builder`] or [`App::with_gate`]; immutable after.
///
/// [`listen`](Self::listen) serves it on an address. It is also a
/// `serve_net::HttpService`, so it runs on any serve-net server as it is,
/// and [`respond`](Self::respond) runs it from a wrapper's own service.
///
/// ```
/// use web_net::{App, get};
///
/// let app = App::builder()
///     .route(get("/", |cx| cx.html(200, "<h1>Hello</h1>")))
///     .route(get("/users/:id", |cx| {
///         let id: u64 = cx.param_as("id")?;
///         cx.text(200, &format!("user {id}"))
///     }))
///     .build()?;
///
/// let reply = serve_net::testing::respond(&app, b"GET /users/7 HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!((reply.status, reply.text()), (200, "user 7"));
///
/// let reply = serve_net::testing::respond(&app, b"GET /users/7/ HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!(reply.status, 301);
/// assert_eq!(reply.header("location"), Some(&b"/users/7"[..]));
/// # Ok::<(), web_net::BuildError>(())
/// ```
pub struct App<G: Gate = Open, E: Render = NoRender> {
    /// Shared with the jobs of the work pools, which run after `call`
    /// returned.
    pub(crate) parts: Arc<AppParts<G, E>>,
}

/// What an [`App`] holds.
pub(crate) struct AppParts<G: Gate, E: Render> {
    gate: G,
    shared: Shared<E>,
    site: Site,
    trie: Trie,
    endpoints: Vec<Endpoint>,
    entries: Vec<Entry<G, E>>,
    allow_all: Box<str>,
    assets: Vec<Assets>,
    health: Vec<(Box<str>, Health)>,
    pub(crate) streams: Arc<assets::Streams>,
    readers: crate::pool::Readers,
    /// The pools of routes marked `WorkClass::Cpu` and `WorkClass::Io`.
    pub(crate) cpu: crate::pool::Work,
    pub(crate) io: crate::pool::Work,
}

impl App<Open> {
    /// A builder with the [`Open`] gate: every visitor is a guest and every
    /// route is public, so routes declare no access.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder().route(get("/", |cx| cx.text(200, "hi"))).build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!((r.status, r.text()), (200, "hi"));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn builder() -> Builder<Open> {
        Builder::new(Open)
    }
}

impl<G: Gate> App<G> {
    /// A builder with `gate` for authentication and authorization. Every
    /// route then declares its access, [`public`](crate::Route::public) or
    /// [`allow(rule)`](crate::Route::allow), or the build fails.
    ///
    /// ```
    /// use serve_net::testing::respond;
    /// use web_net::{App, Denial, Gate, Guest, Request, get};
    ///
    /// enum Rule { Staff }
    /// struct NoStaff;
    /// impl Gate for NoStaff {
    ///     type Identity = Guest;
    ///     type Rule = Rule;
    ///     fn authenticate(&self, _: &Request<'_>) -> Result<Guest, Denial> { Ok(Guest) }
    ///     fn authorize(&self, _: &Guest, _: &Rule, _: &Request<'_>) -> Result<(), Denial> {
    ///         Err(Denial::forbidden("staff.only"))
    ///     }
    /// }
    ///
    /// // A route that declares no access stops the build.
    /// assert!(App::with_gate(NoStaff).route(get("/", |cx| cx.text(200, "hi"))).build().is_err());
    ///
    /// let app = App::with_gate(NoStaff)
    ///     .route(get("/", |cx| cx.text(200, "hi")).public())
    ///     .route(get("/admin", |cx| cx.text(200, "admin")).allow(Rule::Staff))
    ///     .build()?;
    /// assert_eq!(respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").status, 200);
    /// assert_eq!(respond(&app, b"GET /admin HTTP/1.1\r\nHost: localhost\r\n\r\n").status, 403);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn with_gate(gate: G) -> Builder<G> {
        Builder::new(gate)
    }
}

/// Declares an application. Every mistake is reported by
/// [`build`](Self::build) at once, before anything listens.
///
/// ```
/// use web_net::{App, get};
///
/// let app = App::builder()
///     .host("example.com")
///     .development()
///     .health("/healthz")
///     .route(get("/", |cx| cx.text(200, "home")))
///     .build()?;
/// let r = serve_net::testing::respond(&app, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!(r.text(), "ok");
/// # Ok::<(), web_net::BuildError>(())
/// ```
pub struct Builder<G: Gate, E: Render = NoRender> {
    gate: G,
    routes: Vec<Route<G::Identity, G::Rule, E>>,
    hooks: Vec<(Hook, Routes, HookFn<G::Identity, E>)>,
    site: Site,
    base: String,
    render: Option<E>,
    checkpoint: Option<Box<dyn crate::Checkpoint>>,
    events: Box<dyn Events>,
    page_limit: usize,
    stream_buffer: usize,
    readers: usize,
    /// Threads and waiting places of the work pools; `None` for the
    /// defaults.
    cpu_pool: Option<(usize, usize)>,
    io_pool: Option<(usize, usize)>,
    sign_in: Option<String>,
    challenge: String,
    wipe: bool,
    security: SecurityHeaders,
    assets: Vec<Assets>,
    health: Vec<(String, Health)>,
    csrf: Option<CsrfSetup>,
    redirect_hosts: Vec<Box<str>>,
    compression: Option<Compression>,
    /// Problems found before `build` (an engine set after routes).
    early: Vec<Problem>,
}

impl<G: Gate, E: Render> Builder<G, E> {
    fn new(gate: G) -> Self {
        Self {
            gate,
            routes: Vec::new(),
            hooks: Vec::new(),
            site: Site::default(),
            base: String::new(),
            render: None,
            checkpoint: None,
            events: Box::new(NoEvents),
            page_limit: DEFAULT_PAGE_LIMIT,
            stream_buffer: crate::DEFAULT_STREAM_BUFFER,
            readers: DEFAULT_READERS,
            cpu_pool: None,
            io_pool: None,
            sign_in: None,
            challenge: "Session".into(),
            wipe: false,
            security: SecurityHeaders::default(),
            assets: Vec::new(),
            health: Vec::new(),
            csrf: None,
            redirect_hosts: Vec::new(),
            compression: None,
            early: Vec::new(),
        }
    }

    /// Compress replies with gzip when the client accepts it: HTML, CSS,
    /// JavaScript, JSON, XML, SVG, and other text, over a minimum size. Off
    /// by default: a proxy in front usually compresses.
    ///
    /// A compressed page that carries a secret beside text the visitor
    /// chose (a reflected query value) can leak the secret through its
    /// compressed size (BREACH). csrf-sec masks its tokens per reply; keep
    /// compression off for pages with other secrets.
    ///
    /// ```
    /// use web_net::{App, Compression, get};
    ///
    /// let app = App::builder()
    ///     .compress(Compression::default())
    ///     .route(get("/", |cx| cx.text(200, &"hello ".repeat(400))))
    ///     .build()?;
    /// let r = serve_net::testing::respond(
    ///     &app,
    ///     b"GET / HTTP/1.1\r\nHost: localhost\r\nAccept-Encoding: gzip\r\n\r\n",
    /// );
    /// assert_eq!(r.header("content-encoding"), Some(&b"gzip"[..]));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn compress(mut self, compression: Compression) -> Self {
        self.compression = Some(compression);
        self
    }

    /// CSRF protection with csrf-sec (re-exported as
    /// [`web_net::csrf_sec`](crate::csrf_sec)), from a persisted 32-byte
    /// key (make one once with `csrf_sec::Csrf::generate_key()` and store
    /// it). Required as soon as one route takes an unsafe method and is not
    /// [exempt](crate::Route::csrf_exempt).
    ///
    /// The site's origin comes from its own settings: the first
    /// [`host`](Self::host), with `https` under
    /// [`https_only`](Self::https_only) (`http://localhost` for a site with
    /// no declared host). Each request is checked against the origin it came
    /// in on, which is always one of the site's hosts. A weak key (all bytes
    /// equal) is a build problem. For several keys, key rotation, or other
    /// settings, see [`csrf_engine`](Self::csrf_engine).
    ///
    /// ```
    /// use web_net::{App, get, post};
    ///
    /// let app = App::builder()
    ///     .csrf(*b"a persisted 32-byte secret key!!")
    ///     .route(get("/", |cx| cx.text(200, "form")))
    ///     .route(post("/", |cx| cx.redirect(303, "/")))
    ///     .build()?;
    /// // A POST without a token is refused before its handler runs.
    /// let r = serve_net::testing::respond(
    ///     &app,
    ///     b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    /// );
    /// assert_eq!(r.status, 403);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn csrf(mut self, key: [u8; csrf_sec::KEY_LEN]) -> Self {
        self.csrf = Some(CsrfSetup::Key(SecretKey(key)));
        self
    }

    /// CSRF protection with a `Csrf` the application built itself: several
    /// keys during a rotation, a token lifetime, allowed sibling origins.
    /// Use [`csrf`](Self::csrf) when one key is enough.
    ///
    /// web-net always applies the origin policy and a token, whatever the
    /// `Csrf`'s `Mode`; its keys, lifetimes, and allowed origins apply as set.
    /// Each request is checked against the origin it came in on.
    ///
    /// ```
    /// use std::time::Duration;
    /// use web_net::{App, csrf_sec::{Csrf, KeyId}, get};
    ///
    /// let csrf = Csrf::builder()
    ///     .key(KeyId(2), *b"the key now used to sign tokens!")
    ///     .accept(KeyId(1), *b"last month's key, still checked!")
    ///     .own_origin("https://example.com")
    ///     .lifetime(Duration::from_secs(4 * 3600))
    ///     .build()
    ///     .unwrap();
    /// let app = App::builder()
    ///     .host("example.com")
    ///     .csrf_engine(csrf)
    ///     .route(get("/", |cx| cx.text(200, "form")))
    ///     .build()?;
    /// # let _ = app;
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn csrf_engine(mut self, csrf: csrf_sec::Csrf) -> Self {
        self.csrf = Some(CsrfSetup::Engine(csrf));
        self
    }

    /// Hosts that [`Context::redirect_external`] may send a visitor to
    /// (`accounts.example.com`). Everything else is refused.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .redirect_hosts(&["accounts.example.com"])
    ///     .route(get("/login", |cx| cx.redirect_external(302, "https://accounts.example.com/login")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("location"), Some(&b"https://accounts.example.com/login"[..]));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn redirect_hosts(mut self, hosts: &[&str]) -> Self {
        self.redirect_hosts.extend(
            hosts
                .iter()
                .map(|h| h.to_ascii_lowercase().into_boxed_str()),
        );
        self
    }

    /// Serves a folder of files under a mount path, before routing and
    /// without the gate (files are public).
    ///
    /// ```
    /// use web_net::{App, Assets};
    ///
    /// let dir = std::env::temp_dir().join("web-net-doc-builder-assets");
    /// std::fs::create_dir_all(&dir).unwrap();
    /// std::fs::write(dir.join("hello.txt"), "hello").unwrap();
    ///
    /// let app = App::builder().assets(Assets::new("/static", &dir)).build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /static/hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!((r.status, r.text()), (200, "hello"));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn assets(mut self, assets: Assets) -> Self {
        self.assets.push(assets);
        self
    }

    /// A liveness path (`/healthz`): `200 ok` whenever the process answers.
    /// Answered before routing and without the gate.
    ///
    /// ```
    /// let app = web_net::App::builder().health("/healthz").build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!((r.status, r.text()), (200, "ok"));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn health(mut self, path: &str) -> Self {
        self.health.push((path.to_owned(), Health::Live));
        self
    }

    /// A readiness path (`/readyz`): `200 ready` when `check` says so,
    /// `503 not ready` otherwise. Keep `check` to a flag read: it runs on the
    /// request path.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicBool, Ordering};
    /// use serve_net::testing::respond;
    ///
    /// let up = Arc::new(AtomicBool::new(false));
    /// let flag = Arc::clone(&up);
    /// let app = web_net::App::builder()
    ///     .ready("/readyz", move || flag.load(Ordering::Relaxed))
    ///     .build()?;
    /// let req = b"GET /readyz HTTP/1.1\r\nHost: localhost\r\n\r\n";
    /// assert_eq!(respond(&app, req).status, 503);
    /// up.store(true, Ordering::Relaxed);
    /// assert_eq!(respond(&app, req).text(), "ready");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn ready(mut self, path: &str, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.health
            .push((path.to_owned(), Health::Ready(Arc::new(check))));
        self
    }

    /// The security headers every reply carries (default
    /// [`SecurityHeaders::default`]).
    ///
    /// ```
    /// use web_net::{App, SecurityHeaders, get};
    ///
    /// // A proxy in front sets the security headers, so web-net sends none.
    /// let app = App::builder()
    ///     .security_headers(SecurityHeaders::none())
    ///     .route(get("/", |cx| cx.html(200, "<p>hi</p>")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("content-security-policy"), None);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn security_headers(mut self, policy: SecurityHeaders) -> Self {
        self.security = policy;
        self
    }

    /// Adds a route.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder().route(get("/about", |cx| cx.text(200, "about"))).build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /about HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "about");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn route(mut self, route: Route<G::Identity, G::Rule, E>) -> Self {
        self.routes.push(route);
        self
    }

    /// Adds a group's routes.
    ///
    /// ```
    /// use web_net::{App, Group, get};
    ///
    /// let app = App::builder()
    ///     .group(Group::at("/admin").route(get("/users", |cx| cx.text(200, "users"))))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /admin/users HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "users");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn group(mut self, group: Group<G::Identity, G::Rule, E>) -> Self {
        self.routes.extend(group.into_routes());
        self
    }

    /// Runs `f` at `hook` for the routes `routes` selects.
    ///
    /// ```
    /// use web_net::{App, Hook, Routes, get};
    ///
    /// let app = App::builder()
    ///     .hook(Hook::Finish, Routes::all(), |cx| {
    ///         cx.set_header("x-served-by", "web-net");
    ///         Ok(())
    ///     })
    ///     .route(get("/", |cx| cx.text(200, "home")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.header("x-served-by"), Some(&b"web-net"[..]));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn hook<F>(mut self, hook: Hook, routes: Routes, f: F) -> Self
    where
        F: Fn(&mut Context<'_, G::Identity, E>) -> Result + Send + Sync + 'static,
    {
        self.hooks.push((hook, routes, Arc::new(f)));
        self
    }

    /// A host the site answers (`example.com`, or `localhost:8080` with its
    /// port). The first one is canonical; any other host gets 421.
    ///
    /// With no host declared, the site answers the development hosts only
    /// (`localhost`, `127.0.0.1`, `[::1]`, `*.localhost`), so a site works
    /// on a laptop as it is and a name someone else points at the server
    /// (DNS rebinding) is never the site. Declare the production host before
    /// deploying, or [`any_host`](Self::any_host) for a site that must
    /// answer every name.
    ///
    /// ```
    /// use web_net::{App, get};
    /// use serve_net::testing::respond;
    ///
    /// let app = App::builder().route(get("/", |cx| cx.text(200, "hi"))).build()?;
    /// assert_eq!(respond(&app, b"GET / HTTP/1.1\r\nHost: localhost:8080\r\n\r\n").status, 200);
    /// assert_eq!(respond(&app, b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n").status, 421);
    ///
    /// let app = App::builder().host("example.com").route(get("/", |cx| cx.text(200, "hi"))).build()?;
    /// assert_eq!(respond(&app, b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n").status, 200);
    /// assert_eq!(respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").status, 421);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn host(mut self, host: &str) -> Self {
        self.site.hosts.push(host.to_ascii_lowercase().into());
        self
    }

    /// A host that is redirected (301, or 308 for unsafe methods) to the
    /// canonical host (`www.example.com` to `example.com`).
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .host("example.com")
    ///     .alias("www.example.com")
    ///     .route(get("/", |cx| cx.text(200, "home")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: www.example.com\r\n\r\n");
    /// assert_eq!((r.status, r.header("location")), (301, Some(&b"http://example.com/"[..])));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn alias(mut self, host: &str) -> Self {
        self.site.aliases.push(host.to_ascii_lowercase().into());
        self
    }

    /// A development instance of a site with declared hosts: `localhost`,
    /// `127.0.0.1`, `[::1]`, and `*.localhost` are answered as the site too
    /// (with any port), and HTTPS is not required for them. Never set this
    /// in production. (A site with no declared host answers only these
    /// already.)
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .host("example.com")
    ///     .development()
    ///     .route(get("/", |cx| cx.text(200, "home")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost:8080\r\n\r\n");
    /// assert_eq!(r.status, 200);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn development(mut self) -> Self {
        self.site.development = true;
        self
    }

    /// Answers every `Host`, for a site behind a front that checked the
    /// host already, or one that is reached by names it cannot list. Not
    /// with [`host`](Self::host).
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder().any_host().route(get("/", |cx| cx.text(200, "hi"))).build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: anything.example\r\n\r\n");
    /// assert_eq!(r.status, 200);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn any_host(mut self) -> Self {
        self.site.any_host = true;
        self
    }

    /// The path the site is installed under (`/blog`). It is removed before
    /// routing and added back by [`Context::url`], so routes and links are written
    /// as if the site were at `/`. Requests outside it get 404.
    ///
    /// ```
    /// use serve_net::testing::respond;
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .base("/blog")
    ///     .route(get("/posts", |cx| cx.text(200, "posts")))
    ///     .build()?;
    /// assert_eq!(respond(&app, b"GET /blog/posts HTTP/1.1\r\nHost: localhost\r\n\r\n").text(), "posts");
    /// assert_eq!(respond(&app, b"GET /posts HTTP/1.1\r\nHost: localhost\r\n\r\n").status, 404);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn base(mut self, base: &str) -> Self {
        self.base = base.to_owned();
        self
    }

    /// The trailing-slash policy (default [`TrailingSlash::Strip`]).
    ///
    /// ```
    /// use web_net::{App, TrailingSlash, get};
    ///
    /// // Both spellings reach the route and neither is redirected.
    /// let app = App::builder()
    ///     .trailing_slash(TrailingSlash::Ignore)
    ///     .route(get("/docs", |cx| cx.text(200, "docs")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /docs/ HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!((r.status, r.text()), (200, "docs"));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn trailing_slash(mut self, policy: TrailingSlash) -> Self {
        self.site.slash = policy;
        self
    }

    /// Paths are lower case: one with an upper-case letter is redirected.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .lowercase_paths()
    ///     .route(get("/about", |cx| cx.text(200, "about")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /About HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!((r.status, r.header("location")), (301, Some(&b"/about"[..])));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn lowercase_paths(mut self) -> Self {
        self.site.lowercase = true;
        self
    }

    /// Plain HTTP is redirected to HTTPS on the canonical host (behind a
    /// TLS proxy, serve-net must trust the proxy's scheme). Needs a host.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .host("example.com")
    ///     .https_only()
    ///     .route(get("/", |cx| cx.text(200, "home")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
    /// assert_eq!((r.status, r.header("location")), (301, Some(&b"https://example.com/"[..])));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn https_only(mut self) -> Self {
        self.site.https_only = true;
        self
    }

    /// The site-relative sign-in page. A [`Denial::sign_in`] on a `GET` or
    /// `HEAD` is then answered with a 303 to it, the page asked for passed
    /// as `next`; without it, or for other methods, the answer is 401.
    ///
    /// ```
    /// use web_net::{App, get};
    /// # use web_net::{Denial, Gate, Guest, Request};
    /// # enum Rule { Member }
    /// # struct Members;
    /// # impl Gate for Members {
    /// #     type Identity = Guest;
    /// #     type Rule = Rule;
    /// #     fn authenticate(&self, _: &Request<'_>) -> Result<Guest, Denial> { Ok(Guest) }
    /// #     fn authorize(&self, _: &Guest, _: &Rule, _: &Request<'_>) -> Result<(), Denial> {
    /// #         Err(Denial::sign_in("session.none"))
    /// #     }
    /// # }
    /// // `Members` answers `Rule::Member` with `Denial::sign_in` for everyone.
    /// let app = App::with_gate(Members)
    ///     .sign_in("/login")
    ///     .route(get("/login", |cx| cx.text(200, "sign in")).public())
    ///     .route(get("/account", |cx| cx.text(200, "account")).allow(Rule::Member))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /account HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!((r.status, r.header("location")), (303, Some(&b"/login?next=/account"[..])));
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn sign_in(mut self, path: &str) -> Self {
        self.sign_in = Some(path.to_owned());
        self
    }

    /// The `WWW-Authenticate` value sent with a 401 (default `Session`).
    ///
    /// ```
    /// let app = web_net::App::builder().www_authenticate("Bearer").build()?;
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn www_authenticate(mut self, challenge: &str) -> Self {
        challenge.clone_into(&mut self.challenge);
        self
    }

    /// Where refusals, denials, and failures are reported.
    ///
    /// ```
    /// use std::sync::Arc;
    /// use std::sync::atomic::{AtomicU32, Ordering};
    /// use web_net::{App, Error, Event, EventKind, Events, get};
    ///
    /// #[derive(Default)]
    /// struct Failures(AtomicU32);
    /// impl Events for Failures {
    ///     fn event(&self, e: &Event<'_>) {
    ///         if e.kind == EventKind::Failed {
    ///             self.0.fetch_add(1, Ordering::Relaxed);
    ///         }
    ///     }
    /// }
    ///
    /// let failures = Arc::new(Failures::default());
    /// let app = App::builder()
    ///     .events(Arc::clone(&failures))
    ///     .route(get("/", |_cx| Err(Error::unavailable("db.down"))))
    ///     .build()?;
    /// serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(failures.0.load(Ordering::Relaxed), 1);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn events(mut self, events: impl Events) -> Self {
        self.events = Box::new(events);
        self
    }

    /// The in-flight revocation check at web-net's stages.
    ///
    /// ```
    /// use serve_net::{Envelope, Verdict};
    /// use web_net::{App, Checkpoint, Stage, get};
    ///
    /// struct Maintenance;
    /// impl Checkpoint for Maintenance {
    ///     fn check(&self, _: &Envelope, _: Stage) -> Verdict {
    ///         Verdict::Deny { status: 503 }
    ///     }
    /// }
    ///
    /// let app = App::builder()
    ///     .checkpoint(Maintenance)
    ///     .route(get("/", |cx| cx.text(200, "hi")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.status, 503);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn checkpoint(mut self, checkpoint: impl crate::Checkpoint) -> Self {
        self.checkpoint = Some(Box::new(checkpoint));
        self
    }

    /// The budget for one rendered page (default 8 MiB).
    ///
    /// ```
    /// use web_net::{App, Context, Guest, get};
    /// # use web_net::{Output, Render, RenderError, TemplateId};
    /// # struct Pages;
    /// # impl Render for Pages {
    /// #     type View<'a> = str;
    /// #     fn template(&self, name: &str) -> Option<TemplateId> {
    /// #         (name == "page").then_some(TemplateId(0))
    /// #     }
    /// #     fn render(&self, _: TemplateId, text: &str, out: &mut Output<'_>) -> Result<(), RenderError> {
    /// #         out.write_str(text)
    /// #     }
    /// # }
    /// // `Pages` is an engine whose one template, "page", writes the view (a `str`).
    /// let app = App::builder()
    ///     .render(Pages)
    ///     .page_limit(4)
    ///     .route(get("/", |cx: &mut Context<'_, Guest, Pages>| cx.render("more than four bytes")).template("page"))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.status, 500);
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn page_limit(mut self, bytes: usize) -> Self {
        self.page_limit = bytes;
        self
    }

    /// The buffer each reply sent with [`Context::stream`] reads into
    /// (default [`DEFAULT_STREAM_BUFFER`](crate::DEFAULT_STREAM_BUFFER),
    /// 64 KiB; 1 KiB to 16 MiB). It is also the most one part of such a
    /// reply carries, so it bounds the memory each download holds.
    ///
    /// ```
    /// let app = web_net::App::builder().stream_buffer(256 << 10).build()?;
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn stream_buffer(mut self, bytes: usize) -> Self {
        self.stream_buffer = bytes;
        self
    }

    /// The threads that read the later parts of large replies (static files
    /// over [`INLINE_LIMIT`](crate::INLINE_LIMIT), bodies from
    /// [`Context::stream`]) away from serve-net's worker when reads are
    /// slow (default [`DEFAULT_READERS`], 4; at most 256). A cold disk or a
    /// slow reader then holds up no other connection on that worker. `0`
    /// reads every part on the worker.
    ///
    /// Every read is timed. After one that took a millisecond or more, the
    /// reply's next part goes to a reader; after a fast one, it is read on
    /// the worker again, since a read from the page cache costs less than
    /// the hand-off to another thread. The first part is always read on the
    /// worker, so a file or reader that fails before the reply starts still
    /// gets its error page. The threads start with the first part that
    /// needs them. When every place in their queue is taken, the part is
    /// read on the worker.
    ///
    /// ```
    /// let app = web_net::App::builder().readers(8).build()?;
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn readers(mut self, threads: usize) -> Self {
        self.readers = threads;
        self
    }

    /// The pool that runs the handlers of routes marked `class`
    /// ([`WorkClass::Cpu`] or [`WorkClass::Io`], see
    /// [`Route::work`](crate::Route::work)): `threads` threads, and `queue`
    /// requests waiting for one. A slow handler then holds up no other
    /// request on serve-net's worker.
    ///
    /// The gate, the route's rules, the checkpoint and the CSRF check run
    /// on the worker first, so a refused request never takes a place. When
    /// every thread is busy and every place in the queue is taken, the
    /// request is answered at once with 503 and `Retry-After: 1`. The two
    /// pools never lend each other threads, and their threads start with
    /// the first request that needs them.
    ///
    /// Every pool is fair. No client holds more than a quarter of its places
    /// (threads and queue together), counted by the client address or by the
    /// gate's own key ([`Gate::pool_claim`](crate::Gate::pool_claim)). A
    /// request starts only while its client runs fewer requests than threads
    /// stand idle (a /48 three times that), so, from 2 threads up, one busy
    /// client leaves threads for the next: of 16 threads one address alone
    /// runs at most 8 requests that are not vouched, a second 4, then 2, 1
    /// and 1. A few clients busy at once use about k/(k+1) of
    /// the threads while their requests wait; give the pool more threads if
    /// one client needs more, or, for one big client of the program's own,
    /// no client key at all ([`PoolClaim::shared`](crate::PoolClaim::shared)).
    /// A quarter more places, on top, wait only for requests the gate vouches
    /// for; those are counted apart and go ahead of the rest, except that one
    /// other request goes after every three of them, and from 4 threads up a
    /// thread is kept for them.
    ///
    /// Sizes: the line is meant for up to about 640 waiting requests per
    /// pool, since choosing the next one looks through those waiting.
    /// serve-net parks at most 4,096 deferred requests per worker by default
    /// and answers 503 past that, and each waiting request holds a copy of
    /// its body.
    ///
    /// Defaults: `Cpu` has a thread for every two cores (at least one), so
    /// slow handlers never take every core from the request threads, and
    /// twice as many places in its queue. `Io` has [`DEFAULT_IO_POOL`] (16
    /// threads, 64 places). `threads` `0` runs that class on the worker. At
    /// most 1,024 threads and 65,536 places.
    ///
    /// Which class: `Cpu` for work that computes without bound (rendering a
    /// large report, resizing an image). `Io` for work that waits (a
    /// database, another service), including work that computes only behind
    /// a cap of its own that may make it wait, since a waiting thread costs
    /// little. Work shorter than about 50 µs belongs inline, unmarked: the
    /// hand-off to a pool and back costs more than it saves.
    ///
    /// ```
    /// use serve_net::WorkClass;
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .pool(WorkClass::Cpu, 4, 8)
    ///     .route(get("/report", |cx| cx.text(200, "report")).work(WorkClass::Cpu))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET /report HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "report");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn pool(mut self, class: WorkClass, threads: usize, queue: usize) -> Self {
        match class {
            WorkClass::Cpu => self.cpu_pool = Some((threads, queue)),
            WorkClass::Io => self.io_pool = Some((threads, queue)),
            _ => self.early.push(Problem {
                subject: "pool".into(),
                message: "a pool is for WorkClass::Cpu or WorkClass::Io; Quick runs on the worker"
                    .into(),
            }),
        }
        self
    }

    /// Zero the reply buffers web-net reuses after every request, so one
    /// visitor's page never lingers in memory another request reuses. Costs
    /// one pass over the bytes written.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// let app = App::builder()
    ///     .wipe_buffers()
    ///     .route(get("/", |cx| cx.text(200, "a private page")))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "a private page");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn wipe_buffers(mut self) -> Self {
        self.wipe = true;
        self
    }

    /// Compiles the application.
    ///
    /// # Errors
    ///
    /// A [`BuildError`] listing every problem: a route without declared
    /// access, a malformed pattern, two handlers for one method of one
    /// path, an unknown template, a malformed host or base path.
    ///
    /// ```
    /// use web_net::{App, get};
    ///
    /// assert!(App::builder().route(get("/", |cx| cx.text(200, "hi"))).build().is_ok());
    ///
    /// // Every problem is listed, not only the first.
    /// let err = App::builder()
    ///     .base("blog")
    ///     .route(get("/a", |cx| cx.text(200, "a")))
    ///     .route(get("/a", |cx| cx.text(200, "again")))
    ///     .build()
    ///     .unwrap_err();
    /// assert_eq!(err.problems().len(), 2);
    /// ```
    pub fn build(self) -> std::result::Result<App<G, E>, BuildError> {
        let mut problems = self.early;
        let mut problem = |subject: &str, message: String| {
            problems.push(Problem {
                subject: subject.to_owned(),
                message,
            });
        };

        // Site.
        let base = self.base.trim_end_matches('/');
        if !base.is_empty() {
            match url::normalize(base, self.site.lowercase) {
                Ok(n) if n == base && !base.contains(['?', '#']) => {}
                _ => problem(
                    "base",
                    format!("'{}' is not a canonical path such as '/blog'", self.base),
                ),
            }
        }
        for h in self.site.hosts.iter().chain(&self.site.aliases) {
            if !valid_host(h) {
                problem("host", format!("'{h}' is not a host name or address"));
            }
        }
        if self.site.any_host && !self.site.hosts.is_empty() {
            problem(
                "any_host",
                "any_host() and host(..) contradict each other; keep one".into(),
            );
        }
        if self.site.https_only && self.site.hosts.is_empty() {
            problem(
                "https_only",
                "redirecting to HTTPS needs a declared host; add .host(\"example.com\")".into(),
            );
        }
        if let Some(s) = &self.sign_in {
            if !is_local_target(s) {
                problem("sign_in", format!("'{s}' is not a site-relative path"));
            }
        }
        if !(1 << 10..=16 << 20).contains(&self.stream_buffer) {
            problem(
                "stream_buffer",
                "the stream buffer must be between 1 KiB and 16 MiB".into(),
            );
        }
        if self.readers > 256 {
            problem("readers", "at most 256 reader threads".into());
        }
        for (threads, queue) in [self.cpu_pool, self.io_pool].into_iter().flatten() {
            if threads > MAX_POOL_THREADS {
                problem("pool", "at most 1,024 threads in a pool".into());
            }
            if queue > MAX_POOL_QUEUE {
                problem("pool", "at most 65,536 places in a pool's queue".into());
            }
        }
        if self.challenge.is_empty() || !self.challenge.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            problem("www_authenticate", "the value must be visible ASCII".into());
        }
        let has_csrf = self.csrf.is_some();
        let csrf = match self.csrf {
            Some(CsrfSetup::Key(key)) => {
                match csrf_sec::Csrf::new(key.0, &site_origin(&self.site)) {
                    Ok(csrf) => Some(csrf),
                    Err(e) => {
                        problem("csrf", e.to_string());
                        None
                    }
                }
            }
            Some(CsrfSetup::Engine(csrf)) => Some(csrf),
            None => None,
        };

        if !self.security.valid() {
            problem(
                "security_headers",
                "every header value must be visible ASCII and not empty".into(),
            );
        }
        let mut assets = self.assets;
        for a in &mut assets {
            let subject = format!("assets {}", a.mount);
            if a.mount.is_empty()
                || !is_local_target(&a.mount)
                || url::normalize(&a.mount, self.site.lowercase).map_or(true, |n| n != a.mount)
            {
                problem(
                    &subject,
                    "the mount must be a canonical path such as '/static'".into(),
                );
            }
            match std::fs::canonicalize(&a.dir) {
                Ok(root) if root.is_dir() => a.root = root,
                _ => problem(
                    &subject,
                    format!("'{}' is not a folder that exists", a.dir.display()),
                ),
            }
            for r in &self.routes {
                if a.strip(&r.pattern).is_some() {
                    problem(
                        &r.pattern,
                        format!(
                            "the route is under the assets mount '{}' and can never run",
                            a.mount
                        ),
                    );
                }
            }
        }
        for h in &self.redirect_hosts {
            if !valid_host(h) {
                problem(
                    "redirect_hosts",
                    format!("'{h}' is not a host name or address"),
                );
            }
        }
        let mut health = Vec::new();
        for (p, h) in self.health {
            if !is_local_target(&p) || url::normalize(&p, false).map_or(true, |n| n != p) {
                problem(
                    "health",
                    format!("'{p}' is not a canonical site-relative path"),
                );
            }
            health.push((p.into_boxed_str(), h));
        }

        // Routes.
        let mut trie = Trie::default();
        let mut endpoints: Vec<Endpoint> = Vec::new();
        let mut entries: Vec<Entry<G, E>> = Vec::new();
        let mut all = MethodSet::EMPTY;
        for r in self.routes {
            let parts = match router::parse(&r.pattern) {
                Ok(p) => p,
                Err(e) => {
                    problem(&r.pattern, e.message());
                    continue;
                }
            };
            if r.handlers.is_empty() {
                problem(&r.pattern, "the route has no handler".into());
                continue;
            }
            // Request paths are lowered before routing, so a literal with an
            // upper-case letter could never match.
            if self.site.lowercase
                && r.pattern
                    .split('/')
                    .filter(|s| !s.starts_with([':', '*']))
                    .any(|s| s.bytes().any(|b| b.is_ascii_uppercase()))
            {
                problem(
                    &r.pattern,
                    "with lowercase_paths, request paths are lowered, so a literal must be lower case to match".into(),
                );
                continue;
            }
            let mut access = r.access;
            if matches!(access, Access::Undeclared) && rules_impossible::<G::Rule>() {
                // A gate without rules has only public routes.
                access = Access::Public;
            }
            if matches!(access, Access::PublicInRuled) {
                problem(
                    &r.pattern,
                    "the route is public inside a group with a rule; the group's rule holds for every route in it, so move the route out of the group".into(),
                );
                continue;
            }
            if matches!(access, Access::Undeclared) {
                problem(
                    &r.pattern,
                    "the route declares no access; add .public() or .allow(rule)".into(),
                );
                continue;
            }
            let template = match (r.template, &self.render) {
                (None, _) => None,
                (Some(t), None) => {
                    problem(
                        &r.pattern,
                        format!("template '{t}' is declared but no render engine is set"),
                    );
                    None
                }
                (Some(t), Some(engine)) => {
                    let id = engine.template(t);
                    if id.is_none() {
                        problem(&r.pattern, format!("the engine has no template '{t}'"));
                    }
                    id
                }
            };
            let ep = trie.insert(&parts, endpoints.len() as u32) as usize;
            if ep == endpoints.len() {
                endpoints.push(Endpoint {
                    methods: [None; 10],
                    allow: Box::from(""),
                    set: MethodSet::EMPTY,
                });
            }
            let names: Box<[Box<str>]> = router::names(&parts).into();
            if r.csrf_exempt.is_some_and(|reason| reason.trim().is_empty()) {
                problem(&r.pattern, "a CSRF exemption needs its reason".into());
            }
            if let Some(why) = r.cors.as_deref().and_then(Cors::problem) {
                problem(&r.pattern, why.into());
            }
            if let Err(e) = r.form_limits.validate() {
                problem(&r.pattern, format!("the form limits are inconsistent: {e}"));
            }
            for (m, h) in r.handlers {
                let subject = format!("{} {}", m.as_str().unwrap_or("?"), r.pattern);
                if m == Method::Other || m == Method::Connect || m == Method::Trace {
                    problem(&subject, "this method cannot be routed".into());
                    continue;
                }
                let slot = &mut endpoints[ep].methods[m.index() as usize];
                if slot.is_some() {
                    problem(
                        &subject,
                        "a handler for this method and path exists already".into(),
                    );
                    continue;
                }
                *slot = Some(entries.len() as u32);
                let csrf = r.csrf_exempt.is_none() && !m.is_safe();
                if csrf && !has_csrf {
                    problem(
                        &subject,
                        "an unsafe method needs CSRF protection; set Builder::csrf(..) or mark the route csrf_exempt(\"reason\")".into(),
                    );
                }
                let pick = |at: Hook| -> Box<[HookFn<G::Identity, E>]> {
                    self.hooks
                        .iter()
                        .filter(|(h, sel, _)| *h == at && sel.matches(&r.pattern, r.name))
                        .map(|(_, _, f)| Arc::clone(f))
                        .collect()
                };
                entries.push(Entry {
                    handler: h,
                    access: access.clone(),
                    names: names.clone(),
                    pattern: r.pattern.as_str().into(),
                    work: r.work,
                    template,
                    csrf,
                    limits: r.form_limits,
                    cors: r.cors.clone(),
                    cache: r.cache,
                    cache_values: (
                        r.cache.value(true).map(String::into_boxed_str),
                        r.cache.value(false).map(String::into_boxed_str),
                    ),
                    routed: pick(Hook::Routed),
                    finish: pick(Hook::Finish),
                    before_render: pick(Hook::BeforeRender),
                });
            }
        }
        for e in &mut endpoints {
            let mut set = MethodSet::EMPTY;
            for m in [
                Method::Get,
                Method::Head,
                Method::Post,
                Method::Put,
                Method::Delete,
                Method::Options,
                Method::Patch,
            ] {
                if e.methods[m.index() as usize].is_some() {
                    set = set.with(m);
                }
            }
            if set.contains(Method::Get) {
                set = set.with(Method::Head);
            }
            set = set.with(Method::Options);
            e.set = set;
            all = all.union(set);
            let mut v = Vec::new();
            set.write_allow(&mut v);
            e.allow = String::from_utf8(v).unwrap_or_default().into();
        }
        let (cpu_threads, cpu_queue) = self.cpu_pool.unwrap_or_else(default_cpu_pool);
        let (io_threads, io_queue) = self.io_pool.unwrap_or(DEFAULT_IO_POOL);
        // A pool smaller than the gate needs shows only under load: refuse
        // it here, in one line.
        for (class, name, threads) in [
            (WorkClass::Cpu, "Cpu", cpu_threads),
            (WorkClass::Io, "Io", io_threads),
        ] {
            let need = self.gate.pool_needs(class);
            if need > threads && entries.iter().any(|e| e.work == class) {
                problem(
                    "pool",
                    format!(
                        "the gate needs {need} threads for {name} work and the {name} pool has {threads}; raise it with Builder::pool(WorkClass::{name}, {need}, ..) or make the gate need fewer"
                    ),
                );
            }
        }
        if !problems.is_empty() {
            return Err(BuildError::new(problems));
        }
        let mut v = Vec::new();
        all.with(Method::Options).write_allow(&mut v);
        Ok(App {
            parts: Arc::new(AppParts {
                gate: self.gate,
                shared: Shared {
                    render: self.render,
                    checkpoint: self.checkpoint,
                    events: Arc::from(self.events),
                    page_limit: self.page_limit,
                    stream_buffer: self.stream_buffer,
                    base: base.into(),
                    sign_in: self.sign_in.map(Into::into),
                    challenge: self.challenge.into(),
                    wipe: self.wipe,
                    security: self.security,
                    csrf,
                    redirect_hosts: self.redirect_hosts,
                    compression: self.compression,
                },
                site: self.site,
                trie,
                endpoints,
                entries,
                allow_all: String::from_utf8(v).unwrap_or_default().into(),
                assets,
                health,
                streams: Arc::default(),
                readers: crate::pool::Readers::new(self.readers),
                cpu: crate::pool::Work::new("web-net-cpu", cpu_threads, cpu_threads + cpu_queue),
                io: crate::pool::Work::new("web-net-io", io_threads, io_threads + io_queue),
            }),
        })
    }
}

impl<G: Gate> Builder<G, NoRender> {
    /// The template engine. Set it before adding routes and hooks: their
    /// handlers are typed by it, so any added before are dropped and the
    /// build says so.
    ///
    /// ```
    /// use web_net::{App, Context, Guest, Output, Render, RenderError, TemplateId, get};
    ///
    /// struct Pages;
    /// impl Render for Pages {
    ///     type View<'a> = str;
    ///     fn template(&self, name: &str) -> Option<TemplateId> {
    ///         (name == "page").then_some(TemplateId(0))
    ///     }
    ///     fn render(&self, _: TemplateId, title: &str, out: &mut Output<'_>) -> Result<(), RenderError> {
    ///         out.write_str("<h1>")?;
    ///         out.write_str(title)?; // a real engine escapes
    ///         out.write_str("</h1>")
    ///     }
    /// }
    ///
    /// let app = App::builder()
    ///     .render(Pages)
    ///     .route(get("/", |cx: &mut Context<'_, Guest, Pages>| cx.render("Home")).template("page"))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "<h1>Home</h1>");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn render<E: Render>(self, engine: E) -> Builder<G, E> {
        let mut b = Builder::new(self.gate);
        if !self.routes.is_empty() || !self.hooks.is_empty() {
            b.early.push(Problem {
                subject: "render".into(),
                message: "set the template engine before adding routes and hooks".into(),
            });
        }
        b.render = Some(engine);
        b.site = self.site;
        b.base = self.base;
        b.checkpoint = self.checkpoint;
        b.events = self.events;
        b.page_limit = self.page_limit;
        b.stream_buffer = self.stream_buffer;
        b.readers = self.readers;
        b.cpu_pool = self.cpu_pool;
        b.io_pool = self.io_pool;
        b.sign_in = self.sign_in;
        b.challenge = self.challenge;
        b.wipe = self.wipe;
        b.security = self.security;
        b.assets = self.assets;
        b.health = self.health;
        b.csrf = self.csrf;
        b.redirect_hosts = self.redirect_hosts;
        b.compression = self.compression;
        b
    }
}

impl<G: Gate, E: Render> fmt::Debug for Builder<G, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Builder")
            .field("routes", &self.routes)
            .field("site", &self.site)
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// Whether the gate's rule type is [`NoRule`](crate::NoRule), which has no
/// values: no route can be anything but public.
fn rules_impossible<R: 'static>() -> bool {
    std::any::TypeId::of::<R>() == std::any::TypeId::of::<crate::NoRule>()
}

fn valid_host(h: &str) -> bool {
    let (host, port) = split_port(h);
    let host_ok = if let Some(inner) = host.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        inner.parse::<std::net::Ipv6Addr>().is_ok()
    } else {
        !host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    };
    host_ok && port.is_none_or(|p| !p.is_empty() && p.parse::<u16>().is_ok())
}

/// `example.com:8080` to (`example.com`, `Some("8080")`); `[::1]:80` to
/// (`[::1]`, `Some("80")`).
fn split_port(a: &str) -> (&str, Option<&str>) {
    if a.starts_with('[') {
        return match a.find(']') {
            Some(i) => match a[i + 1..].strip_prefix(':') {
                Some(p) => (&a[..=i], Some(p)),
                None => (a, None),
            },
            None => (a, None),
        };
    }
    match a.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (a, None),
    }
}

/// Case-insensitive, so no request needs a lower-case copy of its host.
fn is_dev_host(host: &str) -> bool {
    const SUFFIX: &[u8] = b".localhost";
    let b = host.as_bytes();
    ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|d| d.eq_ignore_ascii_case(host))
        || (b.len() > SUFFIX.len() && b[b.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX))
}

/// The authority without trailing dots, and its host without the port.
fn host_parts(authority: &str) -> (&str, &str) {
    let full = authority.trim_end_matches('.');
    (full, split_port(full).0.trim_end_matches('.'))
}

/// Whether a declared host (lower case) names this authority: the whole
/// authority, or the host when the declared one has no port.
fn host_listed(list: &[Box<str>], full: &str, host: &str) -> bool {
    list.iter().any(|h| {
        h.eq_ignore_ascii_case(full) || (split_port(h).1.is_none() && h.eq_ignore_ascii_case(host))
    })
}

thread_local! {
    /// Reply buffers reused between requests on one thread. Taken for the
    /// length of one request and put back, so nothing about a request lives
    /// here between calls.
    static SCRATCH: Cell<Option<Box<Out>>> = const { Cell::new(None) };
}

/// Buffers bigger than this are dropped instead of kept.
const KEEP_CAPACITY: usize = 1 << 20;

/// Where the site check sent a request.
enum Placed<'a> {
    Here(Cow<'a, str>),
    Redirect(String),
    Refuse(u16, &'static str, Option<url::UrlError>),
}

impl<G: Gate, E: Render> App<G, E> {
    /// Serves the application on `addr` (`"127.0.0.1:8080"`): one TCP
    /// listener per address it resolves to, with serve-net's default
    /// limits, keep-alive, and workers. For TLS, several listeners, or
    /// other limits, hand the app to `serve_net::Server::builder()...serve(app)`.
    ///
    /// ```no_run
    /// use web_net::{App, get};
    ///
    /// App::builder()
    ///     .route(get("/", |cx| cx.html(200, "<h1>Hello</h1>")))
    ///     .build()?
    ///     .listen("127.0.0.1:8080")?
    ///     .wait();
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// serve-net's [`ServeError`](serve_net::ServeError): the address does
    /// not resolve, or a port cannot be bound.
    pub fn listen(
        self,
        addr: impl std::net::ToSocketAddrs,
    ) -> std::result::Result<serve_net::Running, serve_net::ServeError> {
        listen(addr, self)
    }

    /// Runs the pipeline for one request, for a wrapper that holds the app
    /// (a gateway). `who` is `Some` when the wrapper authenticated the
    /// request already: web-net takes it as given and does not call the
    /// gate's `authenticate` (nor write the gate's cookie). Authorization
    /// still runs for every route that is not public. `None` runs the whole
    /// pipeline, as serve-net's `HttpService::call` does.
    ///
    /// The report says what ran and whether a cache in front may keep the
    /// reply for guests.
    ///
    /// A wrapper forwards serve-net's `HttpService::done` to the app as
    /// well (`HttpService::done(&app, env, finished)`): a large file sent in
    /// parts keeps a record until its last part or until `done`, and records
    /// of downloads the client dropped are freed only there. Without it they
    /// accumulate until new large-file replies are refused with 503.
    ///
    /// A wrapper passes the outcome on as it is. `Outcome::Deferred` means
    /// the reply is finished on another thread (a route marked `Cpu` or
    /// `Io`, a download part read on a reader thread): the reply the wrapper
    /// holds is then empty and must not be written to. With `who` given, the
    /// identity is only lent, so a route marked `Cpu` or `Io` runs here, on
    /// the caller's thread; [`respond_owned`](Self::respond_owned) hands it
    /// over so that such a route runs on its pool.
    ///
    /// ```
    /// use serve_net::{Envelope, HttpReply, HttpRequest, HttpService, Outcome};
    /// use web_net::{App, Guest, get};
    ///
    /// // A front that authenticated every request already.
    /// struct Front(App);
    /// impl HttpService for Front {
    ///     fn call(&self, req: &HttpRequest<'_>, env: &Envelope, reply: &mut HttpReply) -> Outcome {
    ///         self.0.respond(req, env, Some(&Guest), reply).outcome
    ///     }
    /// }
    ///
    /// let front = Front(App::builder().route(get("/", |cx| cx.text(200, "hi"))).build()?);
    /// let r = serve_net::testing::respond(&front, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "hi");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    pub fn respond(
        &self,
        req: &HttpRequest<'_>,
        env: &Envelope,
        who: Option<&G::Identity>,
        reply: &mut HttpReply,
    ) -> Served {
        let given = match who {
            Some(w) => Given::Lent(w),
            None => Given::Gate,
        };
        self.serve(req, env, given, reply)
    }

    /// As [`respond`](Self::respond) with an identity the wrapper made, but
    /// handed over: a route marked `Cpu` or `Io` takes it to its pool and
    /// answers there, returning `Outcome::Deferred`, which the wrapper
    /// passes on as it is. The gate's `authenticate` is not called and its
    /// cookie is not written; the wrapper writes its own.
    ///
    /// ```
    /// use serve_net::{Envelope, HttpReply, HttpRequest, HttpService, Outcome, WorkClass};
    /// use web_net::{App, Guest, get};
    ///
    /// struct Front(App);
    /// impl HttpService for Front {
    ///     fn call(&self, req: &HttpRequest<'_>, env: &Envelope, reply: &mut HttpReply) -> Outcome {
    ///         self.0.respond_owned(req, env, Guest, reply).outcome
    ///     }
    /// }
    ///
    /// let app = App::builder()
    ///     .route(get("/report", |cx| cx.text(200, "report")).work(WorkClass::Io))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&Front(app), b"GET /report HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "report");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    pub fn respond_owned(
        &self,
        req: &HttpRequest<'_>,
        env: &Envelope,
        who: G::Identity,
        reply: &mut HttpReply,
    ) -> Served {
        self.serve(req, env, Given::Owned(who), reply)
    }

    fn serve(
        &self,
        req: &HttpRequest<'_>,
        env: &Envelope,
        given: Given<'_, G::Identity>,
        reply: &mut HttpReply,
    ) -> Served {
        let mut report = Served {
            outcome: Outcome::Done,
            route: None,
            cache: Cacheable::No,
        };
        // Handlers and hooks are caught where they run; this catches the
        // rest of the application's code on the request path (the gate, a
        // checkpoint, a readiness check, identity methods). Whatever the
        // reply held is discarded and the built-in 500 goes out instead.
        match catch_unwind(AssertUnwindSafe(|| {
            self.run(req, env, given, reply, &mut report)
        })) {
            Ok(outcome) => report.outcome = outcome,
            Err(_) if reply.parts().is_streamed() => {
                // The head has left: no page can follow it.
                self.event(EventKind::Panicked, env, None, 500, "body.panic", None);
                report.outcome = assets::ABORT;
            }
            Err(_) => {
                *reply.parts_mut() = Default::default();
                report = Served {
                    outcome: Outcome::Done,
                    route: None,
                    cache: Cacheable::No,
                };
                let at = At {
                    env,
                    tls: self.tls(env, req.head().authority()),
                    json: wants_json(req.header("accept")),
                };
                self.refuse_with(
                    500,
                    "pipeline.panic",
                    EventKind::Panicked,
                    None,
                    None,
                    at,
                    reply,
                    false,
                );
            }
        }
        report
    }

    /// Looks at a head before admission: which route would run and how it
    /// behaves. Nothing is answered and no gate is called.
    ///
    /// ```
    /// use serve_net::WorkClass;
    /// use web_net::{App, get};
    /// use serve_net::{Envelope, HttpReply, HttpRequest, HttpService, Outcome};
    ///
    /// // A dispatcher in front of the app that answers with what `classify` said.
    /// struct Probe(App);
    /// impl HttpService for Probe {
    ///     fn call(&self, req: &HttpRequest<'_>, _: &Envelope, reply: &mut HttpReply) -> Outcome {
    ///         let c = self.0.classify(req.head());
    ///         reply.text(200, &format!("{:?} {:?}", c.route, c.work));
    ///         Outcome::Done
    ///     }
    /// }
    ///
    /// let app = App::builder()
    ///     .route(get("/report", |cx| cx.text(200, "report")).work(WorkClass::Io))
    ///     .build()?;
    /// let r = serve_net::testing::respond(&Probe(app), b"GET /report HTTP/1.1\r\nHost: localhost\r\n\r\n");
    /// assert_eq!(r.text(), "Some(RouteId(0)) Io");
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn classify(&self, head: &HttpHead<'_>) -> Classified {
        let none = Classified {
            route: None,
            work: WorkClass::Quick,
        };
        let Placed::Here(path) = self.place(head.authority(), head.path(), Scheme::Https, true)
        else {
            return none;
        };
        let Some((ep, _)) = self.parts.trie.find(&path) else {
            return none;
        };
        match self.entry_for(ep as usize, head.method()) {
            Some(i) => Classified {
                route: Some(RouteId(i)),
                work: self.parts.entries[i as usize].work,
            },
            None => none,
        }
    }

    /// `Ok` when `who` may use at least one method of the endpoint (one is
    /// public, or every rule of one allows); else the first denial.
    fn may_use_any<'r>(
        &'r self,
        endpoint: &Endpoint,
        who: &G::Identity,
        req: &mut Request<'r>,
    ) -> std::result::Result<(), Denial> {
        let mut first = None;
        for i in endpoint.methods.iter().flatten() {
            let entry = &self.parts.entries[*i as usize];
            let rules = match &entry.access {
                Access::Rules(rules) => rules,
                _ => return Ok(()),
            };
            req.route = Some(&entry.pattern);
            match rules
                .iter()
                .try_for_each(|r| self.parts.gate.authorize(who, r, req))
            {
                Ok(()) => return Ok(()),
                Err(d) => {
                    first.get_or_insert(d);
                }
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Settles a handler's streamed body: the range, the `HEAD` case, and
    /// the first part. `Ok(None)` when the reply needs no stream (416).
    #[allow(clippy::type_complexity)]
    fn prepare_stream(
        &self,
        body: crate::Body,
        http: &HttpRequest<'_>,
        route: Option<&str>,
        out: &mut Out,
    ) -> std::result::Result<Option<First>, (u16, &'static str, Option<std::io::Error>)> {
        use crate::body::{Part, Plan, Reading};
        let get = http.method() == Method::Get;
        let plan = crate::body::plan(
            &body,
            get,
            http.header("range"),
            http.header("if-range"),
            out.get("etag"),
        );
        if body.seekable() {
            out.header("accept-ranges", b"bytes");
        }
        let (start, remaining) = match plan {
            Plan::Whole => (0, body.len()),
            Plan::Range(a, b) => {
                out.status = 206;
                let total = body.len().unwrap_or(0);
                out.header("content-range", format!("bytes {a}-{b}/{total}").as_bytes());
                (a, Some(b - a + 1))
            }
            Plan::Unsatisfiable(len) => {
                out.status = 416;
                out.header("content-range", format!("bytes */{len}").as_bytes());
                return Ok(None);
            }
        };
        let head = http.method() == Method::Head;
        if !head && !self.parts.streams.room() {
            return Err((503, "body.busy", None));
        }
        let route = route.unwrap_or("");
        let mut reading = Reading::new(
            body,
            start,
            remaining,
            self.parts.shared.stream_buffer,
            route,
        )
        .map_err(|e| (500, "body.read", Some(e)))?;
        if head {
            return Ok(Some(First::Empty(reading)));
        }
        match reading.fill() {
            Ok(Part::Data(n)) => Ok(Some(First::Part(reading, n))),
            Ok(Part::End) => Ok(Some(First::Empty(reading))),
            Ok(Part::Short) => Err((500, "body.short", None)),
            Err(e) => Err((500, "body.read", Some(e))),
        }
    }

    /// Sends the first part of a streamed body and follows the rest.
    fn start_stream(&self, first: First, env: &Envelope, reply: &mut HttpReply) -> Outcome {
        match first {
            First::Empty(reading) => {
                reading.open(reply);
                Outcome::Done
            }
            First::Part(reading, n) => {
                reading.open(reply).send(reading.bytes(n));
                if reading.done() {
                    return Outcome::Done;
                }
                let key = (env.connection().get(), env.seq().get());
                self.parts
                    .streams
                    .keep(key, assets::Ongoing::Reader(reading));
                Outcome::More
            }
        }
    }

    /// A later part of a reply in parts. When the last read was slow it is
    /// read on a reader thread and handed to serve-net through the reply's
    /// token, so a slow disk or reader holds up no other connection on this
    /// worker.
    fn next_part(&self, env: &Envelope, reply: &mut HttpReply) -> Outcome {
        let key = (env.connection().get(), env.seq().get());
        // The record is gone: end the connection rather than send anything
        // else inside this reply.
        let Some(ongoing) = self.parts.streams.take(key) else {
            return assets::ABORT;
        };
        let failed = PartFailed {
            events: Arc::clone(&self.parts.shared.events),
            id: RequestId::of(env),
        };
        let Some(place) = self.parts.readers.place(ongoing.slow()) else {
            let (outcome, more) = read_part(ongoing, reply, &failed);
            if let Some(more) = more {
                self.parts.streams.keep(key, more);
            }
            return outcome;
        };
        let mut token = reply.defer();
        let streams = Arc::clone(&self.parts.streams);
        let job: crate::pool::Job = Box::new(move || {
            let _place = place;
            let read = catch_unwind(AssertUnwindSafe(|| {
                read_part(ongoing, token.reply(), &failed)
            }));
            match read {
                Ok((outcome, more)) => hand_over(token, outcome, more, &streams, key),
                // The head has left, so no page can follow it: dropping the
                // token ends the connection, as a panic on the worker does.
                Err(_) => failed.event(EventKind::Panicked, None, "body.panic", None),
            }
        });
        if let Err(job) = self.parts.readers.run(job) {
            // No reader thread could start: read it here.
            job();
        }
        Outcome::Deferred
    }

    /// What a request held once it is over, for `HttpService::done`.
    pub(crate) fn forget(&self, env: &Envelope) {
        self.parts
            .streams
            .remove((env.connection().get(), env.seq().get()));
    }

    /// The gate.
    ///
    /// ```
    /// use web_net::{App, Open};
    ///
    /// let app = App::builder().build()?;
    /// let gate: &Open = app.gate();
    /// # let _ = gate;
    /// # Ok::<(), web_net::BuildError>(())
    /// ```
    #[must_use]
    pub fn gate(&self) -> &G {
        &self.parts.gate
    }

    fn entry_for(&self, ep: usize, m: Method) -> Option<u32> {
        let methods = &self.parts.endpoints[ep].methods;
        match m {
            Method::Other => None,
            Method::Head => {
                methods[Method::Head.index() as usize].or(methods[Method::Get.index() as usize])
            }
            m => methods[m.index() as usize],
        }
    }

    /// Steps 1 and 2: which site, which canonical path. `quiet` (for
    /// `classify`) skips building a redirect.
    fn place<'a>(
        &self,
        authority: Option<&'a str>,
        raw: &'a str,
        scheme: Scheme,
        quiet: bool,
    ) -> Placed<'a> {
        let site = &self.parts.site;
        let authority = authority.unwrap_or("");
        let (full, host_only) = host_parts(authority);
        let listed = |list: &[Box<str>]| host_listed(list, full, host_only);
        // With no host declared, the development hosts are the site, and no
        // other: a name rebound to this address by someone else's DNS is
        // not (DNS rebinding), unless the site said `any_host`.
        let dev_only = site.hosts.is_empty() && !site.any_host;
        let dev = (site.development || dev_only) && is_dev_host(host_only);
        if dev_only && !dev {
            return Placed::Refuse(421, "host.unknown", None);
        }
        let mut target_host: Option<&str> = None;
        // With hosts declared, an empty or missing Host is as unknown as any
        // other host.
        if !site.hosts.is_empty() && !dev && !listed(&site.hosts) {
            if listed(&site.aliases) {
                target_host = site.hosts.first().map(AsRef::as_ref);
            } else {
                return Placed::Refuse(421, "host.unknown", None);
            }
        }
        let mut https = scheme == Scheme::Https;
        if site.https_only && !https && !dev {
            https = true;
            target_host = target_host.or(site.hosts.first().map(AsRef::as_ref));
        }

        // The path: canonical, inside the base, with the slash policy.
        let canon = match url::normalize(raw, site.lowercase) {
            Ok(c) => c,
            Err(e) => return Placed::Refuse(400, e.code(), Some(e)),
        };
        let base = self.parts.shared.base.as_ref();
        let c: &str = &canon;
        let rel_start = if base.is_empty() {
            0
        } else if c == base {
            c.len()
        } else if c.strip_prefix(base).is_some_and(|r| r.starts_with('/')) {
            base.len()
        } else {
            return Placed::Refuse(404, "site.outside_base", None);
        };
        let rel = &c[rel_start..];
        let mut fixed: Option<String> = None;
        let health = self.parts.health.iter().any(|(p, _)| p.as_ref() == rel);
        if rel.is_empty() {
            fixed = Some("/".into());
        } else if rel.len() > 1 && !health {
            match site.slash {
                TrailingSlash::Strip => {
                    if let Some(s) = rel.strip_suffix('/') {
                        fixed = Some(s.to_owned());
                    }
                }
                TrailingSlash::Add => {
                    let trimmed = rel.strip_suffix('/').unwrap_or(rel);
                    let file_like = trimmed.rsplit('/').next().unwrap_or("").contains('.');
                    if file_like && rel.ends_with('/') {
                        // `/style.css/` and `/style.css` are one page: no slash.
                        fixed = Some(trimmed.to_owned());
                    } else if !file_like && !rel.ends_with('/') {
                        fixed = Some(format!("{rel}/"));
                    }
                }
                TrailingSlash::Ignore => {}
            }
        }
        if target_host.is_none() && fixed.is_none() {
            if let Cow::Borrowed(c) = canon {
                let mut path = &c[rel_start..];
                if site.slash == TrailingSlash::Ignore && path.len() > 1 {
                    path = path.strip_suffix('/').unwrap_or(path);
                }
                return Placed::Here(Cow::Borrowed(path));
            }
        }
        if quiet {
            return Placed::Refuse(0, "", None);
        }
        let rel_out = fixed.as_deref().unwrap_or(rel);
        let mut loc = String::with_capacity(raw.len() + 32);
        if let Some(h) = target_host {
            loc.push_str(if https { "https://" } else { "http://" });
            loc.push_str(h);
        }
        loc.push_str(base);
        loc.push_str(rel_out);
        Placed::Redirect(loc)
    }

    fn run(
        &self,
        http: &HttpRequest<'_>,
        env: &Envelope,
        given: Given<'_, G::Identity>,
        reply: &mut HttpReply,
        report: &mut Served,
    ) -> Outcome {
        // A later part of a reply in parts: its file or its reader, or the
        // end of the connection; never another reply inside this one.
        if reply.parts().is_streamed() {
            return self.next_part(env, reply);
        }
        let method = http.method();
        let raw_path = http.path();
        let authority = http.head().authority();
        let at = At {
            env,
            tls: self.tls(env, authority),
            json: wants_json(http.header("accept")),
        };
        if raw_path == "*" {
            // The host is checked as for any request: `OPTIONS *` to a host
            // the site does not serve is a 421 too.
            if self.claim(authority, &self.parts.shared.base).is_none() {
                self.refuse(
                    421,
                    "host.unknown",
                    EventKind::Refused,
                    None,
                    None,
                    at,
                    reply,
                );
                return Outcome::Done;
            }
            if method == Method::Options {
                reply
                    .status(204)
                    .header("allow", self.parts.allow_all.as_bytes());
                self.secure(reply, at.tls, |_| false);
            } else {
                self.refuse(
                    400,
                    "url.asterisk",
                    EventKind::Refused,
                    None,
                    None,
                    at,
                    reply,
                );
            }
            return Outcome::Done;
        }
        let host_raw = authority.unwrap_or("");
        let placed = self.place(authority, raw_path, env.client().scheme(), false);
        let path = match placed {
            Placed::Here(path) => path,
            Placed::Redirect(mut loc) => {
                if let Some(q) = http.query() {
                    loc.push('?');
                    loc.push_str(q);
                }
                let status = if matches!(method, Method::Get | Method::Head) {
                    301
                } else {
                    308
                };
                reply.status(status).header("location", loc.as_bytes());
                self.secure(reply, at.tls, |_| false);
                return Outcome::Done;
            }
            Placed::Refuse(status, code, src) => {
                let src = src
                    .as_ref()
                    .map(|e| e as &(dyn std::error::Error + 'static));
                self.refuse(status, code, EventKind::Refused, None, src, at, reply);
                return Outcome::Done;
            }
        };
        // Early: health paths and files, before the gate and the router.
        if let Some(outcome) = self.early(http, at, &path, reply) {
            return outcome;
        }
        // CORS preflights carry no credentials: answered before the gate.
        if let Some(outcome) = self.preflight(http, at, &path, reply) {
            return outcome;
        }

        let mut req = Request {
            http,
            env,
            path: &path,
            host: host_raw,
            route: None,
            tls: at.tls,
            json: at.json,
        };

        // Authentication, unless the caller did it. The gate's cookie is
        // written only for an identity the gate made.
        let ours = matches!(given, Given::Gate);
        let movable = !matches!(given, Given::Lent(_));
        let mut owned: Option<G::Identity> = None;
        let pooled = 'here: {
            let who: &G::Identity = match given {
                Given::Lent(w) => w,
                Given::Owned(w) => owned.insert(w),
                Given::Gate => match self.parts.gate.authenticate(&req) {
                    Ok(w) => owned.insert(w),
                    Err(d) => {
                        self.deny(d, &req, reply);
                        return Outcome::Done;
                    }
                },
            };
            let mut gate_cookie = if ours { who.set_cookie() } else { None };
            let outcome = match self.routed(http, env, at, &mut req, who, reply, report) {
                Ok((idx, caps)) => {
                    let entry = &self.parts.entries[idx];
                    // A route marked Cpu or Io runs on its pool, with the
                    // identity moved there. An identity the caller lent
                    // cannot move: that request runs here.
                    if movable && self.pool_of(entry.work).is_some() {
                        // How the request may use the pool is the gate's
                        // call, made here on the request thread.
                        let claim = self.parts.gate.pool_claim(who, &req);
                        break 'here (idx, caps, claim);
                    }
                    self.run_handler(
                        entry,
                        req,
                        who,
                        caps,
                        &mut gate_cookie,
                        reply,
                        &mut report.cache,
                    )
                }
                Err(outcome) => outcome,
            };
            // The gate's own cookie (a dead session cleared, a pre-session id
            // set) leaves on every exit after authentication, once. A
            // handler's reply wrote it already, before the handler's own
            // fields (so a fresh session cookie set by the handler wins);
            // every other exit writes it here. A caller that authenticated
            // itself writes its own.
            if let Some(c) = gate_cookie {
                reply.header("set-cookie", c.as_bytes());
                report.cache = Cacheable::No;
            }
            return outcome;
        };
        let Some(who) = owned else {
            // Only an owned identity is sent to a pool.
            return Outcome::Close;
        };
        report.cache = Cacheable::No;
        self.queue(pooled, (who, ours), http, at, &path, host_raw, reply)
    }

    /// The pool for routes marked `work`, when it has threads.
    fn pool_of(&self, work: WorkClass) -> Option<&crate::pool::Work> {
        match work {
            WorkClass::Cpu => Some(&self.parts.cpu),
            WorkClass::Io => Some(&self.parts.io),
            _ => None,
        }
        .filter(|pool| pool.is_on())
    }

    /// Sends a cleared request to its route's pool: the handler runs on a
    /// pool thread and answers through serve-net's deferred reply. Every
    /// place taken answers 503 at once.
    #[allow(clippy::too_many_arguments)]
    fn queue(
        &self,
        (idx, caps, claim): (usize, Captures, crate::PoolClaim),
        (who, ours): (G::Identity, bool),
        http: &HttpRequest<'_>,
        at: At<'_>,
        path: &str,
        host: &str,
        reply: &mut HttpReply,
    ) -> Outcome {
        use serve_net::engine::Family;

        let entry = &self.parts.entries[idx];
        let mut cache = Cacheable::No;
        let Some(pool) = self.pool_of(entry.work) else {
            return self.answer(
                idx,
                caps,
                (&who, ours),
                http,
                at,
                path,
                host,
                reply,
                &mut cache,
            );
        };
        let Some(place) = pool.place_for(claim.client, claim.wide, claim.account) else {
            self.refuse(
                503,
                "pool.busy",
                EventKind::Refused,
                Some(&entry.pattern),
                None,
                at,
                reply,
            );
            reply.header("retry-after", "1");
            if let Some(c) = who.set_cookie().filter(|_| ours) {
                reply.header("set-cookie", c.as_bytes());
            }
            return Outcome::Done;
        };
        // An owned copy of the request (head and body), zeroed when dropped.
        let Some(request) = serve_net::HttpFamily.detach(http) else {
            drop(place);
            return self.answer(
                idx,
                caps,
                (&who, ours),
                http,
                at,
                path,
                host,
                reply,
                &mut cache,
            );
        };
        let mut token = reply.defer();
        if token.is_cancelled() {
            // A reply that cannot be deferred (a wrapper's own): answered
            // here, with what the reply held put back.
            std::mem::swap(reply.parts_mut(), token.reply().parts_mut());
            drop((token, place));
            return self.answer(
                idx,
                caps,
                (&who, ours),
                http,
                at,
                path,
                host,
                reply,
                &mut cache,
            );
        }
        let app = App {
            parts: Arc::clone(&self.parts),
        };
        let env = at.env.clone();
        let path = Zeroed(path.into());
        let host = Zeroed(host.into());
        let (tls, json) = (at.tls, at.json);
        let job = move |mut token: serve_net::ReplyToken, held: crate::pool::Held| {
            // The client left, the deadline passed or the server stops:
            // nothing runs, and the place goes back.
            if token.is_cancelled() {
                return;
            }
            let route = Some(&*app.parts.entries[idx].pattern);
            let mut outcome = Outcome::Close;
            let ran = catch_unwind(AssertUnwindSafe(|| {
                let at = At {
                    env: &env,
                    tls,
                    json,
                };
                // A session revoked while the request waited is refused
                // here, as it would be on the worker.
                if let Err(refused) = app.check_authorized(at, route, token.reply()) {
                    if refused == Outcome::Close {
                        token.reply().close();
                    }
                    if let Some(c) = who.set_cookie().filter(|_| ours) {
                        token.reply().header("set-cookie", c.as_bytes());
                    }
                    outcome = Outcome::Done;
                    return;
                }
                request.with(&mut |http| {
                    let mut cache = Cacheable::No;
                    outcome = app.answer(
                        idx,
                        caps,
                        (&who, ours),
                        http,
                        at,
                        &path,
                        &host,
                        token.reply(),
                        &mut cache,
                    );
                });
            }));
            if ran.is_err() {
                // The handler's own panics get the 500 page inside it; this
                // one came from around it (the checkpoint, a reader's first
                // read, a hook). The same page as on the worker, without the
                // engine.
                *token.reply().parts_mut() = Default::default();
                let at = At {
                    env: &env,
                    tls,
                    json,
                };
                app.refuse_with(
                    500,
                    "pipeline.panic",
                    EventKind::Panicked,
                    route,
                    None,
                    at,
                    token.reply(),
                    false,
                );
                outcome = Outcome::Done;
            }
            // The place and the thread's share go back before the answer
            // leaves, so the client's next request finds them free.
            drop(held);
            let key = (env.connection().get(), env.seq().get());
            hand_over(token, outcome, None, &app.parts.streams, key);
        };
        // Run here when not one thread could start.
        pool.run(place, Box::new(Pooled { token, job }));
        Outcome::Deferred
    }

    /// The checkpoint at [`Stage::Authorized`]: after the access check,
    /// before any hook or handler. Asked again on a pool thread, since a
    /// request may wait there while a session is revoked.
    fn check_authorized(
        &self,
        at: At<'_>,
        route: Option<&str>,
        reply: &mut HttpReply,
    ) -> Result<(), Outcome> {
        if let Some(cp) = &self.parts.shared.checkpoint {
            match cp.check(at.env, Stage::Authorized) {
                Verdict::Pass => {}
                Verdict::Deny { status } => {
                    // A refusal is an error status, whatever the checkpoint
                    // said: anything else is answered as 403.
                    let status = if (400..=599).contains(&status) {
                        status
                    } else {
                        403
                    };
                    self.refuse(
                        status,
                        "checkpoint.denied",
                        EventKind::Revoked,
                        route,
                        None,
                        at,
                        reply,
                    );
                    return Err(Outcome::Done);
                }
                _ => {
                    self.refuse(
                        403,
                        "checkpoint.killed",
                        EventKind::Revoked,
                        route,
                        None,
                        at,
                        reply,
                    );
                    return Err(Outcome::Close);
                }
            }
        }
        Ok(())
    }

    /// The handler of entry `idx` for a cleared request whose identity the
    /// gate made (on a pool thread, or here when the request cannot go to
    /// one), with the gate's cookie.
    #[allow(clippy::too_many_arguments)]
    fn answer(
        &self,
        idx: usize,
        caps: Captures,
        (who, ours): (&G::Identity, bool),
        http: &HttpRequest<'_>,
        at: At<'_>,
        path: &str,
        host: &str,
        reply: &mut HttpReply,
        cache: &mut Cacheable,
    ) -> Outcome {
        let entry = &self.parts.entries[idx];
        let req = Request {
            http,
            env: at.env,
            path,
            host,
            route: Some(&entry.pattern),
            tls: at.tls,
            json: at.json,
        };
        let mut gate_cookie = if ours { who.set_cookie() } else { None };
        let outcome = self.run_handler(entry, req, who, caps, &mut gate_cookie, reply, cache);
        if let Some(c) = gate_cookie {
            reply.header("set-cookie", c.as_bytes());
            *cache = Cacheable::No;
        }
        outcome
    }

    /// The handler, with its hooks, on a buffer web-net holds.
    #[allow(clippy::too_many_arguments)]
    fn run_handler(
        &self,
        entry: &Entry<G, E>,
        req: Request<'_>,
        who: &G::Identity,
        caps: Captures,
        gate_cookie: &mut Option<&str>,
        reply: &mut HttpReply,
        cache: &mut Cacheable,
    ) -> Outcome {
        let binding = who.csrf_binding();
        let mut out = SCRATCH.with(Cell::take).unwrap_or_default();
        out.reset();
        let outcome = self.handle(
            entry,
            req,
            who,
            caps,
            (gate_cookie, binding),
            &mut out,
            reply,
            cache,
        );
        if self.parts.shared.wipe {
            out.wipe();
        }
        if out.body.capacity() <= KEEP_CAPACITY && out.values.capacity() <= KEEP_CAPACITY {
            SCRATCH.with(|s| s.set(Some(out)));
        }
        outcome
    }

    /// Steps 4 onward: route, method, authorization, the checkpoint, CSRF.
    /// The entry and its captures when every check passed, or the reply's
    /// outcome when one refused.
    #[allow(clippy::too_many_arguments)]
    fn routed<'r>(
        &'r self,
        http: &HttpRequest<'_>,
        env: &Envelope,
        at: At<'_>,
        req: &mut Request<'r>,
        who: &G::Identity,
        reply: &mut HttpReply,
        report: &mut Served,
    ) -> std::result::Result<(usize, Captures), Outcome> {
        let method = http.method();
        let path = req.path;
        let host_raw = req.host;
        // Route and method.
        let Some((ep, caps)) = self.parts.trie.find(path) else {
            self.refuse(404, "route.none", EventKind::Refused, None, None, at, reply);
            return Err(Outcome::Done);
        };
        let endpoint = &self.parts.endpoints[ep as usize];
        let Some(idx) = self.entry_for(ep as usize, method) else {
            // The method answers (405, `OPTIONS`) say the path exists, so
            // they go only to someone who may use one of its methods: a
            // route the gate hides reads as missing for every method.
            if let Err(d) = self.may_use_any(endpoint, who, req) {
                self.deny(d, req, reply);
                return Err(Outcome::Done);
            }
            if method == Method::Options {
                reply.status(204).header("allow", endpoint.allow.as_bytes());
                self.secure(reply, at.tls, |_| false);
                return Err(Outcome::Done);
            }
            let status = if method == Method::Other { 501 } else { 405 };
            let code = if status == 501 {
                "method.unknown"
            } else {
                "method.not_allowed"
            };
            self.refuse(status, code, EventKind::Refused, None, None, at, reply);
            if status == 405 {
                reply.header("allow", endpoint.allow.as_bytes());
            }
            return Err(Outcome::Done);
        };
        let entry = &self.parts.entries[idx as usize];
        req.route = Some(&entry.pattern);
        report.route = Some(RouteId(idx));

        // Authorization: every rule, the groups' first.
        if let Access::Rules(rules) = &entry.access {
            for rule in rules {
                if let Err(d) = self.parts.gate.authorize(who, rule, req) {
                    self.deny(d, req, reply);
                    return Err(Outcome::Done);
                }
            }
        }
        self.check_authorized(at, req.route, reply)?;

        // CSRF on unsafe methods.
        let binding = who.csrf_binding();
        match (&self.parts.shared.csrf, entry.csrf) {
            (Some(engine), true) => {
                let scheme = if env.client().scheme() == Scheme::Https {
                    "https://"
                } else {
                    "http://"
                };
                let own = format!("{scheme}{}", host_raw.to_ascii_lowercase());
                match csrf::check(engine, http, binding, who.csrf_scope(), &own, &entry.limits) {
                    Ok(()) => {}
                    Err(code) => {
                        self.refuse(403, code, EventKind::Denied, req.route, None, at, reply);
                        return Err(Outcome::Done);
                    }
                }
            }
            // Built only with an engine when a route needs one.
            (None, true) => {
                self.refuse(
                    500,
                    "csrf.no_engine",
                    EventKind::Failed,
                    req.route,
                    None,
                    at,
                    reply,
                );
                return Err(Outcome::Done);
            }
            (_, false) => {}
        }

        Ok((idx as usize, caps))
    }

    /// A CORS preflight for a route with a policy: answered before the gate.
    fn preflight(
        &self,
        http: &HttpRequest<'_>,
        at: At<'_>,
        path: &str,
        reply: &mut HttpReply,
    ) -> Option<Outcome> {
        if http.method() != Method::Options {
            return None;
        }
        let origin = http.header("origin")?;
        let wanted = Method::from_bytes(http.header("access-control-request-method")?);
        let (ep, _) = self.parts.trie.find(path)?;
        let ep = ep as usize;
        if self.entry_for(ep, Method::Options).is_some() {
            return None;
        }
        let cors = self
            .entry_for(ep, wanted)
            .and_then(|i| self.parts.entries[i as usize].cors.as_ref())?;
        // Only the methods whose routes share this policy.
        let mut set = MethodSet::EMPTY;
        for m in self.parts.endpoints[ep].set.iter() {
            let shares = self.entry_for(ep, m).is_some_and(|i| {
                self.parts.entries[i as usize]
                    .cors
                    .as_ref()
                    .is_some_and(|c| Arc::ptr_eq(c, cors))
            });
            if shares {
                set = set.with(m);
            }
        }
        let ok = cors.preflight(
            origin,
            wanted,
            http.header("access-control-request-headers"),
            set,
            reply,
        );
        if !ok {
            self.event(EventKind::Refused, at.env, None, 204, "cors.denied", None);
        }
        self.secure(reply, at.tls, |_| false);
        Some(Outcome::Done)
    }

    /// Health paths and static files.
    fn early(
        &self,
        http: &HttpRequest<'_>,
        at: At<'_>,
        path: &str,
        reply: &mut HttpReply,
    ) -> Option<Outcome> {
        let method = http.method();
        let get_like = matches!(method, Method::Get | Method::Head);
        if let Some((_, h)) = self.parts.health.iter().find(|(p, _)| p.as_ref() == path) {
            if !get_like {
                self.not_get(method, at, reply);
                return Some(Outcome::Done);
            }
            let (status, text) = match h {
                Health::Live => (200, "ok"),
                Health::Ready(f) if f() => (200, "ready"),
                Health::Ready(_) => (503, "not ready"),
            };
            reply.text(status, text).header("cache-control", "no-store");
            self.secure(reply, at.tls, |_| false);
            return Some(Outcome::Done);
        }
        let (assets, rel) = self
            .parts
            .assets
            .iter()
            .find_map(|a| a.strip(path).map(|rel| (a, rel)))?;
        if !get_like {
            self.not_get(method, at, reply);
            return Some(Outcome::Done);
        }
        let key = (at.env.connection().get(), at.env.seq().get());
        let found = assets::find(assets, rel, http.header("accept-encoding"));
        let Some(found) = found else {
            self.refuse(
                404,
                "assets.none",
                EventKind::Refused,
                None,
                None,
                at,
                reply,
            );
            return Some(Outcome::Done);
        };
        match assets::serve(assets, &found, &self.parts.streams, key, http, reply) {
            Ok(outcome) => {
                self.secure(reply, at.tls, |_| false);
                Some(outcome)
            }
            Err(assets::Unserved::Busy) => {
                // Every slot holds a download in progress: refused cleanly,
                // never by forgetting one of them.
                self.refuse(
                    503,
                    "assets.busy",
                    EventKind::Refused,
                    None,
                    None,
                    at,
                    reply,
                );
                reply.header("retry-after", "5");
                Some(Outcome::Done)
            }
            Err(assets::Unserved::Unreadable) => {
                self.refuse(
                    500,
                    "assets.unreadable",
                    EventKind::Failed,
                    None,
                    None,
                    at,
                    reply,
                );
                Some(Outcome::Done)
            }
        }
    }

    /// 405 (or 204 for `OPTIONS`) on a path that takes `GET` and `HEAD` only.
    fn not_get(&self, method: Method, at: At<'_>, reply: &mut HttpReply) {
        if method == Method::Options {
            reply.status(204).header("allow", "GET, HEAD, OPTIONS");
            self.secure(reply, at.tls, |_| false);
        } else {
            let (status, code) = if method == Method::Other {
                (501, "method.unknown")
            } else {
                (405, "method.not_allowed")
            };
            self.refuse(status, code, EventKind::Refused, None, None, at, reply);
            if status == 405 {
                reply.header("allow", "GET, HEAD, OPTIONS");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle(
        &self,
        entry: &Entry<G, E>,
        req: Request<'_>,
        who: &G::Identity,
        caps: Captures,
        (gate_cookie, binding): (&mut Option<&str>, Option<&[u8]>),
        out: &mut Out,
        reply: &mut HttpReply,
        cacheable: &mut Cacheable,
    ) -> Outcome {
        let at = At {
            env: req.env,
            tls: req.tls,
            json: req.json,
        };
        let route = req.route;
        let http = req.http;
        let guest = who.is_guest();
        let result = {
            let mut cx = Context {
                req,
                who,
                caps,
                names: &entry.names,
                out: &mut *out,
                shared: &self.parts.shared,
                template: entry.template,
                binding,
                scope: who.csrf_scope(),
                limits: &entry.limits,
                before_render: &entry.before_render,
                rendering: false,
            };
            catch_unwind(AssertUnwindSafe(|| -> Result {
                for h in entry.routed.iter() {
                    h(&mut cx)?;
                }
                entry.handler.call(&mut cx)?;
                for h in entry.finish.iter() {
                    h(&mut cx)?;
                }
                Ok(())
            }))
        };
        match result {
            Ok(Ok(())) if !out.invalid => {
                // A body from a reader: the range it sends and its first part
                // are settled before any field is written, so a reader that
                // fails at once still gets a clean error page.
                let mut reading = None;
                if let Some(body) = out.stream.take() {
                    match self.prepare_stream(body, http, route, out) {
                        Ok(r) => reading = r,
                        Err((status, code, source)) => {
                            out.reset();
                            let src = source
                                .as_ref()
                                .map(|e| e as &(dyn std::error::Error + 'static));
                            self.refuse(status, code, EventKind::Failed, route, src, at, reply);
                            if status == 503 {
                                reply.header("retry-after", "5");
                            }
                            return Outcome::Done;
                        }
                    }
                }
                // A handler that sets the gate's cookie itself (a new session
                // after sign-in) replaces it: the gate's is not sent.
                if gate_cookie.is_some_and(|c| out.sets_cookie(c)) {
                    *gate_cookie = None;
                }
                // A reply that sets a cookie is never public, whatever the
                // policy or the handler said: a shared cache would give one
                // visitor's cookie (a pre-session id, the CSRF binding) to
                // every guest.
                let cookies = gate_cookie.is_some() || out.has("set-cookie");
                let ours = !out.has("cache-control");
                if cookies {
                    let public = out
                        .get("cache-control")
                        .is_some_and(|v| v.windows(6).any(|w| w.eq_ignore_ascii_case(b"public")));
                    if ours || public {
                        out.remove("cache-control");
                        out.header("cache-control", b"private, no-store");
                    }
                } else if ours {
                    let (for_guest, for_member) = &entry.cache_values;
                    let value = if guest { for_guest } else { for_member };
                    if let Some(v) = value {
                        out.header("cache-control", v.as_bytes());
                    }
                }
                if let Some(c) = self.parts.shared.compression.filter(|_| reading.is_none()) {
                    compress(c, http.header("accept-encoding"), out);
                }
                *cacheable = match entry.cache {
                    CachePolicy::Guests { max_age } | CachePolicy::Public { max_age }
                        if guest
                            && ours
                            && !cookies
                            && entry.cors.is_none()
                            && matches!(http.method(), Method::Get | Method::Head)
                            && out.status == 200
                            && out
                                .get("vary")
                                .is_none_or(|v| v.eq_ignore_ascii_case(b"accept-encoding")) =>
                    {
                        Cacheable::Guests { max_age }
                    }
                    _ => Cacheable::No,
                };
                reply.status(out.status);
                if let Some(c) = gate_cookie.take() {
                    reply.header("set-cookie", c.as_bytes());
                }
                for &(ns, ne, vs, ve) in &out.spans {
                    let name = core::str::from_utf8(&out.names[ns as usize..ne as usize])
                        .unwrap_or("x-invalid");
                    reply.header(name, &out.values[vs as usize..ve as usize]);
                }
                if !out.has("x-content-type-options") {
                    reply.header("x-content-type-options", "nosniff");
                }
                if let Some(cors) = &entry.cors {
                    cors.actual(http.header("origin"), reply);
                }
                self.secure(reply, at.tls, |n| out.has(n));
                if let Some(first) = reading {
                    return self.start_stream(first, at.env, reply);
                }
                reply.body(&out.body);
                Outcome::Done
            }
            Ok(Ok(())) => {
                out.reset();
                self.refuse(
                    500,
                    "reply.invalid_field",
                    EventKind::Failed,
                    route,
                    None,
                    at,
                    reply,
                );
                Outcome::Done
            }
            Ok(Err(e)) => {
                out.reset();
                let src = std::error::Error::source(&e);
                self.refuse(
                    e.status(),
                    e.code(),
                    EventKind::Failed,
                    route,
                    src,
                    at,
                    reply,
                );
                Outcome::Done
            }
            Err(_) => {
                out.reset();
                self.refuse(
                    500,
                    "handler.panic",
                    EventKind::Panicked,
                    route,
                    None,
                    at,
                    reply,
                );
                Outcome::Done
            }
        }
    }

    /// A gate's denial as a response.
    fn deny(&self, d: Denial, req: &Request<'_>, reply: &mut HttpReply) {
        let env = req.env;
        let at = At {
            env,
            tls: req.tls,
            json: req.json,
        };
        if d.kind() == DenialKind::SignIn {
            if let Some(page) = &self.parts.shared.sign_in {
                if matches!(req.method(), Method::Get | Method::Head) {
                    let mut loc = String::with_capacity(64);
                    loc.push_str(&self.parts.shared.base);
                    loc.push_str(page);
                    loc.push_str(if page.contains('?') {
                        "&next="
                    } else {
                        "?next="
                    });
                    let mut next = String::new();
                    next.push_str(&self.parts.shared.base);
                    next.push_str(req.path);
                    if let Some(q) = req.query() {
                        next.push('?');
                        next.push_str(q);
                    }
                    encode_component(&next, &mut loc);
                    self.event(EventKind::Denied, env, req.route, 303, d.code(), None);
                    reply.status(303).header("location", loc.as_bytes());
                    self.secure(reply, at.tls, |_| false);
                    if let Some(c) = d.cookie() {
                        reply.header("set-cookie", c.as_bytes());
                    }
                    return;
                }
            }
        }
        let status = d.status();
        self.refuse(
            status,
            d.code(),
            EventKind::Denied,
            req.route,
            None,
            at,
            reply,
        );
        if status == 401 {
            reply.header("www-authenticate", self.parts.shared.challenge.as_bytes());
        }
        if let Some(seconds) = d.retry_seconds().filter(|_| matches!(status, 429 | 503)) {
            reply.header("retry-after", seconds.to_string().as_bytes());
        }
        if let Some(c) = d.cookie() {
            reply.header("set-cookie", c.as_bytes());
        }
    }

    fn event(
        &self,
        kind: EventKind,
        env: &Envelope,
        route: Option<&str>,
        status: u16,
        code: &'static str,
        source: Option<&(dyn std::error::Error + 'static)>,
    ) {
        let event = Event {
            kind,
            id: RequestId::of(env),
            route,
            status,
            code,
            source,
        };
        // A sink that panics loses its event, never the visitor's reply.
        let _ = catch_unwind(AssertUnwindSafe(|| self.parts.shared.events.event(&event)));
    }

    /// The one function every refusal and error goes through: the status,
    /// the error template for it or the built-in page, the reference; the
    /// code and source to the events only.
    #[allow(clippy::too_many_arguments)]
    fn refuse(
        &self,
        status: u16,
        code: &'static str,
        kind: EventKind,
        route: Option<&str>,
        source: Option<&(dyn std::error::Error + 'static)>,
        at: At<'_>,
        reply: &mut HttpReply,
    ) {
        self.refuse_with(status, code, kind, route, source, at, reply, true);
    }

    /// [`refuse`](Self::refuse); `engine` false gives the built-in page
    /// without asking the engine (after a panic, the engine may be what
    /// failed).
    #[allow(clippy::too_many_arguments)]
    fn refuse_with(
        &self,
        status: u16,
        code: &'static str,
        kind: EventKind,
        route: Option<&str>,
        source: Option<&(dyn std::error::Error + 'static)>,
        at: At<'_>,
        reply: &mut HttpReply,
        engine: bool,
    ) {
        self.event(kind, at.env, route, status, code, source);
        let reference = RequestId::of(at.env).to_string();
        let mut body = Vec::with_capacity(512);
        if at.json {
            error::json_body(status, &reference, &mut body);
            reply
                .status(status)
                .header("content-type", "application/json")
                .header("x-content-type-options", "nosniff")
                .header("cache-control", "no-store")
                .body(&body);
            self.secure(reply, at.tls, |_| false);
            return;
        }
        let mut done = false;
        if let Some(engine) = self.parts.shared.render.as_ref().filter(|_| engine) {
            let page = ErrorPage {
                status,
                title: error::title(status),
                message: error::message(status),
                reference: &reference,
                base: &self.parts.shared.base,
            };
            let wrote = catch_unwind(AssertUnwindSafe(|| {
                let mut out = Output::new(&mut body, self.parts.shared.page_limit);
                let wrote = engine.error_page(&page, &mut out);
                matches!(wrote, Ok(true)) && !out.over()
            }));
            match wrote {
                Ok(true) => done = true,
                Ok(false) => body.clear(),
                Err(_) => {
                    body.clear();
                    self.event(
                        EventKind::Panicked,
                        at.env,
                        route,
                        status,
                        "render.error_page_panic",
                        None,
                    );
                }
            }
        }
        if !done {
            error::builtin_page(status, &reference, &mut body);
        }
        reply
            .status(status)
            .header("content-type", "text/html; charset=utf-8")
            .header("x-content-type-options", "nosniff")
            .header("cache-control", "no-store")
            .body(&body);
        self.secure(reply, at.tls, |_| false);
    }

    /// Adds the policy's security headers, except those `has` says the reply
    /// set already.
    fn secure(&self, reply: &mut HttpReply, tls: bool, has: impl Fn(&str) -> bool) {
        for (name, value) in self.parts.shared.security.fields(tls) {
            if !has(name) {
                reply.header(name, value.as_bytes());
            }
        }
    }

    /// How well this application claims a request, for [`Sites`](crate::Sites):
    /// the host's rank (2 listed or an alias, 1 a development host, 0 any
    /// host accepted) and the base path's length. `None`: not this site.
    pub(crate) fn claim(&self, authority: Option<&str>, path: &str) -> Option<(u8, usize)> {
        let (full, host_only) = host_parts(authority.unwrap_or(""));
        let listed = |list: &[Box<str>]| host_listed(list, full, host_only);
        let rank = if self.parts.site.hosts.is_empty() && self.parts.site.any_host {
            0
        } else if self.parts.site.hosts.is_empty() {
            if is_dev_host(host_only) {
                1
            } else {
                return None;
            }
        } else if listed(&self.parts.site.hosts) || listed(&self.parts.site.aliases) {
            2
        } else if self.parts.site.development && is_dev_host(host_only) {
            1
        } else {
            return None;
        };
        let base = self.parts.shared.base.as_ref();
        // A site with lower-case paths claims `/BLOG/x` too: it redirects it
        // to `/blog/x` itself, instead of another site answering it.
        let head = path.get(..base.len());
        let starts = head.is_some_and(|h| {
            if self.parts.site.lowercase {
                h.eq_ignore_ascii_case(base)
            } else {
                h == base
            }
        });
        let inside = base.is_empty()
            || (starts && matches!(path.as_bytes().get(base.len()), None | Some(b'/')));
        inside.then_some((rank, base.len()))
    }

    /// Whether HTTPS-only headers apply: the request came over HTTPS and is
    /// not for a development host.
    fn tls(&self, env: &Envelope, authority: Option<&str>) -> bool {
        if env.client().scheme() != Scheme::Https {
            return false;
        }
        let (_, host) = host_parts(authority.unwrap_or(""));
        !(self.parts.site.development && is_dev_host(host))
    }
}

/// Where a part that could not be read is reported.
struct PartFailed {
    events: Arc<dyn Events>,
    id: RequestId,
}

impl PartFailed {
    fn report(
        &self,
        route: &str,
        code: &'static str,
        source: Option<&(dyn std::error::Error + 'static)>,
    ) {
        self.event(EventKind::Failed, Some(route), code, source);
    }

    fn event(
        &self,
        kind: EventKind,
        route: Option<&str>,
        code: &'static str,
        source: Option<&(dyn std::error::Error + 'static)>,
    ) {
        let event = Event {
            kind,
            id: self.id,
            route,
            status: 500,
            code,
            source,
        };
        // A sink that panics loses its event, never the reply.
        let _ = catch_unwind(AssertUnwindSafe(|| self.events.event(&event)));
    }
}

/// Reads one later part into `reply`: the outcome, and the record to keep
/// when more parts follow.
fn read_part(
    ongoing: assets::Ongoing,
    reply: &mut HttpReply,
    failed: &PartFailed,
) -> (Outcome, Option<assets::Ongoing>) {
    use crate::body::Part;
    match ongoing {
        assets::Ongoing::File(stream) => {
            let mut stream = stream;
            let outcome = assets::file_part(&mut stream, reply);
            if outcome == Outcome::More {
                (outcome, Some(assets::Ongoing::File(stream)))
            } else {
                (outcome, None)
            }
        }
        assets::Ongoing::Reader(mut reading) => match reading.fill() {
            Ok(Part::Data(n)) => {
                reading.open(reply).send(reading.bytes(n));
                if reading.done() {
                    (Outcome::Done, None)
                } else {
                    (Outcome::More, Some(assets::Ongoing::Reader(reading)))
                }
            }
            Ok(Part::End) => {
                reading.open(reply);
                (Outcome::Done, None)
            }
            Ok(Part::Short) => {
                failed.report(&reading.route, "body.short", None);
                (assets::ABORT, None)
            }
            Err(e) => {
                failed.report(&reading.route, "body.read", Some(&e));
                (assets::ABORT, None)
            }
        },
    }
}

/// A cleared request waiting in a work pool: its reply's token and the
/// job that answers it.
struct Pooled<F> {
    token: serve_net::ReplyToken,
    job: F,
}

impl<F> crate::pool::Task for Pooled<F>
where
    F: FnOnce(serve_net::ReplyToken, crate::pool::Held) + Send,
{
    fn is_gone(&self) -> bool {
        self.token.is_cancelled()
    }

    fn run(self: Box<Self>, held: crate::pool::Held) {
        let Self { token, job } = *self;
        job(token, held);
    }
}

/// Where a request's identity comes from.
enum Given<'a, I> {
    /// The gate authenticates the request.
    Gate,
    /// The caller's, lent for the call: the request runs on its thread.
    Lent(&'a I),
    /// The caller's, handed over: a marked route takes it to its pool.
    Owned(I),
}

/// A copy of part of a request for a pool job (its path or host, which
/// may carry a token), zeroed when dropped, as serve-net zeroes its copy
/// of the request.
struct Zeroed(Box<str>);

impl std::ops::Deref for Zeroed {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Drop for Zeroed {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_boxed_bytes();
        bytes.iter_mut().for_each(|b| *b = 0);
        std::hint::black_box(&bytes);
    }
}

/// How many times a completion is tried against a full worker queue, a
/// millisecond apart, before the reply is given up.
const HAND_OVER_TRIES: u32 = 5_000;

/// Hands a reply, or a part of one, finished on another thread to
/// serve-net. The record goes back first, so it is there when serve-net
/// asks for the next part; if nobody waits for the reply any more, it goes
/// again. A part that could not be read drops the token, which ends the
/// connection: a body cut short never looks complete.
fn hand_over(
    mut token: serve_net::ReplyToken,
    outcome: Outcome,
    more: Option<assets::Ongoing>,
    streams: &assets::Streams,
    key: assets::StreamKey,
) {
    #[cfg(test)]
    crate::pool::note_hand_over();
    let last = match outcome {
        Outcome::More => false,
        Outcome::Done => true,
        _ => return,
    };
    if let Some(more) = more {
        streams.keep(key, more);
    }
    // A worker whose queue stays full for this long is stuck: the reply is
    // given up (the token drops and ends it) rather than held forever.
    let mut tries = 0u32;
    loop {
        let handed = if last {
            token.complete()
        } else {
            token.complete_part()
        };
        match handed {
            Ok(()) => return,
            // The worker's queue is full: try again shortly.
            Err(serve_net::CompleteError::Busy(t)) if tries < HAND_OVER_TRIES => {
                token = t;
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            // The deadline passed or the client left.
            Err(_) => {
                streams.remove(key);
                return;
            }
        }
    }
}

impl<G: Gate, E: Render> HttpService for App<G, E> {
    fn call(&self, request: &HttpRequest<'_>, env: &Envelope, reply: &mut HttpReply) -> Outcome {
        self.respond(request, env, None, reply).outcome
    }

    /// Frees what the request held: the record of a large file going out
    /// in parts, when the client left before its end.
    fn done(&self, env: &Envelope, _finished: &serve_net::Finished) {
        self.forget(env);
    }

    /// `done` does not read the reply time, so serve-net skips that clock
    /// read unless an observer asks for it.
    fn reads_replied_at(&self) -> bool {
        false
    }
}

/// One TCP listener per address `addr` resolves to, serving `service`.
pub(crate) fn listen<S: HttpService + 'static>(
    addr: impl std::net::ToSocketAddrs,
    service: S,
) -> std::result::Result<serve_net::Running, serve_net::ServeError> {
    let addrs: Vec<std::net::SocketAddr> = addr
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    let mut server = serve_net::Server::builder();
    if addrs.is_empty() {
        // Resolves to nothing: serve-net's validation names the rule.
        server = server.listener(serve_net::ListenerSpec::tcp(
            "web-0",
            &[] as &[std::net::SocketAddr],
        ));
    }
    for (i, a) in addrs.iter().enumerate() {
        server = server.listener(serve_net::ListenerSpec::tcp(
            &format!("web-{i}"),
            std::slice::from_ref(a),
        ));
    }
    server.serve(service)
}

impl<G: Gate, E: Render> fmt::Debug for App<G, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("site", &self.parts.site)
            .field("base", &self.parts.shared.base)
            .field("routes", &self.parts.entries.len())
            .finish_non_exhaustive()
    }
}

/// The site's own origin for CSRF: the first declared host, `https` when
/// the site is HTTPS only.
fn site_origin(site: &Site) -> String {
    let scheme = if site.https_only { "https" } else { "http" };
    let host = site.hosts.first().map_or("localhost", |h| h);
    format!("{scheme}://{host}")
}

/// Whether the client prefers JSON to HTML (no `Accept`: HTML).
fn wants_json(accept: Option<&[u8]>) -> bool {
    // Most requests never name JSON: skip the parse for them.
    accept.is_some_and(|a| a.windows(4).any(|w| w.eq_ignore_ascii_case(b"json")))
        && parse_net::best_media(accept, &["text/html", "application/json"]) == Some(1)
}

/// gzip for a reply worth compressing that the client accepts. Adds `Vary`
/// for every compressible reply, compressed or not, so caches keep the two
/// apart.
fn compress(c: Compression, accept_encoding: Option<&[u8]>, out: &mut Out) {
    if out.status != 200 || out.has("content-encoding") {
        return;
    }
    if !out.get("content-type").is_some_and(compressible) {
        return;
    }
    // The handler's own `Vary` keeps its names and gains this one, so a
    // cache keyed on them never hands a compressed body to a client that
    // did not accept it.
    match out.get("vary") {
        None => out.header("vary", b"accept-encoding"),
        Some(v) => {
            let named = v == b"*"
                || v.split(|&b| b == b',')
                    .any(|t| t.trim_ascii().eq_ignore_ascii_case(b"accept-encoding"));
            if !named {
                let mut joined = v.to_vec();
                joined.extend_from_slice(b", accept-encoding");
                out.remove("vary");
                out.header("vary", &joined);
            }
        }
    }
    let accepts = accept_encoding
        .and_then(|v| parse_net::best_encoding(Some(v), &["gzip", "identity"]))
        == Some(0);
    if !accepts || out.body.len() < c.min_bytes {
        return;
    }
    let level = compress_lib::Level::new(c.level).unwrap_or(compress_lib::Level::DEFAULT);
    let packed = compress_lib::gzip::compress_with(&out.body, level);
    if packed.len() < out.body.len() {
        out.body.clear();
        out.body.extend_from_slice(&packed);
        out.header("content-encoding", b"gzip");
    }
}

/// Percent-encodes a query component: everything but unreserved and `/`.
fn encode_component(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_port() {
        assert_eq!(split_port("a.test:80"), ("a.test", Some("80")));
        assert_eq!(split_port("a.test"), ("a.test", None));
        assert_eq!(split_port("[::1]:8080"), ("[::1]", Some("8080")));
        assert_eq!(split_port("[::1]"), ("[::1]", None));
    }

    #[test]
    fn test_valid_host() {
        for ok in ["example.com", "localhost:8080", "[::1]", "127.0.0.1:80"] {
            assert!(valid_host(ok), "{ok}");
        }
        for bad in ["", "a b", "a:", "a:x", "[zz]", "a/b"] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn test_selector() {
        assert!(Routes::prefix("/blog").matches("/blog", None));
        assert!(Routes::prefix("/blog/").matches("/blog/:slug", None));
        assert!(!Routes::prefix("/blog").matches("/blogger", None));
        assert!(Routes::named(&["a"]).matches("/x", Some("a")));
        assert!(!Routes::named(&["a"]).matches("/x", None));
    }

    /// Every later part of a large static file read on a reader thread and
    /// handed over through the reply's token, over a real socket, twice on
    /// one connection.
    #[test]
    fn test_static_file_parts_on_readers() {
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!("web-net-file-readers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let len = (3 << 20) + 7;
        let data: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
        std::fs::write(dir.join("big.bin"), &data).unwrap();
        let mut app = App::builder()
            .assets(crate::Assets::new("/s", &dir))
            .build()
            .unwrap();
        Arc::get_mut(&mut app.parts)
            .expect("not shared yet")
            .readers = crate::pool::Readers::always(2);
        let server = app.listen("127.0.0.1:0").unwrap();
        let mut s = std::net::TcpStream::connect(server.local_addr().unwrap()).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 64 << 10];
        for round in 0..2 {
            write!(s, "GET /s/big.bin HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
            got.clear();
            let head_end = loop {
                if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i;
                }
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "closed before the head ({round})");
                got.extend_from_slice(&buf[..n]);
            };
            let head = String::from_utf8_lossy(&got[..head_end]).to_ascii_lowercase();
            assert!(head.starts_with("http/1.1 200"), "{head}");
            assert!(head.contains(&format!("content-length: {len}")), "{head}");
            let mut body = got[head_end + 4..].to_vec();
            while body.len() < len {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "the body was cut at {} ({round})", body.len());
                body.extend_from_slice(&buf[..n]);
            }
            assert!(body == data, "the file arrived whole ({round})");
        }
        server.drain(std::time::Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
