//! Tokens for the SV participant's Admin API check, and a fake IdP that
//! issues them to DecMan.
//!
//! `integration-tests/env.sh` sets the shared secret, the audience and the
//! user that the participant accepts once the `canton_admin_auth` phase turns
//! its check on. [`FakeIdp`] serves an OIDC discovery document and a
//! client-credentials token endpoint. It signs a new short-lived HS256 JWT on
//! every request, so a node that runs for a while must replace its token.

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use wiremock::{
    Mock, MockServer, Respond, ResponseTemplate,
    matchers::{body_string_contains, method, path},
};

/// The client the IdP knows. The values need no URL encoding, so the token
/// request can be matched on its raw form body.
pub const CLIENT_ID: &str = "decman-it-admin";
pub const CLIENT_SECRET: &str = "decman-it-admin-secret";
pub const SCOPE: &str = "canton-admin";

/// Seconds each issued token lives. DecMan replaces a token at half its
/// lifetime, and Canton allows no clock leeway, so 10s leaves margin on a
/// loaded runner.
pub const TOKEN_LIFETIME_SECS: u64 = 10;

/// What the participant accepts once its Admin API check is on.
#[derive(Clone)]
pub struct LocalnetAdminAuth {
    pub secret: String,
    pub audience: String,
    pub decman_user: String,
}

#[derive(Serialize)]
struct Claims<'a> {
    sub: &'a str,
    aud: &'a str,
    iat: u64,
    exp: u64,
    jti: u64,
}

impl LocalnetAdminAuth {
    pub fn from_env() -> Result<Self> {
        let read = |key: &str| std::env::var(key).with_context(|| format!("{key} is not set"));
        Ok(Self {
            secret: read("LOCALNET_ADMIN_AUTH_SECRET")?,
            audience: read("LOCALNET_ADMIN_AUTH_AUDIENCE")?,
            decman_user: read("LOCALNET_ADMIN_AUTH_DECMAN_USER")?,
        })
    }

    /// A token DecMan's user may use for `lifetime_secs` from now.
    pub fn token(&self, lifetime_secs: u64) -> Result<String> {
        mint(
            &self.decman_user,
            &self.audience,
            &self.secret,
            lifetime_secs,
            0,
        )
    }
}

/// An HS256 JWT. A `lifetime_secs` of 0 gives a token that expired a minute
/// ago.
pub fn mint(sub: &str, aud: &str, secret: &str, lifetime_secs: u64, jti: u64) -> Result<String> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let (iat, exp) = match lifetime_secs {
        0 => (now - 120, now - 60),
        lifetime => (now, now + lifetime),
    };
    let claims = Claims {
        sub,
        aud,
        iat,
        exp,
        jti,
    };
    Ok(jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes())?,
    )?)
}

pub struct FakeIdp {
    server: MockServer,
    issued: Arc<AtomicU64>,
}

impl FakeIdp {
    pub async fn start(auth: &LocalnetAdminAuth) -> Self {
        let server = MockServer::start().await;
        let issued = Arc::new(AtomicU64::new(0));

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
            .and(body_string_contains(format!("audience={}", auth.audience)))
            .and(body_string_contains(format!("scope={SCOPE}")))
            .respond_with(MintToken {
                auth: auth.clone(),
                issued: issued.clone(),
            })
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

    /// The `DECPM_CANTON_ADMIN_AUTH_*` settings for DecMan.
    pub fn decman_env(&self, auth: &LocalnetAdminAuth) -> Vec<(String, String)> {
        [
            (
                "DECPM_CANTON_ADMIN_AUTH_URL",
                format!("{}/.well-known/openid-configuration", self.server.uri()),
            ),
            ("DECPM_CANTON_ADMIN_AUTH_CLIENT_ID", CLIENT_ID.to_string()),
            (
                "DECPM_CANTON_ADMIN_AUTH_CLIENT_SECRET",
                CLIENT_SECRET.to_string(),
            ),
            ("DECPM_CANTON_ADMIN_AUTH_AUDIENCE", auth.audience.clone()),
            ("DECPM_CANTON_ADMIN_AUTH_SCOPE", SCOPE.to_string()),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
    }

    /// How many tokens the IdP has issued.
    pub fn issued(&self) -> u64 {
        self.issued.load(Ordering::SeqCst)
    }
}

struct MintToken {
    auth: LocalnetAdminAuth,
    issued: Arc<AtomicU64>,
}

impl Respond for MintToken {
    fn respond(&self, _request: &wiremock::Request) -> ResponseTemplate {
        let jti = self.issued.fetch_add(1, Ordering::SeqCst) + 1;
        match mint(
            &self.auth.decman_user,
            &self.auth.audience,
            &self.auth.secret,
            TOKEN_LIFETIME_SECS,
            jti,
        ) {
            Ok(token) => ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": token,
                "token_type": "Bearer",
                "expires_in": TOKEN_LIFETIME_SECS,
            })),
            Err(e) => ResponseTemplate::new(500).set_body_string(format!("minting failed: {e:#}")),
        }
    }
}
