<h1 align="center">
    <img width="90px" height="auto" src="https://raw.githubusercontent.com/jamesgober/jamesgober/main/media/icons/hexagon-3.svg" alt="Triple Hexagon">
    <br><b>CHANGELOG</b>
</h1>
<p>
  All notable changes to <code>web-net</code> will be documented in this file. The format is based on <a href="https://keepachangelog.com/en/1.1.0/">Keep a Changelog</a>,
  and this project adheres to <a href="https://semver.org/spec/v2.0.0.html/">Semantic Versioning</a>.
</p>

---

## [Unreleased]

---

## [0.17.0] - 2026-12-31

Slow handlers no longer hold up other requests.

### Added

- Routes marked `.work(WorkClass::Cpu)` or `.work(WorkClass::Io)` now run
  their hooks and handler on a bounded pool and answer through serve-net's
  deferred reply, so a handler that computes or waits for a while holds up
  no other request on its worker. The gate, the route's rules, the
  checkpoint and the CSRF check still run on the worker first, so a refused
  request never takes a place in a pool. The checkpoint is asked again on
  the pool thread, since a session can be revoked while a request waits;
  the gate's `authenticate` and rules are not, so a gate that ends sessions
  ends them through its checkpoint too.
- `Builder::pool(class, threads, queue)` sets the pool for `Cpu` or `Io`.
  `Cpu` defaults to a thread for every two cores (at least one), so slow
  handlers never take every core from the request threads, with twice as
  many waiting places; `Io` to `DEFAULT_IO_POOL` (16 threads, 64 places).
  The two pools never share threads, and threads start with the first
  request that needs them. `0` threads keeps that class on the worker.
- Pools are fair, in places and in threads. No client holds more than a
  quarter of a pool's places, counted by the client address serve-net
  trusts. A request starts only while its client runs fewer requests than
  threads stand idle, so, from 2 threads up, one busy client leaves
  threads for the next. With the default 16 `Io` threads one address alone
  runs at most 8; a second busy one then gets 4, a third 2, then 1 and 1.
  Vouched requests come on top: with them one address can reach 12 of the
  16, and in a pool of 2 or 3 threads all of them. The price: a few
  clients busy at once use about k/(k+1) of the threads while their
  requests wait (11 of 16 for two, 14 for five). If one client needs more,
  give the pool more threads. A program whose load is one big client of
  its own (a job runner behind one key) gives it no client key
  (`PoolClaim::shared()`), and then nothing is held back. An IPv6 address
  counts by its /64; its /48 may hold half the places and run three times
  what one client may; IPv4-mapped and NAT64 addresses count as IPv4. With
  no address to trust (a Unix socket, FastCGI, any address on this machine)
  no share applies; a program behind such a door gives its own key through
  `Gate::pool_claim`, from the address its front hands on.
- `Gate::pool_claim` and `PoolClaim` (`of`, `address`, `key`, `shared`,
  `kept_for`): a gate can count clients its own way and vouch for a request
  it knows (a returning browser, say) with its account. A quarter more
  places, on top of the pool's own, wait only for vouched requests: one
  per account at a time, and at most a quarter of them per client (a /48
  half), so many accounts from one place cannot take them all. Vouched
  requests are counted apart from their client's others, so neither holds
  the other back, and they go ahead of every other request except one
  after every three vouched starts, so others still get in. From
  4 threads up one thread is kept for vouched requests once the pool has
  seen one. The default counts by address and vouches for no one; existing
  gates need no change.
- A full pool answers 503 with `Retry-After: 1` at once, with the event
  code `pool.busy`. Before it does, it looks for requests nobody waits for
  any more (the reply deadline passed, the client left and it was noticed)
  through the whole line, at most once a millisecond, so they hardly ever
  cost a refusal. Otherwise they give their places back within about a
  second, without a free thread or a new request. The line is meant for up to about 640
  waiting requests per pool, since choosing the next one looks through
  those waiting.
- `Gate::pool_needs(class)`: the fewest threads a pool needs for the
  gate's own work (checks that wait inside a cap of their own). `build`
  refuses an app whose routes use a smaller pool, so the mistake shows at
  the start rather than under load. The default needs nothing.
- `web_net::WorkClass`, re-exported from serve-net, so marking a route
  needs no direct serve-net dependency.
- `App::respond_owned` and `Sites::respond_owned`: as `respond` with an
  identity the wrapper made, handed over so that a marked route can take it
  to its pool.

### Changed

- `.work(..)` used to be a label for a dispatcher in front of the app; it
  now moves the handler. Handlers need nothing new: they were already
  `Send + Sync + 'static`.
