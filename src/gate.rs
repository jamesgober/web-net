//! The two gate checkpoints: authentication (who is asking) and
//! authorization (may they use this route).
//!
//! A handler only ever receives a [`Context`](crate::Context), and web-net builds one
//! only after the route's access check passed. There is no other way to
//! make one, so a route that skips the gate does not compile.

use std::fmt;

use crate::Request;

/// Who is asking. A request that reaches a handler always carries one,
/// possibly a guest.
///
/// ```
/// use web_net::Identity;
///
/// struct User { session: Option<Vec<u8>> }
/// impl Identity for User {
///     fn is_guest(&self) -> bool { self.session.is_none() }
///     fn csrf_binding(&self) -> Option<&[u8]> { self.session.as_deref() }
/// }
///
/// let ann = User { session: Some(b"s-41".to_vec()) };
/// assert!(!ann.is_guest());
/// assert_eq!(ann.csrf_binding(), Some(&b"s-41"[..]));
/// assert_eq!(ann.set_cookie(), None); // the default
/// ```
pub trait Identity: Send + Sync + 'static {
    /// Whether this is a visitor with no signed-in session.
    fn is_guest(&self) -> bool;

    /// The value CSRF tokens are bound to: the session id, or a pre-session
    /// id for a guest. `None` means no binding exists, and an unsafe method
    /// on a CSRF-protected route is refused.
    fn csrf_binding(&self) -> Option<&[u8]> {
        None
    }

    /// The scope CSRF tokens are bound to, beside
    /// [`csrf_binding`](Self::csrf_binding), when the gate issues its own
    /// tokens with one: a sign-in form's token bound to a pre-session id
    /// and the scope `login`, say. web-net issues and checks tokens with the
    /// same binding and scope, so a token the gate issued passes here and
    /// one web-net issued passes the gate. `None` (the default): no scope.
    ///
    /// ```
    /// use web_net::Identity;
    ///
    /// struct Visitor { pre_session: Vec<u8> }
    /// impl Identity for Visitor {
    ///     fn is_guest(&self) -> bool { true }
    ///     fn csrf_binding(&self) -> Option<&[u8]> { Some(&self.pre_session) }
    ///     fn csrf_scope(&self) -> Option<&str> { Some("login") }
    /// }
    /// # assert_eq!(Visitor { pre_session: vec![1] }.csrf_scope(), Some("login"));
    /// ```
    fn csrf_scope(&self) -> Option<&str> {
        None
    }

    /// A `Set-Cookie` value the gate wants on the reply (a dead session's
    /// cookie cleared, a pre-session id set). [`App::respond`](crate::App::respond)
    /// writes it on every exit after authentication, once; when the caller
    /// passes an identity to `respond`, it authenticated and writes its own. A reply that carries it is never
    /// reported as keepable by a cache.
    fn set_cookie(&self) -> Option<&str> {
        None
    }
}

/// The identity of [`Open`]: everyone is a guest.
///
/// ```
/// use web_net::{Guest, Identity};
///
/// assert!(Guest.is_guest());
/// assert_eq!(Guest.csrf_binding(), None);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Guest;

impl Identity for Guest {
    #[inline]
    fn is_guest(&self) -> bool {
        true
    }
}

