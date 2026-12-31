# web-net - Project Plan

> The design, strategy, and decision record for `web-net`. A living document: every design decision, idea, or open question about web-net is written here or in [`ROADMAP.md`](./ROADMAP.md) before it is acted on.
>
> **Read order:** [`../REPS.md`](../REPS.md) &rarr; [`DIRECTIVES.md`](./DIRECTIVES.md) &rarr; **this file** &rarr; [`ROADMAP.md`](./ROADMAP.md).
>
> **Status:** `0.17.0`: beta, slow handlers on fair work pools, on serve-net 0.12 and csrf-sec 1.0, with streaming bodies that declare their length and stream over HTTP/2 (`dev/SIMPLICITY-0.10.md`). Beta polish at `0.9.0` (`dev/READINESS-1.0.md`). Alpha at `0.8.0`. Hardening at `0.7.0`. Performance at `0.6.0`, negotiation and caching at `0.5.0`, actions at `0.4.0`, static files at `0.3.0`, core and design lock at `0.2.0`. The plan below was revised at 0.2.0 (D-005 to D-020): hooks replace middleware, a gate trait replaces per-crate adapters, and rendering reads typed views.

---

## Contents

1. [Purpose](#1-purpose)
2. [web-net and serve-net](#2-web-net-and-serve-net)
3. [The request path](#3-the-request-path)
4. [URL handling](#4-url-handling)
5. [The router](#5-the-router)
6. [Gates: authentication and authorization](#6-gates-authentication-and-authorization)
7. [Handlers and the context](#7-handlers-and-the-context)
8. [Hooks instead of middleware](#8-hooks-instead-of-middleware)
9. [Rendering](#9-rendering)
10. [Errors](#10-errors)
11. [Events and checkpoints](#11-events-and-checkpoints)
12. [Built-in pieces still to come](#12-built-in-pieces-still-to-come)
13. [Threats](#13-threats)
14. [Architecture](#14-architecture)
15. [Ecosystem and dependencies](#15-ecosystem-and-dependencies)
16. [Costs](#16-costs)
17. [Testing](#17-testing)
18. [Open decisions](#18-open-decisions)
19. [Decision log](#19-decision-log)

---

## 1. Purpose

web-net is what a site is written in. It takes a request from serve-net, decides which site and which route it is for, checks who is asking and whether they may, runs the route's handler, renders the page, and answers every refusal and error the same way. It makes the secure way the easy way: a route cannot exist without declared access, a handler only ever sees a request that passed its gate, and two spellings of a path cannot reach different routes.

web-net is generic. Any application with its own authentication, template engine, or detection layer plugs them in through traits; web-net names none of them.

---

## 2. web-net and serve-net

| | serve-net | web-net |
|---|---|---|
| knows | sockets, listeners, connections, ingress modes, the HTTP engine, admission, revocation before dispatch and before the reply | sites, canonical paths, routes, gates, handlers, pages |
| owns | the connection, framing (`content-length`, `connection`), keep-alive, the trusted client address and scheme | everything between "request complete" and "reply ready" |
| never sees | which route matched | a socket, a listener, or which front end the request came through |

`App::listen(addr)` serves an app with serve-net's defaults. An `App` is also a `serve_net::HttpService`, so it runs on any serve-net server as it is. A wrapper with its own service (one that authenticates before the web layer, for example) calls `App::respond(req, env, who, reply)` from its `call`, with `who` the identity it established or `None`, and `App::classify` from its `head` for dispatch decisions before admission. In tests the whole pipeline runs in memory through `serve_net::testing`, no sockets.

---

## 3. The request path

One fixed path. Each step answers or hands on; nothing runs that the request does not need.

| # | Step | Fails with | Notes |
|---|---|---|---|
| 1 | site | 421 unknown host; 301/308 to the canonical host or to HTTPS | host table from the builder; the base path is removed here |
| 2 | url | 400 malformed; 301/308 to the canonical spelling | section 4 |
| 2a | early | 404 for a missing file; 405 for a method other than `GET`/`HEAD` | health paths and static files, before the gate (section 12) |
| 3 | authenticate | the gate's denial (403 for a ban) | skipped when `respond` is given an identity |
| 4 | route | 404 | section 5 |
| 5 | method | 405 + `Allow`; 501 for an unknown method | `HEAD` follows `GET`; `OPTIONS` answered automatically |
| 6 | authorize | 303 to sign-in, 401 + challenge, 403, 404 (hidden), other 4xx | not called for public routes |
| 7 | checkpoint | the checkpoint's status | `Stage::Authorized` |
| 7a | csrf | 403 | unsafe methods on routes that are not exempt (section 12.3) |
| 8 | hooks `Routed` | the hook's error | only hooks registered for this route |
| 9 | handler | the handler's error; 500 on panic | writes into a reply web-net holds |
| 10 | render | 500 | `Stage::BeforeRender` checkpoint first |
| 11 | hooks `Finish` | the hook's error | add headers |
| 12 | finish | 500 for an invalid field | the reply is copied to serve-net; `x-content-type-options: nosniff` and the security headers, except fields the handler set |

The cache fast path for guests sits in front of web-net: `App::respond` reports whether a reply may be kept (section 12.4). The handler's own conditional fast path is `Context::not_modified` (0.3).

Why authentication runs before routing: a ban, an expired session, or a forged token is caught before any route code or route lookup, and the router never needs to know about credentials. The cost is one gate call for requests that end in 404; a gate keeps that cheap (an in-memory session lookup).

---

## 4. URL handling

| Job | Rule | Why |
|---|---|---|
| host | the authority (absolute-form target or `Host`) is matched against the declared hosts, case-insensitively, a trailing dot ignored, any port unless the declared host names one | one site per address set |
| aliases | an alias is redirected to the first declared host (301, 308 for unsafe methods) | one address per page |
| unknown host | 421 when hosts are declared (an empty or missing `Host` included); with none declared the site answers any host | a site never serves a host it does not own |
| development | `localhost`, `127.0.0.1`, `[::1]`, `*.localhost` are the site only on a builder marked `development()`; HTTPS is not required for them | production never trusts "localhost" in a `Host` field |
| HTTPS | `https_only()` redirects plain HTTP to `https://` on the canonical host; it needs a declared host, so a redirect is never built from the request's `Host` | no host-header poisoning through redirects |
| base path | `/blog`: removed before routing, added back by `Context::url` and every redirect; `/blog` itself is redirected to `/blog/`; paths outside get 404 | the site works installed in a folder and moves without editing routes |
| decoding | percent-escapes decoded once; the decoded bytes must be UTF-8; `%2F` (encoded slash), `%5C` and a raw `\`, and any control character (C0, DEL, and C1: U+0080 to U+009F) are refused with 400 | double decoding and encoded separators are classic routing and traversal bypasses |
| canonical form | each decoded segment re-encoded one way: RFC 3986 `pchar` bytes (unreserved, sub-delims, `:`, `@`) written as they are, every other byte as upper-case `%XX` | each path has exactly one spelling, so route literals compare byte for byte |
| dot segments | `.` and `..` removed after decoding (`%2e%2e` is `..`), never above the root | `..` can never escape a folder |
| empty segments | `//` collapses | one URL per page |
| trailing slash | one policy per site: `Strip` (default), `Add` (a last segment with a dot loses its slash instead), `Ignore` | one URL per page, unless the site says otherwise |
| case | `lowercase_paths()` redirects paths with upper-case letters | for sites that promise lower-case URLs |
| redirect | any path not in canonical form is redirected to it, query kept: 301 for `GET` and `HEAD`, 308 otherwise | users and search engines see one address; a POST keeps its method and body |
| query | read on demand by `Context::query`: `+` is a space, escapes decoded; a name that appears twice is a 400 | most pages never read the query; parameter pollution is refused, never resolved |

The fast path: a path with no `%`, no empty segment, no dot segment (and no upper case when the site is lower case) is canonical as it is, and is routed without allocating.

---

## 5. The router

- Patterns: literal segments, parameters `:name` (one segment), a wildcard `*name` at the end (the rest of the path, zero or more segments). At most 8 parameters per pattern. Literals are written decoded and stored canonical.
- Compiled at build time into a segment trie. Precedence: literal, then parameter, then wildcard; when a branch fails further down, the next kind is tried. Each trie node is visited at most once per lookup, so the work is bounded by the path length and the table size, and a lookup allocates nothing (parameters are byte ranges into the path).
- Methods: a table per path, indexed by method. `HEAD` uses the `GET` handler unless the route has its own (serve-net sends the headers and the length without the body). `OPTIONS` is answered with 204 and `Allow` unless the route has its own; `OPTIONS *` with the union of all routes. `CONNECT` and `TRACE` cannot be routed.
- Build-time checks, all reported at once: a malformed pattern, a route with no handler, a route with no declared access, two handlers for one method of one path, an unknown template.
- Two patterns that differ only in parameter names share a trie node; each method keeps its own names.

---

## 6. Gates: authentication and authorization

```rust
pub trait Identity: Send + Sync + 'static {
    fn is_guest(&self) -> bool;
    fn csrf_binding(&self) -> Option<&[u8]> { None }
}

pub trait Gate: Send + Sync + 'static {
    type Identity: Identity;
    type Rule: Send + Sync + 'static;
    fn authenticate(&self, req: &Request<'_>) -> Result<Self::Identity, Denial>;
    fn authorize(&self, who: &Self::Identity, rule: &Self::Rule, req: &Request<'_>) -> Result<(), Denial>;
}
```

- One trait with two checkpoints, so an application has one type parameter (`App<G>`). An implementation joins its authentication and authorization crates; web-net names neither.
- `Open` is the default gate: every visitor is a `Guest`, and its rule type (`NoRule`) has no values, so only public routes can be declared.
- With a gate that has rules, every route declares `.public()` or `.allow(rule)`; groups give a default. A route with neither stops the build (D-002 kept). With a gate whose rule type is `NoRule`, every route is public and declares nothing (D-061).
- A handler receives a `Context`, which only web-net can make, and only after the access check passed. Skipping the gate does not compile.
- `Denial::{sign_in, forbidden, hidden, unavailable}(code)` and `Denial::with_status(status, code)`; `unavailable` is the 503 of a gate that cannot decide now, with `retry_after(seconds)` for `Retry-After`. `sign_in` on a `GET` or `HEAD` with a sign-in page configured is a 303 to it with `next` (the site-relative path and query, percent-encoded); otherwise 401 with the configured `WWW-Authenticate` value (`Builder::www_authenticate`, default `Session`). `with_status` accepts 4xx only; anything else becomes 403, so a gate cannot turn a denial into a success.
- `Request::cookie(name)` reads through cookie-net and refuses ambiguity: a name twice, or two `Cookie` fields, is `Err(Ambiguous)`, never a pick.
- `App::respond` with `Some(identity)` is for a caller that authenticated already; web-net trusts the identity it is given and still authorizes every route that is not public.
- Fail closed: a gate backed by remote state denies when it cannot decide.

---

## 7. Handlers and the context

- A handler is `Fn(&mut Context<'_, I>) -> web_net::Result` (or any `Handler<I>`). Synchronous: serve-net's workers run it; a route declares `.work(WorkClass::Io | Cpu)` so a dispatcher in front can move slow work off the connection's worker (`App::classify`).
- `Context` reads: method, canonical path, fields, identity, reference, parameters (`param` with 500 for a name the pattern lacks, `param_as` with 404 on a value that does not parse), query, body.
- `Context` replies: `html`, `text`, `bytes`, `redirect`, and `render` each write a whole reply and return `Result`, so a handler ends with one (D-062).
- `Context` writes into a reply web-net holds (status, fields, body), copied to serve-net only when the handler and its hooks succeed. An error or a panic discards it whole: a cookie or header set before the failure never leaves.
- Fields are checked as they are set: a name that is not a token, a value with a control character, or a framing field (`content-length`, `transfer-encoding`, `connection`, `keep-alive`, `upgrade`) turns the reply into a 500.
- Redirects from handlers (`redirect(status, path)`) take site-relative paths only: one leading `/`, never `//` or `/\`, visible ASCII. The base path is added. Redirects to other hosts come later, through an allowlist (0.4).
- The reply buffers are reused per thread between requests (taken for one request and put back, so nothing about a request stays there). `wipe_buffers()` zeroes them after every request.

---

## 8. Hooks instead of middleware

Middleware is a chain every request walks, whether or not a link has anything to do with it. A hook is a named point in the fixed path where registered code runs only for the routes it registered for (D-006, superseding the middleware sections of the 0.1 plan).

| Hook | Runs | Typical use |
|---|---|---|
| `Routed` | after the access check and checkpoint, before the handler | locale, an A/B variant, feature flags |
| `Finish` | after the handler succeeded | add headers |

Selection: `Routes::all()`, `Routes::prefix("/blog")` (segment-aware: `/blog` and `/blog/...`, never `/blogger`), `Routes::named(&[...])`. The builder compiles them into each route's lists; a route with no hooks pays nothing, a hook for ten routes costs nothing on the others. More points (before render, after the response) arrive with the steps they belong to.

Request id, access log, timing, CORS, security headers, CSRF, and compression, which were middleware in the 0.1 plan, become fixed steps (security headers, CSRF, compression), serve-net's job (request id, timing via its observer), or events (access log).

---

## 9. Rendering

```rust
pub trait Render: Send + Sync + 'static {
    type View<'a>: ?Sized;           // dyn View + 'a for a dynamic engine; Page or Page<'a> for a typed one
    fn template(&self, name: &str) -> Option<TemplateId>;
    fn render(&self, template: TemplateId, view: &Self::View<'_>, out: &mut Output<'_>) -> Result<(), RenderError>;
    fn error_page(&self, page: &ErrorPage<'_>, out: &mut Output<'_>) -> Result<bool, RenderError> { Ok(false) }
}
pub struct NoRender;                 // the engine of an app without one

pub trait View {
    fn shape(&self) -> &dyn Shape;
    fn get(&self, key: Key) -> Value<'_>;
    fn call(&self, key: Key, args: &[Value<'_>], with: &mut dyn FnMut(Value<'_>)) { /* Absent */ }
}
```

- Two kinds of engine, one trait (D-058). A **typed** engine compiles its templates at boot against the application's own types (`type View<'a> = Page<'a>`) and reads them directly: a misspelled field is a boot error, not an empty string. A **dynamic** engine reads any value through web-net's `View` (`type View<'a> = dyn View + 'a`): the shape for adapters to third-party engines. The view type is generic over a lifetime, so views may borrow what the handler has.
- `App`, `Builder`, `Context`, `Route`, `Group`, and `Sites` are generic over the engine, `E = NoRender` by default. `Builder::render(engine)` sets it, before any route or hook (they are typed by the engine; one added before is a build error). Static dispatch: no engine call goes through a vtable.
- Handlers: `cx.render(&view)` with the engine's view type; `cx.render_view(&dyn View)` for a dynamic engine (so a `Fields` or any view coerces).
- No JSON between data and engine (D-007). Building a text document from typed data and parsing it back costs tens of microseconds per page [est.] and loses every type. An engine resolves the names a template uses to `Key`s once (through the view's `Shape`, cached per `ShapeId`) and reads values by key while rendering.
- `Value`: absent, bool, int, float, text, trusted HTML (`SafeHtml::trusted`, greppable), a computed `Display`, a nested view, a list. `call` passes its result to a closure, so a method can return a value computed for the call.
- Templates a route names (`.template("post")`) are resolved at build; an unknown one stops the build. `Context::render(&view)` renders the route's template; `render_named` resolves per call.
- `Output` writes into the reply body with a page budget (default 8 MiB, `page_limit`); `Output::buffer` hands an engine the `Vec<u8>` itself, and the budget is checked when it returns.
- Error pages: `Render::error_page(&ErrorPage { status, title, message, reference })`; `Ok(false)` (the default) or an error leaves web-net's built-in page.
- Escaping for each output context is the engine's job, with raw output behind an explicit marker. This is where cross-site scripting is prevented.
- web-net has no engine and no template dependency. An engine implements `Render` in its own crate (a first-party engine behind an optional feature of its own); third-party engines plug in through adapter crates that walk a `View` into their value type (D-004 revised).

---

## 10. Errors

- Handlers return `web_net::Error`: a status (400 to 599; anything else is 500), a stable code, an optional source. `From<Denial>` and `From<RenderError>` exist.
- One function answers every refusal and error: the status, the engine's `error/<status>` template if it has one (view fields `status`, `title`, `message`, `reference`), otherwise a built-in page that cannot fail. The visitor sees the generic title and message and the reference; never the code or the source. Error replies carry `cache-control: no-store`.
- The reference is the connection id (hex) and the request number: `1a2b-3`.
- A panic in a hook or handler is caught; the request gets a 500, the reply it had started is discarded, and a `Panicked` event is reported.
- `BuildError` lists every problem in the declaration, each with its subject (`GET /admin`, `host`) and what to do.

---

## 11. Events and checkpoints

- `Events::event(&Event)`: kind (`Refused`, `Denied`, `Failed`, `Panicked`, `Revoked`), reference, route pattern, status, code, and the source error for logs. No request bytes. Security components must hear what web-net turns away, so every refusal is reported, not only failures (D-012).
- `Checkpoint::check(&Envelope, Stage) -> serve_net::Verdict` at `Stage::Authorized` and `Stage::BeforeRender`, for revocation that arrives while a request is in flight (a ban, a revoked session, a lockdown). serve-net's own checkpoint covers admission and the moment before the reply leaves. A checkpoint backed by remote state denies when the remote cannot be reached.

---

## 12. Built-in pieces

| Piece | Version | Detail |
|---|---|---|
| static files | 0.3 (done) | section 12.1 |
| health | 0.3 (done) | `health(path)`: `200 ok`; `ready(path, check)`: `200 ready` or `503 not ready`; `GET`/`HEAD` only, `no-store`, before the gate |
| security headers | 0.3 (done) | section 12.2 |
| cookies out | 0.3 (done) | `Context::set_cookie(&SetCookie)`; cookie-net is re-exported as `web_net::cookie_net` so the versions match |
| conditional fast path | 0.3 (done) | `Context::not_modified(tag)` sets `ETag` and answers 304 when `If-None-Match` matches (weak comparison, `GET`/`HEAD`) |
| forms and uploads | 0.4 (done) | section 12.3 |
| CSRF | 0.4 (done) | section 12.3 |
| actions | 0.4 (done) | the accepted form answers 303 (`redirect(303, ..)`), the refused one renders again with 422 from the `FormError` the handler got |
| external redirects | 0.4 (done) | `Builder::redirect_hosts` and `Context::redirect_external`: `https://` or `http://`, a listed host, no user information, visible ASCII |
| preconditions | 0.4 (done) | `Context::precondition(tag, modified)`: `If-Match` (strong) and `If-Unmodified-Since` answer 412 before an unsafe request changes anything |
| negotiation | 0.5 (done) | error replies in JSON when `Accept` prefers `application/json` to `text/html` (same facts as the page); `Context::accept_language(offers)` and `Context::accept(offers)` |
| CORS | 0.5 (done) | section 12.5 |
| compression | 0.5 (done) | `Builder::compress(Compression)`: gzip through compress-lib for compressible types over a minimum size (1 KiB), only when the client accepts gzip and only when it is smaller; `Vary: accept-encoding` on every compressible reply once enabled. Off by default (a proxy usually compresses). Brotli for dynamic replies waits for an encoder in compress-lib; static files have precompressed `.br` |
| caching | 0.5 (done) | section 12.4 |
| several sites | 0.5 (done) | `Sites`: the application that lists the request's host (or an alias) beats one that answers any host; then the longest base path holding the path; otherwise the first added answers by its own rules (421, 404) |
| before-render hook | 0.5 (done) | `Hook::BeforeRender`, inside `Context::render` before the engine; a hook that renders does not run the hooks again |

### 12.1 Static files

- `Assets::new(mount, dir)`, added with `Builder::assets`. Served in the early step, before the gate and the router: files are public. A route under a mount stops the build (it could never run).
- The path is canonical already (section 4). Each decoded segment is checked again for what file systems read specially, on every platform so a site behaves the same everywhere: a leading dot (`.env`, `.git`; `hidden_files(true)` allows them), `:` (Windows alternate data streams and drive letters), a trailing dot or space (Windows drops them, so `secret.txt.` would open `secret.txt`), `\`, NUL, and the Windows device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`, with any extension). Any of them is a 404.
- The joined path is resolved (`canonicalize`) and must still be under the resolved root, so a symbolic link cannot lead out of the folder, and every resolved name below the root passes the same segment rules: a Windows 8.3 short name (`ENVSEC~1` for `.envsecret`) or a link inside the folder cannot reach a name the request could not spell. Links that stay inside work. The window between the check and the open is only reachable by someone who can write into the folder.
- The file is read (or, for a large one, opened) before any field is written; one that cannot be read is a clean 500.
- A large reply in parts keeps a record per application (keyed by connection and request number) from its first part to its last, or until serve-net reports the request done; a record is never evicted, and past 16,384 at once a new large reply is refused with 503 and `Retry-After` (D-072). Every part reopens the file resolved for the first part and checks its length and modification time; a change, or a short read, ends the connection abortively, so the client sees a cut-short body, never a clean end with other bytes.
- Resolutions are cached per mount for two seconds, checked on each hit with one metadata call that does not follow links; files up to 64 KiB keep their bytes (32 MiB per mount), used while the length and modification time hold (D-074).
- A folder is a 404 unless the mount has an `index` file. There are never listings.
- Validators: a strong `ETag` from the length, the modification time (nanoseconds), and the coding; `Last-Modified`. `If-None-Match` (weak comparison) answers 304; without it, `If-Modified-Since` does. Malformed conditions are ignored, as RFC 9110 says.
- Ranges (`GET` only): one range is a 206 with `Content-Range`; an unsatisfiable one a 416 with `bytes */length`; several ranges, or an `If-Range` that does not match, get the whole file (RFC 9110 lets a server ignore `Range`). `Accept-Ranges: bytes`.
- Precompressed variants (default on): with `Accept-Encoding`, `file.br` or `file.gz` next to the file is served with `Content-Encoding`, its own `ETag`, and `Vary: accept-encoding`. Without the field, the plain file.
- `Cache-Control` per mount (default `no-cache`: kept and revalidated).
- Files up to `INLINE_LIMIT` (1 MiB) are read whole; larger ones go out in 64 KiB parts through serve-net's streamed reply. Each part is read at the offset serve-net reports as sent, so nothing is held between parts; a file that shrinks under the reply closes the connection.
- MIME by extension (`mime_for`), with `charset=utf-8` for text types; anything unknown is `application/octet-stream`, and `nosniff` stops the browser guessing.

### 12.2 Security headers

`SecurityHeaders` (builder `security_headers`) applies to every reply web-net sends: pages, error pages, files, redirects, `OPTIONS`. A field the handler set itself wins. Defaults:

| Field | Default |
|---|---|
| `Content-Security-Policy` | `default-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'` |
| `X-Frame-Options` | `DENY` |
| `Referrer-Policy` | `strict-origin-when-cross-origin` |
| `Permissions-Policy` | `camera=(), microphone=(), geolocation=(), payment=()` |
| `Cross-Origin-Opener-Policy` | `same-origin` |
| `Strict-Transport-Security` | `max-age=31536000`, on HTTPS replies only and never for a development host |
| `X-Content-Type-Options` | `nosniff`, always (also with `SecurityHeaders::none()`) |

Cost: about 400 bytes per reply and one comparison per field against the handler's fields.

### 12.3 Forms, uploads, and CSRF

Forms go through form-net (re-exported as `web_net::form_net`, so its `form!` macro needs no other dependency):

- `Context::form::<T>()` reads a urlencoded or multipart body into a typed form with the route's `form_limits` (default `form_net::Limits::DEFAULT`); `form_inspected` adds an inspector (a content policy that sees every part and field first). The error is form-net's `FormError`, so an action can render the form again with 422; `?` turns it into an `Error` with its status (400, 413, 415, 422, or 403 for a token).
- `Context::upload(&Store)` (feature `uploads`) reads a multipart upload: text in memory, files in the store's private temporary files.
- A form posted with a token lists `csrf_token` in its `ignore` list.

Every unsafe method (`POST`, `PUT`, `PATCH`, `DELETE`) on a route that is not exempt passes the CSRF step after authorization and before any hook or handler. An application with such a route and no `Builder::csrf(Csrf)` does not build; `Route::csrf_exempt(reason)` takes a route out, and an empty reason stops the build.

1. **Binding.** The identity's `csrf_binding()` (the session id, or a pre-session id the gate gives guests). None: 403 `csrf.no_binding`.
2. **Origin policy** (csrf-sec): `Sec-Fetch-Site`, `Origin`, `Referer` against the request's own origin. Cross-site or a foreign origin: 403.
3. **Token**, from exactly one `X-CSRF-Token` field, or else from the `csrf_token` form field, always checked here, before any hook or handler runs:
   - urlencoded: read with form-net's own parser and the route's limits;
   - multipart: read up to the first file part, where the token must already have come (form-net's token placement policy), so an upload is not read twice and a forged or late token stores nothing;
   - anything else (no field, another content type): 403 `csrf.missing`.

(0.4 checked a multipart token in the pass that read the form and replaced the reply when the handler never read it. In 0.7 it turned out the handler's side effects could happen first; the token is now checked before the handler for every encoding, D-046.)

`Context::csrf_token()` issues a token for the visitor's binding, masked differently on every call.

Cost [est., csrf-sec's own measurements]: about 110 ns to verify a token and about 1 ns for the policy; a urlencoded form is parsed once more for its token (the same parser, bounded by the route's limits).

### 12.4 Cache policy and the cacheability report

`Route::cache(CachePolicy)` (or `Group::cache`) sets `Cache-Control` unless the handler set one:

| Policy | Guest | Signed in |
|---|---|---|
| `Unset` (default) | nothing | nothing |
| `NoStore` | `no-store` | `no-store` |
| `Private { max_age }` | `private, max-age=N` | `private, max-age=N` |
| `Public { max_age }` | `public, max-age=N` | `public, max-age=N` |
| `Guests { max_age }` | `public, max-age=N` | `private, no-store` |

A reply that sets a cookie (the handler's, or the gate's through `Identity::set_cookie`) gets `private, no-store` under every policy, `Unset` included, and replaces a `Cache-Control` the handler set when that one says `public`: a shared cache must never hand one visitor's cookie (a pre-session id is the CSRF binding) to the next. The gate's cookie goes before the handler's fields, and is dropped when the handler sets a cookie of the same name (a new session after sign-in), so it never cancels it. With `respond_identified` the caller writes its own cookies after web-net, so it must not keep a reply it adds a cookie to.

`App::respond(req, env, who, reply) -> Served { outcome, route, cache }` tells a cache in front of web-net whether it may keep the reply for guests: `Cacheable::Guests { max_age }` only when the policy is `Guests` or `Public`, web-net set the `Cache-Control` itself (the handler did not), the route has no CORS policy, the request was a guest's `GET` or `HEAD`, the status is 200, no cookie is set, and the reply varies on nothing but `Accept-Encoding`. Everything else is `Cacheable::No`. The cache keys and invalidates on its own terms; web-net only says what is safe to keep.

### 12.5 CORS

`Cors` (on a route or a group): exact origins, or `any_origin()` (answered `*`, never with credentials: the build refuses the pair), allowed request fields, exposed reply fields, credentials, preflight lifetime. Every policy is checked at build (an origin is `scheme://host[:port]` with no path; field names are tokens).

- A preflight (`OPTIONS` with `Origin` and `Access-Control-Request-Method`) for a route with a policy is answered before the gate (preflights carry no credentials): 204 with `Access-Control-Allow-Origin`, `-Methods` (the path's methods whose routes share this policy), `-Headers`, `-Credentials`, `-Max-Age`, `Vary: origin` when the origin, the method, and every requested field are allowed; 204 without them otherwise, and a `cors.denied` event.
- Replies of a route with a policy carry `Vary: origin`, and, for an allowed origin, `Access-Control-Allow-Origin` (`-Credentials`, `-Expose-Headers`).
- Routes without a policy never answer with CORS fields.
- CORS is not authentication and does not lift CSRF: an origin allowed for unsafe methods must also be allowed in csrf-sec's builder (`allow_origin`), or the client sends the token in `X-CSRF-Token`.

---

## 13. Threats

| Threat | Defence | Status |
|---|---|---|
| path tricks bypassing route rules | one normalization before routing; canonical redirect; encoded slash, backslash, controls refused | 0.2 |
| `..` escaping a folder | dot segments removed after decoding, never above the root | 0.2 |
| forgotten authorization | access declared on every route or the build fails; `Context` only after the gate | 0.2 |
| host-header poisoning | unknown hosts 421; redirects use declared hosts only | 0.2 |
| open redirects | handler redirects site-relative only (`//` and `/\` refused); other hosts only from an allowlist, user information refused | 0.2; 0.4 (done) |
| information leaks in errors | generic pages and a reference; codes and sources only to events | 0.2 |
| half-written replies after a failure | the reply is held and discarded on error or panic | 0.2 |
| header injection | reply fields checked as they are set; framing fields refused | 0.2 |
| parameter pollution | a repeated query name is a 400 | 0.2 |
| cookie tossing | a cookie name twice, or two `Cookie` fields, is ambiguous and never picked | 0.2 |
| CSRF | session-bound token and origin policy on every unsafe method; build fails without them; the body is locked until the token is checked | 0.4 (done) |
| XSS | contextual escaping in the engine; a strict CSP by default | engine; 0.3 (done) |
| clickjacking | frame headers by default | 0.3 (done) |
| directory traversal in static files | canonical path, segment rules, resolved path checked against the root | 0.3 (done) |
| hidden and special files | dot files, alternate data streams, trailing dots and spaces, device names refused | 0.3 (done) |
| protocol downgrade | HSTS on HTTPS replies | 0.3 (done) |
| cross-origin reads | no CORS fields without a declared policy; `*` never with credentials | 0.5 (done) |
| shared caches serving personal pages | `Guests` policy is private for signed-in visitors; the report never marks a reply with a cookie or a signed-in visitor as keepable | 0.5 (done) |
| compression side channels (BREACH) | compression off by default; csrf-sec masks tokens per reply | 0.5 (done) |
| resource exhaustion | serve-net's limits; web-net's page budget, segment limit (256), parameter limit (8), field limit (64) | 0.2 |

Every row has an attack test in `tests/attacks.rs` (ids T-1 to T-15 in `docs/SECURITY.md`).

---

## 14. Architecture

```
src/
  lib.rs       crate docs, re-exports
  app.rs       App, Builder, the pipeline, hooks, classify, health, the error function
  assets.rs    static files: resolution, validators, ranges, variants, parts, MIME
  headers.rs   SecurityHeaders
  csrf.rs      the CSRF step and the form token check
  cors.rs      Cors: preflights and reply fields
  policy.rs    CachePolicy, Cacheable, Served, Compression
  sites.rs     Sites: several applications by host and base path
  url.rs       normalization, canonical encoding, TrailingSlash
  router.rs    pattern parsing, the segment trie, captures
  gate.rs      Identity, Gate, Denial, Open, Guest
  request.rs   Request (what gates and handlers read), RequestId, cookie reading
  cx.rs        Context (the handler context), the held reply, query decoding
  route.rs     Route, Group, Handler, get/post/put/patch/delete
  render.rs    Render, View, Shape, Value, List, SafeHtml, Fields, Output, RenderError
  events.rs    Events, Event, Checkpoint, Stage
  error.rs     Error, BuildError, the built-in error page
```

---

## 15. Ecosystem and dependencies

| Crate | Since | Why |
|---|---|---|
| serve-net 0.12 (`http1`) | 0.2 | the server; `HttpService`, requests, replies, the testing helpers; http-net through its re-export |
| cookie-net 0.7 | 0.2 | reading the `Cookie` field; `SetCookie` (re-exported) from 0.3 |
| parse-net 0.9.2 | 0.3 | entity tags, HTTP dates, `Range` and `If-Range`, `Accept-Encoding`; later `Accept` and media types |
| form-net 0.9 | 0.4 | forms and uploads (re-exported) |
| csrf-sec 1.0.0-rc.1 | 0.4 | CSRF tokens and origin policy (re-exported) |
| compress-lib 0.9 | 0.5 | gzip for replies (`Builder::compress`) |

No third-party runtime dependency. First-party crates at published versions only. No template engine: engines depend on web-net, not the other way round.

---

## 16. Costs

Estimates [est.] until measured; the measured numbers and the method are in `docs/PERFORMANCE.md` (0.6: web-net adds about 0.7 µs of its own work per request, plus about 0.35 µs for the default security headers, on a loaded machine; 0.00 allocations per warm request).

| Step | Cost [est.] | Allocation |
|---|---|---|
| host match | 20-50 ns | none (case-insensitive comparison, 0.6) |
| canonical path check (fast path) | 10-50 ns | none |
| non-canonical path (redirect) | 0.3-1 µs | the canonical string; the request ends with the redirect |
| route lookup | 20-100 ns | none |
| method and access dispatch | a few ns, plus the gate's own time | none |
| hooks | zero for a route with none | none |
| held reply copy to serve-net | ~1 ns per byte (one memcpy) | none after warm-up (buffers reused per thread) |
| `wipe_buffers` | one pass over the bytes written | none |
| error page | ~1 µs | the page body |

The held reply costs one copy of the body. It buys the guarantee that a failed handler leaves nothing behind. If serve-net grows a way to clear a reply's fields (or hands out its body buffer), the copy can go; requested from serve-net (O-4).

---

## 17. Testing

- In-process pipeline tests through `serve_net::testing` (`tests/pipeline.rs`): routing, params, methods, HEAD, OPTIONS, redirects, refusals, sites, gates, sign-in, `respond_identified`, build errors, error replies, panics, hooks, render, checkpoints, classify.
- Unit tests per module: normalization (every rule, idempotence), patterns, trie precedence and backtracking.
- Attack tests (`tests/attacks.rs`), one per threat.
- Property tests: normalization idempotent and clean, every spelling reaches one canonical path, decoding inverts the canonical encoding (`src/url.rs`); lookup sound and complete against the plain definition (`src/router.rs`).
- Fuzz targets (`fuzz/`): `request` (any bytes as requests on a keep-alive connection) and `path` (any target: no redirect loops, no bypass of the gate).
- From 0.6: criterion benchmarks for normalization, lookup at 10,000 routes, and the pipeline overhead per request.

---

## 18. Open decisions

| Id | Question | Recommendation |
|---|---|---|
| O-2 | Handlers synchronous? | yes; slow work is declared with `.work()` and moved by a dispatcher in front (answered at 0.2) |
| O-4 | Ask serve-net for a reply body buffer handed out (or a reply reset) so the held reply's copy can go | yes, for serve-net 0.8 or 0.9 |
| O-5 | Redirect status for a non-canonical `GET`: 301 or 308 | 301 (universally cached and understood); 308 for unsafe methods |
| O-8 | Request bodies streamed by serve-net (`BodyPolicy::Stream`) | not supported: web-net reads the body once, buffered (serve-net's default), for CSRF and forms; a route that needs streaming uploads is a 1.x addition |
| O-7 | Ask serve-net for an explicit abort of a reply in parts (today web-net returns `Deferred` without deferring, which serve-net answers with an abortive close once the head has left) | yes, for serve-net 0.8 or 0.9 |
| O-6 | Should 405 and automatic `OPTIONS` answer before authorization (revealing a route's methods to anyone)? | answered at 0.10 (D-075): no. They go only to someone who may use one of the route's methods; CORS preflights, which carry no credentials, still answer before the gate |
| O-10 | Ask serve-net for replies in parts over HTTP/2, and for a way to tell an HTTP/2 stream from an HTTP/1.1 request (h2c with prior knowledge shows nothing to the service) | done in serve-net 0.10 (D-089): replies in parts work over HTTP/2, so web-net no longer needs to tell the two apart |
| O-9 | Ask serve-net for a reply in parts with a declared length, so a large file carries `Content-Length` (GET and HEAD; today both are chunked, and an HTTP/1.0 client cannot tell a cut-short body from a whole one) | done in serve-net 0.10 (D-089): `stream_sized` |
| O-11 | Ask serve-net for in-memory test connections (`respond`, `TestConnection`) that wait for a reply part made on another thread, up to `reply_timeout` | done: serve-net 0.12.5 waits up to `reply_timeout`; `DEFAULT_READERS` became 4 in 0.16.2 (D-095) |
| O-12 | Notice an HTTP/1.1 client closing while its request is parked on a deferred reply, so `ReplyToken::is_cancelled` turns true and a queued pool job is skipped | 2026-12-31: the cause is in net-io (no readiness watch while parked); serve-net recorded it (D-173) and has a test waiting for the net-io fix. Until then a parked client that left is noticed at the reply deadline; web-net treats `is_cancelled` as a hint, so nothing changes here but a raised floor once it ships |

---

## 19. Decision log

| Id | Date | Decision | Reason |
|---|---|---|---|
| D-001 | 2026-10-13 | web-net is the web layer; serve-net is the server | sockets and deployment never leak into application code |
| D-002 | 2026-10-13 | Every route declares its access; the build fails otherwise | nothing becomes reachable by omission |
| D-003 | 2026-10-13 | Loading a record and checking access is one call | object-level checks must be the easy path (planned with the gate implementations, not in 0.2) |
| D-004 | 2026-10-13, revised 2026-11-08 | Rendering behind a trait; web-net ships no engine and depends on none; engines (first or third party) implement `Render` in their own crates | the engine is replaceable and web-net stays at zero third-party dependencies |
| D-005 | 2026-11-08 | The request path is fixed (section 3) and every step is a function call | predictable cost per request; nothing runs that the request does not need |
| D-006 | 2026-11-08 | Hooks per route replace middleware | a route with no hooks pays nothing; no chain every request walks |
| D-007 | 2026-11-08 | Rendering reads typed views by key; no JSON | no serialize-and-parse per page, no lost types |
| D-008 | 2026-11-08 | One `Gate` trait with `authenticate` and `authorize`; `App<G>` has one type parameter; `Open` is the default | the simplest generic shape; an implementation can join two crates behind it |
| D-009 | 2026-11-08 | `Context` is the proof of a cleared request: only web-net constructs it, after the access check | skipping the gate does not compile |
| D-010 | 2026-11-08 | `respond_identified` for callers that authenticate before the web layer | a front layer authenticates once for every service; web-net still authorizes per route |
| D-011 | 2026-11-08 | Non-canonical paths are redirected, not routed; routing only ever sees canonical paths | two spellings cannot reach different routes, and literals compare byte for byte |
| D-012 | 2026-11-08 | Every refusal, denial, failure, and panic is an event | detection must see probes, not only failures |
| D-013 | 2026-11-08 | Dot segments are removed (the newer design), not refused (the 0.1 plan) | RFC 3986 behaviour; the redirect makes the canonical path visible, and `..` never rises above the root |
| D-014 | 2026-11-08 | `%2F`, `%5C` and raw `\`, and every control character are refused, not decoded | encoded separators and controls are bypasses, never legitimate in a page path |
| D-015 | 2026-11-08 | The handler's reply is held by web-net and discarded on error or panic | a failure never sends half a reply (a cookie set before the error) |
| D-016 | 2026-11-08 | Handler redirects are site-relative only | open redirects are impossible from a string passed along |
| D-017 | 2026-11-08 | A repeated query name is a 400; an ambiguous cookie is an error | ambiguity is refused, never resolved by picking |
| D-018 | 2026-11-08 | Development hosts are trusted only on a builder marked `development()` | production never trusts "localhost" |
| D-019 | 2026-11-08 | `https_only` needs a declared host | a redirect is never built from the request's `Host` |
| D-020 | 2026-11-08 | Authentication runs before routing | bans and forged credentials are caught before any route code; the router knows nothing about credentials |
| D-021 | 2026-11-08 | Health paths and static files are answered before the gate and the router | they are public and must stay cheap under load; a route under a mount is a build error |
| D-022 | 2026-11-08 | Asset segments that file systems read specially are refused on every platform, and the resolved path must stay under the resolved root | one behaviour everywhere; no symbolic-link or Windows-name escape |
| D-023 | 2026-11-08 | No directory listings; an index file only when the mount names one | listings leak what a folder holds |
| D-024 | 2026-11-08 | Strict security headers by default; HSTS only on HTTPS and never for development hosts; a handler's own field wins | secure by default without pinning `localhost` to HTTPS in a browser |
| D-025 | 2026-11-08 | Precompressed variants only when the client sent `Accept-Encoding`; each variant has its own `ETag`; `Vary` always on such mounts | caches never mix codings; clients that send no field get the plain file |
| D-026 | 2026-11-08 | Files over 1 MiB go out in 64 KiB parts, each read at serve-net's sent offset | no per-reply state and bounded memory per connection |
| D-027 | 2026-11-08 | One range per request; several ranges get the whole file | multipart byte ranges are rare and a known amplification vector; RFC 9110 allows ignoring `Range` |
| D-028 | 2026-11-08 | cookie-net is re-exported for `Context::set_cookie` | the caller's `SetCookie` is always the version web-net encodes |
| D-029 | 2026-11-08 | Every unsafe method needs CSRF unless the route is exempt with a reason; the build fails without an engine | nothing is unprotected by omission (D-002 for CSRF) |
| D-030 | 2026-11-08 | Urlencoded tokens are checked before the handler; multipart tokens in the form pass, with the raw body locked and an unread form turning the reply into 403 | the token is always checked before the request's data is used, without parsing an upload twice |
| D-031 | 2026-11-08 | No binding, no unsafe request | a guest's forms need a pre-session id from the gate; refusing is the only safe answer without one |
| D-032 | 2026-11-08 | `Context::form` returns form-net's error; `?` maps it to its status | an action renders the form again with the details; a careless handler still answers correctly |
| D-033 | 2026-11-08 | External redirects only to allowlisted hosts, never with user information | open redirects stay impossible |
| D-034 | 2026-11-08 | Preconditions (`If-Match`, `If-Unmodified-Since`) are checked by the handler through `Context::precondition` | only the handler knows the current version of what it changes |
| D-035 | 2026-11-08 | form-net and csrf-sec are re-exported | one version of each in an application, and `form!` works through `web_net::form_net` |
| D-036 | 2026-11-08 | Error replies are JSON when the client prefers it | API clients get the same facts in a form they read; still no detail |
| D-037 | 2026-11-08 | CORS is declared per route or group, preflights are answered before the gate, and nothing without a policy answers with CORS fields | relaxing the same-origin rule is a decision per route, never a default |
| D-038 | 2026-11-08 | Dynamic compression is gzip only, off by default, and only kept when smaller | compress-lib has no Brotli encoder; most deployments compress in front; never make a reply bigger |
| D-039 | 2026-11-08 | `CachePolicy` per route; `App::serve` reports whether a guest's reply may be kept by a cache in front | the front cache can skip the application for guests without ever keeping a personal page |
| D-040 | 2026-11-08 | `Sites` prefers a listed host, then the longest base | a folder site and a root site on one host each get their own paths |
| D-041 | 2026-11-08 | `Hook::BeforeRender` added; no after-response hook | after-response work (access logs, analytics) belongs to serve-net's observer and web-net's events, off the request path |
| D-042 | 2026-11-08 | The warm request path allocates nothing, checked by a counting-allocator test against bare serve-net | a regression shows up as a failing test, not as a slow week |
| D-043 | 2026-11-08 | `Accept` is parsed only when it names JSON | most requests never ask for JSON; the error-reply choice should cost them nothing |
| D-044 | 2026-11-08 | `OPTIONS *` meets the host check like any request | a host the site does not serve learns nothing from it |
| D-061 | 2026-11-11 | A gate whose `Rule` is `NoRule` (the `Open` gate) needs no `.public()`: undeclared routes are public | with no rule values, public is the only access a route can have; writing it on every route of a site with no sign-in was noise. Gates with rules keep D-002 |
| D-062 | 2026-11-11 | `Context::html`, `text`, and the new `bytes(status, type, body)` return `Result`; `body_bytes` is removed | a handler that writes one reply is one expression, without `; Ok(())` |
| D-063 | 2026-11-11 | `Context::param` returns `Result` (500 `route.no_param` for a name the pattern lacks) | the matched pattern always has its parameters; `Option` made handlers write `unwrap_or_default` |
| D-064 | 2026-11-11 | One way per job: `see_other` and `App::with(gate, engine)` removed; `App::respond(req, env, who, reply) -> Served` replaces `respond`, `respond_identified`, and `serve`; `Sites::serve` is `Sites::respond` | the simplicity audit; `redirect(303, ..)`, `with_gate(..).render(..)`, and one answer method cover each |
| D-065 | 2026-11-11 | Names say what they touch: `Context::accept` and `accept_language` (were `media`, `language`), `reply_buffer` (was `body_mut`), `Builder::www_authenticate` (was `challenge`), `Denial::with_status` and `status()` (were `status` and `status_code()`), `Group::at` (was `new`) | a newcomer reads them without the docs; `status` meant a constructor on `Denial` and a getter on `Error` |
| D-066 | 2026-11-11 | `App::listen(addr)` and `Sites::listen(addr)`: one TCP listener per resolved address, serve-net's defaults | serving a site needed serve-net's builder, a listener spec, and a second dependency |
| D-067 | 2026-11-11 | `Events` and `Checkpoint` are implemented for `Arc<T>` | an application keeps a handle to read what its sink counted, or to flip a lockdown; the orphan rule kept applications from writing it |
| D-068 | 2026-11-11 | `docs/API.md` and the README compile as doctests | the reference cannot drift from the API |
| D-069 | 2026-11-11 | `ErrorPage` carries the site's base path (`base`, `url(path)`) | an error page of a site in a folder links its stylesheet and home inside the folder; the engine had no other way to learn the base |
| D-070 | 2026-11-11 | `Denial::unavailable(code)` (503) and `Denial::retry_after(seconds)`; `with_status` still accepts 4xx only | a gate whose stores are down fails closed; clients and load balancers must read that as retryable, not as "you may not". 503 is its own constructor so a gate still cannot turn a denial into a 500 or a success |
| D-071 | 2026-11-11 | C1 controls (U+0080 to U+009F, `%C2%80` to `%C2%9F`) are controls: refused with 400 `url.control` | D-014 refuses every control character, but only C0 and DEL were checked; NEL (U+0085) is a line break to some log readers. found by the path property test |
| D-072 | 2026-11-11 | Large-file replies in parts: one record per reply, per application, from the first part to the last or to `HttpService::done` (implemented by `App` and `Sites`; a wrapper forwards it); never evicted; a full table (16,384) refuses a new one with 503; parts of 256 KiB, read into one reused buffer | a per-thread table of 256 forgot downloads still in progress, which restarted from byte 0 mid-body and ended cleanly with the wrong bytes |
| D-073 | 2026-11-11 | One `catch_unwind` around the whole pipeline (gate, checkpoint, readiness, identity), one around each event sink call, one around the error template; after a panic the built-in page answers and `Panicked` is reported; the crate's release profile unwinds | only handlers and hooks were caught, though SECURITY T-5 said all were |
| D-074 | 2026-11-11 | A per-mount cache of resolutions (two seconds, a hit checked with `symlink_metadata`) and of small files' bytes (64 KiB each, 32 MiB per mount, valid while length and time hold) | every request and every part resolved the path again |
| D-075 | 2026-11-11 | The 405 and automatic `OPTIONS` answers run after an access check: someone who may use none of the route's methods gets the gate's denial (404 for a hidden route) | they revealed routes the gate hides; this replaces O-6's first answer |
| D-076 | 2026-11-11 | With no host declared, the site is the development hosts only; `Builder::any_host` answers every host | any `Host` was the site by default, the opening for DNS rebinding against internal tools |
| D-077 | 2026-11-11 | With `lowercase_paths`, an upper-case route literal is a build problem | it built and could never match |
| D-078 | 2026-11-11 | `Context::url` (and `ErrorPage::url`) refuse a target that is not a site path (`url.not_local`); `Context::url_path` encodes each segment | `url("//evil.example")` gave a link to another host |
| D-079 | 2026-11-11 | Compression adds `accept-encoding` to a handler's own `Vary` | it dropped it, so a cache keyed on the handler's names could hand gzip to a client that did not accept it |
| D-080 | 2026-11-11 | Large files keep going out chunked, without `Content-Length` (O-9) | serve-net has no declared-length stream and refuses the field from a service |
| D-081 | 2026-11-11 | A checkpoint's `Deny { status }` outside 400 to 599 is answered as 403, at both stages | `Deny { status: 200 }` answered a revoked visitor with a success status |
| D-082 | 2026-11-11 | A group's rule holds for every route in it: a route's own rule adds to it (both checked, outermost first); a route declared public inside a group with a rule stops the build | a route's rule replaced its group's, so narrowing one admin route opened it to non-admins |
| D-083 | 2026-11-11 | cookie-net 0.8, form-net 0.10, csrf-sec 0.10, compress-lib 1.0, parse-net 0.9.3; the README says which third-party crates come through crypt-io | the README claimed none, and three parse-net versions were built; two remain (0.6 through form-net, 0.7 through serve-net's http-net), asked of those crates |
| D-084 | 2026-11-11 | `Cx` is `Context`; every public item has its own runnable example; `escape_html`; the reference is a keyed hash (no counter shows); notes on wildcards, unwinding, entity-tag granularity, and BREACH | plain names, examples on every item, and the small gaps around them |
| D-085 | 2026-11-11 | `Request::cookie` reads every `Cookie` field as one header (each through cookie-net's `get_unique`, the total held to its length limit); a name in two fields is ambiguous | HTTP/2 and HTTP/3 split the cookie into crumbs (RFC 9113 section 8.2.3), so refusing a second field would refuse their real requests; cookie tossing is still refused by name |
| D-086 | 2026-11-13 | serve-net 0.8.1, released as 0.10.1; `Request::tls()` | serve-net 0.4.0 to 0.7.1 were yanked for security fixes (a `Host` that differs from the TLS server name; WebSocket origins), so 0.10.0 could not be resolved. web-net's own items did not change, so a patch release keeps every `0.10` range working; code that names serve-net types moves to 0.8 with it. serve-net now refuses the `Host`/server name mismatch itself; `tls()` hands the handshake to gates. web-net serves no WebSockets, so the origin policy does not reach it |
| D-087 | 2026-11-25 | serve-net 0.9, released as 0.11.0; over HTTP/2 (TLS with `h2`) static files go whole up to 16 MiB, larger ones are 500 `assets.too_large_for_h2`; a later part with no record ends the connection (`is_streamed`) | serve-net 0.9 refuses a reply in parts on an HTTP/2 stream. A minor release, not a patch: the serve-net types web-net passes through changed major version while 0.8 is still current, so a patch would break crates that name them on `cargo update` |
| D-088 | 2026-12-03 | `Context::stream` with `Body::from_reader` and `Body::from_seekable`: read in parts through one buffer per reply (`Builder::stream_buffer`, 64 KiB), backpressure through serve-net's reply in parts, first read before any field (a clean 500 when it fails), later failures end the connection and are reported, one `Range` for seekable bodies; files and readers share one table, and a later part is recognised by `is_streamed` before anything else runs | downloads of stored files must not sit whole in memory. Chunked until serve-net offers a declared-length stream (O-9); whole over HTTP/2 up to 16 MiB until it streams there (O-10). Two constructors rather than one generic, because only a seekable reader can answer a range |
| D-089 | 2026-12-03 | serve-net 0.10, released as 0.13.0: a body of known length (files over 1 MiB, `Body::from_seekable`, `Body::from_reader` with a length) goes out with `stream_sized` and carries `Content-Length`, HEAD and ranges included; unknown length stays chunked; the HTTP/2 whole-body path, its 16 MiB limit, and `assets.too_large_for_h2` / `body.too_large_for_h2` are removed | serve-net 0.10 offers a declared-length stream (O-9) and replies in parts over HTTP/2 with flow control (O-10), so one path serves both protocols and h2c behind a proxy needs no detection. Minor, like D-087: the serve-net types web-net passes through changed major version |
| D-090 | 2026-12-04 | serve-net 0.11, released as 0.14.0; no code change | serve-net 0.11 moves its re-exported net-io to 0.8, and `Request::tls()` returns `serve_net::net_io::TlsInfo`, so the type in web-net's API changes major version: a minor release, like D-087 and D-089. Nothing else web-net uses changed (no WebSockets, no drain report) |
| D-091 | 2026-12-06 | csrf-sec 0.11.1 in 0.14.0: `Builder::csrf(key)` builds the `Csrf` for the site's own origin (first `host`, `https` under `https_only`, `http://localhost` without a host); `Builder::csrf_engine(Csrf)` for a configured one; `Identity::csrf_scope` (default `None`) joins the binding for issuing and checking; every `Reason` has its own code | csrf-sec 0.11 requires the origin. The site already declares its hosts, so asking for the origin again would repeat it; web-net still checks each request against the origin it came in on. A gate that issues a sign-in token bound to a pre-session id with the scope `login` must be checked with the same binding, scope included, or every sign-in through web-net fails as `bad_mac` |
| D-092 | 2026-12-09 | csrf-sec 1.0.0-rc.1, released as 0.15.0; no code change | The release candidate has the same API as 0.11.1. `csrf_sec::Csrf` is re-exported and taken by `Builder::csrf_engine`, so its crate version is part of web-net's API: a minor release. A gate that hands its own `Csrf` to web-net moves to the same csrf-sec |
| D-093 | 2026-12-10 | serve-net 0.12, released as 0.16.0; `App` and `Sites` answer `reads_replied_at` with `false` | serve-net 0.12 added two trait methods with defaults, so nothing had to change, but the types web-net passes through changed major version: a minor release, like D-090. web-net's `done` never reads `Finished::replied_at`, so serve-net can skip that clock read (about 20 ns a request); an observer that reads it keeps its own `true`. web-net has no engine of its own, so `Engine::fresh_when_idle` does not apply |
| D-094 | 2026-12-10 | serve-net 0.12.4, released as 0.16.1: later parts of a reply in parts (static files over 1 MiB, `Context::stream` bodies) whose last read took 1 ms or more are read on the application's reader threads (`Builder::readers`, 0 to 256, default 0 until serve-net's test connections wait for a deferred part (O-11)) and handed over with `HttpReply::defer` and `ReplyToken::complete_part`; fast reads stay on the worker; the first part always runs on the worker | a cold disk or a slow reader held every connection of its worker for each part. serve-net's `Offload` is per service (`HttpService::WORK`), so declaring `Io` would send every web-net request to a pool at about 16 us (Windows) to 80 us (Linux) each. Always deferring cost a single fast download about 40% of its throughput on Windows (two thread wake-ups per 64 KiB part), so the move is decided per part from the last read's time. A full reader queue (1,024 parts) reads on the worker. A part that cannot be read drops the token, which closes the connection abortively; the record goes back before the part is handed over and is removed when nobody waits any more. On by default, CI showed a test file read over 1 ms deferring a part inside `serve_net::testing`, which answers a park with no wake at once (the body stopped after one part), so any downstream test downloading a file could flake: opt-in until serve-net's harness waits. Additive, so a patch release |
| D-095 | 2026-12-11 | serve-net 0.12.5, released as 0.16.2: `DEFAULT_READERS` is 4 and the serve-net floor is 0.12.5 | serve-net 0.12.5's in-memory test connections (`respond`, `TestRequest::send`, `TestConnection::send`) wait for a part completed on another thread, up to the profile's `reply_timeout`, so a download test in a dependent crate gets the whole body with readers on (O-11). The full suite was run with every part forced onto the readers; it found that a reader panic on a reader thread sent no `body.panic` event, now fixed. A default change and a fix with no API change, so a patch release |
| D-096 | 2026-12-31 | 0.17.0: routes marked `WorkClass::Cpu` or `Io` run their hooks and handler on the app's pool for that class (`Builder::pool(class, threads, queue)`; Cpu = cores/2 (min 1) and 2 x that queued, Io = 16 and 64; 0 threads = on the worker), answered through `HttpReply::defer`; the gate, rules, checkpoint and CSRF run on the worker before a place is taken, and the checkpoint is asked again on the pool thread; a full pool answers 503 `Retry-After: 1` (`pool.busy`). Pools are fair: no client holds more than a quarter of the places (default: the trusted client address; IPv6 by /64, and its /48 at most half; no share when the address cannot be trusted, and a program behind such a door gives its own key), and a quarter more places on top wait only for claims the gate makes with `kept_for(account)`: one per account, a quarter of them per client (a /48 half), past that counted like any other (`Gate::pool_claim`, default: by address, never kept). Threads are shared too: a job starts only while its client runs fewer jobs of its kind (vouched or not, counted apart) than threads stand idle to it, a /48 fewer than three times that, and a job with no client key without limit (16 threads: one address 8, then 4, 2, 1, 1); a free thread takes the oldest vouched job with room, then the oldest other job with room, and after three vouched starts in a row another job goes first if one waits; from 4 threads up one thread takes only vouched jobs once the pool has seen one. Jobs nobody waits for any more give their places back under the lock that takes them off the line: before a refusal (the whole line, at most once a millisecond), at the front every 10 ms and anywhere every second (a sweeper thread per pool). The line is meant for up to about 640 waiting (one pick 15 µs at 640, 100 µs at 4,096, release build). `App::respond_owned` and `Sites::respond_owned` hand a wrapper's identity over so its marked routes use the pools | a slow handler (a long computation, a database wait) held every request of its worker. The request is copied with serve-net's public `engine::Family::detach` (zeroed on drop, h1 and h2 alike), the identity is moved, `App` holds its parts in an `Arc` (no public Deref) so the job outlives `call`; path and host copies are zeroed on drop; no unsafe and no new bounds. Fairness: a crowd filled threads and queue before any per-address limit in the handler could act, so a client the gate knows met a 503 first; the share stops one address, the kept places on top stop a crowd of many without idling capacity when no gate vouches. Cpu at half the cores so slow work never takes every core from the request threads; handlers that compute behind a cap of their own that makes them wait belong in Io. serve-net 0.12.6 does not notice an HTTP/1.1 client closing while its reply is parked, so such a queued job still runs and its answer is dropped; the cause is in net-io, tracked as O-12. An identity lent through `respond(.., Some(..), ..)` cannot move: that request runs on the worker. Pool replies report `Cacheable::No`. Counting places alone was not enough: a queue three times the threads let one address hold every thread, and a vouched request joined the end of the one line; places, line and running counts now sit under one lock (about 4 turns of the lock per job; 270,000 to 280,000 empty jobs a second on 16 threads in a release build, so work shorter than about 50 µs stays inline). Without preemption, what counts is what is still free when someone arrives, hence idle threads in reserve instead of lending every one: k busy clients use about k/(k+1) of the threads while their requests wait (16 threads: 11 for two, 14 for five), the price of letting the next client in at once; "least running first plus one spare thread" used T-1 but let one slow address hold 15 of 16. A program with one big client of its own gives it no key. Reader threads keep their own simple queue. A behavior change for `.work`, so a minor |
| D-059 | 2026-11-09 | `Sites` lets a site with lower-case paths claim upper-case spellings of its base | it redirects them itself, instead of another site answering |
| D-060 | 2026-11-09 | The CSRF step always applies csrf-sec's origin policy and a token; csrf-sec's `Mode` setting does not loosen it | one strict rule for every route; a looser mode would need its own decision |
| D-056 | 2026-11-09 | `Event`, `Served`, `Classified`, and `Problem` are `#[non_exhaustive]` | web-net makes them and callers read them; a field added in 1.x must not break anyone |
| D-057 | 2026-11-09 | `Context::next_path` reads the sign-in redirect's `next` and returns it only when it is a path of this site | the sign-in page is the classic open-redirect target |
| D-058 | 2026-11-09 | `Render` has a generic associated view type (`type View<'a>: ?Sized`); `App`, `Builder`, `Context`, `Route`, and `Sites` are generic over the engine (`E = NoRender`); dynamic engines use `type View<'a> = dyn View + 'a` and handlers call `Context::render_view`; error pages go through `Render::error_page` | agreed with Luminess: a typed engine compiles templates at boot against the application's own types and reads them directly, which `&dyn View` cannot carry (one wrapper per nested value); a GAT keeps borrowed views working for both kinds, and static dispatch costs nothing at run time |
| D-046 | 2026-11-09 | Multipart CSRF tokens are checked before the handler, scanning the body up to its first file part | the 0.4 design let a handler run (and change state) before its reply was replaced |
| D-047 | 2026-11-09 | A reply that sets a cookie is never `public`; the cacheability report needs web-net's own `Cache-Control`, no CORS policy, and no cookie | a shared cache must not spread one visitor's cookie or one origin's CORS answer |
| D-048 | 2026-11-09 | Resolved asset names below the root pass the segment rules again | 8.3 short names reached dot files on Windows |
| D-049 | 2026-11-09 | An asset is read before any field is written; a vanished file mid-reply closes the connection | no 500 with a file's validators and cache lifetime, no error page inside a file |
| D-050 | 2026-11-09 | With hosts declared, an empty or missing `Host` is a 421; under `TrailingSlash::Add` a file-like path loses its slash | one rule for every request; one spelling per path |
| D-051 | 2026-11-09 | A reply in parts remembers its file's tag; a changed or vanished file mid-reply aborts the connection | a download must never complete cleanly with the wrong bytes |
| D-052 | 2026-11-09 | The gate's cookie is written before the handler's fields and dropped when the handler sets the same cookie | a stale session's clear must not cancel the session the handler just created |
| D-053 | 2026-11-09 | Any reply that sets a cookie is `private, no-store`, overriding even a handler's `public` | the pre-session id is the CSRF binding: a cached copy would hand one to every guest (login CSRF) |
| D-054 | 2026-11-09 | Health paths keep their declared spelling under every trailing-slash policy | probes must reach them without following redirects |
| D-055 | 2026-11-09 | CORS preflights are answered before authentication | preflights carry no credentials; a gate refusing anonymous requests must not break CORS (and they never get the gate's cookie) |
| D-045 | 2026-11-08 | `Identity::set_cookie` and `Denial::with_cookie`: a cookie the gate sets leaves on every exit of `respond`, once; `respond_identified` leaves it to its caller; such replies are never keepable by a cache | a gate clearing a dead session must reach the browser even when the request is refused, without two writers sending it twice |