- Which class to pick: `Cpu` for work that computes without bound, `Io`
  for work that waits, including work that computes only behind a cap of
  its own that may make it wait. Work shorter than about 50 µs stays
  inline, unmarked: the hand-off to a pool costs more than it saves.
- A client that leaves while its request waits for a pool thread may not
  be noticed before the reply's deadline, so its handler may still run;
  its answer is dropped and its place comes back.
- A reply made on a pool is reported as not keepable by a cache in front.
- A checkpoint is asked twice for a marked request: on the worker and on
  the pool thread.
- Small machines get small `Cpu` pools: on 4 cores, 2 threads and 6
  places, so one address holds 2 places at a time and a page that loads
  three marked images at once gets a 503 for the third. Raise it with
  `Builder::pool`.
- A handler that asks its own app for a page on a route of the same pool
  waits for a free thread of it. With every thread taken that way, the
  inner request gets 503 at the reply deadline. Call the inner code
  directly instead.
- A wrapper calling `App::respond` with an identity it lends keeps every
  route on its own thread, as before. One calling `respond(.., None, ..)`
  or `respond_owned` gets `Outcome::Deferred` for a marked route and must
  pass it on as it is, without writing to the reply.
- A handler that is running when the app is dropped finishes first: a pool
  job keeps what the app holds alive until it ends. A stop waits for
  running handlers until the drain time.
- A part handed back to serve-net is given up after 5 seconds of a full
  completion queue, instead of being retried without end.
- Needs serve-net 0.12.8 or later.

---

## [0.16.2] - 2026-12-11

Reader threads are on by default.

### Changed

- `DEFAULT_READERS` is now `4`: each app reads slow later parts of large
  replies (static files over 1 MiB, bodies from `Context::stream`) on four
  reader threads, so a cold disk or a slow source holds up no other
  connection on its worker. Fast reads still stay on the worker.
  `.readers(0)` keeps every part on the worker, as in 0.16.1.
- Needs serve-net 0.12.5 or later, whose in-memory test connections wait
  for a part read on another thread, so tests that download through them
  get the whole body with readers on.

### Fixed

- A reader that panicked while a later part was read on a reader thread
  ended the connection without reporting it. It now sends the same
  `body.panic` event as a panic on the worker.

---

## [0.16.1] - 2026-12-10

Slow downloads no longer hold up the worker.

### Added

- `Builder::readers(threads)`. With reader threads, when a part of a large
  reply (a static file over 1 MiB, a body from `Context::stream`) takes a
  millisecond or more to read, the next part is read on one of them and
  handed back to serve-net, so a cold disk or a slow source holds up no
  other connection on that worker. Fast reads stay on the worker, where
  they cost less than the hand-off. The first part is always read on the
  worker, so a failure before the reply starts still gets its error page.
  The default (`DEFAULT_READERS`) is `0`, every part on the worker as
  before; `.readers(4)` is a good start for a server. The default stays
  `0` while serve-net's in-memory test connections do not wait for a part
  made on another thread.

### Changed

- Needs serve-net 0.12.4 or later.

---

## [0.16.0] - 2026-12-10

serve-net 0.12.

### Changed

- serve-net 0.12. Code that names serve-net types beside web-net moves to
  `serve-net = "0.12"` with it. Nothing in the web-net API changed.
- `App` and `Sites` tell serve-net they do not read the reply time in
  `done`, so serve-net skips one clock read a request when no observer
  needs it. An observer that reads `Finished::replied_at` still gets it.
- Idle HTTP/1.1 connections hold less memory, through serve-net 0.12.

---

## [0.15.0] - 2026-12-09

csrf-sec 1.0.

### Changed

- csrf-sec 1.0.0-rc.1, the release candidate for csrf-sec 1.0. Its API is
  the same as 0.11.1, so nothing in web-net changed. The re-exported
  `csrf_sec` types (the `Csrf` you pass to `Builder::csrf_engine`) now come
  from csrf-sec 1.0, so code that builds its own `Csrf` moves to
  `csrf-sec = "1.0.0-rc.1"` with web-net. An app that uses
  `Builder::csrf(key)` changes nothing.

---

## [0.14.0] - 2026-12-06

serve-net 0.11 and csrf-sec 0.11.

### Changed

- serve-net 0.11. Its net-io moves to 0.8, so `Request::tls()` now returns
  net-io 0.8's `TlsInfo`. Code that names serve-net or net-io types beside
  web-net moves to `serve-net = "0.11"` (and net-io 0.8) with it.
