//! An IdP and an auth-checking proxy, used to put a Canton Admin API behind
//! token auth.
//!
//! The localnet participants serve their Admin API without auth, so nothing in
//! the e2e suite would exercise the token path that an operator needs once
//! Splice turns Admin API auth on. These two pieces close that gap without
//! touching the localnet bundle:
//!
//! - [`FakeIdp`] serves an OIDC discovery document and a client-credentials
//!   token endpoint. It issues a new short-lived token on every request, so
//!   a node that runs for a few seconds must replace its token.
//! - [`AuthGate`] is an HTTP/2 proxy in front of the real Admin API port. It
//!   forwards a call only when its bearer token is one the IdP issued, and
//!   answers every other call with gRPC `UNAUTHENTICATED`, as Canton does.

use std::{
    convert::Infallible,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result};
use hyper::{
    Body, Client, Request, Response, Server,
    client::HttpConnector,
    header::AUTHORIZATION,
    server::conn::AddrIncoming,
    service::{make_service_fn, service_fn},
};
use tokio::{net::TcpListener, task::JoinHandle};
use wiremock::{
    Mock, MockServer, Respond, ResponseTemplate,
    matchers::{body_string_contains, method, path},
};

/// The client the IdP knows. The values need no URL encoding, so the token
/// request can be matched on its raw form body.
pub const CLIENT_ID: &str = "decman-it-admin";
pub const CLIENT_SECRET: &str = "decman-it-admin-secret";
pub const AUDIENCE: &str = "decman-it-admin-api";

/// Seconds each issued token lives. DecMan replaces a token at half its
/// lifetime, so it fetches a new one every 2 seconds.
pub const TOKEN_LIFETIME_SECS: u64 = 4;

type Issued = Arc<Mutex<Vec<String>>>;

pub struct FakeIdp {
    server: MockServer,
    issued: Issued,
}

impl FakeIdp {
    pub async fn start() -> Self {
        let server = MockServer::start().await;
        let issued = Issued::default();

        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": server.uri(),
                "token_endpoint": format!("{}/token", server.uri()),
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=client_credentials"))
            .and(body_string_contains(format!("client_id={CLIENT_ID}")))
            .and(body_string_contains(format!(
                "client_secret={CLIENT_SECRET}"
            )))
            .and(body_string_contains(format!("audience={AUDIENCE}")))
            .respond_with(MintToken(issued.clone()))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": "invalid_client",
            })))
            .with_priority(2)
            .mount(&server)
            .await;

        Self { server, issued }
    }

    /// The value for `DECPM_CANTON_ADMIN_AUTH_URL`.
    pub fn well_known_url(&self) -> String {
        format!("{}/.well-known/openid-configuration", self.server.uri())
    }

    /// How many tokens the IdP has issued.
    pub fn issued(&self) -> usize {
        self.issued.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

struct MintToken(Issued);

impl Respond for MintToken {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        let mut issued = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let token = format!("it-admin-token-{}", issued.len() + 1);
        issued.push(token.clone());
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": token,
            "token_type": "Bearer",
            "expires_in": TOKEN_LIFETIME_SECS,
        }))
    }
}

#[derive(Default)]
struct Counts {
    forwarded: AtomicUsize,
    refused: AtomicUsize,
}

pub struct AuthGate {
    /// Loopback port the gate listens on; point the client here.
    pub port: u16,
    counts: Arc<Counts>,
    server: JoinHandle<()>,
}

impl AuthGate {
    /// Listen on an ephemeral loopback port and forward calls that carry a
    /// token from `idp` to `127.0.0.1:upstream_port`.
    pub async fn start(upstream_port: u16, idp: &FakeIdp) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .context("binding the auth gate listener")?;
        let port = listener
            .local_addr()
            .context("auth gate local_addr")?
            .port();
        let incoming =
            AddrIncoming::from_listener(listener).context("wrapping the auth gate listener")?;

        let client: Client<HttpConnector, Body> = Client::builder().http2_only(true).build_http();
        let counts = Arc::new(Counts::default());
        let issued = idp.issued.clone();
        let service_counts = counts.clone();
        let make_service = make_service_fn(move |_| {
            let client = client.clone();
            let issued = issued.clone();
            let counts = service_counts.clone();
            async move {
                Ok::<_, Infallible>(service_fn(move |request| {
                    gate(
                        request,
                        upstream_port,
                        client.clone(),
                        issued.clone(),
                        counts.clone(),
                    )
                }))
            }
        });
        let server = tokio::spawn(async move {
            if let Err(e) = Server::builder(incoming)
                .http2_only(true)
                .serve(make_service)
                .await
            {
                tracing::warn!("auth gate stopped: {e}");
            }
        });

        tracing::info!("auth gate on 127.0.0.1:{port} -> 127.0.0.1:{upstream_port}");
        Ok(Self {
            port,
            counts,
            server,
        })
    }

    /// Calls the gate let through to Canton.
    pub fn forwarded(&self) -> usize {
        self.counts.forwarded.load(Ordering::SeqCst)
    }

    /// Calls the gate refused for a missing or unknown token.
    pub fn refused(&self) -> usize {
        self.counts.refused.load(Ordering::SeqCst)
    }
}

impl Drop for AuthGate {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn gate(
    mut request: Request<Body>,
    upstream_port: u16,
    client: Client<HttpConnector, Body>,
    issued: Issued,
    counts: Arc<Counts>,
) -> Result<Response<Body>, Infallible> {
    let token = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::to_string);
    let known = token.is_some_and(|token| {
        issued
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&token)
    });
    if !known {
        counts.refused.fetch_add(1, Ordering::SeqCst);
        return Ok(grpc_error(16, "missing or unknown bearer token"));
    }
    counts.forwarded.fetch_add(1, Ordering::SeqCst);

    let path = request
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_string();
    let Ok(uri) = format!("http://127.0.0.1:{upstream_port}{path}").parse() else {
        return Ok(grpc_error(13, "auth gate could not build the upstream URI"));
    };
    *request.uri_mut() = uri;
    // The gate does the checking, so the localnet participant never sees the
    // token.
    request.headers_mut().remove(AUTHORIZATION);
    Ok(client
        .request(request)
        .await
        .unwrap_or_else(|_| grpc_error(14, "auth gate could not reach the Admin API")))
}

/// A trailers-only gRPC error response.
fn grpc_error(code: u8, message: &str) -> Response<Body> {
    Response::builder()
        .header("content-type", "application/grpc")
        .header("grpc-status", code.to_string())
        .header("grpc-message", message)
        .body(Body::empty())
        .unwrap_or_default()
}