/// Authentication and authorization, the two checkpoints a request passes
/// before a handler runs.
///
/// One trait, so an application has one type parameter. An implementation
/// backed by remote state fails closed: when it cannot decide, it denies.
///
/// ```
/// use web_net::{Denial, Gate, Identity, Request};
///
/// struct User { admin: bool }
/// impl Identity for User {
///     fn is_guest(&self) -> bool { false }
/// }
///
/// enum Rule { Admin }
///
/// struct Demo;
/// impl Gate for Demo {
///     type Identity = User;
///     type Rule = Rule;
///     fn authenticate(&self, req: &Request<'_>) -> Result<User, Denial> {
///         Ok(User { admin: req.header("x-demo-admin").is_some() })
///     }
///     fn authorize(&self, who: &User, rule: &Rule, _req: &Request<'_>) -> Result<(), Denial> {
///         match rule {
///             Rule::Admin if who.admin => Ok(()),
///             Rule::Admin => Err(Denial::forbidden("demo.not_admin")),
///         }
///     }
/// }
/// ```
pub trait Gate: Send + Sync + 'static {
    /// Who a request comes from.
    type Identity: Identity;

    /// A route's access rule, declared with [`Route::allow`](crate::Route::allow).
    type Rule: Send + Sync + 'static;

    /// Runs once per request, before routing. A missing or invalid
    /// credential is a guest (`Ok`); a banned visitor is a denial.
    ///
    /// Not called when the caller passes an identity to
    /// [`App::respond`](crate::App::respond): it authenticated already.
    ///
    /// # Errors
    ///
    /// A [`Denial`] ends the request with its status.
    fn authenticate(&self, req: &Request<'_>) -> Result<Self::Identity, Denial>;

    /// Runs after the route and method matched and before anything else of
    /// the route. Not called for routes declared public.
    ///
    /// # Errors
    ///
    /// A [`Denial`] ends the request with its status.
    fn authorize(
        &self,
        who: &Self::Identity,
        rule: &Self::Rule,
        req: &Request<'_>,
    ) -> Result<(), Denial>;

    /// How a request that passed every check may use a work pool (a route
    /// marked `WorkClass::Cpu` or `Io`, see
    /// [`Builder::pool`](crate::Builder::pool)). Asked on the request
    /// thread, before a place is taken.
    ///
    /// The default counts the request by its client address
    /// ([`PoolClaim::of`]): no address holds more than a quarter of a pool's
    /// places (an IPv6 /48 half), and its request starts only while it runs
    /// fewer than threads stand idle (a /48 three times that). A client of
    /// the program's own that should have every thread gets
    /// [`PoolClaim::shared`]: no share applies. Behind a door with no address to trust (a
    /// Unix socket, FastCGI, any address on this machine) every request
    /// counts as no one in particular and no share applies: such a program
    /// gives its own key here, from the address its front hands on
    /// ([`PoolClaim::address`]).
    ///
    /// A gate marks a request it knows (a returning browser, say) with
    /// [`kept_for`](PoolClaim::kept_for) and its account. Each pool keeps a
    /// quarter more places, on top of its own, for those. Their running
    /// requests are counted apart from the client's others, so neither holds
    /// the other back, and they go ahead of the rest, except that one other
    /// request goes after every three of them. From 4 threads up a thread is
    /// kept for them once the pool has seen one. Vouch only for what is rare
    /// and proven; a mark anyone can get is no mark.
    ///
    /// On the pool thread only the checkpoint is asked again, not
    /// [`authenticate`](Gate::authenticate) or the rules: a gate that ends
    /// sessions ends them through its checkpoint too.
    ///
    /// ```
    /// use web_net::{Denial, Gate, Guest, PoolClaim, Request};
    ///
    /// struct Door;
    /// impl Gate for Door {
    ///     type Identity = Guest;
    ///     type Rule = ();
    ///     fn authenticate(&self, _: &Request<'_>) -> Result<Guest, Denial> {
    ///         Ok(Guest)
    ///     }
    ///     fn authorize(&self, _: &Guest, _: &(), _: &Request<'_>) -> Result<(), Denial> {
    ///         Ok(())
    ///     }
    ///     fn pool_claim(&self, _: &Guest, req: &Request<'_>) -> PoolClaim {
    ///         // A real gate checks a signed cookie and reads its account.
    ///         let account = req.header_str("x-known-account").and_then(|v| v.parse().ok());
    ///         let claim = PoolClaim::of(req);
    ///         match account {
    ///             Some(account) => claim.kept_for(account),
    ///             None => claim,
    ///         }
    ///     }
    /// }
    /// ```
    fn pool_claim(&self, who: &Self::Identity, req: &Request<'_>) -> PoolClaim {
        let _ = who;
        PoolClaim::of(req)
    }

    /// The fewest threads the pool of `class` must have for this gate's own
    /// work: a gate whose checks wait inside a cap of their own (a line
    /// for slow hashing, say) holds up to that many of the pool's threads.
    /// [`Builder::build`](crate::Builder::build) refuses an app whose routes
    /// use a pool smaller than this, so the mistake shows at the start, not
    /// under load. The default needs nothing.
    ///
    /// ```
    /// use serve_net::WorkClass;
    /// use web_net::{App, Denial, Gate, Guest, Request, get};
    ///
    /// struct Capped;
    /// impl Gate for Capped {
    ///     type Identity = Guest;
    ///     type Rule = ();
    ///     fn authenticate(&self, _: &Request<'_>) -> Result<Guest, Denial> {
    ///         Ok(Guest)
    ///     }
    ///     fn authorize(&self, _: &Guest, _: &(), _: &Request<'_>) -> Result<(), Denial> {
    ///         Ok(())
    ///     }
    ///     fn pool_needs(&self, class: WorkClass) -> usize {
    ///         if class == WorkClass::Io { 20 } else { 0 }
    ///     }
    /// }
    ///
    /// let route = || get("/in", |cx| cx.text(200, "in")).public().work(WorkClass::Io);
    /// let small = App::with_gate(Capped).pool(WorkClass::Io, 10, 64).route(route()).build();
    /// assert!(small.is_err());
    /// let big = App::with_gate(Capped).pool(WorkClass::Io, 36, 64).route(route()).build();
    /// assert!(big.is_ok());
    /// ```
    fn pool_needs(&self, class: serve_net::WorkClass) -> usize {
        let _ = class;
        0
    }
}