- csrf-sec 0.11.1 (needs crypt-io 1.7 or later). csrf-sec now requires the
  site's origin, so `Builder::csrf` takes the 32-byte key and web-net builds
  the `Csrf` for the site's own origin: the first `host`, `https` under
  `https_only`, `http://localhost` with no declared host. Each request is
  still checked against the origin it came in on. A weak key is a build
  problem.
- `Builder::csrf_engine(Csrf)` takes a `Csrf` you configured yourself, for
  key rotation, token lifetimes, or allowed sibling origins.

### Added

- `Identity::csrf_scope`: the scope a gate binds its own tokens to, beside
  `csrf_binding` (a sign-in form's token bound to a pre-session id and the
  scope `login`). web-net issues and checks tokens with the same binding
  and scope, so a token the gate issued passes web-net's check and one
  web-net issued passes the gate's. The default is no scope.
- Refusal codes for every csrf-sec reason: `csrf.already_used`,
  `csrf.forgotten`, `csrf.store_unavailable`, `csrf.too_many_uses`.

### Upgrading from 0.13

- `.csrf(Csrf::new(key)?)` becomes `.csrf(key)`. Declare the site's host
  (`.host("example.com")`, and `.https_only()` for HTTPS) so the origin is
  right; a site with several hosts needs nothing more, since each request
  is checked against its own.
- If you built the `Csrf` with `Csrf::builder()`, pass it to
  `.csrf_engine(csrf)` and add `.own_origin("https://example.com")` to the
  csrf-sec builder.
- A gate that issues its own CSRF tokens with a scope implements
  `csrf_scope` with that scope; one that does not use scopes changes
  nothing.
- Move `serve-net` to `0.11` (and net-io to 0.8) if your code names their
  types.

---

## [0.13.1] - 2026-12-03

### Changed

- Requires serve-net 0.10.1, which fixes connections reset in the middle of
  a reply under load (on HTTP/2, the whole connection). No change to the
  web-net API.

---

## [0.13.0] - 2026-12-03

Downloads with their length, and in parts over HTTP/2.

### Changed

- serve-net 0.10. Code that names serve-net types beside web-net moves to
  `serve-net = "0.10"` with it.
- A streamed body of known length (`Body::from_seekable`, or
  `Body::from_reader` with a length) and a large static file now carry
  `Content-Length`, `HEAD` and ranges included, so clients show progress
  and the connection is reused after them. A body of unknown length is
  still chunked.
- Over HTTP/2, large files and streamed bodies go out in parts with flow
  control, like HTTP/1.1. The 16 MiB limit for whole bodies there is gone,
  and so are the `assets.too_large_for_h2` and `body.too_large_for_h2`
  refusals.

---

## [0.12.0] - 2026-12-03

Streaming reply bodies.

### Added

