//! CSRF tokens a gate issues with a scope (a sign-in form's token bound to a
//! pre-session id and the scope `login`) pass web-net's check, and tokens
//! web-net issues for that identity pass the gate's own check.

use serve_net::testing::respond;
use web_net::csrf_sec::{Binding, Csrf};
use web_net::{App, Context, Denial, Gate, Identity, Request, get, post};

const KEY: [u8; 32] = *b"csrf scope test key, 32 bytes!!!";
const PRE: &[u8] = b"pre-session-id-from-the-cookie";

/// A guest with a pre-session id, and the scope the gate uses for it.
struct Visitor {
    scope: Option<&'static str>,
}

impl Identity for Visitor {
    fn is_guest(&self) -> bool {
        true
    }
    fn csrf_binding(&self) -> Option<&[u8]> {
        Some(PRE)
    }
    fn csrf_scope(&self) -> Option<&str> {
        self.scope
    }
}

struct Doorman {
    scope: Option<&'static str>,
}

impl Gate for Doorman {
    type Identity = Visitor;
    type Rule = ();
    fn authenticate(&self, _: &Request<'_>) -> Result<Visitor, Denial> {
        Ok(Visitor { scope: self.scope })
    }
    fn authorize(&self, _: &Visitor, _: &(), _: &Request<'_>) -> Result<(), Denial> {
        Ok(())
    }
}

fn app(scope: Option<&'static str>) -> App<Doorman> {
    App::with_gate(Doorman { scope })
        .csrf(KEY)
        .route(
            get("/login", |cx: &mut Context<'_, Visitor>| {
                let t = cx.csrf_token()?;
                cx.text(200, &t)
            })
            .public(),
        )
        .route(
            post("/login", |cx: &mut Context<'_, Visitor>| {
                cx.text(200, "signed in")
            })
            .public(),
        )
        .build()
        .unwrap()
}

/// The gate's own engine: the same key and the site's origin.
fn gate_engine() -> Csrf {
    Csrf::new(KEY, "http://localhost").unwrap()
}

fn post_login(app: &App<Doorman>, token: &str) -> u16 {
    let raw = format!(
        "POST /login HTTP/1.1\r\nHost: localhost\r\nOrigin: http://localhost\r\nSec-Fetch-Site: same-origin\r\nX-CSRF-Token: {token}\r\nContent-Length: 0\r\n\r\n"
    );
    respond(app, raw.as_bytes()).status
}

#[test]
fn test_gate_issued_login_token_passes_with_the_same_scope() {
    let token = gate_engine()
        .issue_with(&Binding::new(PRE).scope("login"))
        .unwrap();
    assert_eq!(post_login(&app(Some("login")), token.as_str()), 200);
}

#[test]
fn test_scope_is_part_of_the_binding() {
    let scoped = gate_engine()
        .issue_with(&Binding::new(PRE).scope("login"))
        .unwrap();
    // An identity that leaves the scope out does not accept the gate's token,
    assert_eq!(post_login(&app(None), scoped.as_str()), 403);
    // nor one with another scope,
    assert_eq!(post_login(&app(Some("signup")), scoped.as_str()), 403);
    // and a token without the scope does not pass a scoped identity.
    let bare = gate_engine().issue_with(&Binding::new(PRE)).unwrap();
    assert_eq!(post_login(&app(Some("login")), bare.as_str()), 403);
}

#[test]
fn test_web_net_issued_token_passes_the_gates_check() {
    let app = app(Some("login"));
    let r = respond(&app, b"GET /login HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(r.status, 200);
    let token = r.text().to_owned();
    assert!(
        gate_engine()
            .verify_with(&Binding::new(PRE).scope("login"), &token)
            .is_ok()
    );
    assert!(
        gate_engine()
            .verify_with(&Binding::new(PRE), &token)
            .is_err()
    );
    assert_eq!(post_login(&app, &token), 200);
}

#[test]
fn test_weak_key_is_a_build_problem() {
    let built = App::builder()
        .csrf([7u8; 32])
        .route(post("/", |cx| cx.text(200, "x")))
        .build();
    let Err(err) = built else {
        panic!("a weak key does not build");
    };
    assert!(err.to_string().contains("csrf"), "{err}");
}