/// How a request may use a work pool: the client it counts as, and the
/// account a place is kept for. See [`Gate::pool_claim`].
///
/// ```
/// use web_net::PoolClaim;
///
/// let a = PoolClaim::key(7);
/// assert!(!a.is_kept());
/// assert!(a.kept_for(42).is_kept());
/// assert!(!PoolClaim::shared().is_kept());
/// let v6 = PoolClaim::address("2001:db8:1:2::7".parse().unwrap());
/// assert_eq!(v6, PoolClaim::address("2001:db8:1:2::99".parse().unwrap()));
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolClaim {
    /// The client: an address (IPv6 by its /64), or the program's key, kept
    /// apart so a key never counts as the address with the same number.
    pub(crate) client: Option<(Space, u128)>,
    /// An IPv6 client's /48, which one customer often holds whole.
    pub(crate) wide: Option<u128>,
    /// The account a place is kept for.
    pub(crate) account: Option<u128>,
}

/// Where a client key comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Space {
    Address,
    Key,
}

impl PoolClaim {
    /// Counted by the client address serve-net trusts for this request
    /// (the peer, or the address a trusted proxy named), as
    /// [`address`](Self::address) counts it.
    ///
    /// With no address it can trust (unknown, a Unix socket, FastCGI, or an
    /// address on this machine, such as a proxy here that names no client)
    /// the request counts as no one in particular and no share applies,
    /// since every client would look like one. A proxy on another machine
    /// that serve-net is not told to trust counts as one client too: tell
    /// serve-net to trust it. A program behind such a door gives its own key
    /// from what its front hands on, in its gate's
    /// [`pool_claim`](Gate::pool_claim): [`address`](Self::address) with
    /// the client address the front reports, or [`key`](Self::key).
    #[must_use]
    pub fn of(req: &Request<'_>) -> Self {
        use serve_net::IngressKind;
        let client = req.env.client();
        match (client.ingress(), client.addr()) {
            (IngressKind::Unix | IngressKind::FastCgi, _) | (_, None) => Self::shared(),
            (_, Some(a)) if a.is_loopback() || a.to_canonical().is_loopback() => Self::shared(),
            (_, Some(a)) => Self::address(a),
        }
    }