- `Context::stream(status, content_type, Body)` and `Body`: a reply body
  read from a reader and sent in parts as the client takes it, through one
  buffer per reply, so a download of any size never sits whole in memory.
  `Body::from_reader(reader, len)` for any reader; `Body::from_seekable`
  adds one `Range` (206, 416, `If-Range` against the handler's `ETag`).
  `HEAD` sends the fields only.
- `Builder::stream_buffer(bytes)`: the per-reply buffer, 64 KiB by default
  (`DEFAULT_STREAM_BUFFER`), 1 KiB to 16 MiB.
- A reader that fails at the first read gives the 500 page; one that fails
  later, ends short, or panics ends the connection and is reported
  (`body.read`, `body.short`, `body.panic`).

### Changed

- A streamed body goes out chunked: serve-net 0.9 has no reply in parts
  with a declared length, so it carries no `Content-Length` yet. Over
  HTTP/2 it goes whole up to 16 MiB until serve-net can send parts there.
- Files and streamed bodies share one table of replies in progress (16,384
  per application).

### Performance

- 64 downloads of a 100 MB file at once peaked at about 19.5 MiB of heap
  (about 310 KiB each), the same per download as one alone
  (`docs/PERFORMANCE.md`).

---

## [0.11.0] - 2026-11-25

Moves to serve-net 0.9, which adds HTTP/2.

### Changed (breaking)

- serve-net 0.9 (from 0.8). web-net's own API is unchanged, but the
  serve-net types it passes through (`HttpRequest`, `Envelope`,
  `HttpReply`, `Running`) are serve-net 0.9's now. Code that names them
  beside web-net moves to `serve-net = "0.9"` too; nothing else changes.

### Fixed

- Static files over HTTP/2: serve-net 0.9 cannot send a reply in parts on
  an HTTP/2 stream, so a file over 1 MiB was a 500 there. A file up to
  16 MiB now goes whole over HTTP/2 (HEAD too); a larger one is refused
  with 500 `assets.too_large_for_h2`. HTTP/1.1 is unchanged.
- A later part of a large file whose record is gone now ends the
  connection instead of starting the file again, using serve-net's new
  `is_streamed` check.

### Documentation

- The README follows the standard layout (features, why, installation,
  status, troubleshooting, version compatibility), with all six badges.
- `docs/README.md` indexes the documents; `docs/API.md` links to it and
  has a nested table of contents.

---

## [0.10.1] - 2026-11-13

Moves to serve-net 0.8.1. serve-net 0.4.0 to 0.7.1 are yanked for two
security fixes, so 0.10.0 can no longer be resolved from scratch.

### Security

- serve-net 0.8 answers a TLS request whose `Host` names another server than
  the TLS server name with `421 Misdirected Request` before web-net sees it,
  so a TLS policy chosen by server name (client certificates for one host
  and not another) can no longer be stepped around through `Host`.
- serve-net 0.8.1 brings net-io 0.7.2 and its fixes.

### Added

- `Request::tls()`: the TLS handshake when serve-net decrypted the
  connection (server name, protocol, version, cipher suite, and the
  SHA-256 of a verified client certificate's public key), for a gate that
  checks a client certificate.

### Changed

- serve-net 0.8.1 (from 0.7.1). web-net's own API is unchanged, but the
  serve-net types it passes through (`HttpRequest`, `Envelope`,
  `HttpReply`, `Running`) are serve-net 0.8's now: code that names them
  beside web-net moves to `serve-net = "0.8"` as well.
- The tests that pin earlier fixes are `tests/regressions_0_7.rs` and
  `tests/regressions_0_10.rs`.

---

## [0.10.0] - 2026-11-12

A simpler API, and a round of security and correctness fixes. Every public
item was checked against one test: the common case in a line or two, names
a newcomer reads without the docs, one way to do each thing
(`dev/SIMPLICITY-0.10.md`). This release breaks the 0.9 API on purpose; the
table below is the whole migration.

### Changed (breaking)

| 0.9 | 0.10 |
|---|---|
| `serve_net::Server::builder().listener(ListenerSpec::tcp("web", addr)).serve(app)?` | `app.listen(addr)?` (the builder still works for TLS and other limits) |
| A site with no `.host(..)` answered every `Host` | it answers the development hosts only; add `.host("example.com")` before deploying, or `.any_host()` |
| `Cx` | `Context` |
| `cx.html(200, s); Ok(())` | `cx.html(200, s)` (also `text`); in the middle of a handler, `cx.html(200, s)?;` |
| `cx.set_header("content-type", t); cx.body_bytes(b); Ok(())` | `cx.bytes(200, t, b)` |
| `get(..).public()` with `App::builder()` (the `Open` gate) | `get(..)`; `.public()` still compiles and still declares |
| `cx.param("x").unwrap_or_default()` | `cx.param("x")?` |
| `cx.url(path)` | `cx.url(path)?` (refuses a target that is not a site path); `cx.url_path(&[..])` for segments from input |
| `cx.see_other(path)` | `cx.redirect(303, path)` |
| `cx.media(offers)`, `cx.language(offers)` | `cx.accept(offers)`, `cx.accept_language(offers)` |
| `cx.body_mut()` | `cx.reply_buffer()` |
| `App::with(gate, engine)` | `App::with_gate(gate).render(engine)` |
| `app.respond(req, env, reply)` | `app.respond(req, env, None, reply).outcome`, or the `HttpService::call` it already had |
| `app.respond_identified(req, env, who, reply)` | `app.respond(req, env, Some(who), reply).outcome` |
| `app.serve(req, env, who, reply)`, `sites.serve(..)` | `app.respond(req, env, who, reply)`, `sites.respond(..)` |
| A wrapper that calls the app | also forwards serve-net's `done`: `HttpService::done(&app, env, finished)` |
| A route's `.allow(r)` inside a group with `.allow(g)` replaced `g` | both hold; a `.public()` route inside a group with a rule stops the build (move it out of the group) |
| `Denial::status(429, code)`, `denial.status_code()` | `Denial::with_status(429, code)`, `denial.status()` |
| `Builder::challenge(v)` | `Builder::www_authenticate(v)` |
| `Group::new(prefix)` | `Group::at(prefix)` |
| `web_net::csrf_sec::OsPads` (csrf-sec 0.9) | `web_net::csrf_sec::OsRandom` (csrf-sec 0.10); `cookie_net` is 0.8, `form_net` 0.10 |
| A reference shown as `1a-2` | 16 hexadecimal digits; `RequestId::connection()` and `seq()` keep the raw values |

### Fixed

- A large file sent in parts was forgotten once 256 later large-file
  replies had started on its worker, and its next part restarted from byte
  0: the download ended cleanly with one block of wrong bytes. A reply in
  parts now keeps its record to its last part (or until serve-net says the
  request is done) and is never forgotten; past 16,384 at once a new one is
  refused with 503. Each part reopens the file found for the first and
  checks it has not changed.
- A panic in the gate, a checkpoint, a readiness check, an event sink, or
  the error template reset the connection with no reply and no event. Each
  is now caught, answered with the built-in 500 page, and reported as
  `Panicked`; a failing event sink loses its event, never the reply.
- The 405 and automatic `OPTIONS` answers revealed routes the gate hides.
  They now go only to someone who may use one of the route's methods; a
  hidden route reads as missing for every method.
- With no host declared, any `Host` was the site (DNS rebinding). Now only
  the development hosts are; `any_host()` answers every host.
- With `lowercase_paths`, an upper-case route literal built and could never
  match. It is a build problem now.
- `Context::url` accepted `//evil.example`, a link to another host. It now
  refuses any target that is not a path of the site.
- Compression dropped `accept-encoding` from a handler's own `Vary`, so a
  cache could hand gzip to a client that did not accept it.
- A checkpoint's `Deny { status: 200 }` answered a revoked visitor with a
  success status. A status outside 400 to 599 is answered as 403.
- A route's own rule replaced its group's: narrowing one admin route opened
  it to everyone the narrower rule allowed. Both now hold.
- A path that decodes to a C1 control character (U+0080 to U+009F, such as
  `%C2%85`, NEL) is refused with 400 `url.control`, as C0 controls and DEL
  always were. Found by the path property test.
- `Request::cookie` refused any request with two `Cookie` fields, which
  HTTP/2 and HTTP/3 send as a matter of course (cookie crumbs). Several
  fields are now read as one header; a name in two of them is still
  refused, as is a name twice in one.

### Added

- `App::listen(addr)` and `Sites::listen(addr)`: serve on an address with
  serve-net's defaults, no other dependency.
- `Builder::any_host()`.
- `Context::bytes(status, content_type, body)`.
- `Context::url_path(&["tags", tag])`: a link from segments, each encoded.
- `escape_html(text)`, for a handler that writes HTML itself.
- `ErrorPage::base` and `ErrorPage::url(path)`: an error page of a site
  installed in a folder links its stylesheet and home inside the folder.
  `ErrorPage::with_base` for an engine's tests. `ErrorPage::new` is
  unchanged.
- `Denial::unavailable(code)`: a 503 for a gate that cannot decide now (its
  stores are down) and fails closed, so clients and load balancers retry
  instead of reading "forbidden". `Denial::retry_after(seconds)` adds
  `Retry-After` to a 429 or 503. `DenialKind::Unavailable`.
- `HttpService::done` for `App` and `Sites`.
- `Events` and `Checkpoint` for `Arc<T>`, so an application can keep a
  handle to its sink or its lockdown switch.

### Performance

- Static files: resolutions are cached per mount (two seconds, one
  metadata call per hit), small files keep their bytes, and large files go
  out in 256 KiB parts from a reused buffer. A 10 KB file takes 0.45 of
  0.9.0's time on Linux (4.8 µs against 10.4 µs) and about a quarter on
  Windows; a 2 MiB file 0.63 on Linux and a quarter on Windows. Figures in
  `docs/PERFORMANCE.md`.

### Verification

- Both fuzz targets an hour each on the final code (request 4.9 million
  runs, path 14.8 million), no findings; the path property test at 50,000
  cases.
- Request benchmarks against 0.9.0, six alternating rounds per side in one
  job: no measurable change (medians 0.74 to 1.11 of 0.9.0, serve-net
  alone 0.99, on a loaded machine).

### Dependencies

- cookie-net 0.8, form-net 0.10, csrf-sec 0.10 (all re-exported, so their
  own changes reach applications that use them through web-net; csrf-sec's
  `OsPads` is `OsRandom`), compress-lib 1.0, parse-net 0.9.3.
- The README now says what the tree holds: no third-party crate of
  web-net's own; crypt-io brings blake3, subtle, zeroize, and the crates
  beneath them.

### Documentation

- `docs/API.md` rewritten as a task-oriented reference with every public
  item; it and the README compile and run as doctests. Every public item
  has a runnable example of its own.
- `dev/SIMPLICITY-0.10.md`: what changed in the API and why, and what was
  kept with its reason.
- `docs/SECURITY.md`: the new defences; catching panics needs
  `panic = "unwind"`.
- The error reference is a keyed hash: it shows no connection counter.
- The crate's own release profile unwinds (it aborted), so its examples
  isolate panics as a site would.

### Unchanged

- The `Render` trait, `Output`, `NoRender`, and the view types; `ErrorPage`
  only gained `base` and `url`.
- `Gate` and `Identity`; `Denial::sign_in`, `forbidden`, `hidden`,
  `with_cookie`.

---

## [0.9.0] - 2026-11-10

The beta: the pre-1.0 polish pass.

### Fixed

- `Sites` gave the upper-case spelling of a lower-case site's base path to
  another site; the lower-case site now claims it and redirects it.

### Documentation

- `dev/READINESS-1.0.md`: what is done, what is not, and what 1.0 needs.
- The CSRF step is always strict (origin policy and token); request bodies
  are read buffered.

### Verification

- Both fuzz targets 24 hours on this code, no findings.

---

## [0.8.0] - 2026-11-09

The alpha: the API as it should freeze.

### Added

- `Cx::next_path`: the sign-in redirect's `next`, only when it is a path of
  this site.

### Changed

- **`Render` has a generic associated view type** (`type View<'a>: ?Sized`),
  agreed with the Luminess engine and the platform design (PLAN D-058). A
  typed engine compiles against the application's own types
  (`type View<'a> = Page<'a>`); a dynamic one keeps reading web-net's `View`
  (`type View<'a> = dyn View + 'a`). `App`, `Builder`, `Cx`, `Route`,
  `Group`, `Handler`, and `Sites` are generic over the engine (`E =
  NoRender`); `App::with(gate, engine)`; `Builder::render` must come before
  routes and hooks. Handlers render with `cx.render(&view)`, or
  `cx.render_view(&dyn View)` for a dynamic engine. Error pages go through
  `Render::error_page` instead of an `error/<status>` template.
  `Output::buffer`. `NoRender`, `ErrorPage` (with `ErrorPage::new` for an
  engine's own tests).
- `Event`, `Served`, `Classified`, and `Problem` are `#[non_exhaustive]`:
  read their fields; web-net makes them.

---

## [0.7.0] - 2026-11-09

Hardening.

### Added

- `tests/attacks.rs`: one attack per threat (T-1 to T-15), each must fail.
- Property tests for path normalization (idempotent, clean, every spelling
  reaches one path, decoding inverts encoding) and route lookup (sound and
  complete).
- Fuzz targets `request` and `path` (`fuzz/`, not in the package).
- `docs/SECURITY.md`.
- `Identity::set_cookie`: a cookie the gate sets leaves on every exit of
  `App::respond`, once (not with `respond_identified`, whose caller writes
  its own); such replies are never reported keepable.
- `Denial::with_cookie` and `Denial::cookie`.
- `Cx::body_mut`, for an engine that writes into a `Vec<u8>` itself.

- `examples/site.rs` (feature `uploads`): a small site with sessions, a
  pre-session id, sign-in with CSRF, an upload, static files, and Luminess
  pages.

### Fixed

Security fixes:

- A multipart CSRF token was checked after the handler had run; it is now
  checked before any hook or handler, like a urlencoded one.
- A reply that sets a cookie was sent `public` under the `Public` and
  `Guests` policies; it is now `private, no-store`.
- `App::serve` reported replies keepable whose handler set its own
  `Cache-Control`, or whose route has a CORS policy.
- A Windows 8.3 short name (`ENVSEC~1`) reached a dot file in an `Assets`
  folder; resolved names are now checked too.
- A file that could not be read left a 500 carrying the file's validators
  and cache lifetime; a file gone between parts got an error page inside it.
- A preflight listed the path's methods without a CORS policy.
- An empty `Host` passed a site's declared hosts; it is a 421.
- `COM¹`, `LPT³`, `CON .txt` as asset names, and `/style.css/` under
  `TrailingSlash::Add`.

More fixes:

- A large file changed or removed between the parts of its reply could end
  as if complete with the wrong bytes; the connection is now closed
  abortively.
- The gate's cookie (a stale session cleared) was written after the
  handler's and could cancel a fresh sign-in; it now goes first, and is
  dropped when the handler sets the same cookie.
- A handler's `Cache-Control: public` could leave beside the gate's
  pre-session cookie; any reply with a cookie is now `private, no-store`.
- Health paths answer under `TrailingSlash::Add`.
- CORS preflights are answered before authentication.
- In the multipart CSRF scan, a second token is refused even after a first
  one verified.

### Changed

- `OPTIONS *` to a host the site does not serve is a 421.
- `Denial` is `Clone` but no longer `Copy` (it can carry a cookie).
- `Cx::body` no longer refuses multipart bodies: their token was checked
  before the handler.

---

## [0.6.0] - 2026-11-08

Performance.

### Added

- `benches/web.rs` (criterion): web-net against bare serve-net, 10,000
  routes, redirects, 404s, with and without security headers.
  `docs/PERFORMANCE.md` with the method and the numbers.
- `tests/alloc.rs`: the warm request path allocates nothing (counted).
- `tests/scale.rs`: 10,000 routes.

### Changed

- Host checks compare case-insensitively instead of copying the host per
  request; `Cache-Control` values are made at build; `Accept` is parsed only
  when it names JSON. No behaviour change.

---

## [0.5.0] - 2026-11-08

Negotiation, CORS, compression, caching, and several sites.

### Added

- Error replies in JSON when `Accept` prefers `application/json`.
  `Cx::language` and `Cx::media`.
- `Cors` on routes and groups: preflights answered before the gate, reply
  fields for allowed origins, `Vary: origin`; checked at build.
- `Builder::compress(Compression)`: gzip through compress-lib.
- `CachePolicy` on routes and groups (`NoStore`, `Private`, `Public`,
  `Guests`). `App::serve` returning `Served { outcome, route, cache }` with
  `Cacheable`.
- `Sites`: several applications chosen by host and base path.
- `Hook::BeforeRender`.

### Dependencies

- compress-lib 0.9 added.

---

## [0.4.0] - 2026-11-08

Actions: forms, uploads, and CSRF.

### Added

- CSRF on every unsafe method (`POST`, `PUT`, `PATCH`, `DELETE`) through
  csrf-sec: `Builder::csrf(Csrf)`; the identity's `csrf_binding`; the origin
  policy; a token from `X-CSRF-Token` or the `csrf_token` form field
  (urlencoded checked before the handler, multipart in the form pass, the raw
  body locked until then). `Route::csrf_exempt(reason)`. `Cx::csrf_token`.
- `Cx::form`, `Cx::form_inspected` (form-net typed forms with the route's
  limits), `Cx::upload` and `Cx::upload_inspected` (feature `uploads`),
  `Route::form_limits`. `From<form_net::FormError> for Error`.
- `Builder::redirect_hosts` and `Cx::redirect_external`.
- `Cx::precondition` (`If-Match`, `If-Unmodified-Since`, 412).
- Re-exports `web_net::form_net` and `web_net::csrf_sec`.
- Feature `uploads`.

### Changed

- An application with a route that takes an unsafe method now needs
  `Builder::csrf(..)`, or the route needs `csrf_exempt(reason)`; the build
  says which. `Cx::body` refuses an unverified multipart body.

### Dependencies

- form-net 0.9 and csrf-sec 0.9.3 added.

---

## [0.3.0] - 2026-11-08

Static files and the finish step.

### Added

- `Assets` and `Builder::assets`: a folder served under a mount before the
  gate and the router. Segments that file systems read specially are refused
  on every platform (dot files, `:`, a trailing dot or space, `\`, Windows
  device names); the resolved path must stay under the resolved root, so a
  symbolic link cannot lead out. No listings; `index` file per mount.
  Strong `ETag` and `Last-Modified`; `If-None-Match` and `If-Modified-Since`
  answer 304; one byte range (206, 416), `If-Range`; precompressed `.br` and
  `.gz` variants with `Vary`; `Cache-Control` per mount; files over 1 MiB sent
  in 64 KiB parts. `mime_for`, `INLINE_LIMIT`.
- `Builder::health` and `Builder::ready`: liveness and readiness paths
  before the gate.
- `SecurityHeaders` and `Builder::security_headers`: CSP, `X-Frame-Options`,
  `Referrer-Policy`, `Permissions-Policy`, `Cross-Origin-Opener-Policy`, and
  HSTS (HTTPS only, never for development hosts) on every reply, unless the
  handler set the field. `DEFAULT_CSP`.
- `Cx::set_cookie` (cookie-net `SetCookie`; `web_net::cookie_net`
  re-exported) and `Cx::not_modified` (ETag and 304 for pages).

### Changed

- Every reply web-net sends now carries the default security headers. Use
  `SecurityHeaders::none()` for the 0.2 behaviour.

### Dependencies

- parse-net 0.9.2 added.

---

## [0.2.0] - 2026-11-08

The core: a site answers real requests on serve-net. The plan is revised to
the newer design (hooks instead of middleware, one gate trait, typed views
for rendering); see `dev/PLAN.md` D-005 to D-020.

### Added

- `App` and `Builder`: hosts, aliases (redirected), 421 for unknown hosts,
  development hosts, HTTPS redirect, a base path for a site in a folder,
  trailing-slash policy, lower-case paths. `App` is a `serve_net::HttpService`;
  `respond`, `respond_identified` (for a caller that authenticated already),
  and `classify` (route and work class before admission).
- URL normalization: percent-escapes decoded once and re-encoded one way,
  dot segments removed (never above the root), empty segments collapsed;
  `%2F`, backslashes, control characters, and bytes that are not UTF-8
  refused with 400; non-canonical paths redirected (301, 308 for unsafe
  methods).
- Router: a segment trie compiled at build time, literal then parameter then
  wildcard with backtracking, no allocation per lookup; 404; 405 with `Allow`;
  `HEAD` from `GET`; automatic `OPTIONS` (and `OPTIONS *`); 501 for unknown
  methods.
- Gates: `Identity`, `Gate` (authenticate and authorize), `Denial`, `Open`,
  `Guest`. Every route declares `public()` or `allow(rule)` or the build
  fails; handlers get a `Cx` only after the access check. Sign-in redirect
  (303 with `next`) or 401 with a challenge. `Request::cookie` refuses
  ambiguous cookies.
- `Route`, `Group`, `get`/`post`/`put`/`patch`/`delete`, `Handler`.
- `Cx`: parameters (`param`, `param_as`), query (repeated names refused),
  body, status, checked reply fields, `html`, `text`, `url`, local-only
  `see_other` and `redirect`, `render` and `render_named`. The reply is held
  until the handler returns and discarded on an error or a panic.
- Hooks `Routed` and `Finish`, selected by `Routes::all`, `prefix`, `named`.
- Rendering: `Render`, `View`, `Shape`, `Key`, `ShapeId`, `Value`, `List`,
  `SafeHtml`, `Fields`, `Output` (with a page budget), `RenderError`,
  `TemplateId`. Route templates are resolved at build.
- Errors: `Error`, `Result`, `BuildError` (every problem at once),
  `Problem`; one error function with the engine's `error/<status>`
  template or a built-in page, and a request reference.
- `Events` (every refusal, denial, failure, panic, revocation) and
  `Checkpoint` at `Stage::Authorized` and `Stage::BeforeRender`.
- `examples/hello.rs`; `tests/pipeline.rs`; `docs/API.md`.

### Dependencies

- serve-net 0.7.1 (`http1`), cookie-net 0.7.1. No third-party runtime
  dependency.

---

## [0.1.0] - 2026-10-13

The scaffold and the plan. No functional code yet.

### Added

- Crate manifest (edition 2024, MSRV 1.85, no dependencies), `Apache-2.0 OR MIT`
  license, README, REPS, CI (Linux, macOS, Windows on stable and 1.85; audit
  and deny), `deny.toml`, `clippy.toml`, `rustfmt.toml`, `.gitattributes`.
- `dev/PLAN.md` (purpose, scope, architecture, threats, ecosystem, open
  decisions, decision log), `dev/DIRECTIVES.md`, and `dev/ROADMAP.md`.

[Unreleased]: https://github.com/jamesgober/web-net/compare/v0.17.0...HEAD
[0.17.0]: https://github.com/jamesgober/web-net/compare/v0.16.2...v0.17.0
[0.16.2]: https://github.com/jamesgober/web-net/compare/v0.16.1...v0.16.2
[0.16.1]: https://github.com/jamesgober/web-net/compare/v0.16.0...v0.16.1
[0.16.0]: https://github.com/jamesgober/web-net/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/jamesgober/web-net/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/jamesgober/web-net/compare/v0.13.1...v0.14.0
[0.13.1]: https://github.com/jamesgober/web-net/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/jamesgober/web-net/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/jamesgober/web-net/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/jamesgober/web-net/compare/v0.10.1...v0.11.0
[0.10.1]: https://github.com/jamesgober/web-net/compare/v0.10.0...v0.10.1
[0.10.0]: https://github.com/jamesgober/web-net/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/jamesgober/web-net/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/jamesgober/web-net/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/jamesgober/web-net/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/jamesgober/web-net/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jamesgober/web-net/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/jamesgober/web-net/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/jamesgober/web-net/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jamesgober/web-net/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jamesgober/web-net/releases/tag/v0.1.0