    /// Counted by a client address. An IPv4 address counts alone, also when
    /// it comes as an IPv4-mapped or NAT64 (`64:ff9b::/96`) address. An IPv6
    /// address counts by its /64, which one client usually holds whole, and
    /// by its /48, which one customer often holds: a /64 may hold a quarter
    /// of a pool's places, a /48 half.
    #[must_use]
    pub fn address(addr: std::net::IpAddr) -> Self {
        use std::net::IpAddr;
        match addr {
            IpAddr::V4(a) => Self {
                client: Some((Space::Address, u128::from(u32::from(a)))),
                wide: None,
                account: None,
            },
            IpAddr::V6(a) => {
                let bits = u128::from(a);
                // NAT64's well-known prefix carries an IPv4 address.
                const NAT64: u128 = 0x0064_ff9b_u128 << 96;
                match a.to_ipv4_mapped() {
                    Some(v4) => Self::address(IpAddr::V4(v4)),
                    None if bits >> 32 == NAT64 >> 32 => {
                        Self::address(IpAddr::V4(std::net::Ipv4Addr::from(bits as u32)))
                    }
                    None => Self {
                        client: Some((Space::Address, (bits >> 64) | (1 << 127))),
                        wide: Some(bits >> 80),
                        account: None,
                    },
                }
            }
        }
    }

    /// Counted by `key`: the program's own way of telling clients apart
    /// (the same one its limits count by), which may hold a quarter of a
    /// pool's places.
    #[must_use]
    pub const fn key(key: u128) -> Self {
        Self {
            client: Some((Space::Key, key)),
            wide: None,
            account: None,
        }
    }

    /// Counted as no one in particular: no share applies.
    #[must_use]
    pub const fn shared() -> Self {
        Self {
            client: None,
            wide: None,
            account: None,
        }
    }

    /// The same claim, vouched for: a place is kept for `account` (a known
    /// browser's account, say). Each pool keeps a quarter more places, on
    /// top of its own, for such claims. An account holds at most one of
    /// them at a time, and a client at most a quarter of them (a /48 half),
    /// so many accounts from one place cannot take them all. Past that, the
    /// claim counts like any other.
    #[must_use]
    pub const fn kept_for(self, account: u128) -> Self {
        Self {
            account: Some(account),
            ..self
        }
    }

    /// Whether a place is kept for it.
    #[must_use]
    pub const fn is_kept(&self) -> bool {
        self.account.is_some()
    }
}

/// A rule that cannot be made: the rule type of [`Open`], whose routes can
/// only be public.
///
/// ```
/// use web_net::{Gate, NoRule, Open};
///
/// // No value of `NoRule` exists, so no route of an `Open` app can carry a rule.
/// fn rule_type<G: Gate<Rule = NoRule>>(_: &G) {}
/// rule_type(&Open);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoRule {}

/// The default gate: every visitor is a [`Guest`], and only routes declared
/// [`public`](crate::Route::public) can exist.
///
/// ```
/// use web_net::{App, Open, get};
///
/// let app = App::with_gate(Open).route(get("/", |cx| cx.text(200, "hi"))).build()?;
/// let r = serve_net::testing::respond(&app, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
/// assert_eq!(r.text(), "hi");
/// # Ok::<(), web_net::BuildError>(())
/// ```
#[derive(Clone, Copy, Debug, Default)]
pub struct Open;

impl Gate for Open {
    type Identity = Guest;
    type Rule = NoRule;

    #[inline]
    fn authenticate(&self, _req: &Request<'_>) -> Result<Guest, Denial> {
        Ok(Guest)
    }

    fn authorize(&self, _who: &Guest, rule: &NoRule, _req: &Request<'_>) -> Result<(), Denial> {
        match *rule {}
    }
}

/// What the visitor is told when a gate denies.
///
/// ```
/// use web_net::{Denial, DenialKind};
///
/// assert_eq!(Denial::hidden("post.draft").kind(), DenialKind::Hidden);
/// assert_eq!(Denial::with_status(429, "rate.limited").kind(), DenialKind::Status(429));
/// ```
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DenialKind {
    /// Sign in first: a 303 to the site's sign-in page for a page request,
    /// a 401 otherwise.
    SignIn,
    /// 403 Forbidden.
    Forbidden,
    /// 404 Not Found: the visitor is not told that the thing exists.
    Hidden,
    /// Another 4xx status (a 429 for a standing limit, for example).
    Status(u16),
    /// 503 Service Unavailable: the gate cannot decide now (its stores are
    /// down) and fails closed; the client may retry.
    Unavailable,
}

/// A refusal from a gate: what the visitor sees, and a stable code for logs
/// and events (never shown to the visitor).
///
/// ```
/// use web_net::Denial;
///
/// let d = Denial::forbidden("admin.only");
/// assert_eq!((d.status(), d.code()), (403, "admin.only"));
/// assert_eq!(d.to_string(), "denied (403): admin.only");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Denial {
    kind: DenialKind,
    code: &'static str,
    cookie: Option<Box<str>>,
    retry_after: Option<u32>,
}

impl Denial {
    /// Sign in first.
    ///
    /// ```
    /// use web_net::{Denial, DenialKind};
    ///
    /// let d = Denial::sign_in("session.none");
    /// assert_eq!((d.kind(), d.status()), (DenialKind::SignIn, 401));
    /// ```
    #[must_use]
    pub const fn sign_in(code: &'static str) -> Self {
        Self {
            kind: DenialKind::SignIn,
            code,
            cookie: None,
            retry_after: None,
        }
    }

    /// 403 Forbidden.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::forbidden("account.locked").status(), 403);
    /// ```
    #[must_use]
    pub const fn forbidden(code: &'static str) -> Self {
        Self {
            kind: DenialKind::Forbidden,
            code,
            cookie: None,
            retry_after: None,
        }
    }

    /// 404 Not Found, hiding that the resource exists.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::hidden("post.draft").status(), 404);
    /// ```
    #[must_use]
    pub const fn hidden(code: &'static str) -> Self {
        Self {
            kind: DenialKind::Hidden,
            code,
            cookie: None,
            retry_after: None,
        }
    }

    /// Another client-error status (429, 451, ...). A status outside 400
    /// to 499 is answered as 403: a gate cannot turn a denial into a success
    /// or a server error.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::with_status(429, "rate.limited").status(), 429);
    /// assert_eq!(Denial::with_status(500, "oops").status(), 403);
    /// ```
    #[must_use]
    pub const fn with_status(status: u16, code: &'static str) -> Self {
        let kind = if matches!(status, 400..=499) {
            DenialKind::Status(status)
        } else {
            DenialKind::Forbidden
        };
        Self {
            kind,
            code,
            cookie: None,
            retry_after: None,
        }
    }

    /// 503 Service Unavailable: the gate cannot decide now (a store it
    /// needs is down) and fails closed. Clients and load balancers read it
    /// as "try again", not "you may not".
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// let d = Denial::unavailable("gate.unavailable").retry_after(5);
    /// assert_eq!((d.status(), d.retry_seconds()), (503, Some(5)));
    /// ```
    #[must_use]
    pub const fn unavailable(code: &'static str) -> Self {
        Self {
            kind: DenialKind::Unavailable,
            code,
            cookie: None,
            retry_after: None,
        }
    }

    /// A `Retry-After: <seconds>` field on the refusal. Sent only when the
    /// status is 429 or 503, the statuses a client retries.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// let d = Denial::with_status(429, "rate.limited").retry_after(30);
    /// assert_eq!(d.retry_seconds(), Some(30));
    /// ```
    #[must_use]
    pub const fn retry_after(mut self, seconds: u32) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    /// The `Retry-After` seconds, if any.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::forbidden("account.locked").retry_seconds(), None);
    /// assert_eq!(Denial::unavailable("store.down").retry_after(5).retry_seconds(), Some(5));
    /// ```
    #[must_use]
    pub const fn retry_seconds(&self) -> Option<u32> {
        self.retry_after
    }

    /// A `Set-Cookie` value the refusal carries (a dead session's cookie
    /// cleared): written on the denial's reply.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// let d = Denial::sign_in("session.expired").with_cookie("sid=; Max-Age=0; Path=/");
    /// assert_eq!(d.cookie(), Some("sid=; Max-Age=0; Path=/"));
    /// ```
    #[must_use]
    pub fn with_cookie(mut self, set_cookie: impl Into<Box<str>>) -> Self {
        self.cookie = Some(set_cookie.into());
        self
    }

    /// The `Set-Cookie` value, if any.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::forbidden("account.locked").cookie(), None);
    /// assert!(Denial::sign_in("session.expired").with_cookie("sid=; Max-Age=0").cookie().is_some());
    /// ```
    #[must_use]
    pub fn cookie(&self) -> Option<&str> {
        self.cookie.as_deref()
    }

    /// What the visitor is told.
    ///
    /// ```
    /// use web_net::{Denial, DenialKind};
    ///
    /// assert_eq!(Denial::unavailable("store.down").kind(), DenialKind::Unavailable);
    /// ```
    #[must_use]
    pub const fn kind(&self) -> DenialKind {
        self.kind
    }

    /// The code for logs and events.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::hidden("post.draft").code(), "post.draft");
    /// ```
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// The status answered when no sign-in page applies.
    ///
    /// ```
    /// use web_net::Denial;
    ///
    /// assert_eq!(Denial::sign_in("session.none").status(), 401);
    /// assert_eq!(Denial::unavailable("store.down").status(), 503);
    /// ```
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self.kind {
            DenialKind::SignIn => 401,
            DenialKind::Forbidden => 403,
            DenialKind::Hidden => 404,
            DenialKind::Status(s) => s,
            DenialKind::Unavailable => 503,
        }
    }
}

impl fmt::Debug for Denial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Denial")
            .field("kind", &self.kind)
            .field("code", &self.code)
            .field("cookie", &self.cookie.as_ref().map(|_| "<set>"))
            .field("retry_after", &self.retry_after)
            .finish()
    }
}

impl fmt::Display for Denial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "denied ({}): {}", self.status(), self.code)
    }
}

impl std::error::Error for Denial {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_denial_statuses() {
        assert_eq!(Denial::sign_in("a").status(), 401);
        assert_eq!(Denial::forbidden("a").status(), 403);
        assert_eq!(Denial::hidden("a").status(), 404);
        assert_eq!(Denial::with_status(429, "a").status(), 429);
        assert_eq!(Denial::with_status(200, "a").status(), 403);
        assert_eq!(Denial::with_status(500, "a").status(), 403);
        assert_eq!(Denial::forbidden("x.y").code(), "x.y");
        assert_eq!(Denial::unavailable("a").status(), 503);
        assert_eq!(Denial::unavailable("a").kind(), DenialKind::Unavailable);
        assert_eq!(Denial::unavailable("a").retry_seconds(), None);
        assert_eq!(
            Denial::forbidden("a").retry_after(3).retry_seconds(),
            Some(3)
        );
    }
}

#[cfg(test)]
mod pool_claim_tests {
    use super::PoolClaim;

    fn at(a: &str) -> PoolClaim {
        PoolClaim::address(a.parse().unwrap())
    }

    #[test]
    fn test_ipv6_counts_by_its_64_and_its_48() {
        let a = at("2001:db8:1:2::7");
        assert_eq!(a.client, at("2001:db8:1:2:ffff::1").client, "same /64");
        assert_ne!(a.client, at("2001:db8:1:3::7").client, "another /64");
        assert_eq!(a.wide, at("2001:db8:1:3::7").wide, "same /48");
        assert_ne!(a.wide, at("2001:db8:2:2::7").wide, "another /48");
        assert!(a.wide.is_some());
    }

    #[test]
    fn test_ipv4_counts_alone_however_it_comes() {
        let v4 = at("192.0.2.33");
        assert_eq!(v4, at("::ffff:192.0.2.33"), "IPv4-mapped");
        assert_eq!(v4, at("64:ff9b::192.0.2.33"), "NAT64");
        assert_eq!(v4.wide, None);
        assert_ne!(v4.client, at("192.0.2.34").client);
    }

    #[test]
    fn test_a_key_never_counts_as_an_address() {
        let n = u128::from(u32::from(std::net::Ipv4Addr::new(192, 0, 2, 33)));
        assert_ne!(PoolClaim::key(n).client, at("192.0.2.33").client);
        assert_eq!(PoolClaim::shared().client, None);
    }
}
